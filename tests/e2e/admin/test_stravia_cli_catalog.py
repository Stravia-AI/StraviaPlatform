"""A single installed CLI sees the instance's current declarations, not a packaged list."""

from copy import deepcopy
import json

import pytest

from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_files import Relay, piped
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import rejected, success

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def test_cold_management_execution_and_recovery(cli, admin_env):
    catalogs = []

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            response = self.forward()
            if self.path.startswith("/api/v1/cli/v2/catalog"):
                catalogs.append((self.path, len(response.content)))
            self.reply(response)

        def do_PATCH(self):
            self.rfile.read(int(self.headers["Content-Length"]))
            self.send_response(status)
            self.end_headers()
            self.wfile.write(json.dumps({"code": "forbidden" if status == 403 else "project_not_found",
                                         "message": "private-project", "params": {"id": "private-project"}}).encode())

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        success(cli("stats", "overview", "--global"))
        assert [path for path, _ in catalogs] == [
            "/api/v1/cli/v2/catalog?global=true&command=stats&view=paths",
            "/api/v1/cli/v2/catalog?global=true&command=stats+overview",
        ]
        size = sum(length for _, length in catalogs)
        print(f"cold stats overview: {size} B")
        assert 0 < size < 5000
        invalid = cli("stats", "overview", "--start-at", "1735689600100", "--end-at", "1735690499900")
        rejected(invalid, 1)
        error = json.loads(invalid.stderr)
        assert "900000" in error["hint"]
        assert error["params"]["suggested"] == {"start_at": 1735689600000, "end_at": 1735690500000}
        bucket = cli("stats", "series", "--bucket", "1")
        rejected(bucket, 1)
        assert json.loads(bucket.stderr)["params"]["suggested"] == {"bucket": 900}
        logs = cli("logs", "interactions", "--start-at", "1000", "--end-at", "90000000")
        rejected(logs, 1)
        assert "24 h" in json.loads(logs.stderr)["hint"]
        for status in (403, 404):
            result = cli("project", "update", "missing", "--body", '{"name":"example"}', "--yes")
            rejected(result, 4)
            assert json.loads(result.stderr)["suggested_cmd"] == "stravia project list"
            assert json.loads(result.stderr)["code"] == "project_access_denied"
            assert "private-project" not in result.stderr
        assert not any("schemas=none" in path or "missing" in path for path, _ in catalogs)


def test_project_selection_recovery_and_group_help(cli, admin_env):
    catalogs = []
    denied = None

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            if self.path == "/api/v1/projects/default/capabilities":
                self.send_response(404)
                self.end_headers()
                self.wfile.write(b'{"code":"HTTP_404","message":"private-project"}')
                return
            if self.path.startswith("/api/v1/cli/v2/catalog"):
                catalogs.append(self.path)
                if denied:
                    self.send_response(denied)
                    self.end_headers()
                    self.wfile.write(b'{"error":"forbidden","project_id":"private-project"}')
                    return
            super().do_GET()

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        for project, denied in [("missing", None), ("default", 403), ("default", 404)]:
            for args in [("stats", "overview"), ("commands",), ("describe", "stats", "overview")]:
                catalogs.clear()
                result = cli(*args, "--project", project)
                rejected(result, 4)
                error = json.loads(result.stderr)
                assert error["code"] == "project_access_denied"
                assert error["suggested_cmd"] == "stravia project list" and error["hint"]
                assert "private-project" not in result.stderr
                assert len(catalogs) == (1 if denied else 0)
        denied = None
        child = cli("project", "capabilities", "get")
        rejected(child, 4)
        assert json.loads(child.stderr)["suggested_cmd"] == "stravia project list"
        assert "private-project" not in child.stderr
        for args, expected in [(("stats", "help"), ["overview", "series", "models"]),
                               (("stats", "help", "overview"), ["--start-at", "--end-at"]),
                               (("project", "help", "create"), ["--input", "--body"]),
                               (("project", "capabilities", "help"), ["get", "set-web-fetch"])]:
            help_text = cli(*args)
            assert help_text.returncode == 0, help_text.stderr
            assert all(word in help_text.stdout for word in expected)
        assert not any("schemas=none" in path or "+help" in path for path in catalogs)


