"""Exercise project and API key management through the native CLI."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import threading
from urllib.parse import urlsplit

import pytest

from tests.common.helpers import create_scoped_project, http_request
from tests.e2e.admin.test_admin import _create_provider
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def test_global_project_management_requires_login_not_directory(cli, tmp_path):
    (tmp_path / "repo/.stravia.toml").write_text("[invalid")
    for args in (("list",), ("create", "--input", "-", "--yes")):
        result = cli("project", *args)
        assert result.returncode == 3 and not result.stdout and "login" in result.stderr


def test_global_project_change_needs_confirmation_and_matches_console(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    authorize(cli, admin_env)
    config = tmp_path / "repo/.stravia.toml"
    config.write_text("[invalid")
    source = tmp_path / "project.json"
    source.write_text(json.dumps({"name": "confirmed-project", "rpm_limit": 11}))
    args = ("project", "create", "--input", source)
    blocked = cli(*args)
    assert blocked.returncode and not blocked.stdout
    assert all(s in blocked.stderr for s in (base, "global", "projects", "confirmed-project", "--yes"))
    assert "confirmed-project" not in cli("project", "list").stdout
    created = cli(*args, "--yes")
    assert created.returncode == 0, created.stderr
    assert "confirmed-project" in created.stderr and base in created.stderr
    project = json.loads(created.stdout)["data"]
    assert project["rpm_limit"] == 11
    status, body = http_request("GET", base + "/api/v1/projects/" + project["id"], headers=admin_env["auth"])
    assert status == 200 and body["data"] == project
    assert cli("project", "get").returncode == 1
    config.write_text(f'project_id = "{project["id"]}"')
    assert json.loads(cli("project", "get").stdout) == {
        "instance": base, "project_id": project["id"], "data": project,
    }


def _input(tmp_path, payload):
    path = tmp_path / "change.json"
    path.write_text(json.dumps(payload))
    return path


def _issued(cli, tmp_path, source):
    output = tmp_path / "issued.json"
    result = cli("api-key", "create", "--input", source, "--yes", "--to-file", output)
    assert result.returncode == 0 and not result.stdout, result.stderr
    return json.loads(output.read_text())["data"]


def _data(cli, *args):
    result = cli(*args)
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)["data"]


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
def test_confirm_project_recovery_even_if_login_default_is_deleted(cli, admin_env, tmp_path):
    import pty

    base, auth = admin_env["admin"], admin_env["auth"]
    project = create_scoped_project(base, auth, [])
    authorize(cli, admin_env, project)
    path = base + "/api/v1/projects/" + project
    args = ("project", "update", project, "--input", _input(tmp_path, {"is_enabled": False}))
    master, slave = pty.openpty()
    try:
        for answer, enabled in ((b"n\n", True), (b"y\n", False)):
            os.write(master, answer)
            result = cli(*args, stdin=slave)
            assert all(s in result.stderr for s in (base, project, "is_enabled", "false"))
            assert (result.returncode == 0) is not enabled
            assert http_request("GET", path, headers=auth)[1]["data"]["is_enabled"] is enabled
    finally:
        os.close(slave)
        os.close(master)
    assert not _data(cli, "project", "get")["is_enabled"]
    (tmp_path / "repo/.stravia.toml").write_text("[invalid")
    assert _data(cli, "project", "update", project, "--input", _input(tmp_path, {"is_enabled": True}), "--yes")["is_enabled"]
    assert _data(cli, "project", "reset-spend", project, "--yes")["reset_at"]
    assert cli("project", "delete", "--yes").returncode == 2
    assert cli("project", "delete", project).returncode != 0
    assert http_request("GET", path, headers=auth)[0] == 200
    assert _data(cli, "project", "delete", project, "--yes")["ok"]
    assert http_request("GET", path, headers=auth)[0] == 404
    assert "default" in {p["id"] for p in _data(cli, "project", "list")["items"]}
    assert cli("project", "delete", "default", "--yes").returncode != 0
    other = create_scoped_project(base, auth, [])
    edit = _input(tmp_path, {"is_enabled": False})
    assert not _data(cli, "project", "update", other, "--input", edit, "--yes")["is_enabled"]
    assert _data(cli, "project", "reset-spend", other, "--yes")["reset_at"]
    assert _data(cli, "project", "delete", other, "--yes")["ok"]
    assert http_request("GET", base + "/api/v1/projects/" + other, headers=auth)[0] == 404


def test_personal_and_shared_keys_require_explicit_scope_and_disclosure(cli, admin_env, tmp_path):
    base, auth = admin_env["admin"], admin_env["auth"]
    project = create_scoped_project(base, auth, [])
    login, _ = authorize(cli, admin_env)
    (tmp_path / "repo/.stravia.toml").write_text(f'project_id = "{project}"')
    personal = {"name": "private", "history_recall_enabled": True}
    source = _input(tmp_path, personal)
    args = ("api-key", "create", "--input", source)
    blocked = cli(*args)
    assert blocked.returncode != 0 and project in blocked.stderr and not blocked.stdout
    assert not _data(cli, "api-key", "list")["items"]
    refused = cli(*args, "--yes")
    assert refused.returncode == 2 and not refused.stdout and "--to-file" in refused.stderr
    private = tmp_path / "personal.json"
    result = cli(*args, "--yes", "--to-file", private)
    assert result.returncode == 0 and not result.stdout
    item = json.loads(private.read_text())["data"]
    assert item["owner_user_id"] == json.loads(login)["user"]["id"]
    assert item["ownership"] == "personal" and item["project_id"] == project
    path = base + "/api/v1/api-keys/" + item["id"]
    console = http_request("GET", path, headers=auth)[1]["data"]
    assert "key" not in console
    secret = http_request("POST", path + "/reveal", headers=auth)[1]["data"]["key"]
    assert secret and secret not in result.stdout + result.stderr
    assert _data(cli, "api-key", "get", item["id"]) == console
    assert _data(cli, "api-key", "list")["items"] == [console]
    assert cli("api-key", "get", item["id"], "--project", "default").returncode != 0
    with _input(tmp_path, {"name": "team", "ownership": "shared"}).open() as body:
        shared_args = ("api-key", "create", "--input", "-", "--to-file", tmp_path / "team.json")
        rejected = cli(*shared_args, stdin=body)
        assert rejected.returncode and not rejected.stdout and "--yes" in rejected.stderr
        body.seek(0)
        created = cli(*shared_args, "--yes", stdin=body)
    assert created.returncode == 0 and "shared" in created.stderr
    shared = json.loads((tmp_path / "team.json").read_text())["data"]
    assert shared["ownership"] == "shared" and shared["owner_user_id"] is None
    path = base + "/api/v1/api-keys/" + shared["id"]
    assert shared["key"] == http_request("POST", path + "/reveal", headers=auth)[1]["data"]["key"]
    assert shared["key"] not in created.stderr + cli("api-key", "list", "--text").stdout
    assert cli("api-key", "get", shared["id"], "--show-key").returncode == 2
    assert cli("project", "delete", project, "--yes").returncode != 0
    assert _data(cli, "api-key", "reset-spend", shared["id"], "--yes")["reset_at"]
    assert cli("api-key", "delete", shared["id"], "--yes").returncode == 0
    assert cli("api-key", "get", shared["id"]).returncode != 0


def test_key_update_rotate_rebind_and_delete_preserve_owner(cli, admin_env, tmp_path):
    base, auth = admin_env["admin"], admin_env["auth"]
    first, second = (create_scoped_project(base, auth, []) for _ in range(2))
    authorize(cli, admin_env, first)
    source = _input(tmp_path, {"name": "move", "history_recall_enabled": True})
    initial = _issued(cli, tmp_path, source)
    key = initial["id"]
    path = base + "/api/v1/api-keys/" + key

    def current():
        status, result = http_request("GET", path, headers=auth)
        assert status == 200
        return result["data"]

    def reveal():
        return http_request("POST", path + "/reveal", headers=auth)[1]["data"]["key"]

    secret = reveal()
    changes = {"name": "renamed", "is_enabled": False, "rpm_limit": 8}
    edit = ("api-key", "update", key, "--input", _input(tmp_path, changes), "--yes")
    assert cli(*edit, "--project", second).returncode != 0
    assert current()["name"] == "move"
    saved = _data(cli, *edit)
    assert changes.items() <= saved.items() and changes.items() <= current().items()
    assert _data(cli, "api-key", "reset-spend", key, "--yes")["reset_at"]
    for proposal in ({"owner_user_id": None}, {"ownership": "shared"}, {"project_id": second}, {"key": "not-a-rotation"}):
        _input(tmp_path, proposal)
        assert cli(*edit).returncode != 0
    assert reveal() == secret and current()["project_id"] == first
    replacement = "isolated-rotation-value"
    rotate = ("--input", _input(tmp_path, {"key": replacement}))
    assert cli("api-key", "rotate", *rotate, "--yes").returncode == 2
    blocked = cli("api-key", "rotate", key, *rotate)
    assert blocked.returncode and not blocked.stdout and replacement not in blocked.stderr
    assert reveal() == secret
    rotated = cli("api-key", "rotate", key, *rotate, "--yes", "--to-file", tmp_path / "rotated.json")
    assert rotated.returncode == 0 and key in rotated.stderr and first in rotated.stderr
    assert all(s not in rotated.stdout + rotated.stderr for s in (secret, replacement))
    assert reveal() == replacement
    config = tmp_path / "repo/.stravia.toml"
    config.write_text("[invalid")
    rebind = ("api-key", "rebind", key, "--input")
    for dest, args in (("missing", ("--yes",)), (second, ()), (second, ("--project", first, "--yes"))):
        assert cli(*rebind, _input(tmp_path, {"project_id": dest}), *args).returncode != 0
        assert current()["project_id"] == first and current()["history_recall_enabled"]
    moved = cli(*rebind, _input(tmp_path, {"project_id": second}), "--yes")
    assert moved.returncode == 0 and key in moved.stderr and second in moved.stderr
    assert replacement not in moved.stdout + moved.stderr
    for item in (current(), json.loads(moved.stdout)["data"]):
        assert item["project_id"] == second and not item["history_recall_enabled"]
        assert item["owner_user_id"] == initial["owner_user_id"] and item["ownership"] == "personal"
    config.write_text(f'project_id = "{second}"')
    assert cli("api-key", "delete", "--yes").returncode == 2
    for args in ((), ("--project", first, "--yes"), ("--project", "unknown", "--yes")):
        assert cli("api-key", "delete", key, *args).returncode != 0
        assert current()["project_id"] == second
    assert _data(cli, "api-key", "delete", key, "--yes")["ok"]
    assert http_request("GET", path, headers=auth)[0] == 404


def test_over_budget_project_can_be_reset_without_resetting_key(cli, admin_env, tmp_path):
    base, auth = admin_env["admin"], admin_env["auth"]
    provider = _create_provider(admin_env, "project-recovery")
    status, body = http_request("POST", base + "/api/v1/models", {
        "model_id": "project-recovery", "purpose": "inference",
        "billing": {"mode": "per_call", "amount": "0.02", "currency": "usd"},
        "targets": [{"backend_kind": "provider", "provider_id": provider, "model": "gpt-4o-mini"}],
    }, auth)
    assert status == 200
    project = create_scoped_project(base, auth, [body["data"]["id"]])
    authorize(cli, admin_env, project)
    _data(cli, "project", "update", project, "--input", _input(tmp_path, {"spend_limit": "0.01"}), "--yes")
    key = _issued(cli, tmp_path, _input(tmp_path, {"name": "caller"}))

    def infer():
        return http_request("POST", base + "/v1/chat/completions", {
            "model": "project-recovery", "messages": [{"role": "user", "content": "test"}],
        }, {"authorization": "Bearer " + key["key"]})[0]

    assert infer() == 200
    _wait_for("charged project", lambda: _data(cli, "project", "get")["spend"]["spent"] == "0.02")
    assert infer() == 429
    assert _data(cli, "project", "reset-spend", project, "--yes")["spent"] == "0"
    assert _data(cli, "api-key", "get", key["id"])["spend"]["spent"] == "0.02"
    assert infer() == 200


def test_management_failures_never_repeat_writes_or_print_error_bodies(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    cli.route_http_to(base)
    authorize(cli, admin_env, instance="http://stravia.test")
    attempts = []
    path = "/api/v1/projects"

    class FaultProxy(BaseHTTPRequestHandler):
        def do_GET(self):
            endpoint = urlsplit(self.path).path
            assert endpoint in ("/api/v1/cli/me", "/api/v1/cli/v2/catalog")
            status, identity = http_request("GET", base + endpoint, headers={
                "authorization": self.headers["Authorization"],
            })
            self.send_response(status)
            self.end_headers()
            self.wfile.write(json.dumps(identity).encode())

        def do_POST(self):
            request_path = urlsplit(self.path).path
            attempts.append(request_path)
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.server.fault == "disconnect":
                # Apply to the real instance and lose its reply before the client receives headers.
                status, _ = http_request("POST", base + request_path, payload, {
                    "authorization": self.headers["Authorization"],
                })
                self.server.applied = status
                self.close_connection = True
                return
            self.send_response(self.server.fault)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"error":"private-diagnostic","data":null}')

    with ThreadingHTTPServer(("127.0.0.1", 0), FaultProxy) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        try:
            cli.route_http_to(f"http://127.0.0.1:{proxy.server_port}")
            for fault, code in ((403, 4), (503, 5), (200, 5), ("disconnect", 5)):
                proxy.fault = fault
                attempts.clear()
                source = _input(tmp_path, {"name": f"fault-{fault}"})
                run = cli("project", "create", "--input", source, "--yes")
                assert run.returncode == code and not run.stdout and attempts == [path]
                assert "private-diagnostic" not in run.stderr
            assert proxy.applied == 200
        finally:
            proxy.shutdown()
            thread.join()
    status, projects = http_request("GET", base + "/api/v1/projects", headers=admin_env["auth"])
    assert status == 200
    assert [p["name"] for p in projects["data"]["items"] if p["name"].startswith("fault-")] == ["fault-disconnect"]


def test_v2_approval_is_bound_to_private_output(cli, admin_env, tmp_path, monkeypatch):
    authorize(cli, admin_env)
    base = admin_env["admin"] + "/api/v1"
    source = _input(tmp_path, {"name": "approval-test"})
    args = ("api-key", "create", "--input", source)
    blocked = cli(*args, "--yes", "--read-only")
    assert blocked.returncode == 1 and "--read-only" in blocked.stderr
    from tests.e2e.admin.test_stravia_cli import isolated_cli
    with monkeypatch.context() as m:
        m.setenv("STRAVIA_CLI_READ_ONLY", "1")
        isolated = isolated_cli(cli("--version").args[0], tmp_path / "home", tmp_path / "repo")
        assert "--read-only" in isolated(*args, "--yes").stderr
    assert _data(cli, "api-key", "list")["items"] == []
    preview = cli(*args, "--dry-run")
    assert json.loads(preview.stdout)["method"] == "POST"
    assert _data(cli, "api-key", "list")["items"] == []
    key = _issued(cli, tmp_path, source)
    meta = json.loads(cli("describe", "api-key", "reveal", "--json").stdout)
    assert meta["guard"] == "step_up_approval" and meta["secret_output"] and meta["cli_auth_supported"]
    assert meta["response_schema"]["$ref"] and meta["error_codes"]
    assert "default" in {p["id"] for p in json.loads(cli("status").stdout)["projects"]}
    args = ("api-key", "reveal", key["id"])
    refused = cli(*args)
    assert not refused.stdout and "--to-file" in refused.stderr
    dest = tmp_path / "revealed.json"
    with cli.running(*args, "--to-file", dest) as process:
        prompt = process.stderr.readline()
        assert not dest.exists()
        assert "project_id=default" in prompt and "/cli/authorize?approval=" in prompt
        approval_id = prompt.strip().split("?approval=")[1]
        status, pending = http_request("GET", base + "/cli/v2/approvals/" + approval_id, headers=admin_env["auth"])
        assert status == 200 and pending["target_key"] == key["id"]
        assert http_request("POST", base + "/cli/v2/approvals/" + approval_id, {"approved": True}, admin_env["auth"])[0] == 204
        out, err = process.communicate(timeout=10)
        assert process.returncode == 0 and not out and key["key"] not in prompt + err
    assert json.loads(dest.read_text())["data"]["key"] == key["key"]
    assert cli(*args, "--to-file", dest).returncode != 0
    race = tmp_path / "race.json"
    with cli.running(*args, "--to-file", race) as process:
        prompt = process.stderr.readline()
        assert not race.exists()
        approval_id = prompt.strip().split("?approval=")[1]
        race.write_text("other writer")
        assert http_request("POST", base + "/cli/v2/approvals/" + approval_id, {"approved": True}, admin_env["auth"])[0] == 204
        out, err = process.communicate(timeout=10)
        assert process.returncode == 6 and not out and "commit_state=committed" in err and "Do not retry" in err
        assert key["key"] not in err and race.read_text() == "other writer"
    denied = tmp_path / "denied.json"
    with cli.running(*args, "--to-file", denied) as process:
        approval_id = process.stderr.readline().strip().split("?approval=")[1]
        assert http_request("POST", base + "/cli/v2/approvals/" + approval_id, {"approved": False}, admin_env["auth"])[0] == 204
        out, err = process.communicate(timeout=10)
        assert process.returncode == 4 and not out and not denied.exists()
    assert not list(tmp_path.glob(".stravia-*.tmp"))


def test_describe_never_falls_back_on_invalid_project(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    command = ("describe", "api-key", "list", "--json")
    binding = tmp_path / "repo/.stravia.toml"
    for config, code in (("[invalid", 1), ('project_id="missing"', 4)):
        binding.write_text(config)
        result = cli(*command)
        assert result.returncode == code and not result.stdout and result.stderr
    binding.unlink()
    assert cli(*command, "--project", "missing").returncode == 4
    assert json.loads(cli(*command).stdout)["operation_id"] == "api_key_list"
