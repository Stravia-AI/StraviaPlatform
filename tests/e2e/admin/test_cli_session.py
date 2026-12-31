"""Exercise CLI session changes through separate processes sharing one private home."""

from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler
import json
import os
import threading
from urllib.parse import urlsplit

import pytest
import requests

from tests.common.helpers import (
    create_scoped_project, http_request, start_stravia_server, stop_stravia_server, wait_until_ready,
)
from tests.e2e.admin.test_auth import _initialized_server, _login, _recover_in_terminal
from tests.e2e.admin.test_stravia_cli import advance_idle, authorize, cli, finish_login  # noqa: F401
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import ARTICLE, web  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def assert_login_required(result):
    assert result.returncode == 3 and not result.stdout
    error = json.loads(result.stderr)
    assert error["code"] == "login_required" and error["retryable"] is False
    assert error["suggested_cmd"] == "stravia auth login"
    assert "`stravia auth login`" in error["message"]


def devices(env):
    status, active = http_request("GET", env["admin"] + "/api/v1/cli/devices", headers=env["auth"])
    assert status == 200
    return {item["id"] for item in active}


def test_password_change_and_recovery_require_fresh_approval(cli, stravia_binary, tmp_path):
    path = tmp_path / "home/.stravia-cli/credentials.json"
    with _initialized_server(stravia_binary) as server:
        base, browser = server["base"], server["session"]
        authorize(cli, {"admin": base, "auth": browser.auth_headers()})
        replacement = "isolated replacement password"
        assert browser.request("PUT", "/api/v1/auth/credentials", {
            "current_password": "correct horse battery staple", "password": replacement,
        })[0] == 204
        assert_login_required(cli("tools", "list", "--json"))
        assert not path.exists()
        browser = _login(base, password=replacement)
        authorize(cli, {"admin": base, "auth": browser.auth_headers()})
        stop_stravia_server(server["proc"], server["logs"])
        offline = cli("status")
        assert offline.returncode == 1 and not offline.stdout and path.exists()
        _recover_in_terminal(stravia_binary, server["config"], server["data_dir"],
                             "recovered", "isolated recovered password")
        process, logs = start_stravia_server(stravia_binary=stravia_binary, args=[
            "--host", "127.0.0.1", "--port", str(urlsplit(base).port), "--data-dir", str(server["data_dir"]),
        ])
        try:
            wait_until_ready(base + "/api/v1/auth/state")
            assert_login_required(cli("project", "list", "--json"))
            assert not path.exists()
        finally:
            stop_stravia_server(process, logs)


def test_two_terminals_share_rolling_authorization(cli, admin_env, tmp_path):
    before = devices(admin_env)
    stdout, prompt = authorize(cli, admin_env)
    device, = devices(admin_env) - before
    path = tmp_path / "home/.stravia-cli/credentials.json"
    start = threading.Barrier(2)

    def status():
        start.wait(timeout=5)
        return cli("status", "--json")

    for _ in range(2):
        advance_idle(admin_env, device, 29)
        with ThreadPoolExecutor(2) as pool:
            results = [pool.submit(status) for _ in range(2)]
            for future in results:
                result = future.result()
                assert result.returncode == 0 and not result.stderr, result.stderr
                assert json.loads(result.stdout) == json.loads(stdout)
                saved = json.loads(path.read_bytes())
                for field in ("access_token", "refresh_token"):
                    assert saved[field] not in stdout + prompt + result.stdout
        assert devices(admin_env) - before == {device}
    advance_idle(admin_env, device, 29)
    assert cli("logout").returncode == 0
    assert not path.exists() and devices(admin_env) == before