def test_runtime_command_and_parameter_changes_without_reinstall(cli, admin_env, tmp_path):
    requests = []
    option = None

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            requests.append((self.command, self.path))
            response = self.forward()
            if not self.path.endswith("/default/commands") or not option:
                return self.reply(response)
            catalog = response.json()
            catalog["commands"].append({
                "path": "notebook extract", "about": "Read a notebook entry",
                "action": {"kind": "call", "tool": "StraviaRead"},
                "args": [{"name": option, "kind": "option", "required": True,
                          "field": "path", "help": "Reference to the selected page"}],
            })
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(catalog).encode())

        def do_POST(self):
            requests.append((self.command, self.path))
            super().do_POST()

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        ref = success(piped(cli, "saved page", "read", "-"))["files"][0]["path"]
        assert "notebook extract" not in success(cli("commands", "--all"))["commands"]
        assert "--scope" in cli("tools", "list", "--help").stdout
        for option in ("entry", "page"):
            requests.clear()
            assert "notebook extract" in success(cli("commands", "--all"))["commands"]
            assert [p for m, p in requests if "/catalog" in p] == ["/api/v1/cli/v2/catalog?project_id=default&schemas=none"]
            requests.clear()
            help_text = cli("notebook", "extract", "--help").stdout
            assert "--" + option in help_text and "Reference to the selected page" in help_text
            assert "extract" in cli("help", "notebook").stdout
            if option == "page":
                rejected(cli("notebook", "extract", "--entry", ref), 2)
            assert all(method == "GET" and path in (
                "/api/v1/cli/me", "/api/v1/cli/v2/catalog?project_id=default&command=notebook&view=paths",
                "/api/v1/cli/projects/default/commands",
            ) for method, path in requests)
            result = success(cli("notebook", "extract", "--" + option, ref))
            assert result["structured_content"]["content"] == "saved page"
            assert [path for method, path in requests if method == "POST"] == ["/api/v1/cli/projects/default/tools/StraviaRead"]
        requests.clear()
        option = None
        missing = cli("notebook", "extract", "--page", ref)
        rejected(missing, 2)
        assert json.loads(missing.stderr)["code"] == "usage_error"
        assert all(method == "GET" for method, _ in requests)
        requests.clear()
        assert success(cli("stats", "overview", "--global"))["project_id"] is None
        assert [(m, p) for m, p in requests if "/catalog" in p] == [
            ("GET", "/api/v1/cli/v2/catalog?global=true&command=stats&view=paths"),
            ("GET", "/api/v1/cli/v2/catalog?global=true&command=stats+overview"),
        ]
        (tmp_path / "home/.stravia-cli/config.toml").write_text("[broken")
        assert success(cli("system", "status"))["project_id"] is None
        rejected(cli("commands"), 1)


