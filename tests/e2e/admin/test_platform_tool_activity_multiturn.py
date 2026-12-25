"""Multi-turn, multi-tool, and cross-protocol encrypted-thinking E2E tests for
PlatformToolActivity projection & History Marker restoration.

Runs against the real `stravia-server` binary with local HTTP mock upstreams
for:
- Built-in platform tools: `StraviaRead` (history_recall), `WebSearch`
  (DeepSeek built-in search adapter), `StraviaGenerate` (Volcengine image
  adapter), including parallel tool calls and 3-turn continuation.
- All 4 downstream ingress protocols: Open Responses (`/v1/responses`),
  Anthropic Messages (`/v1/messages`), OpenAI Chat Completions
  (`/v1/chat/completions`), and Google Gemini
  (`/v1beta/models/<model>:streamGenerateContent`).
- Cross-protocol encrypted thinking conversion coexisting with platform tool
  activities in multi-turn conversations:
  * Anthropic (`thinking.signature`) -> Responses / Gemini / OpenAI Chat
  * Open Responses (`reasoning.encrypted_content`) -> Anthropic / Gemini
  * Google Gemini (`thoughtSignature`, including empty-text signed thought)
    -> Responses / Anthropic / Gemini
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest

from tests.common.helpers import save_setting
from tests.common.helpers import WebSession, create_scoped_project, http_request
from tests.e2e.storage.test_vendor_plugins import _install_plugin

PNG_B64 = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk"
    "+A8AAQUBAScY42YAAAAASUVORK5CYII="
)

ANTHROPIC_SIG_R1 = "EqoBCk_REAL_ANTHROPIC_ENCRYPTED_SIG_R1"
ANTHROPIC_SIG_R2 = "EqoBCk_REAL_ANTHROPIC_ENCRYPTED_SIG_R2"
ANTHROPIC_REDACTED_R1 = "REDACTED_ANTHROPIC_CIPHER_BLOB_R1"
RESPONSES_CIPHER_R1 = "gAAAAAB_REAL_RESPONSES_ENCRYPTED_CONTENT_R1"
RESPONSES_CIPHER_R2 = "gAAAAAB_REAL_RESPONSES_ENCRYPTED_CONTENT_R2"
GEMINI_SIG_R1 = "GEMINI_REAL_ENCRYPTED_THOUGHT_SIG_R1"
GEMINI_SIG_FC1 = "GEMINI_REAL_ENCRYPTED_FUNC_SIG_1"
GEMINI_SIG_R2 = "GEMINI_REAL_ENCRYPTED_THOUGHT_SIG_R2"

SEARCH_DOC_URL = "https://93.184.216.34/deepseek-rust-doc"


def _sse_request(
    url: str, headers: dict[str, str], payload: dict[str, Any]
) -> list[dict[str, Any]]:
    req = Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Accept": "text/event-stream",
            **headers,
        },
        method="POST",
    )
    events: list[dict[str, Any]] = []
    try:
        resp_ctx = urlopen(req, timeout=60)
    except HTTPError as err:
        err_body = err.read().decode("utf-8", errors="replace")
        raise AssertionError(f"SSE HTTP {err.code} from {url}: {err_body}") from err
    with resp_ctx as resp:
        assert resp.status == 200, f"unexpected SSE status {resp.status}"
        event_name: str | None = None
        data_lines: list[str] = []
        for raw_line in resp:
            line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
            if not line:
                if data_lines:
                    raw = "\n".join(data_lines)
                    if raw != "[DONE]":
                        try:
                            parsed = json.loads(raw)
                        except json.JSONDecodeError:
                            parsed = {"_raw": raw}
                        events.append({"event": event_name, "data": parsed})
                event_name = None
                data_lines = []
            elif line.startswith("event:"):
                event_name = line[len("event:") :].strip()
            elif line.startswith("data:"):
                data_lines.append(line[len("data:") :].lstrip())
    return events


def _admin(env: dict[str, Any], method: str, path: str, payload: Any = None) -> Any:
    status, body = http_request(
        method, f"{env['admin']}/api/v1/{path}", payload=payload, headers=env["auth"]
    )
    assert status in (200, 201), f"{method} {path} -> {status}: {body}"
    return body["data"] if isinstance(body, dict) and "data" in body else body


def _set_display_mode(env: dict[str, Any], mode: str) -> None:
    status, body = save_setting(f"{env['admin']}/api/v1/settings/platform_tool_display", mode, env["auth"])
    assert status == 200, (status, body)


def _create_provider_and_route(
    env: dict[str, Any],
    *,
    name: str,
    vendor: str,
    protocol: str | None,
    base_url: str,
    model_id: str,
    route_model_id: str,
    purpose: str = "inference",
    capabilities: list[str] | None = None,
    output_modalities: list[str] | None = None,
) -> tuple[str, str]:
    source: dict[str, Any] = {
        "type": "custom",
        "vendor": vendor,
        "channel": "default",
        "base_url": base_url,
    }
    if protocol is not None:
        source["protocol"] = protocol
    provider = _admin(
        env,
        "POST",
        "providers",
        {
            "name": f"{name}-provider",
            "source": source,
            "credential": {"type": "api_key", "value": "mock-upstream-key"},
            "vendor_options": {},
        },
    )
    metadata: dict[str, Any] = {
        "id": model_id,
        "name": name,
        "tool_call": True,
        "reasoning": True,
        "modalities": {
            "input": ["text"],
            "output": output_modalities or ["text"],
        },
    }
    if capabilities is not None:
        metadata["capabilities"] = capabilities
    _admin(
        env,
        "POST",
        f"providers/{provider['id']}/models",
        {"model_id": model_id, "metadata": metadata},
    )
    route = _admin(
        env,
        "POST",
        "models",
        {
            "model_id": route_model_id,
            "purpose": purpose,
            "display_name": name,
            "targets": [
                {
                    "backend_kind": "provider",
                    "provider_id": provider["id"],
                    "model": model_id,
                    "enabled": True,
                    "priority": 0,
                    "target_retry_budget": 0,
                    "target_cooldown_ms": 0,
                }
            ],
        },
    )
    return provider["id"], route["id"]


def _create_key(
    env: dict[str, Any],
    name: str,
    route_ids: list[str],
) -> str:
    key = _admin(
        env,
        "POST",
        "api-keys",
        {
            "name": name,
            "project_id": create_scoped_project(env["admin"], env["auth"], route_ids),
            "history_recall_enabled": True,
            "transparent_injection_enabled": True,
        },
    )
    return str(key["key"])


def _assert_no_synthetic_leak(blob: str, context: str) -> None:
    for forbidden in (
        "[Stravia ·",
        "[/Stravia]",
        "<!-- Stravia ",
        "<!-- /Stravia -->",
        "stravia_activity",
        "stravia:h:",
        "stravia_sh:",
        "<!--sh:",
        "srvtoolu_stravia_",
    ):
        assert forbidden not in blob, (
            f"synthetic carrier {forbidden!r} leaked upstream ({context}): {blob[:1200]}"
        )


def _reconstruct_anthropic_content(events: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Reconstruct Anthropic assistant content blocks verbatim as a client replays them."""
    blocks: dict[int, dict[str, Any]] = {}
    json_bufs: dict[int, list[str]] = {}
    for ev in events:
        data = ev["data"]
        t = data.get("type")
        if t == "content_block_start":
            idx = data["index"]
            blocks[idx] = dict(data["content_block"])
            if blocks[idx].get("type") in ("tool_use", "server_tool_use"):
                json_bufs[idx] = []
        elif t == "content_block_delta":
            idx = data["index"]
            delta = data["delta"]
            dt = delta.get("type")
            if dt == "text_delta":
                blocks[idx]["text"] = blocks[idx].get("text", "") + delta.get("text", "")
            elif dt == "thinking_delta":
                blocks[idx]["thinking"] = blocks[idx].get("thinking", "") + delta.get(
                    "thinking", ""
                )
            elif dt == "signature_delta":
                blocks[idx]["signature"] = blocks[idx].get("signature", "") + delta.get(
                    "signature", ""
                )
            elif dt == "input_json_delta":
                json_bufs.setdefault(idx, []).append(delta.get("partial_json", ""))
        elif t == "content_block_stop":
            idx = data["index"]
            if idx in json_bufs and json_bufs[idx]:
                blocks[idx]["input"] = json.loads("".join(json_bufs[idx]))
    return [blocks[i] for i in sorted(blocks)]


