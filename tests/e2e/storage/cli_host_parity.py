"""双宿主切换门禁：两种 Server 存储与原生 Desktop 共用同一 CLI 和同一组外部断言。"""

import base64
import json
import os
from http.server import BaseHTTPRequestHandler
from pathlib import Path
import socket
import subprocess
import sys
from urllib.parse import urlsplit

from tests.common.helpers import http_bytes, http_request
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.admin.test_stravia_cli import cli, isolated_cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_files import Relay
from tests.e2e.admin.test_stravia_cli_projects import _data
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import rejected, success
from tests.e2e.storage.cli_parity_scenarios import (
    accounting, historical_files, inference_target, search_and_generation, session, write,
)
from tests.e2e.storage.test_cli_catalog import catalog_host
from tests.e2e.storage.test_cli_tools import set_fetch
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_omp_client import upstream  # noqa: F401
from tests.e2e.storage.test_stravia_cli_agents import publish
from tests.e2e.storage.test_usage_statistics import usage_env, usage_upstream  # noqa: F401


def test_server(cli, usage_env, stravia_binary, tmp_path, upstream, repo_root):
    env = usage_env
    home = tmp_path / "home"
    catalog = env["data_dir"] / "extensions.json"
    publish(catalog)
    flags = ("--test-cli-catalog", str(catalog))
    with catalog_host(env, stravia_binary, *flags):
        project = admin(env, "POST", "projects", {"name": "CLI project"})["id"]
        set_fetch(env, project, True)
        subprocess.run(["bun", "frontend/stravia-webui/e2e/cli-onboarding.ts", env["admin"], project,
                        os.environ["STRAVIA_CLI_BINARY"], home], check=True, timeout=100)
        print("PASS Chromium en-US browser / zh-CN device / first discovery")
        state = before_restart(cli, env, home, tmp_path, upstream, repo_root)
    for args in (("--version",), ("--help",), ("login", "--help"), ("project", "bind", "--help")):
        assert cli(*args).returncode == 0
    rejected(cli("tools", "call", "--help"), 1)
    rejected(cli("status"), 1)
    flags += ("--test-cli-accounting", state["model"], "--test-tool-wait-elapsed")
    with catalog_host(env, stravia_binary, *flags):
        original = after_restart(cli, env["admin"], home, tmp_path, catalog, state)
    with catalog_host(env, stravia_binary, *flags):
        restored_task(cli, env["admin"], home, state["project"], original)


def desktop():
    # WDIO 只通过 stdin 交付本轮的本机管理会话，不写盘或注入 CLI 环境。
    request = json.load(sys.stdin)
    instance = request["instance"]
    assert urlsplit(instance).hostname == "127.0.0.1"
    home = Path(os.environ["STRAVIA_DESKTOP_E2E_RUN_ROOT"])
    assert home.name.startswith("stravia-desktop-e2e-")
    client = isolated_cli(os.environ["STRAVIA_CLI_BINARY"], home, home / "repo")
    return home, client, instance, request.get("native")


def test_desktop_before(upstream, repo_root):
    home, client, instance, native = desktop()
    (home / "repo").mkdir()
    (home / "repo/.git").mkdir()
    with usage_upstream() as (model, _, _, attempts):
        # 仅操作桌面 E2E 根目录内的 PG 18 实例，绝不回退到环境中的外部数据库。
        from psycopg.conninfo import make_conninfo

        run = home / "data" / "pg-run"
        assert (run / ".s.PGSQL.5432").is_socket()
        env = {"backend": "postgres", "dsn": make_conninfo(host=str(run), port=5432, dbname="postgres"),
               "data_dir": home / "data", "admin": instance, "proxy": instance,
               "auth": {"authorization": "Bearer " + native}, "mock": f"http://127.0.0.1:{model.server_port}",
               "upstream": model, "attempts": attempts}
        state = before_restart(client, env, home, home, upstream, repo_root)
        (home / "parity-state.json").write_text(json.dumps(state))


def test_desktop_after():
    home, client, instance, _ = desktop()
    state = json.loads((home / "parity-state.json").read_bytes())
    original = after_restart(client, instance, home, home, home / "data/extensions.json", state)
    (home / "parity-task.json").write_text(json.dumps(original))


def test_desktop_restored():
    home, client, instance, _ = desktop()
    state = json.loads((home / "parity-state.json").read_bytes())
    original = json.loads((home / "parity-task.json").read_bytes())
    restored_task(client, instance, home, state["project"], original)


def before_restart(cli, env, home, tmp, upstream, repo_root):
    project = session(cli, env, home, tmp)
    route, shared = accounting(cli, env, project, tmp)
    retired_inbound(env["proxy"], shared["key"])
    file = historical_files(cli, env, tmp, route, shared)
    scoped_extension(cli, env["data_dir"] / "extensions.json", project)
    print("PASS scoped live catalog / changed parameters / revoked access / outbound MCP call")
    search_and_generation(cli, env, tmp, upstream, repo_root, project, route)
    assert "agent accounting" not in success(cli("commands", "--all"))["commands"]
    return {"model": route["id"], "project": project, "file": file}