def test_runtime_management_settings_use_selected_project_or_current_user(cli, admin_env, tmp_path):
    from tests.common.helpers import create_scoped_project
    from tests.e2e.admin.test_stravia_cli_projects import _data, _input
    from tests.e2e.storage.test_cost_and_billing import admin

    project = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    writes = []

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            response = self.forward()
            if not self.path.startswith("/api/v1/cli/v2/catalog"):
                return self.reply(response)
            catalog = response.json()
            for name, route in (("network", "/projects/{project_id}/network"), ("requests", "/user-settings/requests")):
                catalog["commands"].append({
                    "command_path": ["configure", name], "operation_id": "configure_" + name,
                    "method": "PUT", "path_template": route, "guard": "confirm", "secret_output": False,
                    "cli_auth_supported": True, "permissions": [{"resource": "settings", "action": "write"}],
                    "params": [{"in": "path", "name": "project_id"}] if name == "network" else [],
                    "request_schema": {"type": "object"}, "request_body_required": True,
                })
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(catalog).encode())

        def do_PUT(self):
            writes.append(self.path)
            # 仅翻译测试实例的新路径；写入仍由真实宿主按登录主体与项目授权。
            self.path = self.path.replace("/network", "/features/web-fetch").replace("/user-settings/requests", "/user-quota/rpm")
            self.reply(self.forward(self.rfile.read(int(self.headers["Content-Length"]))))

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        source = _input(tmp_path, {"mode": "override", "config": {"enabled": True}})
        command = ("configure", "network", "--project", project, "--input", source)
        rejected(cli(*command), 1)
        assert not writes
        assert _data(cli, *command, "--yes")["web_fetch"]["effective"]["enabled"]
        assert admin(admin_env, "GET", f"projects/{project}/capabilities")["web_fetch"]["effective"]["enabled"]
        (tmp_path / "home/.stravia-cli/config.toml").write_text("[broken")
        _input(tmp_path, {"rpm_limit": 7})
        _data(cli, "configure", "requests", "--input", source, "--yes")
        assert admin(admin_env, "GET", "user-quota/rpm")["rpm_limit"] == 7
        assert writes == [f"/api/v1/projects/{project}/network", "/api/v1/user-settings/requests"]


def test_local_read_preference_disables_wait_before_calling_other_tools(cli, admin_env, tmp_path):
    posts = []

    class Capture(Relay):
        base = admin_env["admin"]

        def do_POST(self):
            if "/tools/" in self.path:
                posts.append(self.path)
            super().do_POST()

    with loopback(Capture) as instance:
        authorize(cli, admin_env, instance=instance)
        config = tmp_path / "home/.stravia-cli/config.toml"
        config.write_text("[tools]\nStraviaRead = false\n")
        help_text = cli("help", "tools", "call")
        assert help_text.returncode == 0 and "--args" in help_text.stdout and "--wait" not in help_text.stdout
        rejected(cli("tools", "call", "extension.example", "--args", "{}", "--wait"), 4)
        assert posts == []
        config.unlink()
        assert "--wait" in cli("tools", "call", "--help").stdout


def test_shortcut_can_bind_ordered_files_and_save_only_an_explicit_result(cli, admin_env, tmp_path):
    calls = []

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            response = self.forward()
            if not self.path.endswith("/default/commands"):
                return self.reply(response)
            catalog = response.json()
            catalog["commands"].append({
                "path": "proof", "about": "Save the returned snapshot",
                "action": {"kind": "call", "tool": "StraviaRead"},
                "args": [{"name": "file", "kind": "file", "required": True, "field": "path", "help": "Source"},
                         {"name": "output", "kind": "output", "field": "read_path", "help": "Save snapshot"}],
            })
            catalog["commands"].append({
                "path": "bundle", "about": "Send attachments to an extension",
                "action": {"kind": "call", "tool": "extension", "fixed": {"type": "example"}},
                "args": [{"name": "file", "kind": "attachments", "field": "input.items", "member": "path", "help": "Attach"}],
            })
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(catalog).encode())

        def do_POST(self):
            if self.path.endswith("/tools/extension"):
                body = self.rfile.read(int(self.headers["Content-Length"]))
                end = 4 + int.from_bytes(body[:4], "big")
                calls.append((json.loads(body[4:end]), body[end:]))
                self.send_response(403)
                self.end_headers()
                return
            super().do_POST()

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        first, second, saved = (tmp_path / name for name in ("one.txt", "two.txt", "saved.txt"))
        first.write_bytes(b"one")
        second.write_bytes(b"two")
        assert success(cli("proof", "--file", first))["structured_content"]["content"] == "one"
        assert not saved.exists()
        assert success(cli("proof", "--file", first, "--output", saved))["size"] == 3
        assert saved.read_bytes() == b"one"
        rejected(cli("bundle", "--file", second, "--file", first), 4)
        (header, data), = calls
        assert data == b"twoone"
        assert header["arguments"] == {"type": "example", "input": {"items": [{"path": None}, {"path": None}]}}
        assert [part["pointer"] for part in header["files"]] == ["/input/items/0/path", "/input/items/1/path"]