def _reconstruct_gemini_parts(events: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Reconstruct Gemini model parts verbatim as a client replays them."""
    parts: list[dict[str, Any]] = []
    for ev in events:
        for cand in ev["data"].get("candidates", []):
            for part in cand.get("content", {}).get("parts", []):
                parts.append(part)
    return parts


def _reconstruct_responses_output(events: list[dict[str, Any]]) -> list[dict[str, Any]]:
    completed = [e["data"] for e in events if e["event"] == "response.completed"]
    assert completed, f"missing response.completed: {events}"
    return list(completed[-1]["response"]["output"])


def _reconstruct_openai_chat(events: list[dict[str, Any]]) -> tuple[str, str]:
    reasoning_parts: list[str] = []
    content_parts: list[str] = []
    for ev in events:
        for choice in ev["data"].get("choices", []):
            delta = choice.get("delta") or {}
            if delta.get("reasoning_content"):
                reasoning_parts.append(delta["reasoning_content"])
            if delta.get("content"):
                content_parts.append(delta["content"])
    return "".join(reasoning_parts), "".join(content_parts)


class MultiProtocolUpstream(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), MultiProtocolHandler)
        self.lock = threading.Lock()
        self.requests: dict[str, list[dict[str, Any]]] = {
            "openai_chat": [],
            "responses": [],
            "anthropic": [],
            "gemini": [],
            "search": [],
            "image": [],
        }

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server_port}"

    def reset(self) -> None:
        with self.lock:
            for key in self.requests:
                self.requests[key].clear()


class MultiProtocolHandler(BaseHTTPRequestHandler):
    server: MultiProtocolUpstream

    def log_message(self, *_args: Any) -> None:
        pass

    def _write_sse(self, chunks: list[str]) -> None:
        body = "".join(chunks).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _write_json(self, payload: Any) -> None:
        body = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802
        self._write_json({"is_available": True, "balance_infos": []})

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("content-length", "0"))
        body = json.loads(self.rfile.read(length))
        path = self.path
        with self.server.lock:
            self.server.requests.setdefault("_paths", []).append({"path": path, "model": body.get("model")})

        # 1) fixture.capability-contract image generation (/image)
        if path == "/image":
            with self.server.lock:
                self.server.requests["image"].append(body)
            self._write_json(
                {
                    "artifacts": [
                        {
                            "media_type": "image/png",
                            "bytes": PNG_B64,
                            "upstream_ref": None,
                            "metadata": {},
                        }
                    ],
                    "revised_prompt": None,
                    "usage": None,
                }
            )
            return

        # 2) fixture.capability-contract WebSearch (/search)
        if path == "/search":
            with self.server.lock:
                self.server.requests["search"].append(body)
            self._write_json(
                {
                    "answer": "Rust async runtime grounded answer [sc:doc1].",
                    "sources": [
                        {
                            "id": "doc1",
                            "url": SEARCH_DOC_URL,
                            "title": "DeepSeek Rust Doc",
                        }
                    ],
                    "limitations": [],
                    "usage": None,
                }
            )
            return

        # 3) Open Responses inference upstream
        if path.endswith("/responses"):
            with self.server.lock:
                self.server.requests["responses"].append(body)
            self._handle_responses_upstream(body)
            return

        # 4) Anthropic Messages inference upstream
        if path.endswith("/messages"):
            with self.server.lock:
                self.server.requests["anthropic"].append(body)
            self._handle_anthropic_upstream(body)
            return

        # 5) Google Gemini inference upstream
        if ":streamGenerateContent" in path or ":generateContent" in path:
            with self.server.lock:
                self.server.requests["gemini"].append(body)
            self._handle_gemini_upstream(body, stream=":streamGenerateContent" in path)
            return

        # 6) OpenAI Chat Completions inference upstream
        if path.endswith("/chat/completions"):
            with self.server.lock:
                self.server.requests["openai_chat"].append(body)
            self._handle_openai_chat_upstream(body)
            return

        self.send_error(404, f"unexpected mock path {path}")

    def _handle_deepseek_search(self) -> None:
        item = {
            "type": "web_search_call",
            "id": "srvtoolu_s_00",
            "status": "completed",
            "kind": "search",
            "action": {
                "type": "search",
                "queries": ["Rust async runtime"],
                "sources": [
                    {
                        "type": "url",
                        "url": SEARCH_DOC_URL,
                        "title": "DeepSeek Rust Doc",
                        "snippet": "Tokio and async Rust runtime overview.",
                        "published_at": "2026-01-02T03:04:05+00:00",
                    }
                ],
            },
        }
        completed = {
            "status": "completed",
            "output": [
                item,
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Rust async runtime grounded answer.",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": SEARCH_DOC_URL,
                                    "title": "DeepSeek Rust Doc",
                                    "start_index": 0,
                                    "end_index": 35,
                                }
                            ],
                        }
                    ],
                },
            ],
            "usage": {"input_tokens": 12, "output_tokens": 18, "total_tokens": 30},
        }
        self._write_sse(
            [
                f"event: response.output_item.done\ndata: {json.dumps({'type': 'response.output_item.done', 'item': item})}\n\n",
                f"event: response.completed\ndata: {json.dumps({'type': 'response.completed', 'response': completed})}\n\n",
            ]
        )

    def _handle_openai_chat_upstream(self, body: dict[str, Any]) -> None:
        """Drives multi-tool multi-turn scenarios based on the latest user prompt."""
        messages = body.get("messages", [])
        # Find the last user message and check if tool results arrived after it.
        last_user_idx = -1
        last_user_text = ""
        for idx, msg in enumerate(messages):
            if msg.get("role") == "user":
                last_user_idx = idx
                content = msg.get("content", "")
                if isinstance(content, list):
                    last_user_text = " ".join(
                        p.get("text", "") for p in content if isinstance(p, dict)
                    )
                else:
                    last_user_text = str(content)
        tool_results_after_user = [
            msg for msg in messages[last_user_idx + 1 :] if msg.get("role") == "tool"
        ]
        tool_calls: list[dict[str, Any]] = []
        if not tool_results_after_user:
            if "[CALL_READ_AND_SEARCH]" in last_user_text:
                tool_calls = [
                    {
                        "index": 0,
                        "id": "call_parallel_read",
                        "type": "function",
                        "function": {
                            "name": "StraviaRead",
                            "arguments": json.dumps(
                                {
                                    "path": "stravia://history/",
                                    "activity_title": "翻阅历史对话",
                                },
                                ensure_ascii=False,
                            ),
                        },
                    },
                    {
                        "index": 1,
                        "id": "call_parallel_search",
                        "type": "function",
                        "function": {
                            "name": "StraviaRead",
                            "arguments": json.dumps(
                                {
                                    "path": "stravia://search",
                                    "body": {"question": "Rust async runtime"},
                                    "activity_title": "检索 Rust 异步文档",
                                },
                                ensure_ascii=False,
                            ),
                        },
                    },
                ]
            elif "[CALL_GENERATE]" in last_user_text:
                tool_calls = [
                    {
                        "index": 0,
                        "id": "call_gen_img",
                        "type": "function",
                        "function": {
                            "name": "StraviaGenerate",
                            "arguments": json.dumps(
                                {
                                    "type": "image",
                                    "model": "mt-image-route",
                                    "input": {"prompt": "neon skyline at dusk"},
                                    "activity_title": "绘制霓虹天际线",
                                },
                                ensure_ascii=False,
                            ),
                        },
                    }
                ]
            elif "[CALL_READ]" in last_user_text:
                tool_calls = [
                    {
                        "index": 0,
                        "id": "call_single_read",
                        "type": "function",
                        "function": {
                            "name": "StraviaRead",
                            "arguments": json.dumps(
                                {
                                    "path": "stravia://history/",
                                    "activity_title": "检索历史记录",
                                },
                                ensure_ascii=False,
                            ),
                        },
                    }
                ]

        stream = body.get("stream", False)
        if tool_calls:
            if stream:
                chunks = [
                    f"data: {json.dumps({'id': 'cmpl-tool', 'object': 'chat.completion.chunk', 'model': body['model'], 'choices': [{'index': 0, 'delta': {'role': 'assistant', 'tool_calls': tool_calls}, 'finish_reason': None}]})}\n\n",
                    f"data: {json.dumps({'id': 'cmpl-tool', 'object': 'chat.completion.chunk', 'model': body['model'], 'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'tool_calls'}], 'usage': {'prompt_tokens': 15, 'completion_tokens': 8, 'total_tokens': 23}})}\n\n",
                    "data: [DONE]\n\n",
                ]
                self._write_sse(chunks)
            else:
                self._write_json(
                    {
                        "id": "cmpl-tool",
                        "object": "chat.completion",
                        "model": body["model"],
                        "choices": [
                            {
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": None,
                                    "tool_calls": [
                                        {k: v for k, v in tc.items() if k != "index"}
                                        for tc in tool_calls
                                    ],
                                },
                                "finish_reason": "tool_calls",
                            }
                        ],
                        "usage": {"prompt_tokens": 15, "completion_tokens": 8, "total_tokens": 23},
                    }
                )
            return

        answer = f"OK({len(tool_results_after_user)} tools)"
        if stream:
            chunks = [
                f"data: {json.dumps({'id': 'cmpl-final', 'object': 'chat.completion.chunk', 'model': body['model'], 'choices': [{'index': 0, 'delta': {'role': 'assistant', 'content': answer}, 'finish_reason': None}]})}\n\n",
                f"data: {json.dumps({'id': 'cmpl-final', 'object': 'chat.completion.chunk', 'model': body['model'], 'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': 20, 'completion_tokens': 6, 'total_tokens': 26}})}\n\n",
                "data: [DONE]\n\n",
            ]
            self._write_sse(chunks)
        else:
            self._write_json(
                {
                    "id": "cmpl-final",
                    "object": "chat.completion",
                    "model": body["model"],
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": answer},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 6, "total_tokens": 26},
                }
            )

    def _handle_anthropic_upstream(self, body: dict[str, Any]) -> None:
        """Anthropic upstream with REAL encrypted thinking signatures + platform tool."""
        messages = body.get("messages", [])
        # Determine if the latest user message contains a tool_result (Leg 2) or is fresh.
        last_msg = messages[-1] if messages else {}
        last_content = last_msg.get("content", "")
        has_tool_result = isinstance(last_content, list) and any(
            isinstance(b, dict) and b.get("type") == "tool_result" for b in last_content
        )
        user_text = ""
        if isinstance(last_content, str):
            user_text = last_content
        elif isinstance(last_content, list):
            user_text = " ".join(
                b.get("text", "") for b in last_content if isinstance(b, dict)
            )
        call_tool = (not has_tool_result) and ("[CALL_READ]" in user_text)

        events: list[tuple[str, dict[str, Any]]] = [
            (
                "message_start",
                {
                    "type": "message_start",
                    "message": {
                        "id": "msg_up_anth",
                        "type": "message",
                        "role": "assistant",
                        "model": body["model"],
                        "content": [],
                        "stop_reason": None,
                        "usage": {"input_tokens": 20, "output_tokens": 1},
                    },
                },
            )
        ]
        if call_tool:
            # Block 0: Real encrypted thinking (Leg 1)
            events.extend(
                [
                    (
                        "content_block_start",
                        {
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": {"type": "thinking", "thinking": ""},
                        },
                    ),
                    (
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {
                                "type": "thinking_delta",
                                "thinking": "Anthropic R1 private reasoning.",
                            },
                        },
                    ),
                    (
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {
                                "type": "signature_delta",
                                "signature": ANTHROPIC_SIG_R1,
                            },
                        },
                    ),
                    (
                        "content_block_stop",
                        {"type": "content_block_stop", "index": 0},
                    ),
                ]
            )
            tool_block_index = 1
            if "[REDACTED]" in user_text:
                events.extend(
                    [
                        (
                            "content_block_start",
                            {
                                "type": "content_block_start",
                                "index": 1,
                                "content_block": {
                                    "type": "redacted_thinking",
                                    "data": ANTHROPIC_REDACTED_R1,
                                },
                            },
                        ),
                        (
                            "content_block_stop",
                            {"type": "content_block_stop", "index": 1},
                        ),
                    ]
                )
                tool_block_index = 2
            events.extend(
                [
                    # StraviaRead tool call
                    (
                        "content_block_start",
                        {
                            "type": "content_block_start",
                            "index": tool_block_index,
                            "content_block": {
                                "type": "tool_use",
                                "id": "toolu_anth_read_1",
                                "name": "StraviaRead",
                                "input": {},
                            },
                        },
                    ),
                    (
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": tool_block_index,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": json.dumps(
                                    {
                                        "path": "stravia://history/",
                                        "activity_title": "Anthropic检索历史",
                                    },
                                    ensure_ascii=False,
                                ),
                            },
                        },
                    ),
                    (
                        "content_block_stop",
                        {"type": "content_block_stop", "index": tool_block_index},
                    ),
                    (
                        "message_delta",
                        {
                            "type": "message_delta",
                            "delta": {"stop_reason": "tool_use", "stop_sequence": None},
                            "usage": {"output_tokens": 14},
                        },
                    ),
                    ("message_stop", {"type": "message_stop"}),
                ]
            )
        else:
            sig = ANTHROPIC_SIG_R2 if has_tool_result else "EqoBCk_TURN2_FINAL_SIG"
            thinking_txt = (
                "Anthropic R2 post-tool reasoning."
                if has_tool_result
                else "Anthropic turn 2 reasoning."
            )
            answer_txt = (
                "Anthropic encrypted+tool turn 1 done."
                if has_tool_result
                else "Anthropic turn 2 complete."
            )
            events.extend(
                [
                    (
                        "content_block_start",
                        {
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": {"type": "thinking", "thinking": ""},
                        },
                    ),
                    (
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {"type": "thinking_delta", "thinking": thinking_txt},
                        },
                    ),
                    (
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {"type": "signature_delta", "signature": sig},
                        },
                    ),
                    (
                        "content_block_stop",
                        {"type": "content_block_stop", "index": 0},
                    ),
                    (
                        "content_block_start",
                        {
                            "type": "content_block_start",
                            "index": 1,
                            "content_block": {"type": "text", "text": ""},
                        },
                    ),
                    (
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": 1,
                            "delta": {"type": "text_delta", "text": answer_txt},
                        },
                    ),
                    (
                        "content_block_stop",
                        {"type": "content_block_stop", "index": 1},
                    ),
                    (
                        "message_delta",
                        {
                            "type": "message_delta",
                            "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                            "usage": {"output_tokens": 16},
                        },
                    ),
                    ("message_stop", {"type": "message_stop"}),
                ]
            )

        self._write_sse(
            [f"event: {name}\ndata: {json.dumps(data)}\n\n" for name, data in events]
        )

    def _handle_responses_upstream(self, body: dict[str, Any]) -> None:
        """Open Responses upstream with REAL encrypted_content + platform tool."""
        inp = body.get("input", [])
        if isinstance(inp, str):
            inp = [{"type": "message", "role": "user", "content": inp}]
        last_item = inp[-1] if inp else {}
        has_tool_output = last_item.get("type") == "function_call_output"
        last_text = ""
        if last_item.get("type") == "message" or last_item.get("role") == "user":
            c = last_item.get("content", "")
            if isinstance(c, list):
                last_text = " ".join(p.get("text", "") for p in c if isinstance(p, dict))
            else:
                last_text = str(c)
        call_tool = (not has_tool_output) and ("[CALL_READ]" in last_text)

        base_resp = {
            "id": "resp_up_enc",
            "object": "response",
            "created_at": 1_783_000_000,
            "completed_at": None,
            "status": "in_progress",
            "incomplete_details": None,
            "previous_response_id": None,
            "instructions": None,
            "error": None,
            "model": body["model"],
            "output": [],
            "tools": [],
            "tool_choice": "auto",
            "truncation": "disabled",
            "parallel_tool_calls": True,
            "text": {"format": {"type": "text"}},
            "top_p": None,
            "presence_penalty": None,
            "frequency_penalty": None,
            "top_logprobs": None,
            "temperature": None,
            "reasoning": None,
            "max_output_tokens": None,
            "max_tool_calls": None,
            "store": False,
            "background": False,
            "service_tier": "default",
            "metadata": {},
            "safety_identifier": None,
            "prompt_cache_key": None,
            "usage": None,
        }
        events: list[tuple[str, dict[str, Any]]] = [
            ("response.created", {"type": "response.created", "response": base_resp})
        ]
        if call_tool:
            rs_item = {
                "type": "reasoning",
                "id": "rs_up_r1",
                "summary": [{"type": "summary_text", "text": "Responses R1 summary."}],
                "content": [],
                "encrypted_content": RESPONSES_CIPHER_R1,
            }
            fc_args = json.dumps(
                {"path": "stravia://history/", "activity_title": "Responses检索历史"},
                ensure_ascii=False,
            )
            fc_item = {
                "type": "function_call",
                "id": "fc_up_read_1",
                "call_id": "call_resp_read_1",
                "name": "StraviaRead",
                "arguments": fc_args,
                "status": "completed",
            }
            events.extend(
                [
                    (
                        "response.output_item.added",
                        {
                            "type": "response.output_item.added",
                            "output_index": 0,
                            "item": {
                                "type": "reasoning",
                                "id": "rs_up_r1",
                                "summary": [],
                                "content": [],
                            },
                        },
                    ),
                    (
                        "response.reasoning_summary_part.added",
                        {
                            "type": "response.reasoning_summary_part.added",
                            "item_id": "rs_up_r1",
                            "output_index": 0,
                            "summary_index": 0,
                            "part": {"type": "summary_text", "text": ""},
                        },
                    ),
                    (
                        "response.reasoning_summary_text.delta",
                        {
                            "type": "response.reasoning_summary_text.delta",
                            "item_id": "rs_up_r1",
                            "output_index": 0,
                            "summary_index": 0,
                            "delta": "Responses R1 summary.",
                        },
                    ),
                    (
                        "response.reasoning_summary_text.done",
                        {
                            "type": "response.reasoning_summary_text.done",
                            "item_id": "rs_up_r1",
                            "output_index": 0,
                            "summary_index": 0,
                            "text": "Responses R1 summary.",
                        },
                    ),
                    (
                        "response.reasoning_summary_part.done",
                        {
                            "type": "response.reasoning_summary_part.done",
                            "item_id": "rs_up_r1",
                            "output_index": 0,
                            "summary_index": 0,
                            "part": {"type": "summary_text", "text": "Responses R1 summary."},
                        },
                    ),
                    (
                        "response.output_item.done",
                        {
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": rs_item,
                        },
                    ),
                    (
                        "response.output_item.added",
                        {
                            "type": "response.output_item.added",
                            "output_index": 1,
                            "item": {**fc_item, "arguments": "", "status": "in_progress"},
                        },
                    ),
                    (
                        "response.function_call_arguments.delta",
                        {
                            "type": "response.function_call_arguments.delta",
                            "item_id": "fc_up_read_1",
                            "output_index": 1,
                            "delta": fc_args,
                        },
                    ),
                    (
                        "response.output_item.done",
                        {
                            "type": "response.output_item.done",
                            "output_index": 1,
                            "item": fc_item,
                        },
                    ),
                    (
                        "response.completed",
                        {
                            "type": "response.completed",
                            "response": {
                                **base_resp,
                                "completed_at": 1_783_000_001,
                                "status": "completed",
                                "output": [rs_item, fc_item],
                                "usage": {
                                    "input_tokens": 22,
                                    "output_tokens": 14,
                                    "total_tokens": 36,
                                },
                            },
                        },
                    ),
                ]
            )
        else:
            cipher = RESPONSES_CIPHER_R2 if has_tool_output else "gAAAAAB_TURN2_CIPHER"
            summary_txt = (
                "Responses R2 summary." if has_tool_output else "Responses turn 2 summary."
            )
            answer_txt = (
                "Responses encrypted+tool turn 1 done."
                if has_tool_output
                else "Responses turn 2 complete."
            )
            rs_item = {
                "type": "reasoning",
                "id": "rs_up_r2",
                "summary": [{"type": "summary_text", "text": summary_txt}],
                "content": [],
                "encrypted_content": cipher,
            }
            msg_item = {
                "type": "message",
                "id": "msg_up_r2",
                "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": answer_txt, "annotations": []}],
            }
            events.extend(
                [
                    (
                        "response.output_item.added",
                        {
                            "type": "response.output_item.added",
                            "output_index": 0,
                            "item": {
                                "type": "reasoning",
                                "id": "rs_up_r2",
                                "summary": [],
                                "content": [],
                            },
                        },
                    ),
                    (
                        "response.reasoning_summary_part.added",
                        {
                            "type": "response.reasoning_summary_part.added",
                            "item_id": "rs_up_r2",
                            "output_index": 0,
                            "summary_index": 0,
                            "part": {"type": "summary_text", "text": ""},
                        },
                    ),
                    (
                        "response.reasoning_summary_text.delta",
                        {
                            "type": "response.reasoning_summary_text.delta",
                            "item_id": "rs_up_r2",
                            "output_index": 0,
                            "summary_index": 0,
                            "delta": summary_txt,
                        },
                    ),
                    (
                        "response.reasoning_summary_text.done",
                        {
                            "type": "response.reasoning_summary_text.done",
                            "item_id": "rs_up_r2",
                            "output_index": 0,
                            "summary_index": 0,
                            "text": summary_txt,
                        },
                    ),
                    (
                        "response.reasoning_summary_part.done",
                        {
                            "type": "response.reasoning_summary_part.done",
                            "item_id": "rs_up_r2",
                            "output_index": 0,
                            "summary_index": 0,
                            "part": {"type": "summary_text", "text": summary_txt},
                        },
                    ),
                    (
                        "response.output_item.done",
                        {
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": rs_item,
                        },
                    ),
                    (
                        "response.output_item.added",
                        {
                            "type": "response.output_item.added",
                            "output_index": 1,
                            "item": {**msg_item, "status": "in_progress", "content": []},
                        },
                    ),
                    (
                        "response.content_part.added",
                        {
                            "type": "response.content_part.added",
                            "item_id": "msg_up_r2",
                            "output_index": 1,
                            "content_index": 0,
                            "part": {"type": "output_text", "text": "", "annotations": []},
                        },
                    ),
                    (
                        "response.output_text.delta",
                        {
                            "type": "response.output_text.delta",
                            "item_id": "msg_up_r2",
                            "output_index": 1,
                            "content_index": 0,
                            "delta": answer_txt,
                        },
                    ),
                    (
                        "response.output_text.done",
                        {
                            "type": "response.output_text.done",
                            "item_id": "msg_up_r2",
                            "output_index": 1,
                            "content_index": 0,
                            "text": answer_txt,
                        },
                    ),
                    (
                        "response.content_part.done",
                        {
                            "type": "response.content_part.done",
                            "item_id": "msg_up_r2",
                            "output_index": 1,
                            "content_index": 0,
                            "part": {
                                "type": "output_text",
                                "text": answer_txt,
                                "annotations": [],
                            },
                        },
                    ),
                    (
                        "response.output_item.done",
                        {
                            "type": "response.output_item.done",
                            "output_index": 1,
                            "item": msg_item,
                        },
                    ),
                    (
                        "response.completed",
                        {
                            "type": "response.completed",
                            "response": {
                                **base_resp,
                                "completed_at": 1_783_000_001,
                                "status": "completed",
                                "output": [rs_item, msg_item],
                                "usage": {
                                    "input_tokens": 25,
                                    "output_tokens": 16,
                                    "total_tokens": 41,
                                },
                            },
                        },
                    ),
                ]
            )

        self._write_sse(
            [f"event: {name}\ndata: {json.dumps(data)}\n\n" for name, data in events]
        )

    def _handle_gemini_upstream(self, body: dict[str, Any], *, stream: bool) -> None:
        """Google Gemini upstream with REAL thoughtSignature (incl. empty-text signed thought)."""
        contents = body.get("contents", [])
        last_content = contents[-1] if contents else {}
        parts_in = last_content.get("parts", [])
        has_fn_resp = any("functionResponse" in p for p in parts_in)
        user_text = " ".join(p.get("text", "") for p in parts_in if "text" in p)
        call_tool = (not has_fn_resp) and ("[CALL_READ]" in user_text)

        if "[CLIENT_THOUGHT]" in user_text:
            parts = [
                {"text": "anchor", "thought": True, "thoughtSignature": GEMINI_SIG_R2},
                {"text": "first ", "thought": True},
                {"text": "second", "thought": True},
            ]
            if "[text]" in user_text:
                parts.append({"text": "answer"})
            elif "[end]" not in user_text:
                call = {
                    "functionCall": {"name": "lookup", "args": {"query": "city"}, "id": "client-call"}
                }
                if "[signed-call]" in user_text:
                    call["thoughtSignature"] = GEMINI_SIG_FC1
                else:
                    parts.append({"text": "", "thought": True, "thoughtSignature": GEMINI_SIG_R1})
                parts.append(call)
            resp_chunks = [
                {"candidates": [{"index": 0, "content": {"role": "model", "parts": chunk}}]}
                for chunk in ([[part] for part in parts] if stream else [parts])
            ]
            resp_chunks[-1]["candidates"][0]["finishReason"] = "STOP"
        elif call_tool:
            resp_chunks = [
                {
                    "candidates": [
                        {
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [
                                    {"text": "Gemini R1 private thought.", "thought": True},
                                    {
                                        "text": "",
                                        "thought": True,
                                        "thoughtSignature": GEMINI_SIG_R1,
                                    },
                                    {
                                        "functionCall": {
                                            "name": "StraviaRead",
                                            "args": {
                                                "path": "stravia://history/",
                                                "activity_title": "Gemini检索历史",
                                            },
                                        },
                                        "thoughtSignature": GEMINI_SIG_FC1,
                                    },
                                ],
                            },
                            "finishReason": "STOP",
                        }
                    ],
                    "usageMetadata": {
                        "promptTokenCount": 18,
                        "candidatesTokenCount": 10,
                        "thoughtsTokenCount": 6,
                        "totalTokenCount": 34,
                    },
                }
            ]
            parts = resp_chunks[0]["candidates"][0]["content"]["parts"]
            if "[SPLIT]" in user_text:
                parts[:1] = [
                    {"text": "Gemini R1 ", "thought": True},
                    {"text": "private thought.", "thought": True},
                ]
            if "[PARALLEL]" in user_text:
                parts.append({
                    "functionCall": {
                        "name": "StraviaRead",
                        "args": {"path": "stravia://history/", "activity_title": "Second read"},
                    },
                })
        elif has_fn_resp:
            # Leg 2 deliberately emits an EMPTY-TEXT signed thought right after
            # the platform tool completes, exercising GoogleStreamFormatter's
            # thinking_signature_emitted state across activity -> real thought!
            resp_chunks = [
                {
                    "candidates": [
                        {
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [
                                    {
                                        "text": "",
                                        "thought": True,
                                        "thoughtSignature": GEMINI_SIG_R2,
                                    },
                                    {"text": "Gemini encrypted+tool turn 1 done."},
                                ],
                            },
                            "finishReason": "STOP",
                        }
                    ],
                    "usageMetadata": {
                        "promptTokenCount": 24,
                        "candidatesTokenCount": 9,
                        "thoughtsTokenCount": 5,
                        "totalTokenCount": 38,
                    },
                }
            ]
        else:
            resp_chunks = [
                {
                    "candidates": [
                        {
                            "index": 0,
                            "content": {
                                "role": "model",
                                "parts": [{"text": "Gemini turn 2 complete."}],
                            },
                            "finishReason": "STOP",
                        }
                    ],
                    "usageMetadata": {
                        "promptTokenCount": 30,
                        "candidatesTokenCount": 6,
                        "totalTokenCount": 36,
                    },
                }
            ]

        if stream:
            self._write_sse([f"data: {json.dumps(c)}\n\n" for c in resp_chunks])
        else:
            self._write_json(resp_chunks[-1])


@pytest.fixture(scope="module")
def multiturn_env(admin_env: dict[str, Any], repo_root: Path):
    upstream = MultiProtocolUpstream()
    thread = threading.Thread(target=upstream.serve_forever, daemon=True)
    thread.start()
    try:
        # Install fixture.capability-contract Wasm plugin so WebSearch (/search)
        # and StraviaGenerate (/image) run end-to-end against local mock HTTP.
        session = WebSession(admin_env["admin"])
        status, body = session.request(
            "POST",
            "/api/v1/auth/login",
            {"username": admin_env["username"], "password": admin_env["password"]},
        )
        assert status == 200, body
        admin_env["auth"] = session.auth_headers()
        _install_plugin(
            session,
            repo_root / "target" / "vendor-test-fixtures",
            "capability-multi.wasm",
        )

        # 1) Configure real External WebSearch + Image Generation via fixture plugin
        cap_provider = _admin(
            admin_env,
            "POST",
            "providers",
            {
                "name": "mt-capability-upstream",
                "source": {
                    "type": "custom",
                    "vendor": "fixture.capability-contract",
                    "channel": "default",
                    "base_url": upstream.url,
                },
                "credential": {"type": "fields", "values": {}},
                "vendor_options": {},
            },
        )
        _admin(
            admin_env,
            "POST",
            f"providers/{cap_provider['id']}/models",
            {
                "model_id": "fixture-cap-model",
                "metadata": {
                    "id": "fixture-cap-model",
                    "name": "Fixture search & image model",
                    "capabilities": ["search", "media_image"],
                    "modalities": {"input": ["text"], "output": ["text", "image"]},
                },
            },
        )
        _admin(
            admin_env,
            "POST",
            "models",
            {
                "model_id": "mt-search-route",
                "purpose": "web_search",
                "targets": [
                    {
                        "backend_kind": "provider",
                        "provider_id": cap_provider["id"],
                        "model": "fixture-cap-model",
                        "target_retry_budget": 0,
                        "target_cooldown_ms": 0,
                    }
                ],
            },
        )
        _admin(
            admin_env,
            "PUT",
            "web-search/config",
            {
                "revision": 0,
                "enabled": True,
                "backend": {"kind": "external", "route_id": "mt-search-route"},
                "updated_at": "",
            },
        )
        image_route = _admin(
            admin_env,
            "POST",
            "models",
            {
                "model_id": "mt-image-route",
                "purpose": "image_generation",
                "targets": [
                    {
                        "backend_kind": "provider",
                        "provider_id": cap_provider["id"],
                        "model": "fixture-cap-model",
                        "target_retry_budget": 0,
                        "target_cooldown_ms": 0,
                    }
                ],
            },
        )
        _admin(
            admin_env,
            "PUT",
            "media-generation/config",
            {
                "revision": _admin(admin_env, "GET", "media-generation/config")["revision"],
                "image": {"enabled": True},
                "speech": {"enabled": False},
            },
        )

        # 3) Inference routes across all 4 upstream protocols
        _, chat_route = _create_provider_and_route(
            admin_env,
            name="mt-chat",
            vendor="custom",
            protocol="openai-compatible",
            base_url=f"{upstream.url}/v1",
            model_id="gpt-4o-mini",
            route_model_id="mt-up-chat",
        )
        _, anth_route = _create_provider_and_route(
            admin_env,
            name="mt-anth",
            vendor="custom",
            protocol="anthropic-messages",
            base_url=upstream.url,
            model_id="claude-sonnet-4-5",
            route_model_id="mt-up-anthropic",
        )
        _, resp_route = _create_provider_and_route(
            admin_env,
            name="mt-resp",
            vendor="custom",
            protocol="open-responses",
            base_url=f"{upstream.url}/v1",
            model_id="o4-mini",
            route_model_id="mt-up-responses",
        )
        _, gem_route = _create_provider_and_route(
            admin_env,
            name="mt-gem",
            vendor="custom",
            protocol="google-gemini",
            base_url=upstream.url,
            model_id="gemini-2.5-pro",
            route_model_id="mt-up-gemini",
        )

        _, other_gem_route = _create_provider_and_route(
            admin_env,
            name="mt-gem-other",
            vendor="custom",
            protocol="google-gemini",
            base_url=upstream.url,
            model_id="gemini-2.5-flash",
            route_model_id="mt-up-gemini-other",
        )
        api_key = _create_key(
            admin_env,
            "multiturn-all-tools",
            [chat_route, anth_route, resp_route, gem_route, other_gem_route, image_route["id"]],
        )
        _set_display_mode(admin_env, "auto")

        yield {
            "env": admin_env,
            "upstream": upstream,
            "api_key": api_key,
            "routes": {
                "chat": "mt-up-chat",
                "anthropic": "mt-up-anthropic",
                "responses": "mt-up-responses",
                "gemini": "mt-up-gemini",
                "gemini_other": "mt-up-gemini-other",
            },
        }
    finally:
        _set_display_mode(admin_env, "auto")
        upstream.shutdown()
        upstream.server_close()
        thread.join(timeout=5)


@pytest.mark.e2e
@pytest.mark.admin
def test_three_turn_multi_tool_parallel_and_media_generation(
    multiturn_env: dict[str, Any],
) -> None:
    """3-turn Responses conversation exercising parallel StraviaRead + WebSearch
    on Turn 1, StraviaGenerate (image) on Turn 2, and clean Turn-3 continuation
    with zero re-execution and zero synthetic carrier leakage."""
    env = multiturn_env["env"]
    upstream: MultiProtocolUpstream = multiturn_env["upstream"]
    api_key = multiturn_env["api_key"]
    model = multiturn_env["routes"]["chat"]
    upstream.reset()
    _set_display_mode(env, "auto")

    headers = {"Authorization": f"Bearer {api_key}"}

    # --- Turn 1: Parallel StraviaRead + WebSearch ---
    turn1_events = _sse_request(
        f"{env['proxy']}/v1/responses",
        headers,
        {
            "model": model,
            "stream": True,
            "input": [{"role": "user", "content": "[CALL_READ_AND_SEARCH] turn 1"}],
        },
    )
    assert len(upstream.requests["search"]) == 1, "WebSearch must execute once"
    # Verify activity_title injected on all 3 exposed platform tools
    leg1_tools = {
        t["function"]["name"]: t["function"]["parameters"]
        for t in upstream.requests["openai_chat"][0].get("tools", [])
        if t.get("type") == "function"
    }
    for tool_name in ("StraviaRead", "StraviaGenerate"):
        assert tool_name in leg1_tools, f"missing {tool_name}: {list(leg1_tools)}"
        assert "activity_title" in leg1_tools[tool_name].get("properties", {}), (
            f"activity_title missing on {tool_name}"
        )

    turn1_output = _reconstruct_responses_output(turn1_events)
    done_activities = [
        e["data"]["item"]["stravia_activity"]
        for e in turn1_events
        if e["event"] == "response.output_item.done"
        and isinstance(e["data"].get("item", {}).get("stravia_activity"), dict)
    ]
    assert len(done_activities) == 2, done_activities
    assert {a["kind"] for a in done_activities} == {"generic", "web_search"}, (
        done_activities
    )
    search_act = next(a for a in done_activities if a["kind"] == "web_search")
    assert search_act["title"] == "检索 Rust 异步文档"
    assert search_act["status"] == "completed"
    assert search_act["result"]["kind"] == "web_search"
    assert any(s["url"] == SEARCH_DOC_URL for s in search_act["result"]["sources"])

    # --- Turn 2: Replay Turn 1 verbatim + invoke StraviaGenerate (image) ---
    history = [
        {"role": "user", "content": "[CALL_READ_AND_SEARCH] turn 1"},
        *turn1_output,
        {"role": "user", "content": "[CALL_GENERATE] turn 2"},
    ]
    turn2_events = _sse_request(
        f"{env['proxy']}/v1/responses",
        headers,
        {"model": model, "stream": True, "input": history},
    )
    assert len(upstream.requests["image"]) == 1, "StraviaGenerate must execute once"
    assert len(upstream.requests["search"]) == 1, "Turn 2 replay must NOT re-run WebSearch"

    # Turn 2 Leg 1 upstream request must restore Turn 1's 2 tool calls & results cleanly
    turn2_leg1 = upstream.requests["openai_chat"][2]
    _assert_no_synthetic_leak(json.dumps(turn2_leg1, ensure_ascii=False), "turn2_leg1")
    restored_tool_msgs = [m for m in turn2_leg1["messages"] if m.get("role") == "tool"]
    assert len(restored_tool_msgs) == 2, (
        f"expected 2 restored Turn-1 tool results, got {len(restored_tool_msgs)}"
    )

    turn2_output = _reconstruct_responses_output(turn2_events)
    gen_acts = [
        e["data"]["item"]["stravia_activity"]
        for e in turn2_events
        if e["event"] == "response.output_item.done"
        and isinstance(e["data"].get("item", {}).get("stravia_activity"), dict)
    ]
    assert len(gen_acts) == 1 and gen_acts[0]["tool_name"] == "StraviaGenerate", gen_acts
    assert gen_acts[0]["title"] == "绘制霓虹天际线"
    assert gen_acts[0]["status"] == "completed"
    assert gen_acts[0]["result"]["kind"] == "summary"
    assert "image" in gen_acts[0]["result"]["summary"].lower()

    # --- Turn 3: Replay Turn 1 + Turn 2 verbatim, plain answer ---
    history.extend(turn2_output)
    history.append({"role": "user", "content": "turn 3 summary please"})
    _sse_request(
        f"{env['proxy']}/v1/responses",
        headers,
        {"model": model, "stream": True, "input": history},
    )
    assert len(upstream.requests["search"]) == 1
    assert len(upstream.requests["image"]) == 1
    turn3_upstream = upstream.requests["openai_chat"][-1]
    _assert_no_synthetic_leak(json.dumps(turn3_upstream, ensure_ascii=False), "turn3")
    restored_turn3_tools = [m for m in turn3_upstream["messages"] if m.get("role") == "tool"]
    assert len(restored_turn3_tools) == 3, (
        f"expected all 3 restored tool results across Turns 1+2, got {len(restored_turn3_tools)}"
    )


@pytest.mark.e2e
@pytest.mark.admin
def test_all_four_downstream_protocols_multiturn_replay(
    multiturn_env: dict[str, Any],
) -> None:
    """Multi-turn replay across Anthropic (WebSearch server_tool_use + StraviaRead
    thinking signature, auto & off), Gemini (thoughtSignature, auto & off), and
    OpenAI Chat Completions (reasoning_content strip)."""
    env = multiturn_env["env"]
    upstream: MultiProtocolUpstream = multiturn_env["upstream"]
    api_key = multiturn_env["api_key"]
    model = multiturn_env["routes"]["chat"]
    headers = {"Authorization": f"Bearer {api_key}"}

    # --- 1. Anthropic auto: parallel StraviaRead + WebSearch -> 2-turn replay ---
    upstream.reset()
    _set_display_mode(env, "auto")
    anth_t1 = _sse_request(
        f"{env['proxy']}/v1/messages",
        {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
        {
            "model": model,
            "max_tokens": 256,
            "stream": True,
            "messages": [{"role": "user", "content": "[CALL_READ_AND_SEARCH] anth t1"}],
        },
    )
    anth_t1_blocks = _reconstruct_anthropic_content(anth_t1)
    assert any(
        b.get("type") == "server_tool_use"
        and str(b.get("id", "")).startswith("srvtoolu_stravia_")
        for b in anth_t1_blocks
    ), f"expected Anthropic native server_tool_use for WebSearch: {anth_t1_blocks}"
    assert any(b.get("type") == "web_search_tool_result" for b in anth_t1_blocks), (
        anth_t1_blocks
    )
    assert any(
        b.get("type") == "thinking"
        and str(b.get("signature", "")).startswith("stravia:h:")
        for b in anth_t1_blocks
    ), f"expected Anthropic thinking signature for StraviaRead: {anth_t1_blocks}"

    _sse_request(
        f"{env['proxy']}/v1/messages",
        {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
        {
            "model": model,
            "max_tokens": 256,
            "stream": True,
            "messages": [
                {"role": "user", "content": "[CALL_READ_AND_SEARCH] anth t1"},
                {"role": "assistant", "content": anth_t1_blocks},
                {"role": "user", "content": "anth turn 2 follow-up"},
            ],
        },
    )
    assert len(upstream.requests["search"]) == 1, "Anthropic Turn 2 must not re-run WebSearch"
    anth_t2_up = upstream.requests["openai_chat"][-1]
    _assert_no_synthetic_leak(json.dumps(anth_t2_up, ensure_ascii=False), "anth_auto_t2")
    assert len([m for m in anth_t2_up["messages"] if m.get("role") == "tool"]) == 2, (
        f"expected both StraviaRead & WebSearch restored on Anthropic T2: {anth_t2_up}"
    )

    # --- 2. Anthropic off mode: hidden signature -> 2-turn replay ---
    upstream.reset()
    _set_display_mode(env, "off")
    try:
        anth_off_t1 = _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] anth off t1"}],
            },
        )
        anth_off_blocks = _reconstruct_anthropic_content(anth_off_t1)
        hidden_thinking = [
            b
            for b in anth_off_blocks
            if b.get("type") == "thinking"
            and str(b.get("signature", "")).startswith("stravia:h:")
        ]
        assert hidden_thinking, f"off mode must still emit hidden signature: {anth_off_blocks}"
        assert hidden_thinking[0].get("thinking", "") == "", hidden_thinking

        _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] anth off t1"},
                    {"role": "assistant", "content": anth_off_blocks},
                    {"role": "user", "content": "anth off turn 2"},
                ],
            },
        )
        anth_off_t2_up = upstream.requests["openai_chat"][-1]
        _assert_no_synthetic_leak(
            json.dumps(anth_off_t2_up, ensure_ascii=False), "anth_off_t2"
        )
        assert len([m for m in anth_off_t2_up["messages"] if m.get("role") == "tool"]) == 1
    finally:
        _set_display_mode(env, "auto")

    # --- 3. Gemini auto & off: thoughtSignature -> 2-turn replay ---
    for mode in ("auto", "off"):
        upstream.reset()
        _set_display_mode(env, mode)
        gem_url = f"{env['proxy']}/v1beta/models/{model}:streamGenerateContent?alt=sse"
        gem_t1 = _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {
                "contents": [
                    {"role": "user", "parts": [{"text": f"[CALL_READ] gemini {mode} t1"}]}
                ]
            },
        )
        gem_parts = _reconstruct_gemini_parts(gem_t1)
        sig_parts = [
            p for p in gem_parts if str(p.get("thoughtSignature", "")).startswith("stravia:h:")
        ]
        assert sig_parts, f"Gemini {mode} must emit stravia_sh thoughtSignature: {gem_parts}"
        thought_text = "".join(p.get("text", "") for p in gem_parts if p.get("thought"))
        if mode == "auto":
            assert "[Stravia · StraviaRead]" in thought_text, gem_parts
        else:
            assert "[Stravia ·" not in thought_text, gem_parts

        _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {
                "contents": [
                    {"role": "user", "parts": [{"text": f"[CALL_READ] gemini {mode} t1"}]},
                    {"role": "model", "parts": gem_parts},
                    {"role": "user", "parts": [{"text": f"gemini {mode} t2"}]},
                ]
            },
        )
        gem_t2_up = upstream.requests["openai_chat"][-1]
        _assert_no_synthetic_leak(
            json.dumps(gem_t2_up, ensure_ascii=False), f"gemini_{mode}_t2"
        )
        assert len([m for m in gem_t2_up["messages"] if m.get("role") == "tool"]) == 1, (
            f"Gemini {mode} T2 failed to restore StraviaRead: {gem_t2_up}"
        )
    _set_display_mode(env, "auto")

    # --- 4. OpenAI Chat Completions 2-turn with reasoning_content echo ---
    upstream.reset()
    chat_t1 = _sse_request(
        f"{env['proxy']}/v1/chat/completions",
        headers,
        {
            "model": model,
            "stream": True,
            "messages": [{"role": "user", "content": "[CALL_READ] chat t1"}],
        },
    )
    chat_rc, chat_txt = _reconstruct_openai_chat(chat_t1)
    assert "[Stravia · StraviaRead]" in chat_rc, (chat_rc, chat_txt)
    _sse_request(
        f"{env['proxy']}/v1/chat/completions",
        headers,
        {
            "model": model,
            "stream": True,
            "messages": [
                {"role": "user", "content": "[CALL_READ] chat t1"},
                {
                    "role": "assistant",
                    "reasoning_content": chat_rc,
                    "content": chat_txt,
                },
                {"role": "user", "content": "chat t2 follow-up"},
            ],
        },
    )
    chat_t2_up = upstream.requests["openai_chat"][-1]
    _assert_no_synthetic_leak(json.dumps(chat_t2_up, ensure_ascii=False), "chat_t2")


@pytest.mark.e2e
@pytest.mark.admin
@pytest.mark.parametrize(
    "downstream",
    ["open-responses", "google-gemini", "openai-compatible"],
)
def test_cross_protocol_encrypted_thinking_from_anthropic_upstream(
    multiturn_env: dict[str, Any], downstream: str
) -> None:
    """Upstream Anthropic emits real encrypted thinking signatures (R1 + R2)
    interleaved with a StraviaRead platform tool call. Downstream client on
    another protocol echoes Turn 1 verbatim on Turn 2. Verify Turn 2 upstream
    Anthropic receives back BOTH original signatures AND the restored tool
    call/result, with zero synthetic leakage."""
    env = multiturn_env["env"]
    upstream: MultiProtocolUpstream = multiturn_env["upstream"]
    api_key = multiturn_env["api_key"]
    model = multiturn_env["routes"]["anthropic"]
    upstream.reset()
    _set_display_mode(env, "auto")

    if downstream == "open-responses":
        t1 = _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "input": [{"role": "user", "content": "[CALL_READ] anth->resp t1"}],
            },
        )
        t1_out = _reconstruct_responses_output(t1)
        _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "input": [
                    {"role": "user", "content": "[CALL_READ] anth->resp t1"},
                    *t1_out,
                    {"role": "user", "content": "turn 2 check encrypted restore"},
                ],
            },
        )
    elif downstream == "google-gemini":
        gem_url = f"{env['proxy']}/v1beta/models/{model}:streamGenerateContent?alt=sse"
        t1 = _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {"contents": [{"role": "user", "parts": [{"text": "[CALL_READ] anth->gem t1"}]}]},
        )
        t1_parts = _reconstruct_gemini_parts(t1)
        _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {
                "contents": [
                    {"role": "user", "parts": [{"text": "[CALL_READ] anth->gem t1"}]},
                    {"role": "model", "parts": t1_parts},
                    {"role": "user", "parts": [{"text": "turn 2 check encrypted restore"}]},
                ]
            },
        )
    else:
        t1 = _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] anth->chat t1"}],
            },
        )
        rc, txt = _reconstruct_openai_chat(t1)
        _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] anth->chat t1"},
                    {"role": "assistant", "reasoning_content": rc, "content": txt},
                    {"role": "user", "content": "turn 2 check encrypted restore"},
                ],
            },
        )

    assert len(upstream.requests["anthropic"]) == 3, (
        f"expected 3 upstream requests (T1 Leg1, T1 Leg2, T2), got {len(upstream.requests['anthropic'])}"
    )
    t2_up = upstream.requests["anthropic"][2]
    t2_blob = json.dumps(t2_up, ensure_ascii=False)
    _assert_no_synthetic_leak(t2_blob, f"anthropic->{downstream} T2")
    assert ANTHROPIC_SIG_R1 in t2_blob, (
        f"lost R1 Anthropic encrypted thinking signature across {downstream}: {t2_blob}"
    )
    assert ANTHROPIC_SIG_R2 in t2_blob, (
        f"lost R2 Anthropic encrypted thinking signature across {downstream}: {t2_blob}"
    )
    assert "toolu_anth_read_1" in t2_blob, (
        f"lost restored StraviaRead call across {downstream}: {t2_blob}"
    )


@pytest.mark.e2e
@pytest.mark.admin
@pytest.mark.parametrize(
    "downstream",
    ["anthropic-messages", "google-gemini", "openai-compatible"],
)
def test_cross_protocol_encrypted_thinking_from_responses_upstream(
    multiturn_env: dict[str, Any], downstream: str
) -> None:
    """Upstream Open Responses emits real encrypted_content (R1 + R2) +
    StraviaRead. Downstream Anthropic or Gemini client echoes Turn 1 verbatim
    on Turn 2. Verify Turn 2 upstream Responses receives back BOTH original
    encrypted_content blobs AND restored StraviaRead call+output."""
    env = multiturn_env["env"]
    upstream: MultiProtocolUpstream = multiturn_env["upstream"]
    api_key = multiturn_env["api_key"]
    model = multiturn_env["routes"]["responses"]
    upstream.reset()
    _set_display_mode(env, "auto")

    if downstream == "anthropic-messages":
        t1 = _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] resp->anth t1"}],
            },
        )
        t1_blocks = _reconstruct_anthropic_content(t1)
        _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] resp->anth t1"},
                    {"role": "assistant", "content": t1_blocks},
                    {"role": "user", "content": "turn 2 verify encrypted_content"},
                ],
            },
        )
    elif downstream == "google-gemini":
        gem_url = f"{env['proxy']}/v1beta/models/{model}:streamGenerateContent?alt=sse"
        t1 = _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {"contents": [{"role": "user", "parts": [{"text": "[CALL_READ] resp->gem t1"}]}]},
        )
        t1_parts = _reconstruct_gemini_parts(t1)
        _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {
                "contents": [
                    {"role": "user", "parts": [{"text": "[CALL_READ] resp->gem t1"}]},
                    {"role": "model", "parts": t1_parts},
                    {"role": "user", "parts": [{"text": "turn 2 verify encrypted_content"}]},
                ]
            },
        )
    else:
        t1 = _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] resp->chat t1"}],
            },
        )
        rc, txt = _reconstruct_openai_chat(t1)
        _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] resp->chat t1"},
                    {"role": "assistant", "reasoning_content": rc, "content": txt},
                    {"role": "user", "content": "turn 2 verify encrypted_content"},
                ],
            },
        )

    assert len(upstream.requests["responses"]) == 3, len(upstream.requests["responses"])
    t2_up = upstream.requests["responses"][2]
    t2_blob = json.dumps(t2_up, ensure_ascii=False)
    _assert_no_synthetic_leak(t2_blob, f"responses->{downstream} T2")
    assert RESPONSES_CIPHER_R1 in t2_blob, (
        f"lost R1 Responses encrypted_content across {downstream}: {t2_blob}"
    )
    assert RESPONSES_CIPHER_R2 in t2_blob, (
        f"lost R2 Responses encrypted_content across {downstream}: {t2_blob}"
    )
    assert "call_resp_read_1" in t2_blob, (
        f"lost restored StraviaRead call across {downstream}: {t2_blob}"
    )


@pytest.mark.e2e
@pytest.mark.admin
@pytest.mark.parametrize("ending", ["signed-call", "signed-thought", "text", "end"])
@pytest.mark.parametrize("merged", [False, True], ids=["verbatim", "sdk"])
def test_gemini_client_thought_boundaries(
    multiturn_env: dict[str, Any], ending: str, merged: bool
) -> None:
    """The signed anchor proves parent recovery even when the last thought is unsigned."""
    env = multiturn_env["env"]
    upstream = multiturn_env["upstream"]
    upstream.reset()
    model = multiturn_env["routes"]["gemini"]
    url = f"{env['proxy']}/v1beta/models/{model}:streamGenerateContent?alt=sse"
    headers = {"x-goog-api-key": multiturn_env["api_key"]}
    lookup = {
        "name": "lookup",
        "parameters": {"type": "OBJECT", "properties": {"query": {"type": "STRING"}}},
    }
    tools = [{"functionDeclarations": [lookup]}]
    prompt = {"role": "user", "parts": [{"text": f"[CLIENT_THOUGHT] [{ending}] {merged}"}]}
    events = _sse_request(url, headers, {"contents": [prompt], "tools": tools})
    parts = _reconstruct_gemini_parts(events)
    assert [p.get("text") for p in parts[:4]] == ["anchor", "", "first ", "second"]
    assert parts[1]["thoughtSignature"] == GEMINI_SIG_R2
    has_call = ending in ("signed-call", "signed-thought")
    call_signature = GEMINI_SIG_FC1 if ending == "signed-call" else None
    if has_call:
        assert parts[-1]["functionCall"]["name"] == "lookup"
        assert parts[-1].get("thoughtSignature") == call_signature
    if ending == "signed-thought":
        assert parts[4]["thoughtSignature"] == GEMINI_SIG_R1
    if merged:
        combined = {"text": "first second", "thought": True}
        if ending == "signed-thought":
            combined["thoughtSignature"] = parts.pop(4)["thoughtSignature"]
        parts[2:4] = [combined]
        parts[:2] = [{**parts[0], "thoughtSignature": parts[1]["thoughtSignature"]}]
    reply = {"text": "continue"}
    if has_call:
        reply = {
            "functionResponse": {
                "id": parts[-1]["functionCall"]["id"],
                "name": "lookup",
                "response": {"result": "found"},
            }
        }
    payload = {
        "contents": [prompt, {"role": "model", "parts": parts}, {"role": "user", "parts": [reply]}],
        "tools": tools,
    }
    _sse_request(url, headers, payload)
    assert len(upstream.requests["gemini"]) == 2
    sent = [
        part
        for content in upstream.requests["gemini"][-1]["contents"]
        if content["role"] == "model"
        for part in content["parts"]
    ]
    assert sent[0].get("thoughtSignature") == GEMINI_SIG_R2, sent
    assert sent[1]["text"] == "first second"
    assert sent[1].get("thoughtSignature") == (GEMINI_SIG_R1 if ending == "signed-thought" else None)
    assert len(sent) == (2 if ending == "end" else 3)
    if ending == "text":
        assert sent[-1] == {"text": "answer"}
    if has_call:
        assert sent[-1]["functionCall"]["name"] == "lookup"
        assert sent[-1].get("thoughtSignature") == call_signature
        if ending == "signed-call":
            signature = parts[-1].pop("thoughtSignature")
            parts.insert(-1, {"text": "", "thought": True, "thoughtSignature": signature})
        else:
            parts[-1]["thoughtSignature"] = parts[-2].pop("thoughtSignature")
            if not merged:
                parts.pop(-2)
        _sse_request(url, headers, payload)
        assert len(upstream.requests["gemini"]) == 3
        moved = json.dumps(upstream.requests["gemini"][-1]["contents"])
        assert "thoughtSignature" not in moved
        assert "functionCall" in moved and "functionResponse" in moved


@pytest.mark.e2e
@pytest.mark.admin
@pytest.mark.parametrize(
    "delivery,mode",
    [("split", "auto"), ("merged", "auto"), ("json", "auto"), ("json", "off"), ("parallel", "auto")],
)
def test_gemini_signed_activity_wire_replay(multiturn_env: dict[str, Any], delivery: str, mode: str) -> None:
    env = multiturn_env["env"]
    upstream = multiturn_env["upstream"]
    upstream.reset()
    _set_display_mode(env, mode)
    model = multiturn_env["routes"]["gemini"]
    base = f"{env['proxy']}/v1beta/models/{model}"
    headers = {"x-goog-api-key": multiturn_env["api_key"]}
    variant = "[SPLIT]" if delivery in ("split", "merged") else f"[{delivery.upper()}]"
    prompt = {"role": "user", "parts": [{"text": f"[CALL_READ] {variant} {mode} {delivery}"}]}
    if delivery == "json":
        status, body = http_request("POST", f"{base}:generateContent", payload={"contents": [prompt]}, headers=headers)
        assert status == 200
        parts = body["candidates"][0]["content"]["parts"]
    else:
        events = _sse_request(f"{base}:streamGenerateContent?alt=sse", headers, {"contents": [prompt]})
        parts = _reconstruct_gemini_parts(events)
    if delivery in ("split", "merged"):
        assert [p["text"] for p in parts[:3]] == ["Gemini R1 ", "private thought.", ""]
        assert parts[2]["thoughtSignature"] == GEMINI_SIG_R1
        if delivery == "merged":
            parts[:3] = [{**parts[2], "text": parts[0]["text"] + parts[1]["text"]}]
    if delivery == "parallel":
        lines = [p["text"] for p in parts if p.get("text", "").startswith("[Stravia")]
        assert len(lines) == 4 and "Second read" in lines[1], lines
    if delivery == "json":
        assert parts[0]["thoughtSignature"] == GEMINI_SIG_R1
        assert parts[-1]["thoughtSignature"] == GEMINI_SIG_R2
        assert parts[-1]["text"] == "Gemini encrypted+tool turn 1 done."
    contents = [prompt, {"role": "model", "parts": parts}, {"role": "user", "parts": [{"text": "verify"}]}]
    _sse_request(f"{base}:streamGenerateContent?alt=sse", headers, {"contents": contents})
    assert len(upstream.requests["gemini"]) == 3
    sent = json.dumps(upstream.requests["gemini"][-1]["contents"])
    assert GEMINI_SIG_R1 in sent and GEMINI_SIG_R2 in sent
    assert sent.count('"functionCall"') == (2 if delivery == "parallel" else 1)
    _assert_no_synthetic_leak(sent, f"Gemini {delivery} {mode}")

    if delivery == "merged":
        other = multiturn_env["routes"]["gemini_other"]
        _sse_request(f"{env['proxy']}/v1beta/models/{other}:streamGenerateContent?alt=sse", headers, {"contents": contents})
        foreign = json.dumps(upstream.requests["gemini"][-1]["contents"])
        assert "Gemini R1 private thought." in foreign
        assert GEMINI_SIG_R1 not in foreign and GEMINI_SIG_R2 not in foreign
        parts[0]["text"] += " edited"
    elif delivery == "parallel":
        starts = [p for p in parts if p.get("text", "").startswith("[Stravia")][:2]
        starts[0]["text"], starts[1]["text"] = starts[1]["text"], starts[0]["text"]
    else:
        return
    _sse_request(f"{base}:streamGenerateContent?alt=sse", headers, {"contents": contents})
    edited = json.dumps(upstream.requests["gemini"][-1]["contents"])
    assert GEMINI_SIG_R1 not in edited and GEMINI_SIG_R2 not in edited


@pytest.mark.e2e
@pytest.mark.admin
@pytest.mark.parametrize(
    "downstream",
    ["open-responses", "anthropic-messages", "google-gemini", "openai-compatible"],
)
def test_cross_protocol_encrypted_thinking_from_gemini_upstream(
    multiturn_env: dict[str, Any], downstream: str
) -> None:
    """Upstream Google Gemini emits real thoughtSignature (R1 + empty-text R2
    immediately after StraviaRead). Verify both cross-protocol (Responses /
    Anthropic) and same-protocol (Gemini) preserve BOTH real thoughtSignatures
    and restore StraviaRead cleanly on Turn 2."""
    env = multiturn_env["env"]
    upstream: MultiProtocolUpstream = multiturn_env["upstream"]
    api_key = multiturn_env["api_key"]
    model = multiturn_env["routes"]["gemini"]
    upstream.reset()
    _set_display_mode(env, "auto")

    if downstream == "open-responses":
        t1 = _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "input": [{"role": "user", "content": "[CALL_READ] gem->resp t1"}],
            },
        )
        t1_out = _reconstruct_responses_output(t1)
        _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "input": [
                    {"role": "user", "content": "[CALL_READ] gem->resp t1"},
                    *t1_out,
                    {"role": "user", "content": "turn 2 verify thoughtSignature"},
                ],
            },
        )
    elif downstream == "anthropic-messages":
        t1 = _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] gem->anth t1"}],
            },
        )
        t1_blocks = _reconstruct_anthropic_content(t1)
        _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] gem->anth t1"},
                    {"role": "assistant", "content": t1_blocks},
                    {"role": "user", "content": "turn 2 verify thoughtSignature"},
                ],
            },
        )
    elif downstream == "google-gemini":
        gem_url = f"{env['proxy']}/v1beta/models/{model}:streamGenerateContent?alt=sse"
        t1 = _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {"contents": [{"role": "user", "parts": [{"text": "[CALL_READ] gem->gem t1"}]}]},
        )
        t1_parts = _reconstruct_gemini_parts(t1)
        replay = {
            "contents": [
                {"role": "user", "parts": [{"text": "[CALL_READ] gem->gem t1"}]},
                {"role": "model", "parts": t1_parts},
                {"role": "user", "parts": [{"text": "turn 2 verify thoughtSignature"}]},
            ]
        }
        _sse_request(gem_url, {"x-goog-api-key": api_key}, replay)
    else:
        t1 = _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] gem->chat t1"}],
            },
        )
        rc, txt = _reconstruct_openai_chat(t1)
        _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] gem->chat t1"},
                    {"role": "assistant", "reasoning_content": rc, "content": txt},
                    {"role": "user", "content": "turn 2 verify thoughtSignature"},
                ],
            },
        )

    assert len(upstream.requests["gemini"]) == 3, len(upstream.requests["gemini"])
    t2_up = upstream.requests["gemini"][2]
    t2_blob = json.dumps(t2_up, ensure_ascii=False)
    _assert_no_synthetic_leak(t2_blob, f"gemini->{downstream} T2")
    assert GEMINI_SIG_R1 in t2_blob, (
        f"lost R1 Gemini thoughtSignature across {downstream}: {t2_blob}"
    )
    assert GEMINI_SIG_R2 in t2_blob, (
        f"lost R2 Gemini empty-text thoughtSignature across {downstream}: {t2_blob}"
    )
    if downstream == "google-gemini":
        assert "Gemini R1 private thought." in t2_blob, (
            f"lost readable R1 Gemini thought across {downstream}: {t2_blob}"
        )
    assert "StraviaRead" in t2_blob, (
        f"lost restored StraviaRead functionCall across {downstream}: {t2_blob}"
    )

    if downstream == "google-gemini":
        # 只改原生签名，保留活动标记与其余历史。未命中完整前缀时，连未改的 R2 也不能回放。
        forged = "client-supplied-signature"
        r1 = next(part for part in t1_parts if part.get("thoughtSignature") == GEMINI_SIG_R1)
        r1["thoughtSignature"] = forged
        _sse_request(gem_url, {"x-goog-api-key": api_key}, replay)
        assert len(upstream.requests["gemini"]) == 4
        edited = json.dumps(upstream.requests["gemini"][3]["contents"])
        assert "Gemini R1 private thought." in edited
        assert forged not in edited and GEMINI_SIG_R1 not in edited and GEMINI_SIG_R2 not in edited


@pytest.mark.e2e
@pytest.mark.admin
@pytest.mark.parametrize(
    "downstream",
    ["open-responses", "google-gemini", "openai-compatible"],
)
def test_cross_protocol_anthropic_redacted_thinking_and_tool_activity(
    multiturn_env: dict[str, Any], downstream: str
) -> None:
    """Upstream Anthropic emits BOTH signed thinking AND redacted_thinking alongside
    StraviaRead. Cross-protocol Turn 2 must preserve thinking.signature (R1 & R2),
    redacted_thinking.data, AND restored StraviaRead with zero synthetic leakage."""
    env = multiturn_env["env"]
    upstream: MultiProtocolUpstream = multiturn_env["upstream"]
    api_key = multiturn_env["api_key"]
    model = multiturn_env["routes"]["anthropic"]
    _set_display_mode(env, "auto")
    upstream.reset()

    prompt = f"[CALL_READ] [REDACTED] anth->{downstream} t1"
    if downstream == "open-responses":
        t1 = _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {"model": model, "stream": True, "input": prompt},
        )
        t1_output = _reconstruct_responses_output(t1)
        _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "input": [
                    {"type": "message", "role": "user", "content": prompt},
                    *t1_output,
                    {"type": "message", "role": "user", "content": "turn 2 check redacted restore"},
                ],
            },
        )
    elif downstream == "google-gemini":
        gem_url = f"{env['proxy']}/v1beta/models/{model}:streamGenerateContent?alt=sse"
        t1 = _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {"contents": [{"role": "user", "parts": [{"text": prompt}]}]},
        )
        t1_parts = _reconstruct_gemini_parts(t1)
        _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {
                "contents": [
                    {"role": "user", "parts": [{"text": prompt}]},
                    {"role": "model", "parts": t1_parts},
                    {"role": "user", "parts": [{"text": "turn 2 check redacted restore"}]},
                ]
            },
        )
    else:
        t1 = _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [{"role": "user", "content": prompt}],
            },
        )
        rc, txt = _reconstruct_openai_chat(t1)
        _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [
                    {"role": "user", "content": prompt},
                    {"role": "assistant", "reasoning_content": rc, "content": txt},
                    {"role": "user", "content": "turn 2 check redacted restore"},
                ],
            },
        )

    assert len(upstream.requests["anthropic"]) == 3, len(upstream.requests["anthropic"])
    t2_up = upstream.requests["anthropic"][2]
    t2_blob = json.dumps(t2_up, ensure_ascii=False)
    _assert_no_synthetic_leak(t2_blob, f"anthropic-redacted->{downstream} T2")
    assert ANTHROPIC_SIG_R1 in t2_blob, f"lost R1 signature across {downstream}: {t2_blob}"
    assert ANTHROPIC_REDACTED_R1 in t2_blob, (
        f"lost redacted_thinking data across {downstream}: {t2_blob}"
    )
    assert ANTHROPIC_SIG_R2 in t2_blob, f"lost R2 signature across {downstream}: {t2_blob}"
    assert "toolu_anth_read_1" in t2_blob, f"lost StraviaRead across {downstream}: {t2_blob}"


@pytest.mark.e2e
@pytest.mark.admin
def test_platform_tool_display_off_multiturn_all_four_protocols(
    multiturn_env: dict[str, Any],
) -> None:
    """In platform_tool_display=off mode, ALL 4 downstream protocols hide visible
    activity carriers on Turn 1 yet still carry hidden History Markers so Turn 2
    restores the executed StraviaRead round cleanly with zero synthetic leak."""
    env = multiturn_env["env"]
    upstream: MultiProtocolUpstream = multiturn_env["upstream"]
    api_key = multiturn_env["api_key"]
    model = multiturn_env["routes"]["chat"]
    _set_display_mode(env, "off")
    try:
        # 1) Open Responses (off)
        upstream.reset()
        t1 = _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {"model": model, "stream": True, "input": "[CALL_READ] off resp t1"},
        )
        t1_out = _reconstruct_responses_output(t1)
        assert not any(
            it.get("type") == "reasoning" and it.get("summary") for it in t1_out
        ), f"off mode must hide Responses reasoning summary: {t1_out}"
        assert not any(
            isinstance(it.get("metadata"), dict) and "stravia_activity" in it["metadata"]
            for it in t1_out
        ), f"off mode must not attach stravia_activity metadata: {t1_out}"
        _sse_request(
            f"{env['proxy']}/v1/responses",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "input": [
                    {"type": "message", "role": "user", "content": "[CALL_READ] off resp t1"},
                    *t1_out,
                    {"type": "message", "role": "user", "content": "off resp t2"},
                ],
            },
        )
        t2_blob = json.dumps(upstream.requests["openai_chat"][-1], ensure_ascii=False)
        _assert_no_synthetic_leak(t2_blob, "off_resp_t2")
        assert "call_single_read" in t2_blob, t2_blob

        # 2) Anthropic Messages (off)
        upstream.reset()
        anth_t1 = _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] off anth t1"}],
            },
        )
        anth_blocks = _reconstruct_anthropic_content(anth_t1)
        assert not any(b.get("type") == "server_tool_use" for b in anth_blocks), anth_blocks
        assert not any("[Stravia ·" in str(b.get("thinking", "")) for b in anth_blocks), anth_blocks
        _sse_request(
            f"{env['proxy']}/v1/messages",
            {"x-api-key": api_key, "anthropic-version": "2023-06-01"},
            {
                "model": model,
                "max_tokens": 256,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] off anth t1"},
                    {"role": "assistant", "content": anth_blocks},
                    {"role": "user", "content": "off anth t2"},
                ],
            },
        )
        t2_blob = json.dumps(upstream.requests["openai_chat"][-1], ensure_ascii=False)
        _assert_no_synthetic_leak(t2_blob, "off_anth_t2")
        assert "call_single_read" in t2_blob, t2_blob

        # 3) Google Gemini (off)
        upstream.reset()
        gem_url = f"{env['proxy']}/v1beta/models/{model}:streamGenerateContent?alt=sse"
        gem_t1 = _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {"contents": [{"role": "user", "parts": [{"text": "[CALL_READ] off gem t1"}]}]},
        )
        gem_parts = _reconstruct_gemini_parts(gem_t1)
        assert not any("[Stravia ·" in str(p.get("text", "")) for p in gem_parts), gem_parts
        _sse_request(
            gem_url,
            {"x-goog-api-key": api_key},
            {
                "contents": [
                    {"role": "user", "parts": [{"text": "[CALL_READ] off gem t1"}]},
                    {"role": "model", "parts": gem_parts},
                    {"role": "user", "parts": [{"text": "off gem t2"}]},
                ]
            },
        )
        t2_blob = json.dumps(upstream.requests["openai_chat"][-1], ensure_ascii=False)
        _assert_no_synthetic_leak(t2_blob, "off_gem_t2")
        assert "call_single_read" in t2_blob, t2_blob

        # 4) OpenAI Chat Completions (off)
        upstream.reset()
        chat_t1 = _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [{"role": "user", "content": "[CALL_READ] off chat t1"}],
            },
        )
        rc, txt = _reconstruct_openai_chat(chat_t1)
        assert "[Stravia · StraviaRead]" not in rc and "[Stravia ·" not in txt, (rc, txt)
        assert "[Stravia · Ref · " in rc, f"off mode OpenAI Chat must still emit hidden marker: {rc!r}"
        _sse_request(
            f"{env['proxy']}/v1/chat/completions",
            {"Authorization": f"Bearer {api_key}"},
            {
                "model": model,
                "stream": True,
                "messages": [
                    {"role": "user", "content": "[CALL_READ] off chat t1"},
                    {"role": "assistant", "reasoning_content": rc, "content": txt},
                    {"role": "user", "content": "off chat t2"},
                ],
            },
        )
        t2_blob = json.dumps(upstream.requests["openai_chat"][-1], ensure_ascii=False)
        _assert_no_synthetic_leak(t2_blob, "off_chat_t2")
        assert "call_single_read" in t2_blob, t2_blob
    finally:
        _set_display_mode(env, "auto")
