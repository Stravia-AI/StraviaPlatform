"""原生窗口与浏览器批准后，对两个宿主执行完全相同的项目、计量和工具操作。"""

import base64
from concurrent.futures import ThreadPoolExecutor
import json
import os
import pty
import threading

import requests

from tests.common.helpers import http_request, upload_artifact
from tests.e2e.admin.test_observations import _proxy, _wait_for
from tests.e2e.admin.test_stravia_cli_files import piped
from tests.e2e.admin.test_stravia_cli_projects import _data, _input
from tests.e2e.admin.test_stravia_cli_resources import upstream as provider_input
from tests.e2e.admin.test_stravia_cli_tools import rejected, success
from tests.e2e.storage.test_cli_search_history import ARTICLE, bind_search
from tests.e2e.storage.test_cost_and_billing import admin, call, wait_spent
from tests.e2e.storage.test_history_search import interaction_paths
from tests.e2e.storage.test_omp_client import _Client, _principal, _route, configure_tools
from tests.e2e.storage.test_search_billing import SearchUpstream, _search_route
from tests.e2e.storage.test_stravia_cli_media import compare_images, compare_speech, speech_worker
from tests.e2e.storage.test_stravia_cli_search_history import generic
from tests.e2e.storage.test_usage_statistics import PNG, _run_sql


def write(cli, *args, payload):
    result = piped(cli, json.dumps(payload), *args, "--input", "-", "--yes")
    assert result.returncode == 0, result.stderr
    response = json.loads(args[args.index("--to-file") + 1].read_text() if "--to-file" in args else result.stdout)
    assert response["instance"] in result.stderr
    return response["data"]


def session(cli, env, home, tmp):
    status = success(cli("status"))
    login = status["project"]["id"]
    assert login != "default" and status["project_source"] == "login"
    assert status["instance"] == env["admin"]
    assert cli.terminal("status") == cli("status", "--text").stdout
    assert json.loads(cli.terminal("status", "--json")) == status
    path = home / ".stravia-cli/credentials.json"
    initial = json.loads(path.read_bytes())
    assert path.stat().st_mode & 0o777 == 0o600
    # 只推进隔离登录的访问期限；两个终端使用真实刷新与本机锁。
    slot = "%s" if env["backend"] == "postgres" else "?"
    _run_sql(env, [("UPDATE cli_grants SET access_expires_at=1 WHERE id=" + slot, (initial["device_id"],))])
    with ThreadPoolExecutor(2) as pool:
        pending = [pool.submit(cli, "status") for _ in range(2)]
        assert all(success(run.result()) == status for run in pending)
    current = json.loads(path.read_bytes())
    assert initial["device_id"] == current["device_id"]
    assert all(initial[k] != current[k] for k in ("access_token", "refresh_token"))
    repo = tmp / "repo"
    child = repo / "nested"
    child.mkdir()
    _data(cli, "project", "list")
    assert cli("project", "bind", "default").returncode == 0
    local = repo / ".stravia.toml"
    assert success(cli("status", cwd=child))["project"]["id"] == "default"
    (child / ".stravia.toml").write_text("[tools]\nsearch=false\n")
    assert success(cli("status", cwd=child)) == status
    assert success(cli("status", "--project", login))["project_source"] == "explicit"
    assert success(cli("status"))["project"]["id"] == "default"
    local.write_text('project_id="unknown"\n')
    rejected(cli("tools", "list"), 4)
    local.write_text('instance="http://127.0.0.1:1"\n')
    rejected(cli("status"), 1)
    assert _data(cli, "system", "status")["status"] == "running"
    assert success(cli("stats", "overview", "--global"))["project_id"] is None
    source = _input(tmp, {"name": "Parity"})
    create = ("project", "create", "--input", source)
    rejected(cli(*create), 1)
    master, slave = pty.openpty()
    try:
        os.write(master, b"n\n")
        rejected(cli(*create, stdin=slave), 1)
    finally:
        os.close(master)
        os.close(slave)
    assert not any(p["name"] == "Parity" for p in admin(env, "GET", "projects")["items"])
    project = _data(cli, *create, "--yes")["id"]
    rejected(cli("project", "delete", "--yes"), 2)
    assert admin(env, "GET", f"projects/{project}")["name"] == "Parity"
    local.unlink()
    assert cli("project", "bind", project).returncode == 0
    assert success(cli("status"))["project"]["id"] == project
    print("PASS renewal / PTY / pipes / directory / global recovery / confirmation")
    return project