def test_untrusted_catalog_cannot_select_local_files_or_override_guards(cli, admin_env, tmp_path):
    local = tmp_path / "repo/secret.txt"
    local.write_text("not for discovery")
    destination = tmp_path / "repo/result.txt"
    requests = []
    invalid = None

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            requests.append(self.path)
            if not self.path.startswith("/api/v1/cli/v2/catalog"):
                return super().do_GET()
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(invalid).encode())

        def do_POST(self):
            if self.path.endswith("/token"):
                return super().do_POST()
            requests.append(self.path)
            self.send_error(400)

    entry = {"operation_id": "project_create", "command_path": ["project", "create"], "params": [],
             "cli_auth_supported": True, "method": "POST", "guard": "confirm", "secret_output": False,
             "path_template": "/projects", "permissions": [{"resource": "project", "action": "write"}]}
    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        assert "login" in cli("--help").stdout
        assert success(cli("status"))["project"]["id"] == "default"
        invalid_entries = [dict(entry, command_path=name.split()) for name in ("login", "logout", "status", "project bind", "bad/name", "--yes", "help", "tools list")]
        for route in ("/../logout", "https://example.org", "/projects?project_id=default", "/%2e%2e", "/auth/login", "/cli/logout", "/api-keys/{api_key_id}/reveal"):
            invalid_entries.append(dict(entry, path_template=route))
        for name in ("yes", "project", "scope", "json", "input", "show-key", "output", "file", "to-file", "dry-run"):
            invalid_entries.append(dict(entry, params=[{"name": name, "in": "query"}]))
        invalid_entries.extend([dict(entry, operation_id="\x1b[31m"), dict(entry, guard="shell")])
        for invalid in ([{"version": 2, "components": {}, "commands": [e]} for e in invalid_entries] + [
            {"version": 1, "commands": [entry], "components": {}},
            {"version": 2, "commands": [entry, deepcopy(entry)], "components": {}},
            {"version": 2, "commands": [dict(entry, operation_id="x" * (4 << 20))], "components": {}},
        ]):
            requests.clear()
            result = cli("project", "create", "--yes")
            rejected(result, 1)
            assert "not for discovery" not in result.stderr and not destination.exists()
            assert requests == ["/api/v1/cli/me", "/api/v1/cli/v2/catalog?project_id=default&command=project&view=paths"]


def test_v2_management_without_tools_and_response_shapes(cli, admin_env, tmp_path):
    requests = []

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            if self.path.startswith("/api/v1/cli/projects/"):
                requests.append("tools")
                return self.send_error(403)
            if not self.path.startswith("/api/v1/cli/v2/catalog"):
                return super().do_GET()
            catalog = self.forward().json()
            for method in ("PATCH", "DELETE", "POST"):
                catalog["commands"].append({
                    "operation_id": "fixture_" + method.lower(), "command_path": ["fixture", method.lower()],
                    "path_template": "/fixture", "method": method, "params": [], "guard": "confirm",
                    "permissions": [{"action": "write"}], "cli_auth_supported": True, "secret_output": False,
                    "request_body_required": True, "request_schema": {"type": "array"},
                })
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(catalog).encode())

        def submit(self):
            if self.path != "/api/v1/fixture":
                return super().do_POST()
            requests.append((self.command, json.loads(self.rfile.read(int(self.headers["Content-Length"])))))
            self.send_response(204 if self.command == "DELETE" else 200)
            if self.command == "POST":
                self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if self.command == "PATCH":
                self.wfile.write(b'42')
            elif self.command == "POST":
                self.wfile.write(b'data: 1\n\nevent: done\ndata: {"data":null}\n\n')

        do_PATCH = do_DELETE = do_POST = submit

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        assert "fixture patch" in success(cli("commands", "--all"))["commands"]
        source = tmp_path / "body.json"
        source.write_text('[1,2]')
        for method, expected in (("patch", 42), ("delete", None), ("post", None)):
            args = ("fixture", method, "--input", source)
            rejected(cli(*args), 1)
            result = cli(*args, "--yes", "--wait")
            assert result.returncode == 0 and json.loads(result.stdout)["data"] == expected, result.stderr
        assert requests == ["tools", ("PATCH", [1, 2]), ("DELETE", [1, 2]), ("POST", [1, 2])]


