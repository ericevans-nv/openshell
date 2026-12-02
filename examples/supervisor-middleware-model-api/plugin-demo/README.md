# Relay request checks in OpenShell

Both examples attach one named callback to OpenShell's existing request
middleware hook. The supervisor supplies the intercepted JSON body as
Relay's `LlmRequest.content`. The callback returns the original or rewritten
body, and OpenShell applies the result before it injects provider credentials.
The callback can read the request body. That body may contain sensitive data
even though OpenShell supplies an empty Relay header map.

The agent uses its existing HTTP client. The sandbox policy selects a
trusted registration by name. The built-in adapter carries no redaction rule.
The Rust and Python redaction rules below belong to the fixtures.

| Setup | OpenShell gateway | OpenShell supervisor |
| --- | --- | --- |
| Rust callback | Compile with `relay-middleware`. Register the Rust name at startup. | Compile with `relay-middleware`. Register the same callback at startup. |
| Python plugin | Compile with `relay-middleware`. Load the name catalog for admission. | Compile with `relay-plugins`. Load the signed Relay package and run the local worker. |
| Default build | Uses the existing middleware registry. | Uses the existing middleware registry. |

OpenShell's upstream policy fields are `middleware`, `on_error`, and
`endpoints.include`. The Cargo features, Rust registration API, catalog, and
named invocation API are additions in this prototype. The regular
`network_policies` rule still decides which binary, destination, method, and
path can use the network. The two `.example` destinations below are fixture
names. When setting up a real agent, use its actual destination, request
path, and binary rule.

## 1. Rust callback with OpenAI Chat Completions

1. Write an `LlmRequestInterceptFn`. Copy the registration in
   [the Rust replay](../../../crates/openshell-supervisor-network/src/l7/relay/tests/relay_plugin_redaction_demo.rs)
   for a minimal example. The builder supplies the callback to both trusted
   binaries. Register it before the gateway and supervisor create their
   middleware registries. The shared API is available from the built-ins crate.

   ```rust
   use openshell_supervisor_middleware_builtins::relay::register_configured_relay_callback;

   register_configured_relay_callback("redact-customer-id", bind_request_callback)?;
   ```

   The gateway uses the name and metadata during admission. The supervisor
   binds the policy's `reference` and `replacement` when the check runs.
   Build and deploy both binaries with
   `relay-middleware`. A compiled callback change requires rebuilding and
   redeploying the binaries that register it.

2. Copy [callback.yaml](callback.yaml) and update its network rule for your
   agent. The attachment portion selects your registered name.

   ```yaml
   network_middlewares:
     model-request-check:                    # Policy attachment name.
       middleware: redact-customer-id        # Rust registration to invoke.
       config:
         reference: TEST-CUSTOMER-001        # Literal to replace in the latest user text.
         replacement: "[CUSTOMER_REF]"       # Text the fixture receives in its place.
       on_error: fail_closed                 # Block forwarding if the check fails.
       endpoints:
         include: [chat.example]             # Existing OpenShell destination selector.
   ```

3. Start the agent with the updated policy. Its normal Chat Completions
   request triggers the selected check.

   ```shell
   openshell sandbox create --name callback-agent --policy ./callback.yaml -- your-agent
   ```

Replay the synthetic version from the OpenShell checkout.

```shell
bash examples/supervisor-middleware-model-api/plugin-demo/replay.sh rust
```

## 2. Python worker with Anthropic Messages

1. Author a worker using Relay's existing Python SDK. In
   [openshell_redaction_worker.py](python-worker/openshell_redaction_worker.py),
   `ctx.register_llm_request_intercept("redact-customer-id", redact, priority=0)`
   publishes the callable to Relay. Package and sign the worker using a
   Relay worker manifest. Use the operator's public signing key in Relay's
   trusted plugin configuration.

2. Provision it with the paired Relay CLI on the OpenShell side. Keep the
   manifest and installed worker environment available to the supervisor.

   ```shell
   nemo-relay --config /etc/openshell/relay/gateway.toml plugins add /opt/openshell/relay/relay-plugin.toml
   nemo-relay --config /etc/openshell/relay/gateway.toml plugins enable example.python_customer_id
   ```

3. Install [relay-catalog.toml](relay-catalog.toml) and build and deploy the
   gateway with `relay-middleware` and the supervisor with `relay-plugins`.
   The catalog connects the policy name `redact-customer-id-python`
   to the installed plugin ID and its `redact-customer-id` intercept.
   The catalog's `policy_config = true` opts this registration into receiving
   the attachment's config in the local worker call. The prototype uses a
   reserved entry in Relay's request header map for this handoff. The worker
   consumes the entry before returning, and OpenShell accepts only body edits.
   The gateway validates the registration and config size. The worker
   validates the two fields at request time.
   Set `OPENSHELL_RELAY_CATALOG=/etc/openshell/relay/catalog.toml` in both
   trusted process environments. Set
   `OPENSHELL_RELAY_PLUGINS_CONFIG=/etc/openshell/relay/plugins.toml` in the
   supervisor environment. The gateway checks names without starting worker
   processes. The supervisor initializes the configured catalog once per
   process and Relay starts the managed local Python subprocess. Catalog and
   worker changes require restarting the affected OpenShell processes.
   Selecting or removing an existing registration uses sandbox policy.

