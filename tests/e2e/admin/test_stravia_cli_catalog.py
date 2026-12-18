"""A single installed CLI sees the instance's current declarations, not a packaged list."""

from copy import deepcopy
import json

import pytest

from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_files import Relay, piped
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import rejected, success

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def test_runtime_command_and_parameter_changes_without_reinstall(cli, admin_env, tmp_path):
    requests = []
    option = None

    class Instance(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            requests.append((self.command, self.path))
            response = self.forward()
            if self.path == "/api/v1/cli/commands":
                catalog = response.json()
                catalog.pop("tool_scope_help", None)
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(catalog).encode())
                return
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
        assert "notebook extract" not in success(cli("commands"))["commands"]
        # An instance without the scope declaration must not fall back.
        rejected(cli("tools", "list", "--scope", "group/reports"), 2)
        assert "--scope" not in cli("tools", "list", "--help").stdout
        for option in ("entry", "page"):
            requests.clear()
            assert "notebook extract" in success(cli("commands"))["commands"]
            help_text = cli("notebook", "extract", "--help").stdout
            assert "--" + option in help_text and "Reference to the selected page" in help_text
            assert "extract" in cli("help", "notebook").stdout
            if option == "page":
                rejected(cli("notebook", "extract", "--entry", ref), 2)
            assert all(method == "GET" and path in ("/api/v1/cli/me", "/api/v1/cli/commands",
                                                    "/api/v1/cli/projects/default/commands") for method, path in requests)
            result = success(cli("notebook", "extract", "--" + option, ref))
            assert result["structured_content"]["content"] == "saved page"
            assert [path for method, path in requests if method == "POST"] == ["/api/v1/cli/projects/default/tools/StraviaRead"]
        requests.clear()
        option = None
        rejected(cli("notebook", "extract", "--page", ref), 4)
        assert all(method == "GET" for method, _ in requests)
        (tmp_path / "repo/.stravia.toml").write_text("[broken")
        assert success(cli("runtime"))["project_id"] is None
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
            if self.path != "/api/v1/cli/commands":
                return self.reply(response)
            catalog = response.json()
            for name, route, scope in (("network", "projects/{id}/network", "project"),
                                       ("requests", "user-settings/requests", "global")):
                catalog["commands"].append({
                    "path": "configure " + name, "about": "Change " + name,
                    "action": {"kind": "admin", "method": "PUT", "route": route, "scope": scope},
                    "args": [{"kind": "input", "name": "input", "required": True, "help": "Change"}],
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
        assert admin(admin_env, "GET", f"projects/{project}/effective-config")["web_fetch"]["effective"]["enabled"]
        (tmp_path / "repo/.stravia.toml").write_text("[broken")
        _input(tmp_path, {"rpm_limit": 7})
        _data(cli, "configure", "requests", "--input", source, "--yes")
        assert admin(admin_env, "GET", "user-quota/rpm")["rpm_limit"] == 7
        assert writes == [f"/api/v1/cli/admin/projects/{project}/network", "/api/v1/cli/admin/user-settings/requests"]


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
        config = tmp_path / "repo/.stravia.toml"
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
            if self.path != "/api/v1/cli/commands":
                return super().do_GET()
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(invalid).encode())

        def do_POST(self):
            if self.path.endswith("/token"):
                return super().do_POST()
            requests.append(self.path)
            self.send_error(400)

    entry = {"path": "project create", "about": "Create", "args": [],
             "action": {"kind": "admin", "method": "POST", "route": "projects", "scope": "global"}}
    with loopback(Instance) as instance:
        authorize(cli, admin_env, instance=instance)
        assert "login" in cli("--help").stdout
        assert success(cli("status"))["project"]["id"] == "default"
        invalid_entries = [dict(entry, path=name) for name in ("login", "logout", "status", "project bind", "bad/name", "--yes", "help")]
        for route in ("../logout", "https://example.org", "projects?project_id=default", "%2e%2e", "/api/v1/setup"):
            invalid_entries.append(dict(entry, action=dict(entry["action"], route=route)))
        for name in ("yes", "project", "scope", "json", "input", "show-key", "output", "file"):
            invalid_entries.append(dict(entry, args=[{"name": name, "kind": "flag", "help": "Unsafe"}]))
        invalid_entries.extend([
            dict(entry, about="\x1b[31m"), dict(entry, action={"kind": "shell", "command": "false"}),
            dict(entry, action=dict(entry["action"], method="DELETE")),
            dict(entry, action=dict(entry["action"], route="projects/hardcoded/spend/reset")),
            dict(entry, action=dict(entry["action"], method="PUT", route="models/hardcoded")),
            dict(entry, action=dict(entry["action"], method="PUT", scope="project", route="projects/{id}")),
            dict(entry, action=dict(entry["action"], method="PUT", scope="project", route="projects/{id}/keys/hardcoded")),
            dict(entry, action=dict(entry["action"], scope="project", route="projects/{id}/spend/reset")),
            dict(entry, action=dict(entry["action"], method="DELETE", route="projects/hardcoded/{id}"),
                 args=[{"name": "id", "kind": "positional", "required": True, "help": "ID"}]),
            dict(entry, path="tools list"),
            dict(entry, args=[{"name": "input", "kind": "switch", "field": "ownership", "choices": ["shared", "personal"], "help": "Unsafe"}]),
            dict(entry, args=[{"kind": "input", "name": "input", "required": True, "help": "Input", "default": str(local)}]),
            dict(entry, output=str(destination)),
        ])
        for invalid in ([{"version": 1, "commands": [e]} for e in invalid_entries] + [
            {"version": 2, "commands": [entry]}, {"version": 1, "commands": [entry, deepcopy(entry)]},
            {"version": 1, "commands": [entry] * 513}, {"version": 1, "commands": [dict(entry, about="x" * (4 << 20))]},
        ]):
            requests.clear()
            result = cli("project", "create", "--yes")
            rejected(result, 1)
            assert "not for discovery" not in result.stderr and not destination.exists()
            assert requests == ["/api/v1/cli/me", "/api/v1/cli/commands"]