def test_private_error_routes_drop_untrusted_details(cli, admin_env):
    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            if self.path.endswith("&command=oauth+status"):
                catalog = self.forward().json()
                next(c for c in catalog["commands"] if c["operation_id"] == "oauth_status")["secret_output"] = True
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(catalog).encode())
                return
            if self.path.split("?")[0] not in ("/api/v1/workers/hub-credentials", "/api/v1/workers/events", "/api/v1/oauth/sessions/example/status"):
                return super().do_GET()
            self.send_response(400)
            self.end_headers()
            self.wfile.write(json.dumps({"code": "invalid_input", "message": "private-detail", "params": {"key": "private-detail"},
                                         "hint": "private-detail", "blockers": ["private-detail"], "field": "private-detail"}).encode())

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        for args in [("worker", "hub-credentials", "get"), ("worker", "events", "--wait"), ("oauth", "status", "example")]:
            response = cli(*args)
            assert response.returncode != 0 and not response.stdout
            assert json.loads(response.stderr)["code"] == "invalid_input"
            assert "private-detail" not in response.stderr


def test_read_only_secret_delivery_race_is_not_a_commit(cli, admin_env, tmp_path):
    dest = tmp_path / "oauth.json"

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            if self.path.endswith("&command=oauth+status"):
                catalog = self.forward().json()
                status = next(c for c in catalog["commands"] if c["operation_id"] == "oauth_status")
                assert status["secret_output"] is False
                # 另模拟声明为秘密输出的只读操作，保留文件发布竞争的覆盖。
                if secret:
                    status["secret_output"] = True
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(catalog).encode())
                return
            if self.path != "/api/v1/oauth/sessions/example/status":
                return super().do_GET()
            if secret:
                dest.write_text("other writer")
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"data":{"status":"pending"}}')

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        secret = False
        assert success(cli("oauth", "status", "example"))["data"] == {"status": "pending"}
        assert not dest.exists()
        secret = True
        result = cli("oauth", "status", "example", "--to-file", dest)
        rejected(result, 1)
        assert "--to-file" in result.stderr and "committed" not in result.stderr
        assert dest.read_text() == "other writer"
def test_server_can_require_approval_after_discovery(cli, admin_env, tmp_path):
    from tests.e2e.admin.test_stravia_cli_projects import _input, _issued
    from tests.common.helpers import http_request

    executions = []

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            response = self.forward()
            if not self.path.endswith("&command=api-key+reveal"):
                return self.reply(response)
            catalog = response.json()
            reveal = next(c for c in catalog["commands"] if c["operation_id"] == "api_key_reveal")
            reveal["guard"] = "direct"
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(catalog).encode())

        def do_POST(self):
            if "/reveal?" not in self.path:
                return super().do_POST()
            import requests
            executions.append((self.path, "x-stravia-approval" in self.headers))
            headers = {k: self.headers[k] for k in ("authorization", "x-stravia-approval") if k in self.headers}
            self.reply(requests.post(self.base + self.path, headers=headers, timeout=5))

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        key = _issued(cli, tmp_path, _input(tmp_path, {"name": "approval-after-discovery"}))
        dest = tmp_path / "revealed.json"
        with cli.running("api-key", "reveal", key["id"], "--to-file", dest) as process:
            prompt = process.stderr.readline()
            assert "/cli/authorize?approval=" in prompt
            approval = prompt.strip().split("?approval=")[1]
            url = admin_env["admin"] + "/api/v1/cli/v2/approvals/" + approval
            assert http_request("POST", url, {"approved": True}, admin_env["auth"])[0] == 204
            out, err = process.communicate(timeout=10)
            assert process.returncode == 0 and not out and key["key"] not in prompt + err
        path = f"/api/v1/api-keys/{key['id']}/reveal?project_id=default"
        assert executions == [(path, False), (path, True)]
        assert json.loads(dest.read_text())["data"]["key"] == key["key"]