4. Copy [plugin.yaml](plugin.yaml), update its network rule for your agent,
   and start the agent as usual.

   ```yaml
   network_middlewares:
     model-request-check:                       # Policy attachment name.
       middleware: redact-customer-id-python  # Catalog registration to invoke.
       config:
         reference: TEST-CUSTOMER-001
         replacement: "[CUSTOMER_REF]"
       on_error: fail_closed                    # Block forwarding if the check fails.
       endpoints:
         include: [messages.example]            # Existing OpenShell destination selector.
   ```

   ```shell
   openshell sandbox create --name plugin-agent --policy ./plugin.yaml -- your-agent
   ```

Replay the synthetic version from the OpenShell checkout with the paired CLI
and pinned worker SDK wheelhouse. The worker starts locally and the HTTP
exchange runs through OpenShell's in-memory relay.

```shell
RELAY_CLI=/absolute/path/to/nemo-relay \
PIP_FIND_LINKS=/absolute/path/to/worker-wheelhouse \
bash examples/supervisor-middleware-model-api/plugin-demo/replay.sh python
```

### Prepare a fresh replay checkout

The OpenShell branch includes the patched Relay SDK and runtime in
[third_party/relay](../../../third_party/relay/README.md). Cargo resolves
the remaining Relay crates from the same pinned upstream revision.

On Linux x86-64, use Rust 1.96.1, Python 3.12 with pip and venv, Buf, protoc,
OpenSSL with Ed25519 support, and the standard OpenShell build dependencies.
From the OpenShell repo root, populate Cargo's cache before using the
offline replay script.

```shell
export RUSTUP_TOOLCHAIN=1.96.1
export BUF="$(command -v buf)" PROTOC="$(command -v protoc)"
cargo test --locked -p openshell-supervisor-network --lib --no-run --features relay-middleware
bash examples/supervisor-middleware-model-api/plugin-demo/replay.sh rust
```

The Python replay also needs the Relay CLI and Python worker SDK. Prepare
those tools from the pinned upstream source in a temporary directory. The
OpenShell build itself uses the dependencies declared in its own checkout.

```shell
demo=examples/supervisor-middleware-model-api/plugin-demo
relay_repo=https://github.com/NVIDIA/NeMo-Relay.git
relay_rev=61d956ed538fe0879b4e4b94b65c0d8fa47d5008
relay_tools="$(mktemp -d)"
export NEMO_RELAY_PYTHON="$(command -v python3.12)"
export RELAY_CLI="$relay_tools/bin/nemo-relay"
export PIP_FIND_LINKS="$relay_tools/wheelhouse"

cargo install --locked --debug --git "$relay_repo" --rev "$relay_rev" \
  --root "$relay_tools" nemo-relay-cli
git init --quiet "$relay_tools/source"
git -C "$relay_tools/source" fetch --depth=1 "$relay_repo" "$relay_rev"
git -C "$relay_tools/source" checkout --detach FETCH_HEAD
"$NEMO_RELAY_PYTHON" -m pip wheel --wheel-dir "$PIP_FIND_LINKS" \
  --constraint "$demo/python-wheelhouse-constraints.txt" \
  "$relay_tools/source/python/plugin" setuptools wheel
cargo test --locked -p openshell-supervisor-network --lib --no-run --features relay-plugin-smoke
bash "$demo/replay.sh" python
```

The Python replay signs the synthetic worker with an ephemeral key and
removes its temporary plugin state on exit.

### Replay results

Each case prints the effective policy, the synthetic client request, and the
forwarded JSON captured at the fixture endpoint. The Rust replay sends the
same request with the check off, with [callback.yaml](callback.yaml), and
with [callback-alt.yaml](callback-alt.yaml). The two enabled policies select
the same callback and replace different synthetic customer IDs. The Python
replay does the same with [plugin.yaml](plugin.yaml) and
[plugin-alt.yaml](plugin-alt.yaml) on a single worker activation.

| Path | Check off | Check on |
| --- | --- | --- |
| OpenAI Chat Completions, Rust | HTTP 200. Original request bytes, zero replacements. | HTTP 200. Two replacements in `/messages/3/content`. |
| Anthropic Messages, Python | HTTP 200. Original request bytes, zero replacements. | HTTP 200. Two replacements in `/messages/2/content/0/text`. |

The full forwarded JSON matches the expected result in all allowed cases,
and each client receives the fixture response byte for byte. The Python
replay also verifies that gateway admission rejects an unknown name and
that dispatch selects a single worker registration. The fixture captures no
worker-only header. When `reference` is missing or the worker exits during
a selected call, OpenShell returns HTTP 403 with `middleware_failed` and the
fixture receives no request. These are in-memory OpenShell HTTP
replays with synthetic data and a real local Python worker. The deployment
commands above illustrate a gateway-managed setup.

### Future language support

> Extend callback authoring through Relay's versioned worker protocol. Python
> establishes the first non-Rust path. Additional languages can supply a
> compatible worker behind the same named registration and reuse the same
> OpenShell policy attachment and request adapter. Each runtime needs its
> own SDK or protocol implementation, packaging and activation support, and
> lifecycle tests for registration, deadlines, and failure handling.
