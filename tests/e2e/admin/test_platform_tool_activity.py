"""End-to-end tests for unified PlatformToolActivity projection, activity_title
injection/stripping, platform_tool_display (auto/off), and multi-turn replay
across Open Responses, Anthropic Messages, and OpenAI Chat Completions.
"""

from __future__ import annotations

import json
from typing import Any
from urllib.request import Request, urlopen

import pytest

from tests.common.helpers import save_setting
from tests.common.helpers import create_scoped_project, http_request
from tests.e2e.admin.test_observations import _create_route

ROOT = "stravia://history/"
MODEL = "platform-activity-e2e"
ACTIVITY_TITLE = "检索历史会话"
FINAL_ANSWER = "Platform tool activity complete."


def _sse_request(
    url: str, headers: dict[str, str], payload: dict[str, Any]
) -> list[dict[str, Any]]:
    request = Request(
        url,
        data=json.dumps({**payload, "stream": True}).encode(),
        headers={"content-type": "application/json", **headers},
    )
    events: list[dict[str, Any]] = []
    with urlopen(request, timeout=20) as stream:
        for raw in stream:
            line = raw.strip()
            if not line.startswith(b"data: "):
                continue
            data = line[6:].strip()
            if not data or data == b"[DONE]":
                continue
            events.append(json.loads(data))
    return events


def _set_display_mode(admin_env: dict[str, Any], mode: str) -> tuple[int, Any]:
    return save_setting(f"{admin_env['admin']}/api/v1/settings/platform_tool_display", mode, admin_env["auth"])


@pytest.fixture(scope="module")
def activity_env(admin_env: dict[str, Any]):
    server = admin_env["mock_server"]
    original = server.RequestHandlerClass

    class ActivityMockProvider(original):
        def do_POST(self) -> None:
            body = self._read_body()
            server.captured_requests.append(body)
            messages = body.get("messages", [])
            user_texts = [
                m.get("content", "")
                for m in messages
                if m.get("role") == "user" and isinstance(m.get("content"), str)
            ]
            last_user = user_texts[-1] if user_texts else ""
            has_tool_result = any(m.get("role") == "tool" for m in messages)

            if last_user == "trigger-activity" and not has_tool_result:
                message = {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "id": "call_activity_1",
                            "type": "function",
                            "function": {
                                "name": "StraviaRead",
                                "arguments": json.dumps(
                                    {
                                        "path": ROOT,
                                        "activity_title": ACTIVITY_TITLE,
                                    }
                                ),
                            },
                        }
                    ],
                }
                finish = "tool_calls"
            else:
                message = {"role": "assistant", "content": FINAL_ANSWER}
                finish = "stop"

            model = body.get("model", "mock")
            if body.get("stream"):
                delta = dict(message)
                if "tool_calls" in delta:
                    delta["tool_calls"] = [{"index": 0, **delta["tool_calls"][0]}]
                self._write_sse(
                    [
                        {
                            "id": "chatcmpl-activity",
                            "object": "chat.completion.chunk",
                            "model": model,
                            "choices": [
                                {"index": 0, "delta": delta, "finish_reason": None}
                            ],
                        },
                        {
                            "id": "chatcmpl-activity",
                            "object": "chat.completion.chunk",
                            "model": model,
                            "choices": [
                                {"index": 0, "delta": {}, "finish_reason": finish}
                            ],
                            "usage": {
                                "prompt_tokens": 8,
                                "completion_tokens": 4,
                                "total_tokens": 12,
                            },
                        },
                    ]
                )
            else:
                self._write_json(
                    200,
                    {
                        "id": "chatcmpl-activity",
                        "object": "chat.completion",
                        "model": model,
                        "choices": [
                            {
                                "index": 0,
                                "message": message,
                                "finish_reason": finish,
                            }
                        ],
                        "usage": {
                            "prompt_tokens": 8,
                            "completion_tokens": 4,
                            "total_tokens": 12,
                        },
                    },
                )

    server.RequestHandlerClass = ActivityMockProvider
    try:
        route, _ = _create_route(admin_env, MODEL)
        status, body = http_request(
            "POST",
            f"{admin_env['admin']}/api/v1/api-keys",
            payload={
                "name": "platform-activity-key",
                "project_id": create_scoped_project(admin_env["admin"], admin_env["auth"], [route]),
                "history_recall_enabled": True,
                "transparent_injection_enabled": True,
            },
            headers=admin_env["auth"],
        )
        assert status == 200, body
        yield {"env": admin_env, "server": server, "api_key": body["data"]["key"]}
    finally:
        server.RequestHandlerClass = original
        _set_display_mode(admin_env, "auto")


