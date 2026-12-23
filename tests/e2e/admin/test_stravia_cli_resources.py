"""Use the native CLI to manage global routes and project capabilities on a real instance."""

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import threading
from urllib.parse import urlsplit

import pytest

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
    (tmp_path / "repo/.stravia.toml").write_text("[broken")
    secret = "fixture-only-upstream-credential"

    def run(*args, payload=None):
        if payload is not None:
            source = tmp_path / "request.json"
            source.write_text(json.dumps(payload))
            args = (*args, "--input", source, "--yes")
        result = cli(*args)
        assert secret not in result.stdout + result.stderr
        assert result.returncode == 0, result.stderr
        if payload is not None:
            assert admin_env["admin"] in result.stderr and "global" in result.stderr.lower()
        return json.loads(result.stdout)["data"]

    provider = run("provider", "create", payload=upstream(admin_env, "cli-upstream", secret))
    pid = provider["id"]
    run("provider", "update", pid, payload={"name": "renamed-upstream"})
    assert run("provider", "get", pid)["name"] == console(admin_env, "/providers/" + pid)["name"] == "renamed-upstream"
    assert pid in {item["id"] for item in run("provider", "list")["items"]}
    run("provider", "model-create", pid, payload={
        "model_id": "gpt-4o-mini", "metadata": {"name": "mini", "modalities": {"input": ["text"], "output": ["text"]}},
    })
    assert "gpt-4o-mini" in {item["id"] for item in run("provider", "model-list", pid)["items"]}
    route = run("route", "create", payload={
        "model_id": "cli-route", "purpose": "inference",
        "targets": [{"backend_kind": "provider", "provider_id": pid, "model": "gpt-4o-mini"}],
    })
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
        assert cli(resource, "delete", target).returncode != 0
        assert console(admin_env, f"/{collection}/{target}")["id"]
        removed = cli(resource, "delete", target, "--yes")
        assert removed.returncode == 0 and target in removed.stderr, removed.stderr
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
    binding = tmp_path / "repo/.stravia.toml"
    binding.write_text(f'project_id = "{project}"')
    default = console(admin_env, "/projects/default/capabilities")
    assert json.loads(cli("project", "models").stdout)["data"] == []
    source = tmp_path / "feature.json"

    def set_feature(feature, enabled):
        body = {"mode": "inherit"} if enabled is None else {"mode": "override", "config": {"enabled": enabled}}
        source.write_text(json.dumps(body))
        saved = cli("project", "capabilities", "set-" + feature.replace("/", "-"), "--input", source, "--yes")
        assert saved.returncode == 0, saved.stderr
        assert all(part in saved.stderr for part in (base, project, feature, body["mode"]))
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
        assert http_request("PUT", base + "/api/v1/settings/outbound_proxy", {"value": json.dumps(settings)}, admin_env["auth"])[0] == 200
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
    binding.write_text('project_id = "inaccessible"')
    assert cli("project", "capabilities", "set-web-fetch", "--input", source, "--yes").returncode == 4
    assert console(admin_env, "/projects/default/capabilities") == default
