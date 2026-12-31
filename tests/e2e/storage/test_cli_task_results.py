"""CLI 工具执行交接由真实 Server 处理；回环代理只控制网页何时完成。"""

import base64
import http.client
import json
import socket
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from tests.common.helpers import save_setting
from tests.common.helpers import (
    WebSession, find_free_port, http_request, start_stravia_server, stop_stravia_server, wait_until_ready,
)
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.storage.test_cli_files import frame, send, submit
from tests.e2e.storage.test_cli_tools import assert_tool_error, call, cli_runs, login, set_fetch, tools
from tests.e2e.storage.test_cost_and_billing import admin, call as charge, fetch_row, money, priced_route, wait_spent
from tests.e2e.storage.test_tool_executions import HandoffController
from tests.e2e.storage.test_usage_statistics import PNG, _run_sql, stats, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]
ORIGIN = "http://article.example.org/"


@contextmanager
def restarted(env, binary, *extra):
    base = f"http://127.0.0.1:{find_free_port()}"
    args = ["--data-dir", str(env["data_dir"]), "--host", "127.0.0.1", "--port", base.rsplit(":", 1)[1],
            "--test-tool-wait-elapsed", *extra, *env["storage_runtime"]["server_args"](env["backend"])]
    process, logs = start_stravia_server(stravia_binary=binary, args=args)
    try:
        wait_until_ready(base + "/readyz")
        session = WebSession(base)
        status, _ = session.request("POST", "/api/v1/auth/login", {
            "username": "admin", "password": "correct horse battery staple",
        })
        assert status == 200
        yield {**env, "admin": base, "proxy": base, "auth": session.auth_headers(), "process": process}
    finally:
        stop_stravia_server(process, logs)


def configure_media_task(usage_env):
    _, route, key = priced_route(usage_env, "cli-background", input_modalities=("text", "image"),
                                 billing={"mode": "per_call", "amount": "0.03", "currency": "usd"})
    project = key["project_id"]
    image = f"projects/{project}/features/media-understanding/image"
    admin(usage_env, "DELETE", f"api-keys/{key['id']}")
    set_fetch(usage_env, project, False)
    enabled = {"mode": "override", "config": {
        "enabled": True, "model_id": route["id"], "thinking_level": "medium",
    }}
    admin(usage_env, "PUT", image, enabled)
    return project, image, enabled


@pytest.mark.usefixtures("enforce_instance_window")
def test_cli_media_continuation_authorizes_before_the_last_slot(usage_env):
    from tests.e2e.storage.test_instance_window import seed, window
    from tests.e2e.storage.test_omp_client import _png

    env = usage_env
    project, image, enabled = configure_media_task(env)
    url, cli = tools(env, project), login(env)
    seed(env, 9998)
    source, report = submit(url, cli, base64.b64decode(PNG), "image/png")
    query = {"path": report["path"], "body": {"question": "Compare", "attachments": [source]}}
    _wait_for("parent media Run", lambda: cli_runs(env) == 1)

    def rejected(status, code, count, runs):
        assert_tool_error(call(url, cli, **query), status, code)
        sql = ("SELECT COUNT(*) FROM rejected_request_observations WHERE ingress_protocol='cli' "
               "AND code={0} AND status_code={0}").format("%s" if env["backend"] == "postgres" else "?")
        if status == 503:
            sql += " AND failure_json IS NOT NULL"
        _wait_for(code, lambda: fetch_row(env, sql, (code, status))[0] == count)
        assert window(env, enforce=True)["total"] == 9998 + runs
        assert sum(env["attempts"].values()) == cli_runs(env) == runs

    # 父轮仍可查，仅中断活跃路由列表读取，不能把故障当作关闭模态或项目撤权。
    _run_sql(env, [("ALTER TABLE models RENAME COLUMN display_name TO offline_name", ())])
    try:
        rejected(503, "configuration_unavailable", 1, 1)
    finally:
        _run_sql(env, [("ALTER TABLE models RENAME COLUMN offline_name TO display_name", ())])
    admin(env, "PUT", image, {"mode": "inherit"})
    rejected(403, "authorization_failed", 1, 1)
    admin(env, "PUT", image, enabled)
    # 祖先的同一张图片会被去重；发送新图片，验证上游实际收到了本轮附件。
    data = _png(150)
    followup = {"path": report["path"], "body": {"question": "Compare", "attachments": [None]}}
    pointer = {"pointer": "/body/attachments/0", "mime_type": "image/png", "size": len(data)}
    response = send(url, cli, frame(followup, [pointer], data))
    result = response.json()
    assert response.status_code == 200 and not result["is_error"], result["structured_content"]
    assert result["structured_content"]["path"] != report["path"]
    assert result["files"][0]["path"] in result["structured_content"]["report"]["answer"]
    _wait_for("two media Runs", lambda: cli_runs(env) == 2)
    assert call(url, cli, **query)[0] == 429
    admin(env, "PUT", image, {"mode": "inherit"})
    rejected(403, "authorization_failed", 2, 2)
    hidden = call(tools(env, "default"), cli, **query)
    assert hidden[0] == 200 and hidden[1]["structured_content"]["error"]["message"] == "Turn unavailable"
    # 同一轮次的查库故障不能伪装成无权或满额。只修改隔离库，退出时恢复原列名。
    _run_sql(env, [("ALTER TABLE turn_nodes RENAME COLUMN kind TO offline_kind", ())])
    try:
        rejected(503, "turn_lookup_failed", 1, 2)
    finally:
        _run_sql(env, [("ALTER TABLE turn_nodes RENAME COLUMN offline_kind TO kind", ())])


