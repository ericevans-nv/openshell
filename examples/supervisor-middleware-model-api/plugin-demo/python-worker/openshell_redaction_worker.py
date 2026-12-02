# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

import os

from nemo_relay_plugin import (
    AnnotatedLlmRequest,
    Json,
    LlmRequest,
    LlmRequestInterceptOutcome,
    PluginContext,
    WorkerPlugin,
    serve_plugin,
)


def redact(
    name: str,
    request: LlmRequest,
    annotated: AnnotatedLlmRequest | None,
) -> LlmRequestInterceptOutcome:
    # Fixture-only fault injection. A real check must not exit on model input.
    if name == "fixture-worker-exit":
        os._exit(76)

    headers = request["headers"]
    if not isinstance(headers, dict):
        raise ValueError("expected worker request headers")
    settings = headers.pop("x-openshell-relay-policy-config", None)
    if not isinstance(settings, dict) or settings.keys() != {
        "reference",
        "replacement",
    }:
        raise ValueError("expected reference and replacement policy settings")
    reference = settings["reference"]
    replacement = settings["replacement"]
    if (
        not isinstance(reference, str)
        or not reference
        or not isinstance(replacement, str)
    ):
        raise ValueError("expected nonempty string reference and string replacement")

    body = request["content"]
    if not isinstance(body, dict):
        raise ValueError("expected a JSON object")
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        raise ValueError("expected a final user message")
    message = messages[-1]
    if not isinstance(message, dict) or message.get("role") != "user":
        raise ValueError("expected a final user message")
    parts = message.get("content")
    if not isinstance(parts, list) or not parts:
        raise ValueError("expected explicit Anthropic text blocks")
    for part in parts:
        if not isinstance(part, dict) or part.get("type") != "text":
            raise ValueError("expected explicit Anthropic text blocks")
        text = part.get("text")
        if not isinstance(text, str):
            raise ValueError("expected text in the final user message")
        part["text"] = text.replace(reference, replacement)
    return LlmRequestInterceptOutcome(request=request, annotated_request=annotated)


def unexpected_intercept(
    _name: str,
    _request: LlmRequest,
    _annotated: AnnotatedLlmRequest | None,
) -> LlmRequestInterceptOutcome:
    raise AssertionError("OpenShell selected the wrong Relay registration")


class CustomerIdWorker(WorkerPlugin):
    plugin_id = "example.python_customer_id"

    def register(self, ctx: PluginContext, _config: Json) -> None:
        ctx.register_llm_request_intercept("redact-customer-id", redact, priority=0)
        ctx.register_llm_request_intercept(
            "unselected", unexpected_intercept, priority=-10
        )


async def main() -> None:
    await serve_plugin(CustomerIdWorker())