def inference_target(cli, url, name):
    provider = write(cli, "provider", "create", payload=provider_input({"mock": url}, name, "fixture-only"))
    pid = provider["id"]
    write(cli, "provider", "model-create", pid, payload={"model_id": "gpt-4o-mini", "metadata": {
        "name": name, "modalities": {"input": ["text", "image", "file"], "output": ["text"]},
        "reasoning_efforts": ["medium"],
    }})
    return {"backend_kind": "provider", "provider_id": pid, "model": "gpt-4o-mini",
            "target_retry_budget": 1, "target_cooldown_ms": 0}


def accounting(cli, env, project, tmp):
    target = inference_target(cli, env["mock"], "local")
    route = write(cli, "route", "create", payload={"model_id": "parity", "purpose": "inference",
                  "billing": {"mode": "per_call", "amount": "0.03", "currency": "usd"}, "targets": [target]})
    assert admin(env, "GET", "models/parity")["id"] == route["id"]
    assert admin(env, "GET", "providers/" + target["provider_id"])["name"] == "local"
    write(cli, "project", "capabilities", "set-media-understanding-image", payload={"mode": "override", "config": {
        "enabled": True, "model_id": route["id"], "thinking_level": "medium",
    }})
    personal = write(cli, "api-key", "create", "--to-file", tmp / "personal.json", "--project", "default",
                     payload={"name": "personal", "spend_limit": "0.03", "rpm_limit": 1})
    shared = write(cli, "api-key", "create", "--to-file", tmp / "shared.json", payload={"name": "team", "ownership": "shared"})
    assert personal["ownership"] == "personal" and shared["ownership"] == "shared"
    assert _data(cli, "api-key", "get", shared["id"])["owner_user_id"] is None
    rejected(cli("api-key", "rotate", "--yes"), 2)
    write(cli, "quota", "set-rpm", payload={"rpm_limit": 2})
    write(cli, "quota", "set-spend", payload={"spend_limit": "0.06"})
    assert admin(env, "GET", "user-quota/rpm")["rpm_limit"] == 2
    call(env, personal, route, "recovered")
    wait_spent(env, personal, "0.03")
    assert env["attempts"] == {"recovered": 2}
    assert _proxy(env, personal["key"], "parity", [{"role": "user", "content": "blocked-key"}])[0] == 429
    image = tmp / "pixel.png"
    image.write_bytes(base64.b64decode(PNG))
    result = success(cli("read", "--file", image))
    assert result["structured_content"]["report"]["artifacts"] == [{"path": result["files"][0]["path"]}]
    _wait_for("CLI and personal charges", lambda: _data(cli, "quota", "spend")["spend"]["spent"] == "0.06")
    blocked = cli("read", "--file", image)
    rejected(blocked, 1)
    assert "limit" in blocked.stderr
    call(env, shared, route, "shared")
    wait_spent(env, shared, "0.03")
    assert sum(env["attempts"].values()) == 4
    assert _data(cli, "quota", "spend")["spend"]["spent"] == "0.06"
    assert _data(cli, "project", "get")["spend"]["spent"] == "0.06"
    assert _data(cli, "stats", "overview", "--global")["billing"]["amount"] == "0.09"
    sources = _data(cli, "stats", "sources", "--global")
    assert {s["usage_source"]: s["billing"]["amount"] for s in sources} == {
        "cli": "0.03", "personal_key": "0.03", "shared_key": "0.03"}
    assert _data(cli, "logs", "interactions")["roots"]
    write(cli, "quota", "set-rpm", payload={"rpm_limit": None})
    write(cli, "quota", "set-spend", payload={"spend_limit": None})
    assert _data(cli, "quota", "reset-spend", "--yes")["spend"]["spent"] == "0"
    assert _data(cli, "project", "get")["spend"]["spent"] == "0.06"
    write(cli, "project", "update", project, payload={"spend_limit": "0.06"})
    rejected(cli("read", "--file", image), 1)
    assert _proxy(env, shared["key"], "parity", [{"role": "user", "content": "blocked-project"}])[0] == 429
    assert sum(env["attempts"].values()) == 4
    write(cli, "project", "update", project, payload={"spend_limit": None})
    print("PASS CLI + personal + shared / retry / 4 attempts / 0.09 total / user, project, Key limits")
    return route, shared


