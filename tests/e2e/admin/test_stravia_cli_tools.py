"""Discover and use OAuth tools through the native client and isolated Server."""

import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from tests.common.helpers import save_setting
from tests.common.helpers import create_scoped_project, http_request
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.storage.test_cli_tools import set_fetch
from tests.e2e.storage.test_cost_and_billing import admin

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def success(result):
    assert result.returncode == 0 and not result.stderr, result.stderr
    return json.loads(result.stdout)


def rejected(result, code):
    assert result.returncode == code and not result.stdout and result.stderr, result


def test_offline_help_only_advertises_local_commands_and_online_discovery(cli):
    assert cli("--version").returncode == 0
    assert "stravia commands" in cli("--help").stdout
    assert "--yes" in cli("project", "bind", "--help").stdout
    rejected(cli("read", "--project="), 2)
    rejected(cli("read", "--json", "--text"), 2)
    for args in (("commands",), ("tools", "--help"), ("tools", "list"), ("project", "--help")):
        rejected(cli(*args), 3)


def test_live_catalog_selects_project_and_reflects_revocation(cli, admin_env, tmp_path):
    project = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    authorize(cli, admin_env)
    assert cli("init", "--project", project, "--no-key").returncode == 0
    files, = success(cli("tools", "list"))["tools"]
    assert files["name"] == "StraviaRead" and ":download" in files["description"]
    assert "HTTP(S)" not in files["description"]
    assert "HTTP(S)" not in cli("read", "--help").stdout
    set_fetch(admin_env, project, True)
    assert "HTTP(S)" in cli("read", "--help").stdout
    listing = success(cli("tools", "list"))
    assert listing["instance"] == admin_env["admin"] and listing["project_id"] == project
    tool, = listing["tools"]
    assert tool["name"] == "StraviaRead" and "HTTP(S)" in tool["description"] and "next_path" in tool["description"]
    info = success(cli("tools", "describe", "StraviaRead"))
    assert info["project_id"] == project and info["tool"] == tool
    assert info["tool"]["input_schema"]["required"] == ["path"]
    assert success(cli("tools", "list", "--project", "default"))["tools"] == [files]
    set_fetch(admin_env, project, False)
    assert "HTTP(S)" not in cli("read", "--help").stdout
    assert success(cli("tools", "list"))["tools"] == [files]
    assert success(cli("tools", "describe", "StraviaRead"))["tool"] == files


ARTICLE = "http://article.example.org/lines"
LINES = [f"line {index} 文章\n" for index in range(1, 221)]


