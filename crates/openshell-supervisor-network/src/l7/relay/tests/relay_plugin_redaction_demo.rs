// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use openshell_core::middleware::InProcessMiddleware;
use openshell_policy_schema::{PolicyDocument, parse_policy, serialize_policy};
use openshell_supervisor_middleware::{ChainRunner, MiddlewareRegistry};
use openshell_supervisor_middleware_builtins::relay::{
    FlowError, LlmRequestInterceptOutcome, register_configured_relay_callback,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

use super::{
    L7EvalContext, NetworkInput, OpaEngine, TEST_POLICY, read_http_head, relay_with_inspection,
};

const REFERENCE: &str = "TEST-CUSTOMER-001";
const REPLACEMENT: &str = "[CUSTOMER_REF]";
type Services = Vec<Arc<dyn InProcessMiddleware>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RedactionSettings {
    reference: String,
    replacement: String,
}

struct Fixture {
    host: &'static str,
    path: &'static str,
    latest_text: &'static str,
    policy: PolicyDocument,
    request: Vec<u8>,
    response: Vec<u8>,
}

impl Fixture {
    fn load(
        format: &'static str,
        host: &'static str,
        path: &'static str,
        latest_text: &'static str,
        policy_file: &str,
    ) -> Self {
        let example = example_dir();
        Self {
            host,
            path,
            latest_text,
            policy: parse_policy(&fs::read_to_string(example.join(policy_file)).unwrap()).unwrap(),
            request: fs::read(example.join(format!("fixtures/{format}-request.json"))).unwrap(),
            response: fs::read(example.join(format!("fixtures/{format}-response.sse"))).unwrap(),
        }
    }
}

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/supervisor-middleware-model-api/plugin-demo")
}

#[tokio::test]
#[ignore = "user-run in-memory OpenShell demo"]
async fn relay_request_callback_smoke() {
    let fixture = Fixture::load(
        "openai",
        "chat.example",
        "/v1/chat/completions",
        "/messages/3/content",
        "callback.yaml",
    );
    let field = fixture.latest_text;
    // Application-owned example callback. Registration takes place before registry construction.
    register_configured_relay_callback("redact-customer-id", move |config| {
        let settings: RedactionSettings =
            serde_json::from_value(openshell_core::proto_struct::struct_to_json_value(config))
                .map_err(|_| miette::miette!("expected string reference and replacement"))?;
        if settings.reference.is_empty() {
            return Err(miette::miette!("reference must be nonempty"));
        }
        let settings = Arc::new(settings);
        Ok(Arc::new(move |_, mut request, _| {
            let settings = Arc::clone(&settings);
            Box::pin(async move {
                let Some(Value::String(text)) = request.content.pointer_mut(field) else {
                    return Err(FlowError::InvalidArgument(
                        "missing fixture user text".into(),
                    ));
                };
                *text = text.replace(settings.reference.as_str(), &settings.replacement);
                Ok(LlmRequestInterceptOutcome::from(request))
            })
        }))
    })
    .unwrap();

    println!("OpenShell in-memory HTTP replay | OpenAI Chat Completions | Rust callback");
    let alternate =
        parse_policy(&fs::read_to_string(example_dir().join("callback-alt.yaml")).unwrap())
            .unwrap();
    verify_redaction(
        &fixture,
        openshell_supervisor_middleware_builtins::services(),
        &[
            (
                "on (callback.yaml)",
                &fixture.policy,
                (REFERENCE, REPLACEMENT),
            ),
            (
                "on (callback-alt.yaml)",
                &alternate,
                ("TEST-CUSTOMER-002", "[ALT_CUSTOMER_REF]"),
            ),
        ],
    )
    .await;
}

