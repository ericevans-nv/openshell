// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Connect named, operator-selected Relay request intercepts to OpenShell's HTTP hook.

mod catalog;

pub use catalog::{RelayCatalog, gateway_services};
#[cfg(feature = "relay-plugins")]
pub use catalog::{load_plugin_services, supervisor_services};

use std::sync::{Arc, RwLock};

use miette::{Result, miette};
pub use nemo_relay_types::api::llm::{LlmRequest, LlmRequestInterceptOutcome};
pub use nemo_relay_types::api::runtime::callbacks::LlmRequestInterceptFn;
pub use nemo_relay_types::error::FlowError;
use openshell_core::extension_protocol::http_hooks_middleware_metadata;
use openshell_core::middleware::{
    HttpRequestHookResultStream, HttpRequestView, InProcessMiddleware,
};
use openshell_core::proto::{
    HttpBodyMode, HttpContinue, HttpInspect, HttpPreflightResult, HttpRequestHookEvent,
    HttpRequestHookResult, HttpRequestResult, HttpUnchanged, HttpWholeBodyMode,
    HttpWholeBodyResult, MiddlewareBinding, MiddlewareManifest, SupervisorMiddlewareOperation,
    SupervisorMiddlewarePhase, http_inspect, http_preflight_result, http_request_hook_event,
    http_request_hook_result, http_whole_body_result,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

const BODY_LIMIT: u64 = 16 * 1024;

type BindCallback = dyn Fn(&prost_types::Struct) -> Result<LlmRequestInterceptFn> + Send + Sync;

static CALLBACKS: RwLock<Vec<Arc<RelayRequestMiddleware>>> = RwLock::new(Vec::new());

/// Register an application-owned callback before OpenShell builds its middleware registry.
///
/// # Errors
/// Returns an error for a duplicate name or an unavailable registration lock.
pub fn register_relay_callback(name: &str, callback: LlmRequestInterceptFn) -> Result<()> {
    register(RelayRequestMiddleware::new(name, callback))
}

/// Register a factory that validates one attachment's config and binds a Relay callback.
///
/// OpenShell calls the factory during policy validation and again for each matched
/// request. The factory must only validate settings and construct the callable.
///
/// # Errors
/// Returns an error for a duplicate name or an unavailable registration lock.
pub fn register_configured_relay_callback(
    name: &str,
    bind_callback: impl Fn(&prost_types::Struct) -> Result<LlmRequestInterceptFn>
    + Send
    + Sync
    + 'static,
) -> Result<()> {
    register(RelayRequestMiddleware::configured(name, bind_callback))
}

fn register(middleware: RelayRequestMiddleware) -> Result<()> {
    let mut callbacks = CALLBACKS
        .write()
        .map_err(|_| miette!("Relay registration lock failed"))?;
    let name = &middleware.name;
    if callbacks.iter().any(|entry| &entry.name == name) {
        return Err(miette!("duplicate Relay middleware registration '{name}'"));
    }
    callbacks.push(Arc::new(middleware));
    Ok(())
}

pub(super) fn callbacks() -> Vec<Arc<dyn InProcessMiddleware>> {
    CALLBACKS
        .read()
        .expect("Relay registration lock")
        .iter()
        .cloned()
        .map(|callback| -> Arc<dyn InProcessMiddleware> { callback })
        .collect()
}

/// A bounded, named HTTP request hook using a Relay callable.
pub struct RelayRequestMiddleware {
    name: String,
    bind_callback: Option<Arc<BindCallback>>,
    descriptor_accepts_config: bool,
}

impl RelayRequestMiddleware {
    /// Supply an executable hook for a compiled or plugin-backed registration.
    pub fn new(name: &str, callback: LlmRequestInterceptFn) -> Self {
        Self::configured(name, move |config| {
            require_empty_config(config)?;
            Ok(Arc::clone(&callback))
        })
    }

    fn configured(
        name: &str,
        bind_callback: impl Fn(&prost_types::Struct) -> Result<LlmRequestInterceptFn>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            name: name.to_owned(),
            bind_callback: Some(Arc::new(bind_callback)),
            descriptor_accepts_config: false,
        }
    }

    fn descriptor(name: &str, accepts_config: bool) -> Self {
        Self {
            name: name.to_owned(),
            bind_callback: None,
            descriptor_accepts_config: accepts_config,
        }
    }
}

fn require_empty_config(config: &prost_types::Struct) -> Result<()> {
    if !config.fields.is_empty() {
        return Err(miette!("configure the Relay check where it is registered"));
    }
    Ok(())
}

