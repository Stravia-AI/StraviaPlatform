"""真实客户端从接入页下载的文件启动；模型、搜索和图片上游仅在回环地址运行。

设置 DSH_BINARY / PI_BINARY / OPENCODE_BINARY / OPENCLAW_BINARY / HERMES_BINARY 指向待测程序。
使用与 test_omp_client 相同的服务端、SQLite 和 capability-multi.wasm 夹具。
"""
from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

from tests.common.helpers import http_bytes
from tests.e2e.storage import client_dsh, client_hermes, client_openclaw, client_opencode, client_pi
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_omp_client import (
    _encoded, _png, _principal, _route, _scope, _set_image_generation, _tools, gateway, tools, upstream,
)

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def _binary(driver):
    variable = driver.BINARY.upper() + "_BINARY"
    if not os.environ.get(variable):
        pytest.skip(f"set {variable} to exercise the real client")
    return str(Path(os.environ[variable]).absolute())


def _install(env, key, tool, models, tmp_path, *, web_search=True, image_generation=True):
    plan = admin(env, "POST", "connect-clients/preview", {
        "tool": tool, "host": env["proxy"], "apiKey": key["key"], "models": models,
        "omp": {"webSearch": web_search, "imageGeneration": image_generation},
    })
    home, cwd = tmp_path / "home", tmp_path / "work"
    (home / "tmp").mkdir(parents=True)
    cwd.mkdir()
    assert key["key"] not in plan["preview"]
    for file in plan["downloads"]:
        assert file["path"].startswith("~/")
        path = home / file["path"][2:]
        assert path.resolve().is_relative_to(home)
        if path.name != "stravia.json":
            assert key["key"] not in file["content"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(file["content"], encoding="utf8", newline="")
        path.chmod(0o600)
    return home, cwd


def _openclaw_models(binary, home, cwd):
    result = client_openclaw.invoke(binary, home, cwd, "models", "list", "--refresh", "--provider", "stravia", "--json")
    return {model["key"] for model in json.loads(result)["models"]}


def test_sqlite_model_catalog_separates_direct_discovery_from_tool_eligibility(gateway, upstream, tools):
    chat = _route(gateway, upstream, "chat")
    key = _principal(gateway, "catalog", chat, tools["Studio"], tools["lookup"])

    def discover():
        status, headers, raw = http_bytes("GET", f"{gateway['proxy']}/v1/models", headers={
            "Authorization": f"Bearer {key['key']}",
        })
        assert status == 200
        assert {k.lower(): v for k, v in headers.items()}["cache-control"] == "private, no-store"
        payload = json.loads(raw)
        assert payload["object"] == "list"
        for row in payload["data"]:
            assert set(row) == {"id", "display_name", "object", "created", "owned_by", "stravia"}
        return {row["id"]: row["stravia"] for row in payload["data"]}

    models = discover()
    assert models.keys() == {"chat", "Studio"}
    assert models["Studio"] == {"purpose": "image_generation", "capabilities": {"image_generation_tool": True}}
    assert models["chat"]["capabilities"] == {"remote_compaction": True}
    assert models["chat"]["thinking"]["default_level"] == "high"
    assert "off" in models["chat"]["thinking"]["levels"]
    assert "max_output_tokens" not in models["chat"]
    _set_image_generation(gateway, False)
    assert discover()["Studio"] == {"purpose": "image_generation"}
    _scope(gateway, key, chat)
    assert discover() == {"chat": models["chat"]}


def test_sqlite_responses_finishes_assistant_item_after_platform_tools(gateway, upstream, tools):
    chat = _route(gateway, upstream, "native-chat")
    key = _principal(gateway, "native", chat, *tools.values(), transparent=True)
    upstream.pending_tools.extend([
        ("StraviaRead", {"path": "stravia://search", "body": {"question": "local evidence"}}),
        ("StraviaGenerate", {"type": "image", "model": "Studio", "input": {"prompt": "red square"}}),
    ])
    status, _, raw = http_bytes("POST", f"{gateway['proxy']}/v1/responses", headers={
        "Authorization": f"Bearer {key['key']}",
    }, payload={"model": "native-chat", "input": "Search and draw.", "stream": True})
    assert status == 200
    assert len(upstream.searches) == len(upstream.images) == 1
    events = [json.loads(line[6:]) for line in raw.splitlines()
              if line.startswith(b"data: ") and line != b"data: [DONE]"]
    assert events[-1]["type"] == "response.completed"
    output = events[-1]["response"]["output"]
    # Codex 根据 output_item.done 完成消息，不能只靠终态快照补回文本。
    done = [event for event in events if event["type"] == "response.output_item.done"]
    assert [event["output_index"] for event in done] == list(range(len(output)))
    assert [event["item"] for event in done] == output
    assert output[-1]["type"] == "message"
    assert output[-1]["content"][0]["text"] == "Answer from upstream-native-chat"
    assert [event["type"] for event in events if event.get("item_id") == output[-1]["id"]][-3:] == [
        "response.output_text.delta", "response.output_text.done", "response.content_part.done",
    ]


extension_clients = pytest.mark.parametrize(("tool", "driver"), [
    ("deepseek-harness", client_dsh), ("pi", client_pi), ("opencode", client_opencode),
    ("hermes-agent", client_hermes), ("openclaw", client_openclaw),
], ids=["dsh", "pi", "opencode", "hermes", "openclaw"])


@extension_clients
def test_sqlite_extension_discovery_search_generate_and_edit(tool, driver, tmp_path, request):
    binary = _binary(driver)
    env = request.getfixturevalue("gateway")
    remote = request.getfixturevalue("upstream")
    routes = request.getfixturevalue("tools")
    original = _route(env, remote, "original")
    key = _principal(env, tool, original, *routes.values(), transparent=True)
    eligible = admin(env, "POST", "connect-clients/omp-options", {"apiKey": key["key"]})
    assert [model["modelId"] for model in eligible["models"]] == ["original"]
    home, cwd = _install(env, key, tool, eligible["models"], tmp_path)
    if driver is client_openclaw:
        assert _openclaw_models(binary, home, cwd) == {"stravia/original"}
    assert not (remote.chat or remote.searches or remote.images)

    # 安装之后才授权新模型；用静态预览目录的客户端不能完成这次请求。
    live = _route(env, remote, "live-chat")
    _scope(env, key, live, *routes.values())
    if driver is client_openclaw:
        assert _openclaw_models(binary, home, cwd) == {"stravia/live-chat"}
    refs = ["second.png", "first.png"]
    for index, name in enumerate(refs):
        (cwd / name).write_bytes(_png(index))
    search = getattr(driver, "TOOL_NAMES", {}).get("web_search", "web_search")
    remote.pending_tools.extend([
        (search, {"query": "offline evidence", "allowed_domains": ["example.org"]}),
        ("generate_image", {"model": "Studio", "prompt": "create", "reference_images": []}),
        ("generate_image", {"model": "Studio", "prompt": "revise", "reference_images": refs}),
    ])
    output = driver.run(binary, home, cwd, "live-chat", "Search, generate an image, then revise it.")
    assert "Answer from upstream-live-chat" in output
    assert not remote.pending_tools, [sorted(_tools(body)) for body in remote.chat]
    assert [(r["query"], r["allowed_domains"]) for r in remote.searches] == [("offline evidence", ["example.org"])]
    assert [image["prompt"] for image in remote.images] == ["create", "revise"]
    assert not remote.images[0]["references"]
    assert [ref["bytes"] for ref in remote.images[1]["references"]] == [_encoded(0), _encoded(1)]
    # 核对工具结果确实回传给模型，而不只是客户端进程退出成功。
    turns = [json.dumps(body["input"]) for body in remote.chat if body["model"] == "upstream-live-chat"]
    assert any("Single source" in turn and "https://93.184.216.34/report" in turn for turn in turns)
    images = [file for file in (home / "tmp").rglob("*.png") if file.read_bytes() == _png(255)]
    assert len(images) == 2 and all(any(file.name in turn for turn in turns) for file in images)
    assert not remote.skip_injection
    for body in remote.chat:
        exposed = _tools(body)
        reader = exposed["StraviaRead"]["description"]
        assert "stravia://search" not in reader and "/sources/" in reader
        assert "StraviaGenerate" not in exposed
    if driver is client_openclaw:
        _scope(env, key, *routes.values())
        assert _openclaw_models(binary, home, cwd) == set()
        # 发布目录和原生配置不应保留真实凭据，尤其是会话退出后仍存在的代理目录。
        state = home / ".openclaw"
        secret = key["key"].encode()
        assert not any(secret in file.read_bytes() for file in state.rglob("*")
                       if file.is_file() and not file.is_symlink() and file != state / "stravia.json")
        audit = client_openclaw.invoke(binary, home, cwd, "secrets", "audit", "--check", "--json")
        assert json.loads(audit)["status"] == "clean"


@extension_clients
def test_sqlite_extension_only_suppresses_enabled_capabilities(tool, driver, tmp_path, request):
    binary = _binary(driver)
    env = request.getfixturevalue("gateway")
    remote = request.getfixturevalue("upstream")
    routes = request.getfixturevalue("tools")
    chat = _route(env, remote, "live-chat")
    key = _principal(env, tool, chat, *routes.values(), transparent=True)
    models = admin(env, "POST", "connect-clients/omp-options", {"apiKey": key["key"]})["models"]
    # 同一 Key 重新进入对话。工具可能已安装，但被本次 Agent 的权限关闭。
    cases = [("off", False, False), ("search", True, False), ("image", False, True), ("both", True, True)]
    if driver in (client_opencode, client_pi):
        cases.append(("restricted", True, True))
    cases.append(("off-again", False, False))
    search_name = getattr(driver, "TOOL_NAMES", {}).get("web_search", "web_search")
    for label, search, image in cases:
        home, cwd = _install(env, key, tool, models, tmp_path / label,
                             web_search=search, image_generation=image)
        deny_search = label == "restricted"
        if deny_search and driver is client_pi:
            (home / ".pi/agent/extensions/restrict.js").write_text(
                "export default pi => { pi.on('before_provider_request', ({payload}) => "
                "({...payload, tools: payload.tools.filter(t => t.name !== 'web_search')})); };\n"
            )
        elif deny_search:
            (home / ".config/opencode/opencode.json").write_text(json.dumps({
                "agent": {"build": {"permission": {"web_search": "deny"}}},
                "provider": {"stravia": {"options": {
                    "baseURL": env["proxy"].rstrip("/") + "/v1",
                    "headers": {"x-stravia-skip-injection": "web_search.fetch"},
                }}},
            }))
        query = search and not deny_search
        remote.chat.clear()
        remote.searches.clear()
        remote.images.clear()
        if query:
            remote.pending_tools.append((search_name, {"query": label}))
        else:
            remote.pending_tools.append(("StraviaRead", {"path": "stravia://search", "body": {"question": label}}))
        if image:
            remote.pending_tools.append(("generate_image", {"model": "Studio", "prompt": label, "reference_images": []}))
        output = driver.run(binary, home, cwd, "live-chat", "Search and respond.")
        assert "Answer from upstream-live-chat" in output, label
        assert not remote.pending_tools, label
        assert [s["query"] for s in remote.searches] == [label], label
        assert [i["prompt"] for i in remote.images] == ([label] if image else []), label
        assert not remote.skip_injection, label
        # 平台搜索在隐藏轮内交付；无状态客户端交接生图后不必重放该隐藏结果。
        assert "Single source" in json.dumps(remote.chat[1]["input"]), label
        if query or driver is client_opencode:
            assert "Single source" in json.dumps(remote.chat[-1]["input"]), label
        if image:
            assert any(p.name in json.dumps(remote.chat[-1]["input"]) for p in (home / "tmp").rglob("*.png")), label
        for body in remote.chat:
            exposed = _tools(body)
            if driver is not client_hermes:  # Hermes 通过 tool_call 延迟公开扩展工具。
                assert (search_name in exposed) == query, label
                assert ("generate_image" in exposed) == image, label
            read = exposed["StraviaRead"]["description"]
            assert ("stravia://search" in read) != query, label
            assert ("/sources/" in read) != (deny_search and driver is client_opencode), label
            assert ("StraviaGenerate" in exposed) != image, label
            if not image:
                assert "Studio" in exposed["StraviaGenerate"]["description"], label

    if driver is not client_opencode:
        return
    # 插件的工具可在别的模型上调用，但不能向其他 Provider 披露避让声明。
    home, cwd = _install(env, key, "opencode", models, tmp_path / "external")
    (home / ".config/opencode/opencode.json").write_text(json.dumps({"provider": {"other": {
        "npm": "@ai-sdk/openai", "name": "Other", "models": {"external": {"name": "External"}},
        "options": {"baseURL": remote.url + "/v1", "apiKey": "local-only"},
    }}}))
    output = client_opencode.run(binary, home, cwd, "other/external", "Respond.")
    assert "Answer from external" in output
    assert {"web_search", "generate_image"} <= _tools(remote.chat[-1]).keys()
    assert not remote.skip_injection


def test_sqlite_openclaw_chat_only_and_endpoint_binding(tmp_path, request):
    binary = _binary(client_openclaw)
    env = request.getfixturevalue("gateway")
    remote = request.getfixturevalue("upstream")
    routes = request.getfixturevalue("tools")
    chat = _route(env, remote, "test-chat")
    key = _principal(env, "chat-only", chat, *routes.values())
    models = admin(env, "POST", "connect-clients/omp-options", {"apiKey": key["key"]})["models"]
    home, cwd = _install(env, key, "openclaw", models, tmp_path, web_search=False, image_generation=False)
    output = client_openclaw.run(binary, home, cwd, "test-chat", "Say hello.")
    assert "Answer from upstream-test-chat" in output
    assert all(not {"stravia_web_search", "generate_image"}.intersection(_tools(body)) for body in remote.chat)
    with pytest.raises(RuntimeError, match="web_search is disabled or no provider is available"):
        client_openclaw.invoke(binary, home, cwd, "infer", "web", "search", "--provider", "stravia",
                               "--query", "disabled", "--json")
    with pytest.raises(RuntimeError, match="No image-generation provider registered for stravia"):
        client_openclaw.invoke(binary, home, cwd, "infer", "image", "generate", "--model", "stravia/Studio",
                               "--prompt", "disabled", "--json")
    assert not remote.searches and not remote.images

    # 原生配置改向另一地址时，即使宿主有已缓存的模型，也不能拿到扩展密钥。
    path = home / ".openclaw/openclaw.json"
    native = json.loads(path.read_text())
    native["models"]["providers"]["stravia"]["baseUrl"] = remote.url + "/v1"
    path.write_text(json.dumps(native))
    remote.chat.clear()
    with pytest.raises(RuntimeError, match="(?i)auth|credential"):
        client_openclaw.run(binary, home, cwd, "test-chat", "Different endpoint")
    assert not remote.chat


def test_sqlite_openclaw_managed_web_search_keeps_domain_filter_and_citations(tmp_path, request):
    binary = _binary(client_openclaw)
    env = request.getfixturevalue("gateway")
    remote = request.getfixturevalue("upstream")
    routes = request.getfixturevalue("tools")
    chat = _route(env, remote, "search-chat")
    key = _principal(env, "web-only", chat, *routes.values())
    models = admin(env, "POST", "connect-clients/omp-options", {"apiKey": key["key"]})["models"]
    home, cwd = _install(env, key, "openclaw", models, tmp_path, image_generation=False)
    remote.pending_tools.append(("web_search", {"query": "evidence", "domain_filter": ["example.org"]}))
    client_openclaw.run(binary, home, cwd, "search-chat", "Use web_search.", native_search=True)
    assert [search["allowed_domains"] for search in remote.searches] == [["example.org"]]
    assert all("generate_image" not in _tools(body) for body in remote.chat)
    turns = [json.dumps(body["input"]) for body in remote.chat]
    assert any("citations" in turn and "https://93.184.216.34/report" in turn and "Single source" in turn
               for turn in turns)


def test_sqlite_openclaw_native_providers_without_chat_models(tmp_path, request):
    binary = _binary(client_openclaw)
    env = request.getfixturevalue("gateway")
    remote = request.getfixturevalue("upstream")
    routes = request.getfixturevalue("tools")
    key = _principal(env, "native-tools", *routes.values())
    home, cwd = _install(env, key, "openclaw", [], tmp_path)

    def infer(*args):
        return client_openclaw.invoke(binary, home, cwd, "infer", *args, "--json")

    report = infer("web", "search", "--provider", "stravia", "--query", "native search")
    assert "Single source" in report and "https://93.184.216.34/report" in report
    assert [search["query"] for search in remote.searches] == ["native search"]
    for action, args in [("generate", []), ("edit", ["--file", "generate.png"])]:
        output = f"{action}.png"
        infer("image", action, "--model", "stravia/Studio", "--prompt", action, "--output", output, *args)
        assert (cwd / output).read_bytes() == _png(255)
    assert [image["prompt"] for image in remote.images] == ["generate", "edit"]
    assert [ref["bytes"] for ref in remote.images[1]["references"]] == [_encoded(255)]
    assert not remote.chat