@pytest.mark.usefixtures("count_only_instance_window")
def test_cli_media_report_cursor_uses_result_permissions(usage_env):
    from tests.e2e.storage.test_instance_window import window

    env = usage_env
    project, image, _ = configure_media_task(env)
    url, cli = tools(env, project), login(env)
    env["upstream"].media_answer_prefix = "Pixel.\n" * 200 + "Last page. "
    source, report = submit(url, cli, base64.b64decode(PNG), "image/png")
    cursor = report["pagination"]["next_path"]
    _wait_for("media charge", lambda: admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.03")
    admin(env, "PUT", "user-quota/spend", {"spend_limit": "0.03"})
    assert call(url, cli, path=source)[0] == 429
    assert "Last page." in call(url, cli, path=cursor)[1]["structured_content"]["content"]
    admin(env, "PATCH", f"projects/{project}", {"is_enabled": False})
    assert call(url, cli, path=source)[0] == 403
    assert "Last page." in call(url, cli, path=cursor)[1]["structured_content"]["content"]
    assert call(tools(env, "default"), cli, path=cursor)[1]["is_error"]
    admin(env, "PUT", image, {"mode": "inherit"})
    assert call(url, cli, path=cursor)[0] == 403
    assert sum(env["attempts"].values()) == window(env, enforce=False)["total"] == 1
    row, = stats(env, "sources", project_id=project)
    assert row["request_count"] == 1
    assert cli_runs(env) == 1


@pytest.mark.usefixtures("count_only_instance_window")
def test_cli_media_task_charges_once_and_rechecks_its_own_read_permission(usage_env, stravia_binary):
    from tests.e2e.storage.test_instance_window import window

    project, image, _ = configure_media_task(usage_env)
    stop_stravia_server(usage_env["process"], [])
    with restarted(usage_env, stravia_binary) as env:
        url, cli = tools(env, project), login(env)
        env["upstream"].block_media = True
        try:
            source, task = submit(url, cli, base64.b64decode(PNG), "image/png")
            path = task["path"]
            assert path.startswith("stravia://tool-executions/") and task["status"] in ("pending", "running")
            assert env["entered"].wait(10)
            assert call(url, cli, path=path)[1]["structured_content"]["status"] == "running"
            assert admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0"
            assert window(env, enforce=False)["total"] == 1
        finally:
            env["release"].set()
        status, result = call(url, cli, path=path, body={"wait": 30})
        assert status == 200 and not result["is_error"], result
        completed = result["structured_content"]
        assert completed["status"] == "completed" and completed["path"] == path
        assert completed["result"]["report"]["artifacts"] == [{"path": source}]
        assert window(env, enforce=False)["total"] == 1
        _wait_for("media charge", lambda: admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.03")
        owner = admin(env, "PUT", "user-quota/spend", {"spend_limit": "0.03"})["user_id"]
        assert call(url, cli, path=source)[0] == 429
        assert call(url, cli, path=path)[1] == result
        admin(env, "PATCH", f"projects/{project}", {"is_enabled": False})
        assert call(url, cli, path=path)[1] == result
        assert call(url, cli, path=source)[0] == 403
        admin(env, "PUT", image, {"mode": "inherit"})
        info = http_request("GET", url + "/StraviaRead", headers=cli)[1]["tool"]
        assert "stravia://tool-executions/" in info["description"] and "HTTP(S)" not in info["description"]
        assert set(info["input_schema"]["properties"]["body"]["properties"]) == {"wait"}
        assert call(url, cli, path=path)[0] == 403
        assert admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.03"
        assert admin(env, "GET", f"projects/{project}")["spend"]["spent"] == "0.03"
        row, = stats(env, "sources", project_id=project)
        assert (row["usage_source"], row["owner_user_id"], row["request_count"]) == ("cli", owner, 1)
        money(row["billing"], "0.03", 1)
        assert sum(env["attempts"].values()) == 1


@pytest.fixture
def pages(usage_env):
    entered = {name: threading.Event() for name in ("ok", "failure", "pending", "disconnect")}
    release = {name: threading.Event() for name in entered}
    requests = []

    class Proxy(BaseHTTPRequestHandler):
        def do_GET(self):
            name = self.path.removeprefix(ORIGIN)
            requests.append(name)
            entered[name].set()
            if name == "disconnect":
                self.connection.settimeout(15)
                if not self.connection.recv(1):
                    release[name].set()
                return
            if not release[name].wait(60) or name == "pending":
                return
            body = b"retained page"
            self.send_response(200 if name == "ok" else 404)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        try:
            env = usage_env
            status, saved = save_setting(env["admin"] + "/api/v1/settings/outbound_proxy", {"proxies": [{"id": "fixture", "name": "Fixture",
                                                 "url": f"http://127.0.0.1:{proxy.server_port}"}]}, env["auth"])
            assert status == 200 and saved["data"]["setting"]["key"] == "outbound_proxy"
            admin(env, "PUT", "web-access/settings", {
                "search_provider_ids": [], "fetch_provider_ids": [], "fetch_proxy_mode": "fixture",
            })
            yield entered, release, requests
        finally:
            for event in release.values():
                event.set()
            proxy.shutdown()
            thread.join()


def test_cli_disconnect_before_commit_does_not_hand_off(usage_env, stravia_binary, pages):
    entered, release, requests = pages
    set_fetch(usage_env, "default", True)
    stop_stravia_server(usage_env["process"], [])
    with HandoffController() as barrier:
        barrier.armed = True
        thread = threading.Thread(target=barrier.serve_forever, daemon=True)
        thread.start()
        try:
            with restarted(usage_env, stravia_binary, "--test-handoff-barrier", f"127.0.0.1:{barrier.server_address[1]}") as env:
                cli = login(env)
                url = tools(env, "default")
                connection = http.client.HTTPConnection(env["admin"].removeprefix("http://"), timeout=15)
                try:
                    connection.request("POST", url.removeprefix(env["admin"]) + "/StraviaRead",
                                       json.dumps({"arguments": {"path": ORIGIN + "disconnect"}}),
                                       {**cli, "Content-Type": "application/json"})
                    assert entered["disconnect"].wait(10)
                    task_id, commit, finished = barrier.entered.get(timeout=10)
                    connection.sock.shutdown(socket.SHUT_RDWR)
                finally:
                    connection.close()
                # 先观察本地请求已释放上游连接，再允许持久交接继续，避免用定时延迟猜测先后。
                assert release["disconnect"].wait(10)
                commit.set()
                assert finished.get(timeout=10) == b"\x00"
                task = call(url, cli, path="stravia://tool-executions/" + task_id, body={"wait": 10})[1]
                assert task["structured_content"]["status"] == "failed"
                assert task["structured_content"]["error"]["code"] == "cancelled"
                assert requests == ["disconnect"]
        finally:
            for event in barrier.releases:
                event.set()
            barrier.shutdown()
            thread.join()


def test_cli_task_results_survive_login_cleanup_and_restart(usage_env, stravia_binary, pages):
    entered, release, requests = pages
    _, route, key = priced_route(usage_env, "task-budget", billing={
        "mode": "per_call", "amount": "0.02", "currency": "usd",
    })
    project = key["project_id"]
    for target in (project, "default"):
        set_fetch(usage_env, target, True)
    stop_stravia_server(usage_env["process"], [])
    with restarted(usage_env, stravia_binary) as env:
        url = tools(env, project)
        cli = login(env, project)
        status, meta = http_request("GET", url + "/StraviaRead", headers=cli)
        assert status == 200
        assert "stravia://tool-executions/" in meta["tool"]["description"]
        assert "wait" in meta["tool"]["input_schema"]["properties"]["body"]["properties"]

        def start(name):
            status, answer = call(url, cli, path=ORIGIN + name)
            assert status == 200 and not answer["is_error"], answer
            task = answer["structured_content"]
            assert task["status"] in ("pending", "running") and task["path"].startswith("stravia://tool-executions/")
            assert entered[name].wait(10)
            return task["path"]

        path = start("ok")
        assert call(url, cli, path=path, body={"wait": 0})[1]["structured_content"] == {"path": path, "status": "running"}
        for invalid in ({"wait": -1}, {"wait": 0.5}, {"wait": "1"}, {"question": "new work"}):
            assert call(url, cli, path=path, body=invalid)[0] == 400
        assert http_request("POST", env["admin"] + "/api/v1/cli/logout", headers=cli)[0] == 204
        assert call(url, cli, path=path)[0] == 401
        cli = login(env, project)
        release["ok"].set()
        status, result = call(url, cli, path=path, body={"wait": 120})
        assert status == 200 and not result["is_error"], result
        completed = result["structured_content"]
        assert completed["path"] == path and completed["status"] == "completed"
        assert completed["result"]["content"] == "retained page"
        other = call(tools(env, "default"), cli, path=path)
        missing = "stravia://tool-executions/" + "z" * 28
        unknown = call(tools(env, "default"), cli, path=missing)
        assert other == unknown and other[0] == 200 and other[1]["is_error"]
        assert "retained page" not in json.dumps(other)
        assert call(url, {"authorization": "Bearer invalid-project-key"}, path=path)[0] == 401
        # 同项目 Key 与 OAuth 属于不同主体，不能区分他人的任务和不存在的任务。
        key_auth = {"authorization": "Bearer " + key["key"]}
        key_unknown = call(url, key_auth, path=missing)
        assert key_unknown[0] == 200 and key_unknown[1]["is_error"] is True
        assert key_unknown[1]["structured_content"] == {
            "error": {"code": "read_failed", "message": "Tool execution is unavailable"},
        }
        assert call(url, key_auth, path=path) == key_unknown

        failure = start("failure")
        release["failure"].set()
        status, failed = call(url, cli, path=failure, body={"wait": 120})
        assert status == 200 and not failed["is_error"]
        assert failed["structured_content"]["status"] == "failed" and failed["structured_content"]["error"]
        pending = start("pending")
        assert http_request("DELETE", env["admin"] + "/api/v1/observations/history", headers=env["auth"])[0] == 200
        assert call(url, cli, path=path)[1] == result
        assert call(url, cli, path=pending)[1]["structured_content"]["status"] == "running"

    with restarted(usage_env, stravia_binary) as env:
        url = tools(env, project)
        assert call(url, cli, path=path)[1] == result
        assert call(url, key_auth, path=path) == key_unknown
        assert call(url, cli, path=failure)[1] == failed
        interrupted = call(url, cli, path=pending)[1]
        assert not interrupted["is_error"] and interrupted["structured_content"]["status"] == "interrupted"
        assert interrupted["structured_content"]["error"]
        release["pending"].set()
        assert requests == ["ok", "failure", "pending"]

        charge(env, key, route)
        wait_spent(env, key, "0.02")
        for method, scope in (("PUT", "user-quota/spend"), ("PATCH", "projects/" + project)):
            admin(env, method, scope, {"spend_limit": "0.02"})
            assert call(url, cli, path=path)[1] == result
            assert call(url, cli, path=ORIGIN + "ok")[0] == 429
            admin(env, method, scope, {"spend_limit": None})
        admin(env, "PATCH", "projects/" + project, {"is_enabled": False})
        assert call(url, cli, path=path)[1] == result
        assert call(url, cli, path=ORIGIN + "ok")[0] == 403
        assert requests == ["ok", "failure", "pending"]
        set_fetch(env, project, False)
        assert call(url, cli, path=path)[0] == 403
        set_fetch(env, project, True)
        # 只移动隔离夹具的到期时刻，读取仍走 OAuth 和真实存储。
        binding = "%s" if env["backend"] == "postgres" else "?"
        _run_sql(env, [("UPDATE public_tool_executions SET expires_at='epoch' WHERE id=" + binding, (path.rsplit("/", 1)[1],))])
        assert call(url, cli, path=path)[1]["structured_content"] == unknown[1]["structured_content"]
        assert call(url, cli, path=failure)[1] == failed