@pytest.mark.parametrize("action", ["replace", "logout", "expired", "revoked", "pending-only"])
def test_delayed_approval_cannot_replace_new_login_or_undo_logout(cli, admin_env, action, tmp_path):
    base, auth = admin_env["admin"], admin_env["auth"]
    if action != "pending-only":
        before = devices(admin_env)
        authorize(cli, admin_env)
        device, = devices(admin_env) - before
    with cli.login(base) as (pending, params, _):
        if action == "replace":
            new = create_scoped_project(base, auth, [])
            authorize(cli, admin_env, new)
        elif action == "logout":
            assert cli("logout").returncode == 0
        else:
            if action == "expired":
                advance_idle(admin_env, device, 30)
            if action == "revoked":
                assert http_request("DELETE", base + "/api/v1/cli/devices/" + device, headers=auth)[0] == 204
            assert_login_required(cli("logout", "--json"))
            assert not (tmp_path / "home/.stravia-cli/credentials.json").exists()
        active = devices(admin_env)
        status, consent = http_request("POST", base + "/api/v1/cli/authorize", {
            **params, "approved": True, "project_id": "default",
        }, auth)
        assert status == 200
        assert requests.get(consent["redirect_uri"], timeout=3).status_code == 200
        stdout, stderr = finish_login(pending)
        assert pending.returncode == 1 and not stdout and stderr
    assert devices(admin_env) == active
    result = cli("status")
    if action == "replace":
        assert json.loads(result.stdout)["project"]["id"] == new
    else:
        assert result.returncode == 3 and not result.stdout


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
@pytest.mark.parametrize("same_device", [True, False])
def test_management_confirmation_stays_bound_to_original_login(cli, admin_env, tmp_path, same_device):
    before = devices(admin_env)
    authorize(cli, admin_env)
    device, = devices(admin_env) - before
    source = tmp_path / "project.json"
    name = f"confirmation-{same_device}"
    source.write_text(json.dumps({"name": name}))
    with cli.confirming("project", "create", "--input", source) as process:
        if same_device:
            advance_idle(admin_env, device, 29)
            assert cli("provider", "list").returncode == 0
        else:
            authorize(cli, admin_env)
    assert (process.returncode == 0) is same_device
    result = cli("project", "list")
    assert [p["name"] for p in json.loads(result.stdout)["data"]["items"]].count(name) == int(same_device)


def test_temporary_failures_preserve_login_and_lost_writes_are_not_replayed(cli, admin_env, web, tmp_path):
    base, project = admin_env["admin"], web[0]
    before = devices(admin_env)
    cli.route_http_to(base)
    authorize(cli, admin_env, project, instance="http://stravia.test")
    device, = devices(admin_env) - before
    saved = tmp_path / "home/.stravia-cli/credentials.json"
    original = saved.read_bytes()
    writes = []
    fault = None

    class Relay(BaseHTTPRequestHandler):
        def relay(self):
            path = urlsplit(self.path).path
            data = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if fault and path == "/api/v1/cli/" + fault[0]:
                self.send_response(fault[1])
                self.end_headers()
                self.wfile.write(b'{"error":"invalid_grant"}')
                return
            response = requests.request(self.command, base + path, data=data, headers={
                key: self.headers[key] for key in ("Authorization", "Content-Type") if key in self.headers
            }, timeout=5)
            if self.command == "POST" and path != "/api/v1/cli/token":
                writes.append((path, response.status_code))
                self.close_connection = True
                return
            self.send_response(response.status_code)
            self.end_headers()
            self.wfile.write(response.content)

        do_GET = do_POST = relay

    with loopback(Relay) as proxy:
        cli.route_http_to(proxy)
        advance_idle(admin_env, device, 29)
        for fault in (("me", 503), ("me", 400), ("me", 401), ("token", 503), ("token", 401)):
            result = cli("status", "--json")
            assert result.returncode == 1 and not result.stdout
            assert "stravia login" not in result.stderr and "stravia auth login" not in result.stderr
            assert saved.read_bytes() == original
        fault = None
        read = cli("read", ARTICLE)
        assert read.returncode == 1 and not read.stdout
        assert web[1] == [ARTICLE]
        advance_idle(admin_env, device, 29)
        source = tmp_path / "create.json"
        source.write_text(json.dumps({"name": "interrupted-after-rotation"}))
        change = cli("project", "create", "--input", source, "--yes")
        assert change.returncode == 5 and not change.stdout and "unknown" in change.stderr
        assert writes == [(f"/api/v1/cli/projects/{project}/tools/StraviaRead", 200),
                          ("/api/v1/projects", 200)]
    offline = cli("logout")
    assert offline.returncode == 1 and not offline.stdout and "reach" in offline.stderr
    cli.route_http_to(base)
    assert cli("project", "capabilities", "get").returncode == 0
    assert devices(admin_env) - before == {device}