#[cfg(feature = "relay-plugin-smoke")]
#[tokio::test]
#[ignore = "requires a signed local Relay Python worker; see the example README"]
async fn relay_request_plugin_smoke() {
    use openshell_supervisor_middleware_builtins::relay::{RelayCatalog, load_plugin_services};

    let fixture = Fixture::load(
        "anthropic",
        "messages.example",
        "/v1/messages",
        "/messages/2/content/0/text",
        "plugin.yaml",
    );
    let alternate =
        parse_policy(&fs::read_to_string(example_dir().join("plugin-alt.yaml")).unwrap()).unwrap();
    let catalog = RelayCatalog::read(&example_dir().join("relay-catalog.toml")).unwrap();
    let gateway = MiddlewareRegistry::connect_services(catalog.descriptors(), Vec::new())
        .await
        .unwrap();
    let gateway_policy =
        openshell_policy::parse_sandbox_policy(&serialize_policy(&fixture.policy).unwrap())
            .unwrap();
    gateway
        .ensure_policy_middlewares_registered(&gateway_policy)
        .unwrap();
    gateway
        .validate_policy_configs(&gateway_policy)
        .await
        .unwrap();
    let alternate_gateway_policy =
        openshell_policy::parse_sandbox_policy(&serialize_policy(&alternate).unwrap()).unwrap();
    gateway
        .validate_policy_configs(&alternate_gateway_policy)
        .await
        .unwrap();
    let mut unknown = gateway_policy;
    unknown
        .network_middlewares
        .get_mut("model-request-check")
        .unwrap()
        .middleware = "example/unknown-request-check".into();
    assert!(
        gateway
            .ensure_policy_middlewares_registered(&unknown)
            .is_err()
    );
    println!("PASS | gateway descriptors admit the configured name and reject an unknown name");

    let config = std::env::var_os("OPENSHELL_RELAY_TEST_PLUGINS_CONFIG")
        .expect("install and enable the fixture worker with Relay");
    let services = load_plugin_services(&catalog, Path::new(&config))
        .await
        .unwrap();
    println!("OpenShell in-memory HTTP replay | Anthropic Messages | local Python worker");
    verify_redaction(
        &fixture,
        services.clone(),
        &[
            (
                "on (plugin.yaml)",
                &fixture.policy,
                (REFERENCE, REPLACEMENT),
            ),
            (
                "on (plugin-alt.yaml)",
                &alternate,
                ("TEST-CUSTOMER-002", "[ALT_CUSTOMER_REF]"),
            ),
        ],
    )
    .await;

    let mut invalid = fixture.policy.clone();
    invalid
        .network_middlewares
        .get_mut("model-request-check")
        .unwrap()
        .config
        .remove("reference");
    let mut request: Value = serde_json::from_slice(&fixture.request).unwrap();
    request["model"] = json!("fixture-worker-exit");
    let worker_exit = serde_json::to_vec(&request).unwrap();
    for (label, policy, request) in [
        ("missing reference", &invalid, fixture.request.as_slice()),
        ("worker exited", &fixture.policy, worker_exit.as_slice()),
    ] {
        let policy_yaml = serialize_policy(policy).unwrap();
        let (forwarded, client) = exchange(&fixture, &policy_yaml, services.clone(), request).await;
        let (status, body) = split_response(&client);
        assert_eq!(status, 403, "{label}");
        let denial: Value = serde_json::from_str(body).unwrap();
        assert_eq!(denial["error"], "middleware_failed", "{label}");
        assert!(forwarded.is_none(), "{label}: forwarded a request");
        println!("PASS | {label} | HTTP {status} middleware_failed | upstream_request=false");
    }
}

async fn verify_redaction(
    fixture: &Fixture,
    services: Services,
    policies: &[(&str, &PolicyDocument, (&str, &str))],
) {
    let original: Value = serde_json::from_slice(&fixture.request).unwrap();
    let request_in = serde_json::to_string_pretty(&original).unwrap();
    let mut disabled = fixture.policy.clone();
    disabled.network_middlewares.clear();
    let enabled = policies
        .iter()
        .map(|&(mode, policy, redaction)| (mode, policy, Some(redaction)));
    for (mode, policy, redaction) in std::iter::once(("off", &disabled, None)).chain(enabled) {
        let mut expected = original.clone();
        let mut count = 0;
        if let Some((reference, replacement)) = redaction {
            let message = expected.pointer_mut(fixture.latest_text).unwrap();
            let text = message.as_str().unwrap();
            count = text.matches(reference).count();
            assert_eq!(count, 2);
            *message = json!(text.replace(reference, replacement));
        }
        let policy_yaml = serialize_policy(policy).unwrap();
        println!(
            "\n=== Check {mode} ===\n\nPOLICY — effective OpenShell YAML\n{}\n\nREQUEST IN — synthetic client JSON\n{request_in}\n",
            policy_yaml.trim_end()
        );
        let (forwarded, client) =
            exchange(fixture, &policy_yaml, services.clone(), &fixture.request).await;
        let (status, body) = split_response(&client);
        assert_eq!(status, 200, "{mode}: client HTTP status");
        assert_eq!(
            body.as_bytes(),
            fixture.response,
            "{mode}: fixture response bytes"
        );

        let forwarded = forwarded.expect("fixture received the request");
        let forwarded_json: Value = serde_json::from_slice(&forwarded).unwrap();
        println!(
            "REQUEST FORWARDED — JSON captured at the fixture endpoint\n{}\n",
            serde_json::to_string_pretty(&forwarded_json).unwrap()
        );
        assert_eq!(forwarded_json, expected, "{mode}: complete forwarded JSON");
        if redaction.is_none() {
            assert_eq!(
                forwarded, fixture.request,
                "off preserves original request bytes"
            );
        }
        let final_message = forwarded_json
            .pointer(fixture.latest_text)
            .and_then(Value::as_str)
            .unwrap();
        if let Some((_, replacement)) = redaction {
            assert_eq!(final_message.matches(replacement).count(), count);
        }
        println!(
            "PASS | check {mode} | HTTP {status} | replacements={count} | unrelated_json_preserved=true | fixture_response_bytes_match=true\n  {} = {final_message}",
            fixture.latest_text
        );
    }
}

