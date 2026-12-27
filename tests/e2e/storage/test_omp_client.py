"""Real omp 19.5.1 sessions, using only files downloaded from Connect Client.

Set OMP_BINARY to the standalone 19.5.1 executable. As in test_search_billing,
the Gateway needs the capability-multi.wasm vendor fixture (task build:vendor-fixtures).
"""
from __future__ import annotations

import base64
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import struct
import subprocess
import threading
import time
import zlib

import pytest

from tests.common.helpers import download_observation_bundle, observation_bundle_events
from tests.e2e.admin.test_observation_items import _payload_bytes
from tests.e2e.admin.test_observations import _finished_detail, _route_interactions, _wait_for
from tests.e2e.storage.test_cost_and_billing import admin, money, wait_spent
from tests.e2e.storage.test_search_billing import _admin_session
from tests.e2e.storage.test_usage_statistics import _usage_server, stats
from tests.e2e.storage.test_vendor_plugins import _install_plugin

pytestmark = [pytest.mark.e2e, pytest.mark.storage, pytest.mark.skipif(
    not os.environ.get("OMP_BINARY"), reason="set OMP_BINARY to the standalone omp 19.5.1 executable",
)]


def _png(red: int) -> bytes:
    """Distinct, valid PNGs let a reorder or a dropped reference be observable."""
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(bytes([0, red, 50, 75]))) + chunk(b"IEND", b""))


def _encoded(red: int) -> str:
    return base64.b64encode(_png(red)).decode()


class _Upstream(ThreadingHTTPServer):
    """The only stand-in: remote inference, search and media endpoints."""
    def __init__(self):
        super().__init__(("127.0.0.1", 0), _Handler)
        self.url = f"http://127.0.0.1:{self.server_port}"
        self.chat = []
        self.images = []
        self.image_gate = None
        self.searches = []
        self.skip_injection = []
        self.pending_tools = []