@pytest.mark.e2e
@pytest.mark.admin
def test_platform_tool_display_setting_validation(activity_env: dict[str, Any]) -> None:
    admin_env = activity_env["env"]
    try:
        status, body = http_request(
            "GET",
            f"{admin_env['admin']}/api/v1/settings/platform_tool_display",
            headers=admin_env["auth"],
        )
        assert status == 200 and body["data"]["setting"]["value"] == "auto", body

        status, body = _set_display_mode(admin_env, "off")
        assert status == 200, body
        status, body = http_request(
            "GET",
            f"{admin_env['admin']}/api/v1/settings/platform_tool_display",
            headers=admin_env["auth"],
        )
        assert status == 200 and body["data"]["setting"]["value"] == "off", body

        status, body = _set_display_mode(admin_env, "bogus")
        assert status == 422, body
    finally:
        _set_display_mode(admin_env, "auto")


@pytest.mark.e2e
@pytest.mark.admin
def test_responses_auto_streams_activity_and_replays_cleanly(
    activity_env: dict[str, Any],
) -> None:
    admin_env = activity_env["env"]
    server = activity_env["server"]
    api_key = activity_env["api_key"]
    status, _ = _set_display_mode(admin_env, "auto")
    assert status == 200

    req_start = len(server.captured_requests)
    events = _sse_request(
        f"{admin_env['proxy']}/v1/responses",
        {"authorization": f"Bearer {api_key}"},
        {
            "model": MODEL,
            "input": [{"role": "user", "content": "trigger-activity"}],
        },
    )

    # Upstream received activity_title in the injected StraviaRead tool schema.
    round1_req = server.captured_requests[req_start]
    read_tool = next(
        t for t in round1_req["tools"] if t["function"]["name"] == "StraviaRead"
    )
    assert "activity_title" in read_tool["function"]["parameters"]["properties"]

    # SSE stream emitted live reasoning activity + structured stravia_activity + marker.
    added = next(
        ev
        for ev in events
        if ev["type"] == "response.output_item.added"
        and ev["item"]["type"] == "reasoning"
    )
    assert added["item"]["stravia_activity"]["title"] == ACTIVITY_TITLE
    assert added["item"]["stravia_activity"]["status"] == "running"

    summary_deltas = "".join(
        ev.get("delta", "")
        for ev in events
        if ev["type"] == "response.reasoning_summary_text.delta"
    )
    assert f"[Stravia · StraviaRead] {ACTIVITY_TITLE}" in summary_deltas
    assert "stravia://" not in summary_deltas

    completed = next(
        ev["response"] for ev in events if ev["type"] == "response.completed"
    )
    reasoning_item = next(
        item for item in completed["output"] if item["type"] == "reasoning"
    )
    assert reasoning_item["encrypted_content"].startswith("<!-- Stravia Ref · ")
    assert reasoning_item["stravia_activity"]["status"] == "completed"

    # Turn 2 replay: echo completed output items back verbatim (DeepSeek Harness pattern).
    replay_start = len(server.captured_requests)
    turn2_events = _sse_request(
        f"{admin_env['proxy']}/v1/responses",
        {"authorization": f"Bearer {api_key}"},
        {
            "model": MODEL,
            "input": [
                {"role": "user", "content": "trigger-activity"},
                *completed["output"],
                {"role": "user", "content": "follow-up question"},
            ],
        },
    )
    turn2_completed = next(
        ev["response"] for ev in turn2_events if ev["type"] == "response.completed"
    )
    assert turn2_completed["status"] == "completed"

    upstream_turn2 = json.dumps(server.captured_requests[replay_start:])
    assert "stravia_activity" not in upstream_turn2
    assert "[Stravia · StraviaRead]" not in upstream_turn2


