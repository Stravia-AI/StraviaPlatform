"""Use the native CLI to manage global routes and project capabilities on a real instance."""

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import threading
from urllib.parse import urlsplit

import pytest

from tests.common.helpers import save_setting
from tests.common.helpers import create_scoped_project, http_bytes, http_request
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def console(env, path, method="GET", payload=None):
    status, body = http_request(method, env["admin"] + "/api/v1" + path, payload, env["auth"])
    assert status in (200, 201), (method, path, status)
    return body["data"]


def upstream(env, name, secret):
    return {
        "name": name,
        "source": {"type": "custom", "vendor": "custom", "channel": "default",
                   "protocol": "openai-compatible", "base_url": env["mock"]},
        "credential": {"type": "api_key", "value": secret},
    }


@contextmanager
def loopback(handler):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def test_global_provider_and_route_serve_a_real_client_with_a_broken_binding(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    (tmp_path / "home/.stravia-cli/config.toml").write_text("[broken")
    secret = "fixture-only-upstream-credential"

    def run(*args, payload=None):
        if payload is not None:
            source = tmp_path / "request.json"
            source.write_text(json.dumps(payload))
            preview = cli(*args, "--input", source, "--dry-run")
            assert preview.returncode == 0 and secret not in preview.stdout + preview.stderr
            change = json.loads(preview.stdout)
            assert change["instance"] == admin_env["admin"] and change["scope"] == "global"
            args = (*args, "--input", source, "--yes")
        result = cli(*args)
        assert secret not in result.stdout + result.stderr
        assert result.returncode == 0, result.stderr
        if payload is not None:
            assert not result.stderr
        return json.loads(result.stdout)["data"]

    provider = run("provider", "create", payload=upstream(admin_env, "cli-upstream", secret))
    pid = provider["id"]
    run("provider", "update", pid, payload={"name": "renamed-upstream"})
    assert run("provider", "get", pid)["name"] == console(admin_env, "/providers/" + pid)["name"] == "renamed-upstream"
    assert pid in {item["id"] for item in run("provider", "list")["items"]}
    created = run("provider", "model-create", pid, payload={
        "model_id": "gpt-4o-mini", "metadata": {"name": "mini", "limit": {"output": 8192}, "modalities": {"input": ["text"], "output": ["text"]}},
    })
    assert created["metadata"]["limit"]["output"] == 8192
    run("provider", "model-update", pid, payload={
        "model_id": "gpt-4o-mini", "revision": created["revision"], "changes": {"limit.output": 4096},
    })
    listed = next(item for item in run("provider", "model-list", pid)["items"] if item["id"] == "gpt-4o-mini")
    assert listed["specification"]["limit"]["output"] == 4096
    route = run("route", "create", payload={
        "model_id": "cli-route", "purpose": "inference",
        "targets": [{"backend_kind": "provider", "provider_id": pid, "model": "gpt-4o-mini"}],
    })
    duplicate = cli("route", "create", "--input", tmp_path / "request.json", "--yes")
    assert duplicate.returncode == 1
    conflict = json.loads(duplicate.stderr)
    assert conflict["code"] == "ROUTE_ID_CONFLICT"
    assert conflict["params"]["route_id"] == "cli-route" and conflict["commit_state"] == "none"
    run("route", "update", "cli-route", payload={"display_name": "Renamed route"})
    assert run("route", "get", "cli-route")["display_name"] == console(admin_env, "/models/cli-route")["display_name"] == "Renamed route"
    assert route["id"] in {item["id"] for item in run("route", "list")["items"]}
    project = create_scoped_project(admin_env["admin"], admin_env["auth"], [route["id"]])
    key = console(admin_env, "/api-keys", "POST", {"name": "client", "project_id": project})
    request = {"model": "cli-route", "messages": [{"role": "user", "content": "local"}]}
    auth = {"authorization": "Bearer " + key["key"]}
    status, body = http_request("POST", admin_env["proxy"] + "/v1/chat/completions", request, auth)
    assert status == 200 and body["choices"][0]["message"]["content"] == "mock-ok-0"
    assert admin_env["mock_server"].captured_requests[-1]["model"] == "gpt-4o-mini"
    assert run("route", "target-statuses", "cli-route")["items"][0]["provider_id"] == pid
    for resource, target, collection in (("route", "cli-route", "models"), ("provider", pid, "providers")):
        assert cli(resource, "delete", "--yes").returncode == 2
        blocked = cli(resource, "delete", target)
        assert blocked.returncode != 0 and target in blocked.stderr
        assert console(admin_env, f"/{collection}/{target}")["id"]
        removed = cli(resource, "delete", target, "--yes")
        assert removed.returncode == 0 and not removed.stderr, removed.stderr
        assert http_request("GET", f"{admin_env['admin']}/api/v1/{collection}/{target}", headers=admin_env["auth"])[0] == 404


def test_worker_download_credentials_and_components_with_oauth(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    worker = console(admin_env, "/workers", "POST", {"name": "offline-node"})["worker"]["id"]
    path = tmp_path / "input.json"
    settings = ("worker", "download-settings")
    current = json.loads(cli(*settings, "get").stdout)["data"]
    path.write_text(json.dumps({**current, "shard_concurrency": 6}))
    updated = cli(*settings, "update", "--input", path, "--yes")
    assert updated.returncode == 0 and json.loads(updated.stdout)["data"]["shard_concurrency"] == 6
    hubs = ("worker", "hub-credentials")
    put = (*hubs, "put", "--input", path)
    marker = os.urandom(16).hex()
    path.write_text(json.dumps({"hub": "modelscope", "token": marker}))
    for flags, success in [(('--dry-run',), True), ((), False), (('--yes',), True)]:
        result = cli(*put, *flags)
        assert (result.returncode == 0) == success
        assert marker not in result.stdout + result.stderr
    read = cli(*hubs, "get")
    assert marker not in read.stdout + read.stderr
    assert json.loads(read.stdout)["data"]["modelscope"]["configured"]
    path.write_text(json.dumps({"hub": "modelscope", "token": marker, "unknown": marker}))
    rejected = cli(*put, "--yes")
    assert rejected.returncode != 0 and marker not in rejected.stdout + rejected.stderr
    assert cli(*hubs, "delete", "modelscope", "--yes").returncode == 0
    assert not console(admin_env, "/workers/hub-credentials")["modelscope"]["configured"]

    # 不访问上游发行站：列表读取不存在的节点，安装与卸载指定不支持的组件。
    component = ("worker", "component")
    assert "worker_not_found" in cli(*component, "list", "missing").stderr
    check = cli(*component, "preflight", worker, "engine-audio", "--read-only")
    assert "worker_offline" in check.stderr, check.stderr
    for action in ("install", "uninstall"):
        extra = ("--force", "true", "--drain-mode", "force") if action == "uninstall" else ()
        result = cli(*component, action, worker, "unsupported", *extra, "--yes")
        assert "component_not_found" in result.stderr, result.stderr
    preview = cli("worker", "events", "--worker-id", worker, "--dry-run")
    assert json.loads(preview.stdout)["query"] == [["worker_id", worker]]


def test_worker_model_and_download_oauth(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    worker = console(admin_env, "/workers", "POST", {"name": "models-node"})["worker"]["id"]
    model = ("worker", "model")
    download = ("worker", "download")
    assert json.loads(cli(*model, "list", worker).stdout)["data"] == []
    path = tmp_path / "input.json"
    path.write_text(json.dumps({"path": "/mnt/models", "engine_id": "audio.cpp"}))
    probe = cli(*model, "probe-local", worker, "--read-only", "--input", path)
    assert probe.returncode == 1 and "worker_offline" in probe.stderr, probe.stderr
    marker = os.urandom(16).hex()
    request = {"engine_id": "audio.cpp", "worker_model_id": "sample", "license_class": "commercial_allowed",
               "files": [{"file_key": "model.gguf", "size_bytes": 1024,
                          "checksum": {"kind": "sha256", "sha256": "a" * 64},
                          "candidate_urls": [f"https://user:{marker}@example.invalid/file"]}]}
    path.write_text(json.dumps(request))
    enqueue = (*download, "enqueue", worker, "--input", path)
    for flags in [("--dry-run",), (), ("--yes",)]:
        result = cli(*enqueue, *flags)
        assert marker not in result.stdout + result.stderr
        assert (result.returncode == 0) == bool(flags), result.stderr
    jobs = cli(*download, "list", worker)
    assert marker not in jobs.stdout + jobs.stderr
    job, = json.loads(jobs.stdout)["data"]
    assert job["status"] == "queued"
    cancelled = cli(*download, "cancel", worker, job["id"], "--yes")
    assert json.loads(cancelled.stdout)["data"]["status"] == "cancelled", cancelled.stderr
    assert marker not in cancelled.stdout + cancelled.stderr
    path.write_text(json.dumps({"hf_api_key": marker, "raw": f"/worker/v1/transfers/{marker}"}))
    for flags in [("--dry-run",), (), ("--yes",)]:
        gc_preview = cli("worker", "storage", "gc", worker, "--input", path, *flags)
        assert marker not in gc_preview.stdout + gc_preview.stderr
        assert (gc_preview.returncode == 0) == (flags == ("--dry-run",))
    for sensitive in (f"/worker/v1/streams/{marker}", f"id?token={marker}", f"id#{marker}", f"hf_{marker}"):
        for args in [(*model, "delete", worker, "audio.cpp", sensitive), (*model, "discover", worker, "--engine", sensitive)]:
            result = cli(*args, "--dry-run")
            assert result.returncode != 0 and marker not in result.stdout + result.stderr
    gc = cli("worker", "storage", "gc", worker, "--yes")
    assert gc.returncode == 1 and "worker_offline" in gc.stderr, gc.stderr


def test_redaction_oauth_read_post_and_rule_lifecycle(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    marker = "private-fixture-only-phrase"
    source = tmp_path / "redaction.json"

    def run(*args, payload=None, success=True):
        if payload is not None:
            source.write_text(json.dumps(payload))
            args = (*args, "--input", source)
        result = cli("redaction", *args)
        assert marker not in result.stdout + result.stderr
        assert (result.returncode == 0) == success, result.stderr
        return json.loads(result.stdout) if success else result

    base = admin_env["admin"] + "/api/v1/reversible-redaction"
    status, _ = http_request("POST", base + "/test", {"text": marker}, {
        k: v for k, v in admin_env["auth"].items() if k.lower() != "x-stravia-csrf"
    })
    assert status == 403
    run("custom", "delete", marker, "--dry-run")
    run("discovery", "list", "--cursor", marker, "--dry-run")
    assert run("rules", "--read-only")["data"]["rules"]
    assert run("disable", "--yes", payload={"rule_ids": []})["data"]["rule_ids"] == []
    payload = {"name": "fixture", "spec": {"mode": "simple", "text": marker}}
    run("custom", "create", "--dry-run", payload=payload)
    created = run("custom", "create", "--yes", payload=payload)["data"]
    rule_id = created["id"]
    try:
        assert created in run("custom", "list")["data"]
        duplicate = run("custom", "create", "--yes", payload=payload, success=False)
        assert "custom_credential_rule_conflict" in duplicate.stderr
        assert rule_id in {m["rule_id"] for m in run("test", "--read-only", payload={"text": marker})["data"]["matches"]}
        invalid = run("test", "--read-only", payload={"text": [marker]}, success=False)
        assert "HTTP_422" in invalid.stderr and invalid.returncode != 5
        assert not run("custom", "update", rule_id, "--yes", payload={"name": "fixture", "enabled": False})["data"]["enabled"]
        assert "items" in run("discovery", "list")["data"]
        denied = run("discovery", "hit", "1.0", "0", "--reveal", "true", success=False)
        assert denied.returncode == 4 and "credential_reveal_forbidden" in denied.stderr
        for args in [("hit", "1.0", "0"), ("reuses", "1.0")]:
            assert "credential_discovery_not_found" in run("discovery", *args, success=False).stderr
    finally:
        run("custom", "delete", rule_id, "--yes")


def test_plugin_oauth_binary_preview_confirmation_and_conflict(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    for args, path in [(("list",), "/vendor-plugins"), (("source", "list"), "/plugin-sources"),
                       (("marketplace", "get"), "/plugin-marketplace")]:
        result = cli("plugin", *args, "--read-only")
        assert result.returncode == 0, result.stderr
        assert type(json.loads(result.stdout)["data"]) is type(console(admin_env, path))
    source = tmp_path / "input.json"
    marker = os.urandom(16).hex()
    source.write_text(json.dumps({"url": f"https://test:{marker}@github.com/test/plugins"}))
    dry = cli("plugin", "source", "preview", "--input", source, "--dry-run")
    assert dry.returncode == 0 and marker not in dry.stdout + dry.stderr, dry.stderr
    invalid = cli("plugin", "source", "preview", "--input", source, "--read-only")
    assert invalid.returncode == 1 and marker not in invalid.stdout + invalid.stderr, invalid.stderr
    source.write_bytes(b"invalid wasm")
    binary = cli("plugin", "import", "--input", source, "--read-only")
    assert binary.returncode == 1 and "HTTP_400" in binary.stderr and "invalid wasm" not in binary.stderr, binary.stderr
    source.write_text(json.dumps({"preview_id": "missing"}))
    missing = cli("plugin", "confirm", "--input", source, "--yes")
    assert missing.returncode == 1 and "HTTP_422" in missing.stderr, missing.stderr
    for target in ("Bearer " + marker, "ghp_" + marker + "ABCD", "github_pat_" + marker * 2 + marker[:18],
                   "user:" + marker + "@host/repo", "repo?token=" + marker, "token=" + marker):
        for args in [("--dry-run",), ()]:
            rejected = cli("plugin", "uninstall", target, *args)
            assert rejected.returncode != 0 and marker not in rejected.stdout + rejected.stderr
    ordinary = cli("plugin", "uninstall", "ghp_tools", "--dry-run")
    assert ordinary.returncode == 0 and "ghp_tools" in ordinary.stdout
    blocked = cli("plugin", "uninstall", "absent")
    assert blocked.returncode != 0 and "HTTP_409" not in blocked.stderr
    conflict = cli("plugin", "uninstall", "absent", "--yes")
    assert conflict.returncode == 1 and "HTTP_409" in conflict.stderr, conflict.stderr


def test_plugin_oauth_interrupted_preview_and_nested_errors(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    cli.route_http_to(base)
    authorize(cli, admin_env, instance="http://stravia.test")
    marker = os.urandom(16).hex()

    class TaskResponse(BaseHTTPRequestHandler):
        def relay(self):
            path = urlsplit(self.path).path
            data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if path.endswith("/plugin-sources/preview"):
                self.close_connection = True
                return
            mime = "application/json"
            if path.endswith("/plugin-sources/fixture"):
                status = 200
                response = json.dumps({"data": {"id": "fixture", "repository_id": 42, "enabled": True,
                                             "error": {"code": "network", "message": marker}}}).encode()
            elif path.endswith("/vendor-plugins"):
                status, response = 200, b""
            elif path.endswith(("/plugin-marketplace/preview-install", "/vendor-plugins/confirm")) and "text/event-stream" in self.headers.get("Accept", ""):
                status, mime = 200, "text/event-stream"
                response = ("event: error\ndata: " + json.dumps({"code": "artifact_corrupt", "message": marker}) + "\n\n").encode()
            elif path.endswith("/vendor-plugins/confirm") or path.endswith("/plugin-marketplace/preview-install"):
                status = 200
                response = json.dumps({"data": {"error": {"message": marker}}}).encode()
            else:
                status, _, response = http_bytes(self.command, base + path, json.loads(data) if data else None,
                                                 {"authorization": self.headers["authorization"]})
            self.send_response(status)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        do_GET = do_POST = do_PATCH = relay

    source = tmp_path / "input.json"
    source.write_text("{}")
    with loopback(TaskResponse) as proxy:
        cli.route_http_to(proxy)
        patched = cli("plugin", "source", "update", "fixture", "--input", source, "--yes")
        assert patched.returncode == 0 and marker not in patched.stdout + patched.stderr
        assert json.loads(patched.stdout)["data"]["error"]["code"] == "network"
        empty = cli("plugin", "list")
        assert empty.returncode == 1 and not empty.stdout
        stream = cli("plugin", "marketplace", "preview-install", "--input", source, "--wait=20")
        assert stream.returncode == 1 and "artifact_corrupt" in stream.stderr and marker not in stream.stderr
        write = cli("plugin", "confirm", "--input", source, "--yes", "--wait=20")
        assert write.returncode == 5 and "commit_state=unknown" in write.stderr and not write.stdout
        assert marker not in write.stderr and "commit_state=none" not in write.stderr
        for args, expected in [(("source", "preview"), 1), (("marketplace", "preview-install"), 1), (("confirm",), 5)]:
            result = cli("plugin", *args, "--input", source, "--yes")
            assert not result.stdout and result.returncode == expected, result.stderr
            assert marker not in result.stderr and ("commit_state=unknown" in result.stderr) == (expected == 5)


def test_system_settings_cli_oauth(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    source = tmp_path / "change.json"
    base = admin_env["admin"] + "/api/v1"
    csrf_missing = {k:v for k,v in admin_env["auth"].items() if k.lower() != "x-stravia-csrf"}
    status, failure = http_request("POST", base + "/settings/outbound-proxy/probe", {"url":"invalid"}, csrf_missing)
    assert status == 403 and failure["commit_state"] == "none"
    for path in ["outbound_proxy", "outbound-proxy/system"]:
        assert http_request("GET", base + "/settings/" + path)[0] == 401
    for key in ["..", "%2E%2E", "outbound_proxy/extra", "web_search_config"]:
        assert cli("settings", "get", key, "--dry-run").returncode != 0
    assert cli("updates", "notes", "--target-version", "1.0.0", "--dry-run").returncode == 0
    for args in [("settings", "get", "outbound_proxy"), ("settings", "system-proxy"),
                 ("system", "extensions"), ("updates", "get")]:
        result = cli(*args, "--global", "--read-only")
        assert result.returncode == 0, result.stderr
        data = json.loads(result.stdout)["data"]
        assert isinstance(data, list) if args == ("system", "extensions") else isinstance(data, dict) and data
    change = console(admin_env, "/settings/outbound_proxy")
    marker = os.urandom(16).hex()
    change["setting"]["value"] = {"proxies": [{"id": "test", "name": "local", "url": f"http://user:{marker}@localhost:9191"}]}
    source.write_text(json.dumps(change))
    args = ["settings", "update", "outbound_proxy", "--input", source]
    for flag in ["--dry-run", "--yes"]:
        result = cli(*args, flag)
        assert marker not in result.stdout + result.stderr
        assert result.returncode == 0, result.stderr
    assert cli(*args, "--yes").returncode != 0
    assert marker not in json.dumps(console(admin_env, "/settings/outbound_proxy"))
    source.write_text(json.dumps({"revision": console(admin_env, "/updates")["revision"], "mode": "manual"}))
    assert cli("updates", "check", "--input", source, "--read-only").returncode != 0
    checked = cli("updates", "check", "--input", source, "--yes")
    assert checked.returncode == 0, checked.stderr


def test_media_connect_cli_oauth(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    source = tmp_path / "input.json"
    for group in ("media-generation", "media-understanding", "platform-llm"):
        result = cli(group, "get", "--read-only")
        assert result.returncode == 0, result.stderr
        data = json.loads(result.stdout)["data"]
        assert data == console(admin_env, "/" + group + ("/config" if group == "media-generation" else ""))
        update = {"media-generation": data.get("config"), "media-understanding": {"enabled": False},
                  "platform-llm": {"route_id": None}}[group]
        update["revision"] = (data["audio"] if group == "media-understanding" else data)["revision"]
        source.write_text(json.dumps(update))
        args = [group, "update"] + (["audio"] if group == "media-understanding" else [])
        assert cli(*args, "--input", source, "--read-only").returncode != 0
        saved = cli(*args, "--input", source, "--yes")
        assert saved.returncode == 0, saved.stderr
        assert cli(*args, "--input", source, "--yes").returncode != 0
    routes = cli("media-generation", "eligible-routes", "--kind", "image", "--read-only")
    assert routes.returncode == 0, routes.stderr
    assert json.loads(routes.stdout)["data"] == console(admin_env, "/media-generation/eligible-routes?kind=image")
    marker = os.urandom(16).hex()
    source.write_text(json.dumps({"apiKey": marker}))
    for group, command in [("platform-llm", "conversation-title"), ("platform-llm", "provider-config-group"),
                           ("connect-clients", "prompts"), ("connect-clients", "preview"), ("connect-clients", "omp-options")]:
        result = cli(group, command, "--input", source, "--dry-run")
        assert result.returncode == 0 and marker not in result.stdout + result.stderr
    result = cli("connect-clients", "omp-options", "--input", source, "--read-only")
    assert result.returncode == 1 and marker not in result.stdout + result.stderr


def test_web_oauth_permissions_conflict_and_redaction(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    source = tmp_path / "web.json"
    marker = os.urandom(16).hex()
    source.write_text(json.dumps({"name": "test", "kind": "not-registered", "api_key": marker,
                                  "config": {"endpoint": f"https://user:{marker}@example.test/?{marker}#{marker}"}}))
    for flags, code in [(["--dry-run"], 0), (["--yes"], 1)]:
        result = cli("web", "provider", "create", "--input", source, *flags)
        assert result.returncode == code and marker not in result.stdout + result.stderr
    for flags in (["--dry-run"], []):
        blocked = cli("web", "provider", "test", f"https:/u:{marker}@host.test", *flags)
        assert blocked.returncode != 0 and marker not in blocked.stdout + blocked.stderr
    assert cli("web", "provider", "test", "missing", "--read-only").returncode != 0
    assert cli("web", "provider", "test", "missing").returncode != 0
    assert cli("web", "provider", "delete", "missing").returncode != 0
    for action in ("get", "test", "delete"):
        result = cli("web", "provider", action, "missing", *([] if action == "get" else ["--yes"]))
        assert result.returncode == 1 and "WEB_PROVIDER_NOT_FOUND" in result.stderr, result.stderr
    for group, action in [("provider", "kind-list"), ("provider", "list"), ("search", "external-routes"),
                          ("access", "get"), ("search", "get")]:
        result = cli("web", group, action, "--read-only")
        assert result.returncode == 0, result.stderr
        if action == "get":
            source.write_text(json.dumps(json.loads(result.stdout)["data"]))
            update = cli("web", group, "update", "--input", source, "--yes")
            assert update.returncode == 0, update.stderr
    stale = cli("web", "search", "update", "--input", source, "--yes")
    assert stale.returncode == 1 and "WEB_SEARCH_CONFIG_CONFLICT" in stale.stderr, stale.stderr


def test_web_oauth_interruption_and_nested_errors(cli, admin_env):
    base = admin_env["admin"]
    cli.route_http_to(base)
    authorize(cli, admin_env, instance="http://stravia.test")
    marker = os.urandom(16).hex()

    class WebResponse(BaseHTTPRequestHandler):
        def relay(self):
            path = urlsplit(self.path).path
            if path.startswith("/api/v1/web-"):
                if "/eof" in path:
                    self.close_connection = True
                    return
                status = 200
                response = json.dumps({"data": {"error": {"message": marker}}}).encode()
            else:
                status, _, response = http_bytes(self.command, base + path, None,
                                                 {"authorization": self.headers["authorization"]})
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        do_GET = do_POST = relay

    with loopback(WebResponse) as proxy:
        cli.route_http_to(proxy)
        for action, code in [("get", 1), ("test", 5)]:
            for target in ("eof", "nested"):
                result = cli("web", "provider", action, target, *([] if action == "get" else ["--yes"]))
                assert not result.stdout and marker not in result.stderr
                assert result.returncode == code, result.stderr


def test_worker_read_post_eof_is_not_an_unknown_write(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    worker = console(admin_env, "/workers", "POST", {"name": "offline"})["worker"]["id"]
    cli.route_http_to(base)
    authorize(cli, admin_env, instance="http://stravia.test")
    requests = []

    class Interrupted(BaseHTTPRequestHandler):
        def relay(self):
            path = urlsplit(self.path).path
            data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            status, _, response = http_bytes(
                self.command, base + path, json.loads(data) if data else None,
                {"authorization": self.headers["authorization"]},
            )
            if path.startswith(f"/api/v1/workers/{worker}/"):
                requests.append((path, status))
                self.close_connection = True
                return
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        do_POST = do_GET = relay

    source = tmp_path / "body.json"
    with loopback(Interrupted) as proxy:
        cli.route_http_to(proxy)
        source.write_text(json.dumps({"engine_id": "audio.cpp", "path": "/mnt/models"}))
        read = cli("worker", "model", "probe-local", worker, "--input", source, "--read-only")
        assert read.returncode == 1 and "unknown" not in read.stderr, read.stderr
        source.write_text(json.dumps({"model_source_key": "hub:org/model", "license_id": "test"}))
        write = cli("worker", "model", "accept-license", worker, "--input", source, "--yes")
        assert write.returncode == 5 and "commit_state=unknown" in write.stderr, write.stderr
    assert requests == [(f"/api/v1/workers/{worker}/models/probe-local", 409),
                        (f"/api/v1/workers/{worker}/models/license-acceptances", 201)]


def test_worker_nested_task_errors_do_not_report_success(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    worker = console(admin_env, "/workers", "POST", {"name": "tasks"})["worker"]["id"]
    cli.route_http_to(base)
    authorize(cli, admin_env, instance="http://stravia.test")
    marker = os.urandom(16).hex()

    class TaskResponse(BaseHTTPRequestHandler):
        def relay(self):
            path = urlsplit(self.path).path
            data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if path.startswith(f"/api/v1/workers/{worker}/"):
                if path.endswith("/models/card"):
                    status = 503
                    response = json.dumps({"code": "upstream_unavailable", "commit_state": "none", "retryable": True,
                                           "message": marker, "field": marker, "blockers": [{"id": marker}]}).encode()
                else:
                    status = 200
                    response = json.dumps({"data": {"error": {"code": "execution_failed", "message": marker}}}).encode()
            else:
                status, _, response = http_bytes(self.command, base + path, json.loads(data) if data else None,
                                                 {"authorization": self.headers["authorization"]})
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        do_GET = do_POST = relay

    source = tmp_path / "rpc.json"
    with loopback(TaskResponse) as proxy:
        cli.route_http_to(proxy)
        for group, action, body, exit_code in [
            ("model", "probe-local", {"engine_id": "audio.cpp", "path": "/mnt"}, 1),
            ("model", "card", {"engine_id": "audio.cpp", "repo_id": "org/model"}, 1),
            ("model", "import-local", {"engine_id": "audio.cpp", "source_paths": ["/mnt"], "worker_model_id": "test"}, 5),
            ("storage", "gc", {"dry_run": True}, 1),
            ("storage", "gc", {"dry_run": False}, 5),
        ]:
            source.write_text(json.dumps(body))
            result = cli("worker", group, action, worker, "--input", source, "--yes")
            assert marker not in result.stdout + result.stderr
            assert not result.stdout and result.returncode == exit_code, result.stderr
            error = json.loads(result.stderr.splitlines()[-1])
            if action == "card":  # HTTP 503 的结构化错误直接携带提交状态。
                assert error["commit_state"] == "none" and error["code"] == "upstream_unavailable"
            else:  # HTTP 200 的嵌套任务失败由客户端生成安全消息。
                state = "unknown" if exit_code == 5 else "none"
                assert f"commit_state={state}" in error["message"]


def test_remote_worker_switch_requires_confirmation_and_rejects_a_stale_source(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    source = console(admin_env, "/workers", "POST", {"name": "offline-source"})["worker"]["id"]
    target = console(admin_env, "/workers", "POST", {"name": "pending-target"})["worker"]["id"]
    listed = cli("worker", "list")
    assert listed.returncode == 0
    assert source in {item["id"] for item in json.loads(listed.stdout)["data"]["items"]}
    patch = tmp_path / "update.json"
    patch.write_text(json.dumps({"notes": "verified"}))
    updated = cli("worker", "update", source, "--input", patch, "--yes")
    assert updated.returncode == 0, updated.stderr
    assert console(admin_env, f"/workers/{source}")["notes"] == "verified"
    issued = tmp_path / "enrollment.json"
    patch.write_text(json.dumps({"revoke_existing": True}))
    result = cli("worker", "enrollment", "issue", source, "--input", patch, "--yes", "--to-file", issued)
    assert result.returncode == 0 and not result.stdout and "swe_" not in result.stderr
    assert issued.stat().st_size > 0
    path = tmp_path / "switch.json"
    path.write_text(json.dumps({"current_worker_id": source, "target_worker_id": target}))
    switch = ("worker", "switch-remote", "--input", path)
    blocked = cli(*switch)
    assert blocked.returncode != 0 and "--yes" in blocked.stderr
    assert cli(*switch, "--project", "default", "--yes").returncode == 2
    rejected = cli(*switch, "--yes")
    assert rejected.returncode != 0 and "worker_switch_stale" in rejected.stderr
    for worker in (source, target):
        assert console(admin_env, f"/workers/{worker}")["admin_state"] == "pending"


def test_provider_update_requires_an_id_and_confirmation_even_with_piped_json(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    provider = console(admin_env, "/providers", "POST", upstream(admin_env, "before-confirmation", "original-fixture-only"))
    pid = provider["id"]
    path = tmp_path / "change.json"
    secret = "rotated-fixture-only"
    path.write_text(json.dumps({
        "adapter_credentials": {"custom_field": secret}, "models_source": f"https://example.org/?value={secret}",
    }))
    blocked = cli("provider", "update", pid, "--input", path)
    assert blocked.returncode != 0 and not blocked.stdout and secret not in blocked.stderr
    assert "adapter_credentials" in blocked.stderr and "--yes" in blocked.stderr
    path.write_text(json.dumps({"source": {"type": "catalog", "base_url_override": f"https://example.org/?key={secret}"}}))
    blocked = cli("provider", "create", "--input", path)
    assert blocked.returncode != 0 and "--yes" in blocked.stderr and secret not in blocked.stderr
    path.write_text(json.dumps({"name": "after-confirmation", "api_key": secret}))
    assert cli("provider", "update", "--input", path, "--yes").returncode == 2
    update = ("provider", "update", pid, "--input")
    with path.open() as body:
        denied = cli(*update, "-", stdin=body)
    assert denied.returncode != 0 and not denied.stdout and "--yes" in denied.stderr
    assert secret not in denied.stderr
    assert cli(*update, path, "--project", "default", "--yes").returncode == 2
    if os.name == "posix":
        import pty

        master, slave = pty.openpty()
        try:
            os.write(master, b"n\n")
            cancelled = cli(*update, path, stdin=slave)
            assert cancelled.returncode != 0 and not cancelled.stdout
            assert all(s in cancelled.stderr for s in (admin_env["admin"], pid, "after-confirmation", "api_key"))
            assert "global" in cancelled.stderr.lower() and secret not in cancelled.stderr
        finally:
            os.close(slave)
            os.close(master)
    assert console(admin_env, "/providers/" + pid)["name"] == "before-confirmation"
    with path.open() as body:
        changed = cli(*update, "-", "--yes", stdin=body)
    assert changed.returncode == 0 and secret not in changed.stderr + changed.stdout
    assert console(admin_env, "/providers/" + pid)["name"] == "after-confirmation"
    text = cli("provider", "get", pid, "--text")
    assert "after-confirmation" in text.stdout and secret not in text.stdout + text.stderr


def test_denied_and_interrupted_changes_are_not_replayed(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    project = create_scoped_project(base, admin_env["auth"], [])
    original = console(admin_env, "/projects/default/capabilities")
    cli.route_http_to(base)
    authorize(cli, admin_env, instance="http://stravia.test")
    writes = []

    class Interrupt(BaseHTTPRequestHandler):
        def relay(self):
            path = urlsplit(self.path).path
            data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            # Revoke the selected project after discovery, just before the real authorization check.
            if self.command == "PUT" and not writes:
                assert http_request("DELETE", f"{base}/api/v1/projects/{project}", headers=admin_env["auth"])[0] == 200
            status, _, response = http_bytes(
                self.command, base + path, json.loads(data) if data else None,
                {"authorization": self.headers["authorization"]},
            )
            if self.command != "GET":
                writes.append((path, status))
                if self.command == "POST" and status == 200:
                    self.close_connection = True
                    return
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        do_POST = do_GET = do_PUT = relay

    source = tmp_path / "provider.json"
    with loopback(Interrupt) as proxy:
        cli.route_http_to(proxy)
        source.write_text(json.dumps({"mode": "override", "config": {"enabled": True}}))
        denied = cli("project", "capabilities", "set-web-fetch", "--project", project, "--input", source, "--yes")
        assert denied.returncode == 4 and not denied.stdout
        assert writes == [(f"/api/v1/projects/{project}/features/web-fetch", 403)]
        assert console(admin_env, "/projects/default/capabilities") == original
        source.write_text(json.dumps(upstream(admin_env, "lost-response", "lost-fixture-only")))
        result = cli("provider", "create", "--input", source, "--yes")
    assert result.returncode == 5 and not result.stdout and "lost-fixture-only" not in result.stderr
    assert writes[1:] == [("/api/v1/providers", 200)]
    assert [item["name"] for item in console(admin_env, "/providers")["items"]].count("lost-response") == 1


def test_capabilities_apply_to_only_the_selected_project_and_enable_free_fetch(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    project = create_scoped_project(base, admin_env["auth"], [])
    authorize(cli, admin_env)
    assert cli("init", "--project", project, "--no-key").returncode == 0
    default = console(admin_env, "/projects/default/capabilities")
    assert json.loads(cli("project", "models").stdout)["data"] == []
    source = tmp_path / "feature.json"

    def set_feature(feature, enabled):
        body = {"mode": "inherit"} if enabled is None else {"mode": "override", "config": {"enabled": enabled}}
        source.write_text(json.dumps(body))
        args = ("project", "capabilities", "set-" + feature.replace("/", "-"), "--input", source)
        blocked = cli(*args)
        assert blocked.returncode != 0 and not blocked.stdout
        assert all(part in blocked.stderr for part in (base, project, feature, body["mode"]))
        saved = cli(*args, "--yes")
        assert saved.returncode == 0 and not saved.stderr, saved.stderr
        view = json.loads(saved.stdout)["data"]
        assert view["project_id"] == project
        return view

    set_feature("web-search", False)
    set_feature("media-understanding/image", False)
    set_feature("media-understanding/audio", False)
    set_feature("media-generation/image", True)
    set_feature("media-generation/speech", False)
    set_feature("reversible-redaction", True)
    view = set_feature("web-fetch", True)
    assert view == console(admin_env, f"/projects/{project}/capabilities")
    assert view == json.loads(cli("project", "capabilities", "get").stdout)["data"]
    for group, kind, enabled in (("media_understanding", "image", False), ("media_understanding", "audio", False),
                                 ("media_generation", "image", True), ("media_generation", "speech", False)):
        assert view[group][kind]["mode"] == "override" and view[group][kind]["effective"]["enabled"] is enabled
    assert view["reversible_redaction"]["effective"]["enabled"] is True
    assert view["web_search"]["effective"]["enabled"] is False
    assert view["web_fetch"]["effective"]["enabled"] is True
    assert json.loads(cli("project", "capabilities", "get", "--project", "default").stdout)["data"] == default

    class Page(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.end_headers()
            self.wfile.write(b"Free page, no model required.")

    article = "http://article.example.org/fixture"
    with loopback(Page) as proxy:
        settings = {"proxies": [{"id": "fixture", "name": "Fixture", "url": proxy}]}
        assert save_setting(base + "/api/v1/settings/outbound_proxy", settings, admin_env["auth"])[0] == 200
        console(admin_env, "/web-access/settings", "PUT", {
            "search_provider_ids": [], "fetch_provider_ids": [], "fetch_proxy_mode": "fixture",
        })
        page = cli("read", article)
        assert page.returncode == 0, page.stderr
        result = json.loads(page.stdout)
        assert result["project_id"] == project and "Free page" in result["structured_content"]["content"]
        assert cli("read", article, "--project", "default").returncode == 4
        inherited = set_feature("web-fetch", None)
        assert inherited["web_fetch"]["effective"]["enabled"] is False
        assert cli("read", article).returncode == 4
    source.write_text(json.dumps({"mode": "override", "config": {"enabled": True}}))
    assert cli("project", "capabilities", "../web-fetch", "--input", source, "--yes").returncode == 2
    assert cli("project", "capabilities", "set-web-fetch", "--input", source).returncode != 0
    assert console(admin_env, f"/projects/{project}/capabilities")["web_fetch"]["mode"] == "inherit"
    assert cli("project", "capabilities", "set-web-fetch", "--project", "inaccessible", "--input", source, "--yes").returncode == 4
    assert console(admin_env, "/projects/default/capabilities") == default