fn split_response(client: &[u8]) -> (u16, &str) {
    let (head, body) = std::str::from_utf8(client)
        .unwrap()
        .split_once("\r\n\r\n")
        .expect("complete HTTP response");
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, body)
}

async fn exchange(
    fixture: &Fixture,
    policy_yaml: &str,
    services: Services,
    request: &[u8],
) -> (Option<Vec<u8>>, Vec<u8>) {
    let registry = MiddlewareRegistry::connect_services(services, Vec::new())
        .await
        .unwrap();
    let engine = OpaEngine::from_strings(TEST_POLICY, policy_yaml).unwrap();
    engine.set_middleware_runner_for_tests(ChainRunner::from_registry(registry));
    let binary = "/usr/bin/curl";
    let input = NetworkInput {
        host: fixture.host.into(),
        port: 443,
        binary_path: PathBuf::from(binary),
        binary_sha256: "unused".into(),
        ancestors: Vec::new(),
        cmdline_paths: Vec::new(),
    };
    let (endpoint, generation) = engine
        .query_endpoint_config_with_generation(&input)
        .unwrap();
    let config = crate::l7::parse_l7_config(&endpoint.unwrap()).unwrap();
    let tunnel = engine.clone_engine_for_tunnel(generation).unwrap();
    let context = L7EvalContext {
        host: fixture.host.into(),
        port: 443,
        request_default_port: Some(443),
        policy_name: "model-requests".into(),
        binary_path: binary.into(),
        ..Default::default()
    };
    let (mut app, mut relay_client) = duplex(8192);
    let (mut relay_upstream, mut fixture_server) = duplex(8192);
    let request_head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        fixture.path,
        fixture.host,
        request.len()
    );
    let response_head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        fixture.response.len()
    );
    let (relay, forwarded, client) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(
            async {
                let result = relay_with_inspection(
                    &config,
                    tunnel,
                    &mut relay_client,
                    &mut relay_upstream,
                    &context,
                )
                .await;
                relay_client.shutdown().await.unwrap();
                relay_upstream.shutdown().await.unwrap();
                result
            },
            async {
                let mut first = [0u8];
                if fixture_server.read(&mut first).await.unwrap() == 0 {
                    return None;
                }
                let head = read_http_head(&mut first.as_slice().chain(&mut fixture_server)).await;
                let head = std::str::from_utf8(&head).unwrap();
                assert!(
                    !head
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .any(|(name, _)| {
                            name.eq_ignore_ascii_case("x-openshell-relay-policy-config")
                        }),
                    "worker-only policy settings reached the fixture HTTP headers"
                );
                let length = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    .expect("forwarded request has Content-Length");
                let mut forwarded = vec![0; length];
                fixture_server.read_exact(&mut forwarded).await.unwrap();
                fixture_server
                    .write_all(response_head.as_bytes())
                    .await
                    .unwrap();
                fixture_server.write_all(&fixture.response).await.unwrap();
                fixture_server.shutdown().await.unwrap();
                Some(forwarded)
            },
            async {
                app.write_all(request_head.as_bytes()).await.unwrap();
                app.write_all(request).await.unwrap();
                let mut client = Vec::new();
                app.read_to_end(&mut client).await.unwrap();
                client
            },
        )
    })
    .await
    .expect("in-memory OpenShell relay finished");
    relay.unwrap();
    (forwarded, client)
}