@pytest.mark.e2e
@pytest.mark.admin
def test_anthropic_and_openai_auto_vs_off_mode(activity_env: dict[str, Any]) -> None:
    admin_env = activity_env["env"]
    server = activity_env["server"]
    api_key = activity_env["api_key"]

    try:
        # 1. Anthropic auto mode: signed thinking block with stravia_sh: signature.
        status, _ = _set_display_mode(admin_env, "auto")
        assert status == 200
        anthropic_events = _sse_request(
            f"{admin_env['proxy']}/v1/messages",
            {
                "x-api-key": api_key,
                "anthropic-version": "2023-06-01",
            },
            {
                "model": MODEL,
                "max_tokens": 128,
                "messages": [{"role": "user", "content": "trigger-activity"}],
            },
        )
        thinking_text = "".join(
            ev["delta"].get("thinking", "")
            for ev in anthropic_events
            if ev.get("type") == "content_block_delta"
            and ev.get("delta", {}).get("type") == "thinking_delta"
        )
        signatures = [
            ev["delta"]["signature"]
            for ev in anthropic_events
            if ev.get("type") == "content_block_delta"
            and ev.get("delta", {}).get("type") == "signature_delta"
        ]
        assert f"[Stravia · StraviaRead] {ACTIVITY_TITLE}" in thinking_text
        assert any(sig.startswith("stravia:h:") for sig in signatures), signatures

        # 2. OpenAI Chat auto mode: streams reasoning_content delta.
        openai_auto = _sse_request(
            f"{admin_env['proxy']}/v1/chat/completions",
            {"authorization": f"Bearer {api_key}"},
            {
                "model": MODEL,
                "messages": [{"role": "user", "content": "trigger-activity"}],
            },
        )
        reasoning_auto = "".join(
            choice.get("delta", {}).get("reasoning_content", "") or ""
            for chunk in openai_auto
            for choice in chunk.get("choices", [])
        )
        assert f"[Stravia · StraviaRead] {ACTIVITY_TITLE}" in reasoning_auto

        # 3. Off mode: no activity_title in schema, no visible text, marker-only on Responses.
        status, _ = _set_display_mode(admin_env, "off")
        assert status == 200
        off_start = len(server.captured_requests)
        responses_off = _sse_request(
            f"{admin_env['proxy']}/v1/responses",
            {"authorization": f"Bearer {api_key}"},
            {
                "model": MODEL,
                "input": [{"role": "user", "content": "trigger-activity"}],
            },
        )
        off_round1 = server.captured_requests[off_start]
        off_read_tool = next(
            t for t in off_round1["tools"] if t["function"]["name"] == "StraviaRead"
        )
        assert "activity_title" not in off_read_tool["function"]["parameters"]["properties"]

        completed_off = next(
            ev["response"] for ev in responses_off if ev["type"] == "response.completed"
        )
        reasoning_off = next(
            item for item in completed_off["output"] if item["type"] == "reasoning"
        )
        assert reasoning_off["encrypted_content"].startswith("<!-- Stravia Ref · ")
        assert reasoning_off.get("summary") == []
        assert "stravia_activity" not in reasoning_off

        openai_off = _sse_request(
            f"{admin_env['proxy']}/v1/chat/completions",
            {"authorization": f"Bearer {api_key}"},
            {
                "model": MODEL,
                "messages": [{"role": "user", "content": "trigger-activity"}],
            },
        )
        reasoning_off_text = "".join(
            choice.get("delta", {}).get("reasoning_content", "") or ""
            for chunk in openai_off
            for choice in chunk.get("choices", [])
        )
        assert "[Stravia · StraviaRead]" not in reasoning_off_text
        assert "[Stravia · Ref · " in reasoning_off_text
    finally:
        _set_display_mode(admin_env, "auto")
