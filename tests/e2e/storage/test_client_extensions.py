"""真实客户端从接入页下载的文件启动；模型、搜索和图片上游仅在回环地址运行。

设置 DSH_BINARY / PI_BINARY / OPENCODE_BINARY / OPENCLAW_BINARY / HERMES_BINARY 指向待测程序。
使用与 test_omp_client 相同的服务端、SQLite 和 capability-multi.wasm 夹具。
"""
from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

from tests.e2e.storage import client_dsh, client_hermes, client_openclaw, client_opencode, client_pi
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_omp_client import (
    _encoded, _png, _principal, _route, _scope, _tools, gateway, tools, upstream,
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


@pytest.mark.parametrize(("tool", "driver"), [
    ("deepseek-harness", client_dsh), ("pi", client_pi),
    ("opencode", client_opencode), ("hermes-agent", client_hermes),
    ("openclaw", client_openclaw),
], ids=["dsh", "pi", "opencode", "hermes", "openclaw"])
def test_sqlite_extension_discovery_search_generate_and_edit(tool, driver, tmp_path, request):
    binary = _binary(driver)
    env = request.getfixturevalue("gateway")
    remote = request.getfixturevalue("upstream")
    routes = request.getfixturevalue("tools")
    original = _route(env, remote, "original")
    key = _principal(env, tool, original, *routes.values())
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
