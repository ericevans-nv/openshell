#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

demo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd -- "$demo/../../.."

case "${1:-}" in
  rust)
    feature=relay-middleware
    test_name=relay_request_callback_smoke
    ;;
  python)
    feature=relay-plugin-smoke
    test_name=relay_request_plugin_smoke
    : "${RELAY_CLI:?Set RELAY_CLI to the absolute path of the paired nemo-relay CLI built for this replay}"
    : "${PIP_FIND_LINKS:?Set PIP_FIND_LINKS to the absolute path of the local worker SDK wheelhouse}"
    export NEMO_RELAY_TEST_SKIP_IMPLICIT_CONFIG=1
    export NEMO_RELAY_PYTHON="${NEMO_RELAY_PYTHON:-python3}"
    export PIP_NO_INDEX=1

    replay_dir="$(mktemp -d /tmp/openshell-relay-python-smoke.XXXXXX)"
    trap 'rm -rf -- "$replay_dir"' EXIT
    package="$replay_dir/worker"
    mkdir -- "$package"
    cp "$demo/python-worker/"{openshell_redaction_worker.py,pyproject.toml} "$package/"
    worker="$package/openshell_redaction_worker.py"
    digest="$(sha256sum "$worker")"
    sed "s/@SHA256@/${digest%% *}/" "$demo/python-worker/relay-plugin.toml.in" > "$package/relay-plugin.toml"

    openssl genpkey -algorithm ED25519 -out "$replay_dir/signing.pem"
    openssl pkeyutl -sign -rawin -inkey "$replay_dir/signing.pem" -in "$worker" |
      openssl base64 -A > "$package/artifact.sig"
    public_key="$(openssl pkey -in "$replay_dir/signing.pem" -pubout -outform DER |
      tail -c 32 | openssl base64 -A)"
    rm -f -- "$replay_dir/signing.pem"

    relay_config="$replay_dir/gateway.toml"
    : > "$relay_config"
    "$RELAY_CLI" --config "$relay_config" plugins add "$package/relay-plugin.toml"
    printf '\n[plugins.policy.defaults]\ntrusted_public_keys = ["ed25519:%s"]\n' "$public_key" >> "$replay_dir/plugins.toml"
    "$RELAY_CLI" --config "$relay_config" plugins enable example.python_customer_id
    export OPENSHELL_RELAY_TEST_PLUGINS_CONFIG="$replay_dir/plugins.toml"
    ;;
  *)
    printf 'Usage: bash %s {rust|python}\n' "$0" >&2
    exit 2
    ;;
esac

cargo test --locked --offline -p openshell-supervisor-network --lib --features "$feature" \
  "l7::relay::tests::relay_plugin_redaction_demo::$test_name" -- --exact --ignored --nocapture