def historical_files(cli, env, tmp, route, key):
    edit = ("api-key", "update", key["id"])
    write(cli, *edit, payload={"transparent_injection_enabled": True})
    grant = call(env, key, route, "upload-grant")["choices"][0]["message"]["content"]
    assert env["upstream"].upload_prompt and grant.startswith("stravia_upload_")

    def upload(token):
        return upload_artifact(env["proxy"], {"Authorization": "Bearer " + token}, b"private", "text/plain")

    assert upload(grant)[0] == 201
    write(cli, *edit, payload={"transparent_injection_enabled": False})
    assert upload(grant)[0] in (401, 403)
    assert call(env, key, route, "upload-grant")["choices"][0]["message"]["content"] == "<stravia-upload-key>"
    assert not env["upstream"].upload_prompt
    status, asset = upload(key["key"])
    assert status == 201
    call(env, key, route, "zebranote " + asset["path"])
    paths = _wait_for("indexed project history", lambda: interaction_paths(
        success(cli("history", "zebranote"))["structured_content"]))
    transcript, = paths
    assert asset["path"] in success(cli("read", transcript))["structured_content"]["content"]
    rejected(cli("read", asset["path"]), 1)
    rejected(cli("read", transcript, "--project", "default"), 1)
    text = "first\n第二行\nlast"
    file = tmp / "repo/notes.txt"
    file.write_text(text)
    payload = success(cli("read", "--file", file, "--range", "2-2"))
    assert payload == success(piped(cli, text, "read", "-", "--range", "2-2"))
    assert payload["structured_content"]["content"] == "第二行\n"
    ref = payload["files"][0]["path"]
    output = tmp / "download.txt"
    success(cli("download", ref, "--output", output))
    assert output.read_bytes() == text.encode()
    rejected(cli("read", ref, "--project", "default"), 1)
    print("PASS transparent grant revoked / direct upload / history without attachment access / file bytes")
    return ref


def search_and_generation(cli, env, tmp, upstream, repo_root, project, route):
    component = repo_root / "target/vendor-test-fixtures/capability-multi.wasm"
    response = requests.post(env["admin"] + "/api/v1/vendor-plugins/import", data=component.read_bytes(),
                             headers={**env["auth"], "Content-Type": "application/wasm"}, timeout=30)
    assert response.status_code == 200
    admin(env, "POST", "vendor-plugins/confirm", {"preview_id": response.json()["data"]["id"], "allow_data_discard": False})
    with SearchUpstream() as search:
        thread = threading.Thread(target=search.serve_forever, daemon=True)
        thread.start()
        try:
            model, _ = _search_route(env, search.url)
            assert "search" not in success(cli("commands"))["commands"]
            bind_search(env, search, model, project)
            assert "--domain" in cli("search", "--help").stdout
            config = tmp / "repo/.stravia.toml"
            binding = config.read_text()
            config.write_text(binding + "\n[tools]\nsearch=false\n")
            blocked = generic("stravia://search", question="disabled")
            rejected(cli("search", "disabled"), 4)
            rejected(cli(*blocked), 4)
            assert not search.requests
            page = success(cli("read", ARTICLE + ":1-1"))["structured_content"]
            assert page["content"].strip() == "Evidence from the cited page."
            assert success(cli(*generic(page["read_path"] + ":2-2")))["structured_content"]["content"] == page["content"]
            config.write_text(binding + "\n[tools]\nsearch=true\n")
            report = success(cli("search", "evidence"))["structured_content"]
            source, = report["report"]["sources"]
            assert source["url"] == ARTICLE and source["path"] in report["report"]["answer"]
            assert success(cli("read", report["pagination"]["next_path"]))["structured_content"]["content"].strip() == "Second line."
            cited = success(cli("read", source["path"]))["structured_content"]
            assert cited["content"] == "Evidence from the cited page.\n" * 200
            assert success(cli("read", cited["next_path"]))["structured_content"]["content"].strip() == "Evidence from the cited page."
            write(cli, "project", "capabilities", "set-web-search", payload={"mode": "inherit"})
            rejected(cli("search", "--help"), 4)
            rejected(cli(*blocked), 4)
            rejected(cli("read", source["path"]), 4)
            assert len(search.requests) == 1 and search.pages == [ARTICLE, ARTICLE]
            config.write_text(binding)
        finally:
            search.shutdown()
            thread.join()
    models = configure_tools(env, upstream)
    write(cli, "project", "update", project, payload={"allow_all_models": False, "model_ids": [route["id"], models["Studio"]]})
    compare_images(cli, project, upstream, tmp)
    config.unlink()
    assert cli("project", "bind", "default").returncode == 0
    with speech_worker(env) as speech:
        compare_speech(cli, speech, tmp)
    config.unlink()
    print("PASS web range / search sources / revocation / 4 image generations and edits / 3 speech tasks")
    client = _Client(tmp / "extension-home", upstream)
    chat = _route(env, upstream, "interactive")
    key = _principal(env, "interactive", chat, *models.values(), transparent=True)
    client.install(env, key, webSearch=True)
    with client.session() as rpc:
        assert rpc.models().keys() == {"interactive"}
        rpc.select("interactive")
        result = client.invoke(rpc, "web_search", query="test evidence", allowed_domains=["example.org"])
        assert "[1]" in result[0]["text"]
    assert "Single source" in json.dumps(upstream.chat[-1]["input"])
    assert [req["query"] for req in upstream.searches] == ["test evidence"]
    print(f"PASS existing HTTP extension / {client.version} / 1 search")