@pytest.fixture
def web(cli, admin_env):
    project = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    set_fetch(admin_env, project, True)
    authorize(cli, admin_env, project)
    requests = []

    class Proxy(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            body = "".join(LINES).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        try:
            status, saved = save_setting(admin_env["admin"] + "/api/v1/settings/outbound_proxy", {"proxies": [{"id": "fixture", "name": "Fixture",
                                                 "url": f"http://127.0.0.1:{proxy.server_port}"}]}, admin_env["auth"])
            assert status == 200 and saved["data"]["setting"]["key"] == "outbound_proxy", saved
            admin(admin_env, "PUT", "web-access/settings", {
                "search_provider_ids": [], "fetch_provider_ids": [], "fetch_proxy_mode": "fixture",
            })
            yield project, requests
        finally:
            proxy.shutdown()
            thread.join()


def call(path):
    return "tools", "call", "StraviaRead", "--args", json.dumps({"path": path})


def test_read_ranges_and_continue_without_refetch_after_generic_call(cli, web, admin_env):
    project, requests = web
    assert "--args" in cli("tools", "call", "--help").stdout
    assert "next_path" in cli("read", "--help").stdout
    first = success(cli(*call(ARTICLE + ":2-101,111-219")))
    assert first["instance"] == admin_env["admin"] and first["project_id"] == project
    page = first["structured_content"]
    assert page["content"] == "".join(LINES[1:101] + LINES[110:210]) and page["has_more"]
    last = success(cli("read", page["next_path"]))
    assert last["project_id"] == project and last["instance"] == first["instance"]
    assert last["structured_content"]["content"] == "".join(LINES[210:219])
    assert not last["structured_content"]["has_more"]
    assert success(cli(*call(page["next_path"]))) == last
    assert success(cli("read", page["read_path"] + ":-1"))["structured_content"]["content"] == LINES[-1]
    assert success(cli("read", ARTICLE + ":1+2"))["structured_content"]["content"] == "".join(LINES[:2])
    assert admin(admin_env, "GET", "api-keys")["items"] == []
    set_fetch(admin_env, project, False)
    for path in (ARTICLE, page["next_path"]):
        rejected(cli("read", path), 4)
        rejected(cli(*call(path)), 4)
    assert requests == [ARTICLE, ARTICLE]


def test_preferences_override_one_item_at_a_time_but_not_project_policy(cli, web, admin_env, tmp_path):
    project, requests = web
    global_config = tmp_path / "home/.stravia-cli/config.toml"
    local = global_config
    global_config.write_text('[tools]\nweb_fetch = false\n"extension.example" = false\nsearch = false\n')
    files, = success(cli("tools", "list"))["tools"]
    assert "HTTP(S)" not in files["description"] and ":download" in files["description"]
    assert "tool-executions" in files["description"] and "wait" in files["input_schema"]["properties"]["body"]["properties"]
    assert success(cli("tools", "describe", "StraviaRead"))["tool"] == files
    local_file = tmp_path / "repo/notes.txt"
    local_file.write_bytes(b"private text")
    page = success(cli("read", "--file", local_file))["structured_content"]
    assert success(cli(*call(page["read_path"])))["structured_content"]["content"] == "private text"
    task = cli("read", "stravia://tool-executions/" + "a" * 28)
    rejected(task, 1)
    assert "execution_unavailable" in task.stderr
    for command in (("read", ARTICLE), call(ARTICLE),
                    ("tools", "call", "extension.example", "--args", "{}")):
        result = cli(*command)
        rejected(result, 4)
        assert "locally" in result.stderr
    assert requests == []
    local.write_text('[tools]\nweb_fetch = true\nsearch = false\n"extension.example" = false\n')
    tool, = success(cli("tools", "list"))["tools"]
    assert success(cli("tools", "describe", "StraviaRead"))["tool"] == tool
    webpage = success(cli("read", ARTICLE + ":1+1"))["structured_content"]
    assert webpage["content"] == LINES[0]
    assert success(cli(*call(ARTICLE + ":2+1")))["structured_content"]["content"] == LINES[1]
    assert "locally" in cli("tools", "describe", "extension.example").stderr
    global_config.write_text("[tools]\nStraviaRead = false\n")
    assert success(cli("tools", "list"))["tools"] == []
    rejected(cli("read", ARTICLE), 4)
    rejected(cli("tools", "describe", "StraviaRead"), 4)
    rejected(cli("read", "--file", local_file), 4)
    rejected(cli(*call(page["read_path"])), 4)
    global_config.write_text("[tools]\nweb_fetch = true\n")
    local.write_text("[tools]\nweb_fetch = false\n")
    rejected(cli("read", ARTICLE), 4)
    rejected(cli(*call(ARTICLE)), 4)
    rejected(cli("read", webpage["read_path"]), 4)
    rejected(cli(*call(webpage["read_path"] + ":download")), 4)
    assert success(cli("read", page["read_path"]))["structured_content"]["content"] == "private text"
    local.write_text("[tools]\nweb_fetch = true\n")
    set_fetch(admin_env, project, False)
    files, = success(cli("tools", "list"))["tools"]
    assert "HTTP(S)" not in files["description"] and ":download" in files["description"]
    assert success(cli("tools", "describe", "StraviaRead"))["tool"] == files
    rejected(cli("read", ARTICLE), 4)
    rejected(cli(*call(ARTICLE)), 4)
    assert requests == [ARTICLE, ARTICLE]
    for bad in ('project_id = "default"', '[tools]\nweb_fetch = "sensitive-value"', "#" * 65537):
        global_config.write_text(bad)
        result = cli("tools", "list")
        rejected(result, 1)
        assert "config.toml" in result.stderr and "sensitive-value" not in result.stderr
    assert success(cli("status"))["project"]["id"] == project
    assert success(cli("logout"))["logged_out"] is True


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
def test_tools_terminal_and_pipe_preserve_page_text_and_references(cli, web, admin_env):
    project, requests = web
    page = success(cli("read", ARTICLE))["structured_content"]
    path = page["read_path"] + ":1-2"
    text = cli.terminal("read", path)
    assert text == cli("--text", *call(path)).stdout
    assert admin_env["admin"] in text and project in text
    assert "".join(LINES[:2]) in text and page["read_path"] in text
    assert page["next_path"] in cli("read", page["read_path"], "--text").stdout
    for args in (("tools", "list"), ("tools", "describe", "StraviaRead"), call(path), ("read", path)):
        piped = success(cli(*args))
        assert piped == success(cli(*args, "--json")) == json.loads(cli.terminal(*args, "--json"))
        terminal = cli.terminal(*args)
        assert not terminal.startswith("{") and project in terminal
        assert terminal == cli(*args, "--text").stdout == cli.terminal(*args, "--text")
    assert requests == [ARTICLE]


def test_invalid_input_and_stale_project_do_not_fetch_fall_back_or_charge(cli, web, admin_env, tmp_path):
    project, requests = web
    local = tmp_path / "repo/report.txt"
    local.write_text("private local text")
    for args in ("[]", "{", "null", '{"path":42}', json.dumps({"path": ARTICLE, "body": "secret-value"})):
        error = cli("tools", "call", "StraviaRead", "--args", args)
        rejected(error, 2)
        assert "secret-value" not in error.stderr
    for path in (str(local), "./report.txt", ARTICLE + ":raw:raw", ARTICLE + ":1-2:2-3"):
        for command in (("read", path), call(path)):
            result = cli(*command)
            rejected(result, 2)
            assert "private local text" not in result.stderr
    rejected(cli("tools", "call", "..", "--args", "{}"), 2)
    error = cli("read", "http://127.0.0.1/")
    rejected(error, 1)
    assert "read_failed" in error.stderr
    stale = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    assert cli("init", "--project", stale, "--no-key").returncode == 0
    admin(admin_env, "DELETE", "projects/" + stale)
    config = tmp_path / "home/.stravia-cli/config.toml"
    for command in (("read", ARTICLE), call(ARTICLE)):
        rejected(cli(*command), 4)
        rejected(cli(*command, "--project", "missing"), 4)
    config.write_text("[broken")
    rejected(cli(*call(ARTICLE), "--project", project), 1)
    assert requests == []
    for resource in ("user-quota/spend", "projects/" + project, "projects/default"):
        assert admin(admin_env, "GET", resource)["spend"]["spent"] == "0"