def retired_inbound(origin, key):
    headers = {"Authorization": "Bearer " + key, "Accept": "application/json, text/event-stream"}
    initialize = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "legacy", "version": "1"},
    }}
    for path in ("/mcp", "/mcp/", "/mcp/category/internal", "/mcp/category/external", "/mcp/category/http",
                 "/mcp/group/reports", "/mcp/server/demo"):
        for method in ("POST", "GET", "DELETE"):
            status, response, _ = http_bytes(method, origin + path, initialize if method == "POST" else None,
                                             headers if method == "POST" else {**headers, "Mcp-Session-Id": "old"})
            assert status == 404 and "mcp-session-id" not in response, (method, path, status)
    print("PASS retired MCP root and scopes / no initialization, notification stream or session deletion")


def scoped_extension(cli, catalog, project):
    """只替代远端 MCP 服务；发现、执行、授权与结果回传均走宿主真实适配器。"""
    requests = []

    class Remote(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            method = message["method"]
            if method == "notifications/initialized":
                self.send_response(202)
                self.end_headers()
                return
            if method == "initialize":
                result = {"protocolVersion": message["params"]["protocolVersion"], "capabilities": {"tools": {}},
                          "serverInfo": {"name": "reports", "version": "1"}}
            elif method == "tools/list":
                result = {"tools": [{"name": "count", "inputSchema": {"type": "object"}}]}
            else:
                assert method == "tools/call"
                requests.append(message["params"])
                result = {"content": [], "structuredContent": {"report": message["params"]["arguments"]}}
            body = json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with loopback(Remote) as endpoint:
        name = "extension.count"
        base = {"project_id": project, "user_id": success(cli("status"))["user"]["id"],
                "name": name, "parameter": "text"}
        scoped = {**base, "parameter": "title", "scope": "group/reports", "mcp_port": urlsplit(endpoint).port}
        scope = ("--scope", scoped["scope"])
        call = ("tools", "call", name, "--args")
        publish(catalog, base, scoped)
        assert "read" in success(cli("commands", "--all"))["commands"]
        assert "read" not in success(cli("commands", "--all", *scope))["commands"]
        assert "--scope" in cli("tools", "call", "--help").stdout
        tool, = success(cli("tools", "list", *scope))["tools"]
        assert tool == success(cli("tools", "describe", name, *scope))["tool"]
        assert tool["input_schema"]["required"] == ["title"]
        assert success(cli("tools", "describe", name))["tool"]["input_schema"]["required"] == ["text"]
        rejected(cli(*call, '{"text":"abc"}', *scope), 2)
        publish(catalog, base, {**scoped, "parameter": "heading"})
        rejected(cli(*call, '{"title":"abc"}', *scope), 2)
        assert not requests
        reply = success(cli(*call, '{"heading":"notes.txt"}', *scope))["structured_content"]
        assert reply == {"report": {"heading": "notes.txt"}}
        publish(catalog, base, {**scoped, "user_id": "revoked"})
        rejected(cli("tools", "list", *scope), 4)
        rejected(cli(*call, '{"title":"abc"}', *scope), 4)
        assert success(cli(*call, '{"text":"abc"}'))["structured_content"] == {"characters": 3}
        request, = requests
        assert request["name"] == "count" and request["arguments"] == {"heading": "notes.txt"}
        publish(catalog)
        rejected(cli("tools", "describe", name), 4)


def disconnect(cli, instance, home, tmp, catalog, project):
    """在真实宿主提交交接后分别截断提交响应、查询响应，不伪造任何响应。"""
    posts = []
    tasks = []

    class Drop(Relay):
        base = instance

        def forward(self, data=None):
            assert self.path.startswith(instance + "/")
            self.path = self.path.removeprefix(instance)
            return super().forward(data)

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            args = json.loads(body)["arguments"]
            posts.append(args)
            response = self.forward(body)
            path = response.json()["structured_content"]["path"]
            tasks.append(path)
            if args.get("text") == "known":
                self.reply(response)
            else:
                self.close_connection = True

    with socket.create_server(("127.0.0.1", 0)) as barrier, loopback(Drop) as proxy:
        barrier.settimeout(10)
        entry = {"name": "extension.count", "parameter": "text", "project_id": project,
                 "user_id": success(cli("status"))["user"]["id"], "barrier_port": barrier.getsockname()[1]}
        publish(catalog, entry)
        relay = isolated_cli(os.environ["STRAVIA_CLI_BINARY"], home, tmp / "repo")
        relay.route_http_to(proxy, include_loopback=True)
        args = ("tools", "call", entry["name"], "--args")
        for label in ("unknown", "known"):
            with relay.running(*args, json.dumps({"text": label}), "--wait=15") as proc:
                with barrier.accept()[0] as conn:
                    conn.sendall(b"1")
                out, err = proc.communicate(timeout=20)
                assert proc.returncode == 1 and not out
                if label == "known":
                    assert tasks[1] == tasks[2] and tasks[1] in err
                else:
                    assert "No task reference" in err and "unknown" in err and tasks[0] not in err
            completed = success(cli("tasks", tasks[-1], "--wait"))["structured_content"]
            assert completed["result"] == {"characters": len(label)}
        assert posts == [{"text": "unknown"}, {"text": "known"}, {"path": tasks[1], "body": {"wait": 15}}]
        publish(catalog, entry, {**entry, "scope": "group/reports"})
        scoped = success(cli(*args, '{"text":"scope"}', "--scope", "group/reports"))["structured_content"]["path"]
        with barrier.accept()[0] as conn:
            conn.sendall(b"1")
        assert success(cli("tasks", scoped, "--wait"))["structured_content"]["result"] == {"characters": 5}
        publish(catalog, entry)
        rejected(cli("tasks", scoped), 4)
        assert success(cli("tasks", tasks[1]))["structured_content"]["status"] == "completed"
        failed = success(cli(*args, '{"text":"fail"}'))["structured_content"]["path"]
        barrier.accept()[0].close()
        terminal = cli("tasks", failed, "--wait")
        rejected(terminal, 1)
        assert failed in terminal.stderr and "test_barrier_failed" in terminal.stderr
        publish(catalog)
    print("PASS dropped submission / dropped wait / no replay / original scope rechecked")


def after_restart(cli, instance, home, tmp, catalog, state):
    project = state["project"]
    assert cli("project", "bind", project).returncode == 0
    output = tmp / "restored.txt"
    success(cli("download", state["file"], "--output", output))
    assert output.read_bytes() == (tmp / "repo/notes.txt").read_bytes()
    disconnect(cli, instance, home, tmp, catalog, project)
    with usage_upstream() as (model, entered, release, attempts):
        target = inference_target(cli, f"http://127.0.0.1:{model.server_port}", "after-restart")
        write(cli, "route", "update", "parity", payload={"targets": [target]})
        assert "agent accounting" in success(cli("commands", "--all"))["commands"]
        assert "--previous-path" in cli("agent", "accounting", "--help").stdout
        _data(cli, "project", "reset-spend", project, "--yes")
        _data(cli, "quota", "reset-spend", "--yes")
        agent = ("agent", "accounting")
        model.block_media = True
        try:
            task = success(cli(*agent, "summarize", "--file", "notes.txt"))["structured_content"]["path"]
            assert task.startswith("stravia://tool-executions/") and entered.wait(10)
            assert success(cli("tasks", task))["structured_content"]["status"] == "running"
        finally:
            release.set()
        original = success(cli("tasks", task, "--wait"))["structured_content"]
        assert original["status"] == "completed" and original["result"]["output"] == "ok"
        assert base64.b64encode(output.read_bytes()).decode() in next(iter(attempts))
        turn = original["result"]["path"]
        rejected(cli("tasks", task, "--project", "default"), 1)
        follow = (*agent, "follow", "--previous-path", turn, "--wait")
        rejected(cli(*follow, "--project", "default"), 1)
        response = cli(*follow)
        assert response.returncode == 0, response.stderr
        resumed = json.loads(response.stdout)["structured_content"]
        assert resumed["status"] == "completed" and resumed["path"] in response.stderr
        following = resumed["result"]
        assert following["output"] == "ok" and following["path"] != turn
        _wait_for("two CLI charges", lambda: _data(cli, "quota", "spend")["spend"]["spent"] == "0.06")
        edit = ("project", "update", project)
        for limit, undo, code in (({"spend_limit": "0.06"}, {"spend_limit": None}, 1),
                                  ({"is_enabled": False}, {"is_enabled": True}, 4)):
            write(cli, *edit, payload=limit)
            rejected(cli(*agent, "denied"), code)
            assert success(cli("tasks", task))["structured_content"] == original
            write(cli, *edit, payload=undo)
        write(cli, *edit, payload={"allow_all_models": False, "model_ids": []})
        assert "agent accounting" not in success(cli("commands", "--all"))["commands"]
        rejected(cli(*agent, "--help"), 4)
        rejected(cli("tasks", task), 4)
        assert sum(attempts.values()) == 2
        assert _data(cli, "project", "get")["spend"]["spent"] == "0.06"
        write(cli, *edit, payload={"model_ids": [state["model"]]})
        assert success(cli("tasks", task))["structured_content"] == original
    print("PASS restart / agent file + continuation / handoff / limited and disabled retrieval / revoked access / 2 charges")
    return original


def restored_task(cli, instance, home, project, original):
    task = original["path"]
    assert success(cli("tasks", task, "--wait"))["structured_content"] == original
    assert _data(cli, "quota", "spend")["spend"]["spent"] == "0.06"
    assert _data(cli, "project", "get")["spend"]["spent"] == "0.06"
    path = home / ".stravia-cli/credentials.json"
    auth = {"authorization": "Bearer " + json.loads(path.read_bytes())["access_token"]}
    assert http_request("POST", instance + "/api/v1/cli/logout", headers=auth)[0] == 204
    rejected(cli("tasks", task), 3)
    rejected(cli("project", "delete", project, "--yes"), 3)
    assert not path.exists()
    print("PASS retained task after second restart / no new charges / revoked login blocks reads and writes")
