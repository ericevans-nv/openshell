<!--
SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
SPDX-License-Identifier: Apache-2.0
-->

# NeMo Relay source for the OpenShell prototype

The SDK and runtime source in this directory comes from
[NeMo Relay revision `61d956ed538fe0879b4e4b94b65c0d8fa47d5008`](https://github.com/NVIDIA/NeMo-Relay/tree/61d956ed538fe0879b4e4b94b65c0d8fa47d5008).
OpenShell's Cargo workspace pins the remaining Relay crates to that revision
and overrides the SDK and runtime with these local copies. The Relay license
is in [LICENSE](LICENSE).

The runtime adds `invoke_llm_request_intercept` in
[`api/llm.rs`](crates/runtime/src/api/llm.rs). It locates one enabled global
registration and invokes it through Relay's existing request-intercept code.
The [SDK re-exports it](crates/sdk/src/lib.rs) for the OpenShell supervisor.
The local manifests retain the library dependencies and resolve other
Relay crates from the same upstream revision. Upstream test targets and
development dependencies are omitted from this source copy.