class _Handler(BaseHTTPRequestHandler):
    server: _Upstream

    def log_message(self, *_args):
        pass

    def _send(self, body, content_type="application/json"):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(200)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        server = self.server
        server.skip_injection.extend(self.headers.get_all("X-Stravia-Skip-Injection", []))
        if self.path == "/search":
            server.searches.append(body)
            self._send({"answer": "Evidence [sc:item].", "limitations": ["Single source"],
                        "sources": [{"id": "item", "url": "https://93.184.216.34/report", "title": "Report"}]})
            return
        if self.path == "/image":
            server.images.append(body)
            if server.image_gate is not None:
                entered, release = server.image_gate
                entered.set()
                if not release.wait(60):
                    return
            self._send({"artifacts": [] if body["prompt"] == "empty" else [
                {"media_type": "image/png", "bytes": _encoded(255)}], "revised_prompt": None, "usage": None})
            return
        if not self.path.endswith(("/responses", "/chat/completions")):
            self.send_error(404)
            return
        server.chat.append(body)
        index = len(server.chat)
        text = f"Answer from {body['model']}"
        if self.path.endswith("/chat/completions"):
            response = {"id": f"chatcmpl-{index}", "model": body["model"], "created": 1788825600}
            if not body.get("stream"):
                self._send({**response, "object": "chat.completion", "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": text}}]})
                return
            chunk = {**response, "object": "chat.completion.chunk", "choices": [{"index": 0,
                     "delta": {"role": "assistant", "content": text}, "finish_reason": "stop"}]}
            self._send(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode(), "text/event-stream")
            return

        if any(item.get("type") == "compaction_trigger" for item in body["input"]):
            item = {"type": "compaction", "id": f"cmp_{index}", "encrypted_content": f"opaque-{index}"}
        elif server.pending_tools and (server.pending_tools[0][0] in _tools(body) or "tool_call" in _tools(body)):
            name, args = server.pending_tools.pop(0)
            item = {"id": f"fc_{index}", "type": "function_call", "call_id": f"call_{index}",
                    "name": name, "arguments": json.dumps(args), "status": "completed"}
        else:
            item = {"id": f"msg_{index}", "type": "message", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": text, "annotations": []}]}
        result = {"id": f"resp_{index}", "model": body["model"], "object": "response", "status": "completed",
                  "created_at": 1788825600, "completed_at": 1788825601, "output": [item],
                  "incomplete_details": None, "previous_response_id": None, "instructions": None, "error": None,
                  "tools": [], "tool_choice": "auto", "truncation": "disabled", "parallel_tool_calls": True,
                  "text": {"format": {"type": "text"}}, "top_p": None, "presence_penalty": None,
                  "frequency_penalty": None, "top_logprobs": None, "temperature": None, "reasoning": None,
                  "max_output_tokens": None, "max_tool_calls": None, "store": False, "background": False,
                  "service_tier": "default", "metadata": {}, "safety_identifier": None, "prompt_cache_key": None,
                  "usage": {"input_tokens": 250, "output_tokens": 8, "total_tokens": 258,
                            "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}}}
        if not body.get("stream"):
            self._send(result)
            return
        events = [{"type": "response.created", "response": {**result, "status": "in_progress", "output": [], "usage": None}}]
        added = dict(item)
        if item["type"] == "message":
            added.update(content=[], status="in_progress")
        elif item["type"] == "function_call":
            added.update(arguments="", status="in_progress")
        events.append({"type": "response.output_item.added", "output_index": 0, "item": added})
        ref = {"output_index": 0, "item_id": item["id"]}
        if item["type"] == "message":
            ref["content_index"] = 0
            part = item["content"][0]
            events.extend([
                {**ref, "type": "response.content_part.added", "part": {**part, "text": ""}},
                {**ref, "type": "response.output_text.delta", "delta": text},
                {**ref, "type": "response.output_text.done", "text": text},
                {**ref, "type": "response.content_part.done", "part": part},
            ])
        elif item["type"] == "function_call":
            events.extend([
                {**ref, "type": "response.function_call_arguments.delta", "delta": item["arguments"]},
                {**ref, "type": "response.function_call_arguments.done", "arguments": item["arguments"]},
            ])
        events.extend([{"type": "response.output_item.done", "output_index": 0, "item": item},
                       {"type": "response.completed", "response": result}])
        for number, event in enumerate(events):
            event["sequence_number"] = number
        self._send("".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode(), "text/event-stream")


class _Rpc:
    def __init__(self, process, stderr):
        self.process = process
        self.stderr = stderr
        self.frames = queue.Queue()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()
        self.tools = []

    def _read(self):
        for line in self.process.stdout:
            self.frames.put(line)
        self.frames.put(None)

    def _until(self, kind):
        deadline = time.monotonic() + 30
        while True:
            try:
                line = self.frames.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                pytest.fail(f"omp timed out waiting for {kind}: {self.stderr.read_text()[-2000:]}")
            if line is None:
                pytest.fail(f"omp exited before {kind}: {self.stderr.read_text()[-2000:]}")
            event = json.loads(line)
            if event["type"] == "tool_execution_end":
                self.tools.append(event)
            if event["type"] == "extension_error":
                pytest.fail(str(event))
            if event["type"] == kind:
                return event

    def command(self, command, **params):
        self.process.stdin.write(json.dumps({"id": command, "type": command, **params}) + "\n")
        self.process.stdin.flush()
        frame = self._until("response")
        assert frame["command"] == command and frame["success"], frame.get("error")
        return frame.get("data")

    def prompt(self, message, *, error=False, **params):
        self.tools.clear()
        self.command("prompt", message=message, **params)
        result = self._until("prompt_result")
        assert result["status"] == ("error" if error else "completed"), result
        return result

    def models(self):
        catalog = self.command("get_available_models")["models"]
        rows = [m for m in catalog if m["provider"] == "stravia"]
        assert len({m["id"] for m in rows}) == len(rows), "duplicate Stravia model"
        return {m["id"]: m for m in rows}

    def select(self, model):
        return self.command("set_model", provider="stravia", modelId=model)


class _Client:
    def __init__(self, home, upstream):
        self.upstream = upstream
        self.home = home
        self.work = home / "work"
        self.temp = home / "tmp"
        self.agent = home / ".omp/agent"
        for path in (self.work, self.temp, self.agent / "extensions"):
            path.mkdir(parents=True)
        # Never inherit the developer's credentials, discovery paths or CLI profile.
        self.env = {"HOME": str(home), "TMPDIR": str(self.temp), "PATH": os.environ["PATH"],
                    "PI_PROXY": "http://127.0.0.1:1", "NO_PROXY": "localhost,127.0.0.1"}
        self.binary = Path(os.environ["OMP_BINARY"]).resolve()
        self.version = subprocess.check_output([self.binary, "--version"], cwd=self.work, env=self.env,
                                               text=True, timeout=15).strip()
        (self.agent / "models.yml").write_text(json.dumps({"providers": {"other": {
            "api": "openai-responses", "baseUrl": upstream.url + "/v1", "apiKey": "local-only", "authHeader": True,
            # Explicit non-reasoning capability avoids unrelated paid thinking probes on first use.
            "models": [{"id": "external", "name": "External", "reasoning": False,
                        "input": ["text", "image"], "contextWindow": 128000}],
        }}}))

    def install(self, env, key, **options):
        body = {"apiKey": key["key"]}
        eligible = admin(env, "POST", "connect-clients/omp-options", body)
        if options.get("webSearch"):
            assert eligible["webSearch"] == "available"
        if options.get("imageGeneration"):
            assert eligible["imageGeneration"] == "available"
            assert eligible["imageModelCount"] > 0
        if "compactionModel" in options:
            assert options["compactionModel"] in [row["modelId"] for row in eligible["models"]]
        plan = admin(env, "POST", "connect-clients/preview", {
            **body, "host": env["proxy"], "tool": "omp", "models": eligible["models"],
            "omp": {"webSearch": False, "imageGeneration": False, **options},
        })
        files = {row["path"]: row["content"] for row in plan["downloads"]}
        assert files.keys() == {"~/.omp/agent/extensions/stravia.js", "~/.omp/agent/stravia.json"}
        assert key["key"] not in files["~/.omp/agent/extensions/stravia.js"]
        for path, content in files.items():
            target = self.home / path.removeprefix("~/")
            target.write_text(content)
            target.chmod(0o600)
        return eligible

    @contextmanager
    def session(self, *flags, methods=("remote", "soft")):
        (self.agent / "config.yml").write_text(json.dumps({
            "modelRoles": {"default": "other/external"}, "generate_image": {"enabled": False},
            "retry": {"enabled": False, "modelFallback": False},
            "compaction": {"methodOrder": methods, "keepRecentTokens": 64, "autoContinue": False},
        }))
        args = [self.binary, "--mode", "rpc", "--no-ui", "--no-lsp", "--no-prewalk", "--no-judge", *flags]
        stderr = self.home / "omp.stderr"
        with stderr.open("w") as log, subprocess.Popen(
            args, cwd=self.work, env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, text=True,
        ) as process:
            rpc = _Rpc(process, stderr)
            try:
                rpc._until("ready")
                rpc.command("set_event_filter", events=["tool_execution_end"])
                yield rpc
            finally:
                process.stdin.close()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                rpc.reader.join(timeout=2)
            assert process.returncode == 0, stderr.read_text()[-2000:]

    def invoke(self, rpc, name, *, error=False, **args):
        self.upstream.pending_tools.append((name, args))
        rpc.prompt(f"Run {name} now")
        event, = rpc.tools
        assert event["toolName"] == name and bool(event.get("isError")) == error, event
        return event["result"]["content"]


@pytest.fixture
def upstream():
    with _Upstream() as upstream:
        thread = threading.Thread(target=upstream.serve_forever, daemon=True)
        thread.start()
        try:
            yield upstream
        finally:
            upstream.shutdown()
            thread.join(timeout=5)


@pytest.fixture
def client(tmp_path, upstream):
    installed = _Client(tmp_path / "home", upstream)
    assert installed.version == "omp/19.5.1"
    return installed


@pytest.fixture
def gateway(stravia_binary, storage_runtime, tmp_path):
    with _usage_server("postgres", stravia_binary, storage_runtime, tmp_path / "gateway") as env:
        yield env


def _route(env, upstream, name, *, native=True):
    provider = admin(env, "POST", "providers", {
        "name": name, "source": {"type": "custom", "vendor": "custom", "channel": "default",
            "protocol": "open-responses" if native else "openai-compatible", "base_url": upstream.url},
        "credential": {"type": "api_key", "value": "local-upstream"}, "vendor_options": {},
    })
    model = f"upstream-{name}"
    admin(env, "POST", f"providers/{provider['id']}/models", {"model_id": model, "metadata": {
        "name": name, "modalities": {"input": ["text", "image"], "output": ["text"]},
        "reasoning_efforts": ["none", "low", "medium", "high"], "limit": {"context": 128000},
    }})
    return admin(env, "POST", "models", {
        "model_id": name, "display_name": "Shared name", "purpose": "inference", "default_thinking_level": "high",
        "targets": [{"backend_kind": "provider", "provider_id": provider["id"], "model": model,
                     "target_retry_budget": 0, "target_cooldown_ms": 0}],
    })["id"]


def _principal(env, name, *routes, token=None, transparent=False):
    project = admin(env, "POST", "projects", {"name": name, "allow_all_models": False, "model_ids": routes})
    return admin(env, "POST", "api-keys", {"name": name, "project_id": project["id"], "key": token,
                                         "transparent_injection_enabled": transparent})


def _scope(env, key, *routes):
    admin(env, "PATCH", f"projects/{key['project_id']}", {"allow_all_models": False, "model_ids": routes})


def test_warm_catalog_tracks_project_key_instance_and_preference(client, gateway, stravia_binary, storage_runtime, tmp_path):
    first = _route(gateway, client.upstream, "Chat-A")
    second = _route(gateway, client.upstream, "Chat-B")
    a = _principal(gateway, "first", first, second)
    b = _principal(gateway, "second", second)
    client.install(gateway, a, compactionModel="Chat-B")
    with client.session() as rpc:
        models = rpc.models()
        assert models.keys() == {"Chat-A", "Chat-B"}
        assert rpc.command("get_state")["model"]["provider"] == "other"
        chat = models["Chat-A"]
        assert chat["contextWindow"] == 128000 and "image" in chat["input"]
        assert chat["api"] == "openai-responses" and chat["preferWebsockets"]
        assert set(chat["thinking"]["efforts"]) == {"low", "medium", "high"}
        assert chat["thinking"]["defaultLevel"] == "high"
        assert all(row["compactionModel"] == "stravia/Chat-B" for row in models.values())
    client.install(gateway, a, compactionModel="Chat-A")
    with client.session() as rpc:
        assert rpc.models()["Chat-B"]["compactionModel"] == "stravia/Chat-A"
    client.install(gateway, b)
    with client.session() as rpc:
        models = rpc.models()
        assert models.keys() == {"Chat-B"} and not models["Chat-B"].get("compactionModel")
        rpc.select("Chat-B")
        assert not client.upstream.chat
        _scope(gateway, b, first)
        rpc.prompt("revoked route", error=True)
        assert not client.upstream.chat
    # No new download: refresh must discover newly authorized A and remove B.
    with client.session() as rpc:
        assert rpc.models().keys() == {"Chat-A"}
    _scope(gateway, b)
    with client.session() as rpc:
        assert not rpc.models()
    # An empty directory is also a cached result in 19.5.1. It must not mask a new key.
    client.install(gateway, a)
    with client.session("--model", "stravia/Chat-A") as rpc:
        assert rpc.command("get_state")["model"]["id"] == "Chat-A"
        assert rpc.models().keys() == {"Chat-A", "Chat-B"}
    with _usage_server("postgres", stravia_binary, storage_runtime, tmp_path / "second") as other:
        third = _route(other, client.upstream, "Chat-C")
        same_token = _principal(other, "same-token", third, token=b["key"])
        client.install(other, same_token)
        with client.session() as rpc:
            assert rpc.models().keys() == {"Chat-C"}
            rpc.select("Chat-C")
            rpc.prompt("use the new instance")
        assert [body["model"] for body in client.upstream.chat] == ["upstream-Chat-C"]


def test_multi_turn_image_budget_retains_twenty_and_drops_oldest(client, gateway):
    route = _route(gateway, client.upstream, "vision")
    client.install(gateway, _principal(gateway, "vision", route))
    with client.session() as rpc:
        rpc.select("vision")
        for start, end in [(0, 6), (6, 20), (20, 21)]:
            rpc.prompt(f"Read images up to {end}", images=[
                {"type": "image", "mimeType": "image/png", "data": _encoded(i)} for i in range(start, end)
            ])
            body = client.upstream.chat[-1]
            urls = [part["image_url"] for item in body["input"] if isinstance(item.get("content"), list)
                    for part in item["content"] if part["type"] == "input_image"]
            assert len(urls) == min(end, 20)
            if start:
                retained = previous[max(end - 20, 0):]
                assert urls[:len(retained)] == retained
            previous = urls


def test_compaction_uses_host_method_then_eligible_model_and_preserves_chat(client, gateway):
    current = _route(gateway, client.upstream, "current")
    preferred = _route(gateway, client.upstream, "preferred")
    text = _route(gateway, client.upstream, "text", native=False)
    key = _principal(gateway, "long-chat", current, preferred, text)
    chat = client.upstream.chat

    def compact(expected, *, native, external=False):
        with client.session(methods=("remote", "soft") if native else ("soft",)) as rpc:
            if not external:
                rpc.select("current")
            rpc.prompt("First chapter. " + "Remember the blue bicycle. " * 100)
            rpc.prompt("Second chapter.")
            before = len(chat)
            result = rpc.command("compact")
            calls = chat[before:]
            if native:
                assert [body["model"] for body in calls] == [expected]
                assert calls[0]["input"][-1]["type"] == "compaction_trigger"
                assert calls[0]["stream"] is True
            else:
                # omp 19.5.1 asks for the full summary and a separate short summary.
                assert [body["model"] for body in calls] == [expected, expected]
                assert f"Answer from {expected}" in result["summary"]
                assert f"Answer from {expected}" in result["shortSummary"]
            rpc.prompt("Continue after compaction")
            assert chat[-1]["model"] == ("external" if external else "upstream-current")

    client.install(gateway, key, compactionModel="preferred")
    compact("upstream-preferred", native=True)
    compact("external", native=False, external=True)
    client.install(gateway, key, compactionModel="text")
    compact("upstream-current", native=True)
    compact("upstream-text", native=False)
    # An installed preference that is no longer authorized must not block soft compaction.
    _scope(gateway, key, current)
    compact("upstream-current", native=False)
    client.install(gateway, key)
    compact("upstream-current", native=True)


@pytest.fixture
def tools(gateway, upstream, repo_root):
    _install_plugin(_admin_session(gateway), repo_root / "target/vendor-test-fixtures", "capability-multi.wasm")
    return configure_tools(gateway, upstream)


def configure_tools(gateway, upstream):
    """向已导入能力夹具的宿主注册真实搜索及图片路由。"""
    provider = admin(gateway, "POST", "providers", {
        "name": "tools", "source": {"type": "custom", "vendor": "fixture.capability-contract",
                                  "channel": "default", "base_url": upstream.url},
        "credential": {"type": "fields", "values": {}}, "vendor_options": {},
    })
    routes = {}
    for name, inputs in [("lookup", ["text"]), ("Studio", ["text", "image"]), ("Draw", ["text"])]:
        search = name == "lookup"
        admin(gateway, "POST", f"providers/{provider['id']}/models", {"model_id": name, "metadata": {
            "id": name, "name": name, "capabilities": ["search" if search else "media_image"],
            "modalities": {"input": inputs, "output": ["text" if search else "image"]},
        }})
        route = admin(gateway, "POST", "models", {
            "model_id": name, "purpose": "web_search" if search else "image_generation",
            "billing": {"mode": "per_call", "amount": "0.01" if search else "0.02", "currency": "usd"},
            "targets": [{"backend_kind": "provider", "provider_id": provider["id"], "model": name,
                         "target_retry_budget": 0, "target_cooldown_ms": 0}],
        })
        routes[name] = route["id"]
    admin(gateway, "PUT", "web-search/config", {
        "revision": 0, "enabled": True, "backend": {"kind": "external", "route_id": "lookup"}, "updated_at": "",
    })
    _set_image_generation(gateway, True)
    return routes


def _set_image_generation(gateway, enabled):
    current = admin(gateway, "GET", "media-generation/config")
    admin(gateway, "PUT", "media-generation/config", {
        "revision": current["revision"], "image": {"enabled": enabled}, "speech": current["config"]["speech"],
    })


def _wire_turns(env, route):
    # The public observation export sees omp's original delta. The provider sees a
    # reconstructed request and is not evidence that previous_response_id was sent.
    def finished():
        interactions = _route_interactions(env, route)
        if not interactions:
            return None
        detail = _finished_detail(env, interactions[0]["id"])
        if not detail or len(detail["runs"]) < 2:
            return None
        if all((run.get("trace") or {}).get("status") == "complete" for run in detail["runs"]):
            return detail
        return None

    detail = _wait_for("complete Stravia tool exchange", finished)
    _, _, archive = download_observation_bundle(env, detail)
    for run in detail["runs"]:
        records = observation_bundle_events(archive, run["id"])
        yield json.loads(_payload_bytes(records, "client_to_platform"))


def _tools(body):
    return {row["name"]: row for row in body.get("tools", []) if row["type"] == "function"}


def test_stravia_strict_search_and_incremental_responses(client, gateway, tools):
    chat = _route(gateway, client.upstream, "interactive")
    key = _principal(gateway, "interactive", chat, *tools.values(), transparent=True)
    client.install(gateway, key, webSearch=True)
    with client.session() as rpc:
        assert rpc.models().keys() == {"interactive"}
        rpc.select("interactive")
        result = client.invoke(rpc, "web_search", query="test evidence", allowed_domains=["example.org"])
        assert "[1]" in result[0]["text"]
    first, continuation = _wire_turns(gateway, chat)
    assert first["store"] is True
    schema = _tools(first)
    assert "generate_image" not in schema
    assert schema["web_search"]["strict"] is True
    params = schema["web_search"]["parameters"]
    assert params["additionalProperties"] is False
    assert set(params["required"]) == set(params["properties"])
    assert continuation["previous_response_id"]
    assert any(item["type"] == "function_call_output" for item in continuation["input"])
    assert not any(item.get("type") == "function_call" for item in continuation["input"])
    assert "Single source" in json.dumps(client.upstream.chat[-1]["input"])
    assert len(client.upstream.searches) == 1
    for body in client.upstream.chat:
        exposed = _tools(body)
        assert "stravia://search" not in exposed["StraviaRead"]["description"]
        assert "Studio" in exposed["StraviaGenerate"]["description"]
    assert not client.upstream.skip_injection


def test_omp_only_suppresses_active_extension_tools(client, gateway, tools):
    remote = client.upstream
    chat = _route(gateway, remote, "interactive")
    key = _principal(gateway, "interactive", chat, *tools.values(), transparent=True)
    for search, restricted in [(True, False), (False, False), (True, True)]:
        client.install(gateway, key, webSearch=search, imageGeneration=True)
        if restricted:
            # --no-tools also unloads the provider; --tools always includes extension tools.
            (client.agent / "extensions/restrict.js").write_text(
                "export default pi => { pi.on('session_start', () => pi.setActiveTools(['read'])); };\n"
            )
        remote.chat.clear()
        with client.session() as rpc:
            rpc.select("interactive")
            if restricted:
                rpc.prompt("Respond without search or image generation.")
            else:
                result = client.invoke(rpc, "generate_image", model="Studio", prompt="create", reference_images=[])
                _check_preview(client, result)
        assert remote.chat and not remote.skip_injection
        for body in remote.chat:
            exposed = _tools(body)
            reader = exposed["StraviaRead"]["description"]
            if restricted:
                assert "generate_image" not in exposed and "web_search" not in exposed
            assert ("stravia://search" in reader) == (not search or restricted)
            assert "/sources/" in reader
            assert ("StraviaGenerate" in exposed) == restricted
    assert [image["prompt"] for image in remote.images] == ["create", "create"]


def _check_preview(client, content):
    preview, = [item for item in content if item["type"] == "image"]
    assert preview["data"] == _encoded(255) and preview["mimeType"] == "image/png"
    text = "\n".join(item["text"] for item in content if item["type"] == "text")
    saved, = [path for path in client.temp.rglob("*") if path.is_file() and str(path) in text]
    assert saved.is_absolute() and saved.read_bytes() == _png(255)
    assert not any(p.read_bytes() == _png(255) for p in client.work.glob("*.png"))


def test_tools_only_on_external_chat_bill_selected_project_and_preserve_references(client, gateway, tools):
    key = _principal(gateway, "tools-only", *tools.values())
    eligible = client.install(gateway, key, webSearch=True, imageGeneration=True)
    assert eligible["models"] == []
    assert eligible["imageGeneration"] == "available" and eligible["imageModelCount"] == 2
    up = client.upstream
    assert not (up.chat or up.searches or up.images)
    refs = ["second.png", "first.png"]
    for i, name in enumerate(refs):
        (client.work / name).write_bytes(_png(i))
    with client.session() as rpc:
        assert not rpc.models()
        report = client.invoke(rpc, "web_search", query="offline evidence", allowed_domains=["example.org"])
        answer = report[0]["text"]
        assert "[1]" in answer and "https://93.184.216.34/report" in answer and "Single source" in answer
        assert [(r["query"], r["allowed_domains"]) for r in up.searches] == [("offline evidence", ["example.org"])]
        assert "https://93.184.216.34/report" in json.dumps(up.chat[-1]["input"])
        image_schema = _tools(up.chat[0])["generate_image"]["parameters"]
        assert set(image_schema["properties"]["model"]["enum"]) == {"Studio", "Draw"}
        for prompt, paths in [("create", []), ("revise", refs)]:
            result = client.invoke(rpc, "generate_image", model="Studio", prompt=prompt, reference_images=paths)
            _check_preview(client, result)
            assert _encoded(255) in json.dumps(up.chat[-1]["input"])
        assert [body["prompt"] for body in up.images] == ["create", "revise"]
        assert not up.images[0]["references"]
        assert [image["bytes"] for image in up.images[1]["references"]] == [_encoded(0), _encoded(1)]
        assert {body["model"] for body in up.chat} == {"external"}
        wait_spent(gateway, key, "0.05")
        assert not admin(gateway, "GET", f"api-keys/{key['id']}")["transparent_injection_enabled"]
        project, = stats(gateway, "projects")
        assert project["project_id"] == key["project_id"]
        money(project["billing"], "0.05", 3)
        usage = {row["model_id"]: row for row in stats(gateway, "models")}
        money(usage[tools["Studio"]]["billing"], "0.04", 2)
        assert tools["Draw"] not in usage

        client.invoke(rpc, "generate_image", model="Studio", prompt="over limit", reference_images=refs * 3, error=True)
        assert len(up.images) == 2
        client.invoke(rpc, "generate_image", model="Studio", prompt="empty", reference_images=[], error=True)
        assert [body["prompt"] for body in up.images] == ["create", "revise", "empty"]
        _scope(gateway, key, tools["Draw"], tools["lookup"])
        client.invoke(rpc, "generate_image", model="Studio", prompt="revoked", reference_images=[], error=True)
        assert len(up.images) == 3

    # Draw remains authorized but cannot edit; it cannot silently drop either reference.
    client.install(gateway, key, imageGeneration=True)
    with client.session() as rpc:
        client.invoke(rpc, "generate_image", model="Draw", prompt="unsupported edit", reference_images=refs, error=True)
        assert len(up.images) == 3
    assert len(up.searches) == 1


def test_builtin_search_unchanged_and_disabled_extensions_cannot_supply_tools(client, gateway, tools):
    with client.session() as rpc:
        rpc.prompt("baseline tools")
        baseline = _tools(client.upstream.chat[-1])
    key = _principal(gateway, "image-only", *tools.values())
    client.install(gateway, key, imageGeneration=True)
    with client.session() as rpc:
        rpc.prompt("only image enabled")
        active = _tools(client.upstream.chat[-1])
        assert active["web_search"] == baseline["web_search"]
        assert "generate_image" in active and "generate_image" not in baseline
    client.install(gateway, key, webSearch=True, imageGeneration=True)
    for restriction in ("--no-extensions", "--no-tools"):
        with client.session(restriction) as rpc:
            rpc.prompt("restricted tools")
            restricted = _tools(client.upstream.chat[-1])
            assert "generate_image" not in restricted
            if restriction == "--no-tools":
                assert "web_search" not in restricted
            else:
                assert restricted["web_search"] == baseline["web_search"]