#[tonic::async_trait]
impl InProcessMiddleware for RelayRequestMiddleware {
    async fn describe(&self) -> MiddlewareManifest {
        MiddlewareManifest {
            name: self.name.clone(),
            service_version: env!("CARGO_PKG_VERSION").into(),
            extension: Some(http_hooks_middleware_metadata(
                &self.name,
                openshell_core::VERSION,
            )),
            bindings: vec![MiddlewareBinding {
                operation: SupervisorMiddlewareOperation::HttpRequest as i32,
                phase: SupervisorMiddlewarePhase::PreCredentials as i32,
                max_payload_bytes: BODY_LIMIT,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    async fn validate_config(&self, _: &str, config: &prost_types::Struct) -> Result<()> {
        match &self.bind_callback {
            Some(bind_callback) => bind_callback(config).map(|_| ()),
            None if self.descriptor_accepts_config => Ok(()),
            None => require_empty_config(config),
        }
    }

    async fn evaluate_http_request(&self, _: HttpRequestView<'_>) -> Result<HttpRequestResult> {
        Err(miette!("Relay request middleware requires HTTP hooks"))
    }

    async fn open_http_request_hook(
        &self,
        mut input: mpsc::Receiver<HttpRequestHookEvent>,
    ) -> std::result::Result<HttpRequestHookResultStream, Status> {
        let bind_callback = self
            .bind_callback
            .clone()
            .ok_or_else(|| Status::failed_precondition("Relay callback is unavailable"))?;
        let (output, receiver) = mpsc::channel(1);
        tokio::spawn(async move {
            let result = tokio::select! {
                () = output.closed() => return,
                result = evaluate(&mut input, &output, bind_callback.as_ref()) => result,
            };
            if let Err(error) = result {
                let _ = output.send(Err(error)).await;
            }
        });
        Ok(Box::pin(ReceiverStream::new(receiver)))
    }
}

async fn evaluate(
    input: &mut mpsc::Receiver<HttpRequestHookEvent>,
    output: &mpsc::Sender<std::result::Result<HttpRequestHookResult, Status>>,
    bind_callback: &BindCallback,
) -> std::result::Result<(), Status> {
    use http_request_hook_event::Event;
    use http_request_hook_result::Result as Reply;

    let Some(Event::Preflight(preflight)) = input.recv().await.and_then(|event| event.event) else {
        return Err(Status::invalid_argument("expected request preflight"));
    };
    let request = preflight
        .request
        .ok_or_else(|| Status::invalid_argument("missing request head"))?;
    let target = request
        .target
        .ok_or_else(|| Status::invalid_argument("missing request target"))?;
    if target.method != "POST" {
        return send(
            output,
            Reply::PreflightResult(HttpPreflightResult {
                decision: Some(http_preflight_result::Decision::ContinueWithoutBody(
                    HttpContinue {},
                )),
                ..Default::default()
            }),
        )
        .await;
    }

    let callback = bind_callback(&preflight.config.unwrap_or_default())
        .map_err(|_| Status::invalid_argument("invalid Relay request middleware config"))?;

    let mut content_types = request
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("content-type"));
    let json = content_types.next().is_some_and(|header| {
        header
            .value
            .split(';')
            .next()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    });
    let encoded_or_signed = request.headers.iter().any(|header| {
        [
            "content-encoding",
            "content-digest",
            "content-md5",
            "digest",
            "repr-digest",
            "signature",
            "signature-input",
        ]
        .iter()
        .any(|name| header.name.eq_ignore_ascii_case(name))
    });
    let limit = preflight
        .limits
        .map_or(0, |limits| limits.max_whole_body_bytes.min(BODY_LIMIT));
    if !json
        || content_types.next().is_some()
        || encoded_or_signed
        || limit == 0
        || !preflight
            .permitted_body_modes
            .contains(&(HttpBodyMode::WholeBody as i32))
    {
        return Err(Status::failed_precondition(
            "bounded unencoded JSON inspection required",
        ));
    }
    send(
        output,
        Reply::PreflightResult(HttpPreflightResult {
            decision: Some(http_preflight_result::Decision::Inspect(HttpInspect {
                mode: Some(http_inspect::Mode::WholeBody(HttpWholeBodyMode {
                    max_body_bytes: limit,
                })),
            })),
            ..Default::default()
        }),
    )
    .await?;
    if !matches!(
        input.recv().await.and_then(|event| event.event),
        Some(Event::Begin(_))
    ) {
        return Err(Status::invalid_argument("expected request body begin"));
    }
    let Some(Event::WholeBody(body)) = input.recv().await.and_then(|event| event.event) else {
        return Err(Status::invalid_argument("expected complete request body"));
    };
    if body.data.len() as u64 > limit || !body.trailers.is_empty() {
        return Err(Status::failed_precondition(
            "invalid body size or unexpected trailers",
        ));
    }
    let original: Value = serde_json::from_slice(&body.data)
        .map_err(|_| Status::invalid_argument("invalid model request JSON"))?;
    let model = original
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("model-api")
        .to_owned();
    let outcome = callback(
        model,
        LlmRequest {
            headers: Default::default(),
            content: original.clone(),
        },
        None,
    )
    .await
    .map_err(|_| Status::failed_precondition("Relay request intercept failed"))?;
    if !outcome.request.headers.is_empty()
        || outcome.annotated_request.is_some()
        || !outcome.pending_marks.is_empty()
        || !outcome.optimization_contributions.is_empty()
    {
        return Err(Status::failed_precondition(
            "expected a body-only Relay intercept outcome",
        ));
    }
    let body = if outcome.request.content == original {
        http_whole_body_result::Body::Unchanged(HttpUnchanged {})
    } else {
        let replacement = serde_json::to_vec(&outcome.request.content)
            .map_err(|_| Status::internal("could not encode rewritten body"))?;
        if replacement.len() as u64 > limit {
            return Err(Status::failed_precondition(
                "rewritten body exceeds inspection limit",
            ));
        }
        http_whole_body_result::Body::Replacement(replacement)
    };
    send(
        output,
        Reply::WholeBodyResult(HttpWholeBodyResult {
            body: Some(body),
            ..Default::default()
        }),
    )
    .await
}

async fn send(
    output: &mpsc::Sender<std::result::Result<HttpRequestHookResult, Status>>,
    reply: http_request_hook_result::Result,
) -> std::result::Result<(), Status> {
    output
        .send(Ok(HttpRequestHookResult {
            result: Some(reply),
        }))
        .await
        .map_err(|_| Status::cancelled("request hook closed"))
}