def test_statistic_receipts_fail_closed_without_diagnostics(cli, admin_env):
    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            if self.path.startswith("/api/v1/cli/v2/catalog"):
                catalog = self.forward().json()
                if "paths" in catalog:
                    catalog["paths"].append("stats latency")
                catalog["commands"].append({
                    "operation_id": "host_latency", "command_path": ["stats", "latency"],
                    "method": "GET", "path_template": "/stats/latency", "guard": "direct", "secret_output": False,
                    "cli_auth_supported": True, "permissions": [{"resource": "stats", "action": "read"}], "params": [],
                })
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(catalog).encode())
                return
            if self.path == "/api/v1/stats/latency":
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"data":{"p50_ms":42}}')
                return
            if not self.path.startswith("/api/v1/stats/overview") or kind is None:
                return self.reply(self.forward())
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.end_headers()
            self.wfile.write(body)

    with loopback(Instance) as instance:
        kind = None
        authorize(cli, admin_env, instance=instance)
        assert success(cli("stats", "latency"))["data"] == {"p50_ms": 42}
        overview = success(cli("stats", "overview"))["data"]
        frame = b'data: ' + json.dumps({"data": overview}).encode() + b'\n\n'
        kind, body = "text/event-stream", frame + b'data: [DONE]\n\n'
        assert success(cli("stats", "overview", "--wait"))["data"] == overview
        for kind, body in [
            ("application/json", b'{}'),
            ("application/json", b'{"data":{}}'),
            ("application/json", b'{"data":[],"TaskError":{"message":"internal-diagnostic"}}'),
            ("application/json", b'{"code":"FAIL","message":"internal-diagnostic","commit_state":"none","retryable":false}'),
            ("text/event-stream", frame + b'event: error\ndata: [DONE]\n\n'),
            ("text/event-stream", b'event: error\ndata: {"message":"internal-diagnostic","commit_state":"unknown"}\n\n'),
            ("text/event-stream", b'event: progress\ndata: 50\n\n'),
        ]:
            result = cli("stats", "overview", "--wait")
            rejected(result, 1)
            assert "internal-diagnostic" not in result.stdout + result.stderr
            assert "commit_state" not in result.stderr


def test_incomplete_management_responses_and_model_confirmation(cli, admin_env):
    class Instance(Relay):
        base = admin_env["admin"]

        def do_PATCH(self):
            self.rfile.read(int(self.headers["Content-Length"]))
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"data":{"commit_state":"partial","provider_id":"source","session_id":"operation"}}')

        def do_POST(self):
            if not self.path.endswith("/account-hold/links"):
                return super().do_POST()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b'event: progress\ndata: 50\n\n')

    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        partial = piped(cli, '{}', "provider", "update-oauth", "source", "--input", "-", "--yes")
        rejected(partial, 7)
        assert all(word in partial.stderr for word in ("partial", "source", "operation", "Do not retry"))
        interrupted = cli("provider", "account-links", "source", "--wait")
        # account-links 是只读 POST；只有写入中断才报告提交状态不明。
        rejected(interrupted, 1)
        assert "unknown" not in interrupted.stderr and "Do not retry" not in interrupted.stderr
        for model in ("first", "second"):
            preview = cli("provider", "model-delete", "source", "--model-id", model)
            rejected(preview, 1)
            assert f"/providers/source/model?model_id={model}" in preview.stderr
