// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::Path;
use std::sync::Arc;

use miette::{Result, miette};
use openshell_core::middleware::InProcessMiddleware;
use serde::Deserialize;

use super::RelayRequestMiddleware;

type MiddlewareList = Vec<Arc<dyn InProcessMiddleware>>;
const CATALOG_CONFIG: &str = "OPENSHELL_RELAY_CATALOG";

/// Operator-owned mapping from OpenShell policy names to worker registrations.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayCatalog {
    #[serde(default)]
    request_intercepts: Vec<Registration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    name: String,
    #[cfg_attr(not(feature = "relay-plugins"), allow(dead_code))]
    plugin_id: String,
    #[cfg_attr(not(feature = "relay-plugins"), allow(dead_code))]
    intercept: String,
    #[serde(default)]
    policy_config: bool,
}

impl RelayCatalog {
    /// Read the trusted catalog shared by the gateway and supervisors.
    ///
    /// # Errors
    /// Returns an error for an unreadable or malformed catalog.
    pub fn read(path: &Path) -> Result<Self> {
        let source = std::fs::read_to_string(path)
            .map_err(|_| miette!("cannot read Relay middleware catalog"))?;
        let catalog: Self =
            toml::from_str(&source).map_err(|_| miette!("invalid Relay middleware catalog"))?;
        let mut names = std::collections::HashSet::new();
        for registration in &catalog.request_intercepts {
            if registration.name.trim().is_empty()
                || registration.plugin_id.trim().is_empty()
                || registration.intercept.trim().is_empty()
                || !names.insert(&registration.name)
            {
                return Err(miette!("empty or duplicate Relay middleware registration"));
            }
        }
        Ok(catalog)
    }

    /// Describe available policy names without loading worker code.
    pub fn descriptors(&self) -> MiddlewareList {
        self.request_intercepts
            .iter()
            .map(|registration| -> Arc<dyn InProcessMiddleware> {
                Arc::new(RelayRequestMiddleware::descriptor(
                    &registration.name,
                    registration.policy_config,
                ))
            })
            .collect()
    }
}

fn configured_catalog() -> Result<RelayCatalog> {
    match std::env::var_os(CATALOG_CONFIG) {
        Some(path) => RelayCatalog::read(Path::new(&path)),
        None => Ok(RelayCatalog::default()),
    }
}

/// Install the descriptors at gateway startup alongside built-in Rust callbacks.
///
/// # Errors
/// Returns an error if the configured catalog cannot be loaded.
pub fn gateway_services() -> Result<MiddlewareList> {
    let mut services = crate::services();
    services.extend(configured_catalog()?.descriptors());
    Ok(services)
}

/// Load the operator's Relay plugin configuration in the trusted supervisor.
///
/// # Errors
/// Returns an error for failed activation or an unresolved catalog entry.
#[cfg(feature = "relay-plugins")]
pub async fn load_plugin_services(
    catalog: &RelayCatalog,
    plugins_config: &Path,
) -> Result<MiddlewareList> {
    use nemo_relay::middleware::callbacks::LlmRequestInterceptFn;
    use nemo_relay::plugin::{DynamicPluginKind, PluginConfig, initialize};
    use nemo_relay::registry::{
        RuntimeRegistrationKind, RuntimeRegistrationOwnerKind, list_runtime_registrations,
    };

    let host = Arc::new(
        initialize(PluginConfig::default(), Some(plugins_config.to_path_buf()))
            .await
            .map_err(|_| miette!("Relay plugin activation failed"))?,
    );
    let report = host.report();
    if !host.is_active() || report.config.has_errors() {
        return Err(miette!("Relay plugin activation failed"));
    }
    let registrations =
        list_runtime_registrations(Some(&[RuntimeRegistrationKind::LlmRequestIntercept].into()))
            .map_err(|_| miette!("cannot read Relay intercept registrations"))?;

    let mut services = MiddlewareList::with_capacity(catalog.request_intercepts.len());
    for descriptor in &catalog.request_intercepts {
        if !report.dynamic_plugins.iter().any(|plugin| {
            plugin.selected
                && plugin.kind == DynamicPluginKind::Worker
                && plugin.plugin_id == descriptor.plugin_id
        }) {
            return Err(miette!(
                "Relay worker for '{}' is unavailable",
                descriptor.name
            ));
        }
        let mut matching = registrations.iter().filter(|entry| {
            entry.local_name == descriptor.intercept
                && entry.owner.kind == RuntimeRegistrationOwnerKind::Plugin
                && entry.owner.plugin_kind.as_deref() == Some(descriptor.plugin_id.as_str())
        });
        let Some(entry) = matching.next() else {
            return Err(miette!(
                "Relay callback for '{}' is unavailable",
                descriptor.name
            ));
        };
        if matching.next().is_some() {
            return Err(miette!(
                "Relay callback for '{}' is ambiguous",
                descriptor.name
            ));
        }
        let effective_name = entry.effective_name.clone();
        let host = Arc::clone(&host);
        let callback: LlmRequestInterceptFn = Arc::new(move |model, request, _| {
            let effective_name = effective_name.clone();
            let host = Arc::clone(&host);
            Box::pin(async move {
                let result =
                    nemo_relay::llm::invoke_llm_request_intercept(&effective_name, &model, request)
                        .await;
                drop(host);
                result
            })
        });
        let service = if descriptor.policy_config {
            RelayRequestMiddleware::configured(&descriptor.name, move |config| {
                let config = openshell_core::proto_struct::struct_to_json_value(config);
                let callback = Arc::clone(&callback);
                Ok(Arc::new(move |model, mut request, annotated| {
                    // Worker-only input. The HTTP hook rejects returned headers.
                    request
                        .headers
                        .insert("x-openshell-relay-policy-config".into(), config.clone());
                    callback(model, request, annotated)
                }))
            })
        } else {
            RelayRequestMiddleware::new(&descriptor.name, callback)
        };
        services.push(Arc::new(service));
    }
    Ok(services)
}

/// Load the worker registrations once and retain them for this supervisor process.
///
/// # Errors
/// Returns an error if the configured catalog or its worker activation fails.
#[cfg(feature = "relay-plugins")]
pub async fn supervisor_services() -> Result<MiddlewareList> {
    static PLUGINS: tokio::sync::OnceCell<MiddlewareList> = tokio::sync::OnceCell::const_new();
    let plugins = PLUGINS
        .get_or_try_init(|| async {
            let catalog = configured_catalog()?;
            if catalog.request_intercepts.is_empty() {
                return Ok(Vec::new());
            }
            let path = std::env::var_os("OPENSHELL_RELAY_PLUGINS_CONFIG").ok_or_else(|| {
                miette!("Relay worker catalog requires OPENSHELL_RELAY_PLUGINS_CONFIG")
            })?;
            load_plugin_services(&catalog, Path::new(&path)).await
        })
        .await?;
    let mut services = crate::services();
    services.extend(plugins.iter().cloned());
    Ok(services)
}
