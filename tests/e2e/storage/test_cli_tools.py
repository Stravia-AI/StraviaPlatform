"""OAuth discovery, result retrieval and root accounting against an isolated server."""

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from tests.common.helpers import save_setting
from tests.common.helpers import create_scoped_project, http_request
from tests.e2e.admin.test_cli_oauth import approve, exchange
from tests.e2e.admin.test_observations import _finished_detail, _forest, _wait_for
from tests.e2e.admin.test_stravia_cli import authorize, cli as native_cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_projects import _data
from tests.e2e.storage.test_cost_and_billing import admin, fetch_row, key_reader
from tests.e2e.storage.test_usage_statistics import stats, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def set_fetch(env, project, enabled):
    payload = {"mode": "inherit"} if enabled is None else {"mode": "override", "config": {"enabled": enabled}}
    return admin(env, "PUT", f"projects/{project}/features/web-fetch", payload)


def test_project_can_enable_cli_fetch_without_search_or_models(usage_env):
    project = create_scoped_project(usage_env["admin"], usage_env["auth"], [])
    path = f"projects/{project}/capabilities"
    initial = admin(usage_env, "GET", path)
    assert initial["web_fetch"]["mode"] == "inherit"
    assert initial["web_fetch"]["effective"]["enabled"] is False
    set_fetch(usage_env, project, True)
    updated = admin(usage_env, "GET", path)
    assert updated["web_fetch"]["effective"]["enabled"] is True
    assert updated["web_search"] == initial["web_search"]
    assert admin(usage_env, "GET", "projects/default/capabilities")["web_fetch"]["effective"]["enabled"] is False
    assert set_fetch(usage_env, project, None)["web_fetch"] == initial["web_fetch"]


def login(env, project="default"):
    response = exchange(env["admin"], approve(env["admin"], env["auth"], project))
    assert response.status_code == 200
    return {"authorization": "Bearer " + response.json()["access_token"]}


def cli_runs(env):
    return fetch_row(env, "SELECT COUNT(*) FROM inference_run_observations WHERE ingress_protocol='cli'")[0]


def tools(env, project):
    return f"{env['admin']}/api/v1/cli/projects/{project}/tools"


def call(url, headers, **arguments):
    return http_request("POST", url + "/StraviaRead", {"arguments": arguments}, headers)


def test_cli_directory_requires_current_grant_project_and_fetch_permission(usage_env):
    env = usage_env
    project = create_scoped_project(env["admin"], env["auth"], [])
    url = tools(env, project)
    cli = login(env)
    key = admin(env, "POST", "api-keys", {"name": "model", "project_id": "default"})
    for denied in ({}, env["auth"], {"authorization": "Bearer invalid-project-key"}):
        for path in (url, url + "/StraviaRead"):
            assert http_request("GET", path, headers=denied)[0] == 401
        assert call(url, denied, path="stravia://history/")[0] == 401
    cross_project = {"authorization": "Bearer " + key["key"]}
    for status, error in (http_request("GET", url, headers=cross_project),
                          http_request("GET", url + "/StraviaRead", headers=cross_project),
                          call(url, cross_project, path="stravia://history/")):
        assert status == 403 and error["code"] == "project_key_mismatch"
    status, info = http_request("GET", url + "/StraviaRead", headers=cli)
    assert status == 200 and "stravia://history/" in info["tool"]["description"]
    assert "HTTP(S)" not in info["tool"]["description"]
    assert ":download" in info["tool"]["description"]
    set_fetch(env, project, True)
    status, listing = http_request("GET", url, headers=cli)
    assert status == 200 and listing["project_id"] == project
    assert [tool["name"] for tool in listing["tools"]] == ["StraviaRead"]
    status, info = http_request("GET", url + "/StraviaRead", headers=cli)
    assert status == 200 and info["project_id"] == project
    assert info["tool"]["input_schema"]["required"] == ["path"]
    assert "next_path" in info["tool"]["description"] and "stravia://search" not in info["tool"]["description"]
    assert http_request("POST", url + "/StraviaGenerate", {"arguments": {}}, cli)[0] == 403
    assert call(url, cli, path="stravia://search", body={"question": "q"})[0] == 403
    for args in ({"path": "stravia://history/:download"},
                 {"path": "file:///home/private"}, {"path": "https://example.org/", "body": {"question": "q"}},
                 {"path": "https://example.org/:download"}, {"path": 1}):
        assert call(url, cli, **args)[0] == 400
    set_fetch(env, project, False)
    assert "HTTP(S)" not in http_request("GET", url + "/StraviaRead", headers=cli)[1]["tool"]["description"]
    assert call(url, cli, path="stravia://history/")[1]["is_error"] is False
    assert call(url, cli, path="http://127.0.0.1/")[0] == 403
    set_fetch(env, project, True)
    admin(env, "PATCH", "projects/" + project, {"is_enabled": False})
    assert call(url, cli, path="http://127.0.0.1/")[0] == 403
    admin(env, "DELETE", "projects/" + project)
    assert http_request("GET", url, headers=cli)[0] == 403
    assert call(url, cli, path="http://127.0.0.1/")[0] == 403
    assert http_request("POST", env["admin"] + "/api/v1/cli/logout", headers=cli)[0] == 204
    assert call(tools(env, "default"), cli, path="http://127.0.0.1/")[0] == 401


def assert_tool_error(result, status, code):
    actual, error = result
    assert actual == status and error["error"] == error["code"] == code
    assert set(error) == {"error", "code", "message", "hint", "params", "retryable"}
    assert isinstance(error["message"], str) and error["message"]
    assert isinstance(error["hint"], str) and error["hint"] and error["params"] == {}
    assert error["retryable"] is (status == 503 or code.endswith("_rpm_limit"))
    if status == 503:
        assert error["message"] == "Tool execution unavailable."
        assert error["hint"] == "Check the tool status before retrying."


def assert_limit(result, code):
    assert_tool_error(result, 429, code)


def test_cli_and_personal_key_share_root_admission_across_projects(usage_env):
    from tests.e2e.admin.test_observations import _create_route, _proxy

    env = usage_env
    route, first = _create_route(env, "cli-rpm")
    project = create_scoped_project(env["admin"], env["auth"], [route])
    shared = admin(env, "POST", "api-keys", {"name": "shared", "project_id": project, "ownership": "shared"})
    set_fetch(env, project, True)
    cli = login(env)
    url = tools(env, project)
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 1})
    admin(env, "PATCH", f"projects/{project}", {"rpm_limit": 2})
    assert http_request("GET", url, headers=cli)[0] == 200
    assert http_request("GET", url + "/StraviaRead", headers=cli)[0] == 200
    # 被内置抓取器拒绝的本地地址仍是一次新执行，不依赖外部网络。
    assert call(url, cli, path="http://127.0.0.1/")[0] == 200
    assert_limit(call(url, cli, path="http://127.0.0.1/"), "user_rpm_limit")
    status, error = _proxy(env, first, "cli-rpm", [{"role": "user", "content": "personal"}])
    assert status == 429 and error["error"]["type"] == "STRAVIA_USER_RPM_LIMIT"
    assert _proxy(env, shared["key"], "cli-rpm", [{"role": "user", "content": "shared"}])[0] == 200
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 2})
    assert_limit(call(url, cli, path="http://127.0.0.1/"), "project_rpm_limit")
    assert _proxy(env, first, "cli-rpm", [{"role": "user", "content": "personal"}])[0] == 200
    assert env["attempts"] == {"shared": 1, "personal": 1}
    user = admin(env, "GET", "user-quota/spend")["user_id"]
    expected = {("cli", user), ("personal_key", user), ("shared_key", None)}
    _wait_for("three distinct usage sources", lambda: {
        (row["usage_source"], row["owner_user_id"]) for row in stats(env, "sources") if row["request_count"] == 1
    } == expected)
    assert {(row["usage_source"], row.get("owner_user_id")) for root in _forest(env)["roots"]
            for row in root["interactions"]} == expected
    assert {row["usage_source"] for row in stats(env, "sources", project_id=project)} == {"cli", "shared_key"}
    assert len(stats(env, "api-keys")) == 2


def test_paid_cli_tool_shares_user_limits_and_survives_restart(usage_env, stravia_binary, native_cli, tmp_path):
    from contextlib import ExitStack
    from tests.e2e.admin.test_observations import _proxy
    from tests.e2e.storage.test_usage_statistics import _run_sql
    from tests.common.helpers import WebSession, find_free_port, start_stravia_server, stop_stravia_server, wait_until_ready
    from tests.e2e.storage.test_cost_and_billing import call as key_call, money, priced_route, wait_spent

    env = usage_env
    with ExitStack() as cleanup:
        _, route, key = priced_route(env, "cli-paid", spend_limit="0.02",
                                     billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
        first = key["project_id"]
        second = create_scoped_project(env["admin"], env["auth"], [route["id"]])
        shared = admin(env, "POST", "api-keys", {"name": "shared", "ownership": "shared", "project_id": first})
        user = "user-quota/spend"
        project = f"projects/{second}"
        owner = admin(env, "PUT", user, {"spend_limit": "0.04"})["user_id"]
        admin(env, "PATCH", project, {"spend_limit": "0.02"})
        def restart():
            stop_stravia_server(env["process"], [])
            base = f"http://127.0.0.1:{find_free_port()}"
            process, logs = start_stravia_server(stravia_binary=stravia_binary, args=[
                "--data-dir", str(env["data_dir"]), "--host", "127.0.0.1", "--port", base.rsplit(":", 1)[1],
                *env["storage_runtime"]["server_args"](env["backend"]), "--test-cli-accounting", route["id"],
            ])
            cleanup.callback(stop_stravia_server, process, logs)
            wait_until_ready(base + "/readyz")
            session = WebSession(base)
            assert session.request("POST", "/api/v1/auth/login", {
                "username": "admin", "password": "correct horse battery staple",
            })[0] == 200
            env.update(admin=base, proxy=base, auth=session.auth_headers(), process=process)

        restart()
        cli = login(env)

        def paid(target):
            return http_request("POST", tools(env, target) + "/agent_accounting",
                                {"arguments": {"prompt": "known", "artifacts": []}}, cli, timeout=60)

        def spent(path):
            return admin(env, "GET", path)["spend"]["spent"]

        key_call(env, key, route)
        wait_spent(env, key, "0.02")
        authorize(native_cli, env, second)
        result = native_cli("tools", "call", "agent_accounting", "--args", '{"prompt":"known","artifacts":[]}')
        assert result.returncode == 0 and not json.loads(result.stdout)["is_error"], result.stderr
        _wait_for("paid CLI attempt", lambda: spent(user) == "0.04")
        assert spent(project) == "0.02"
        assert_limit(paid(first), "user_spend_limit")
        assert_limit(paid(second), "project_spend_limit")
        assert http_request("GET", tools(env, second) + "/agent_accounting", headers=cli)[0] == 200
        key_call(env, shared, route)
        wait_spent(env, shared, "0.02")
        assert spent(user) == "0.04"
        admin(env, "POST", f"api-keys/{key['id']}/spend/reset")
        admin(env, "POST", project + "/spend/reset")
        assert_limit(paid(second), "user_spend_limit")
        admin(env, "POST", user + "/reset")
        assert paid(second)[0] == 200
        _wait_for("project charged again", lambda: spent(project) == "0.02")
        admin(env, "POST", user + "/reset")
        assert_limit(paid(second), "project_spend_limit")
        assert paid(first)[0] == 200
        _wait_for("CLI charged in first project", lambda: spent(user) == "0.02")
        assert sum(env["attempts"].values()) == 5
        assert spent(f"projects/{first}") == "0.06" and spent(f"api-keys/{key['id']}") == "0"

        # 计费尝试可能先于根请求终态落盘；在同一份完整快照上比较两个接口及重启后的统计。
        def settled_sources():
            sources = stats(env, "sources")
            return sources if any(row["usage_source"] == "cli" and row["request_count"] == 3 for row in sources) else None

        sources = _wait_for("three CLI root requests recorded", settled_sources)
        reports = env["admin"] + "/api/v1/stats/sources"
        assert http_request("GET", reports + "?project_id=", headers=cli)[0] == 400
        assert http_request("GET", reports, headers=cli)[1]["data"] == sources
        assert http_request("GET", reports + "?project_id=" + second, headers=cli)[1]["data"] == stats(
            env, "sources", project_id=second,
        )
        rows = {row["usage_source"]: row for row in sources}
        assert rows["cli"]["owner_user_id"] == rows["personal_key"]["owner_user_id"] == owner
        assert rows["cli"]["request_count"] == 3 and rows["shared_key"]["owner_user_id"] is None
        money(rows["cli"]["billing"], "0.06", 3)
        money(rows["personal_key"]["billing"], "0.02", 1)
        money(rows["shared_key"]["billing"], "0.02", 1)
        money(stats(env, "sources", project_id=second)[0]["billing"], "0.04", 2)
        assert {row["api_key_id"] for row in stats(env, "api-keys")} == {key["id"], shared["id"]}
        money(stats(env)["billing"], "0.10", 5)
        # CLI 默认取登录项目；同一笔消费在来源、项目、密钥中可见，但不能跨视图相加。
        for view in ("overview", "sources", "api-keys", "series", "models"):
            assert _data(native_cli, "stats", view) == stats(env, view, project_id=second)
            assert _data(native_cli, "stats", view, "--project", first) == stats(env, view, project_id=first)
        assert _data(native_cli, "stats", "api-keys") == []
        assert native_cli("stats", "projects").returncode == 2
        assert native_cli("stats", "sources", "--global", "--project", first).returncode == 2
        assert native_cli("stats", "sources", "--project", "unknown").returncode == 4
        assert native_cli("init", "--project", "unknown", "--no-key").returncode == 4
        for view in ("overview", "sources", "api-keys", "projects", "providers", "workers"):
            assert _data(native_cli, "stats", view, "--global") == stats(env, view)
        money(_data(native_cli, "stats", "overview", "--global")["billing"], "0.10", 5)
        window = ("--start-at", "900000", "--end-at", "1800000")
        assert _data(native_cli, "stats", "sources", "--global", *window) == []
        assert sum(env["attempts"].values()) == 5
        restart()
        assert spent(user) == spent(project) == "0.02"
        assert stats(env, "sources") == sources
        assert_limit(paid(second), "project_spend_limit")
        assert sum(env["attempts"].values()) == 5

        # 仅推进用户周期。首笔 CLI 入账后，个人 Key 和 CLI 必须同时被用户上限拦下。
        authorize(native_cli, env, first)
        policy = {"type": "monthly", "day": 1, "timezone": "UTC",
                  "time": f"{(time.gmtime().tm_hour + 12) % 24:02}:00"}
        admin(env, "PUT", user, {"spend_limit": "0.02", "spend_reset_policy": policy})
        _run_sql(env, [("UPDATE spend_ledgers SET next_reset_at='epoch' WHERE owner_kind=3", ())])
        result = native_cli("tools", "call", "agent_accounting", "--args", '{"prompt":"known","artifacts":[]}')
        assert result.returncode == 0 and not json.loads(result.stdout)["is_error"], result.stderr
        _wait_for("first charge after rollover", lambda: spent(f"projects/{first}") == "0.08")
        assert spent(user) == "0.02" and spent(f"api-keys/{shared['id']}") == "0.02"
        assert_limit(paid(first), "user_spend_limit")
        status, error = _proxy(env, key["key"], route["model_id"], [{"role": "user", "content": "blocked"}])
        assert status == 429 and error["error"]["code"] == "user_spend_limit_reached"
        assert sum(env["attempts"].values()) == 6


def set_fetch_proxy(env, url):
    status, saved = save_setting(env["admin"] + "/api/v1/settings/outbound_proxy", {"proxies": [
        {"id": "fixture", "name": "Fixture", "url": url},
    ]}, env["auth"])
    assert status == 200 and saved["data"]["setting"]["key"] == "outbound_proxy", saved
    admin(env, "PUT", "web-access/settings", {
        "search_provider_ids": [], "fetch_provider_ids": [], "fetch_proxy_mode": "fixture",
    })


def test_cli_web_pages_are_private_and_survive_login(usage_env):
    env = usage_env
    base = env["admin"]
    project = create_scoped_project(base, env["auth"], [])
    for target in (project, "default"):
        set_fetch(env, target, True)
    url = tools(env, project)
    cli = login(env, project)
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 5})
    lines = [f"line {index} 中文\n" for index in range(1, 221)]
    requests = []

    class Proxy(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            self.send_response(200)
            if self.path.endswith("/article"):
                self.send_header("Content-Type", "text/html; charset=utf-8")
                body = b"<html><body><article><h1>News</h1><p>Free webpage content.</p></article></body></html>"
            elif self.path.endswith("/image"):
                self.send_header("Content-Type", "image/png")
                body = b"\x89PNG\r\n\x1a\n"
            else:
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                body = "".join(lines).encode()
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    origin = "http://article.example.org"
    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        try:
            set_fetch_proxy(env, f"http://127.0.0.1:{proxy.server_port}")
            status, result = call(url, cli, path=origin + "/article")
            assert status == 200 and result["project_id"] == project and not result["is_error"], result
            page = result["structured_content"]
            assert page["representation"] == "markdown" and "Free webpage content." in page["content"]
            assert "<article>" not in page["content"]
            assert call(url, cli, path=origin + "/image")[1]["is_error"] is True
            assert call(url, cli, path="http://127.0.0.1/")[1]["is_error"] is True
            status, result = call(url, cli, path=origin + "/lines:2-101,111-219")
            assert status == 200 and not result["is_error"], result
        finally:
            proxy.shutdown()
            thread.join()
    assert requests == [origin + "/article", origin + "/image", origin + "/lines"]
    first = result["structured_content"]
    assert first["content"] == "".join(lines[1:101] + lines[110:210])
    assert first["returned_ranges"][1]["end_line"] == 210 and first["has_more"]
    cursor = first["next_path"]
    assert admin(env, "GET", "api-keys")["items"] == []
    assert not env["attempts"]
    observed = _wait_for("completed CLI read", lambda: next((
        item for root in _forest(env, project_id=project)["roots"] for item in root["interactions"]
        if item["first_route_id"] == "StraviaRead" and item["status"] == "completed"
    ), None))
    assert observed["project_id"] == project
    user = http_request("GET", base + "/api/v1/cli/me", headers=cli)[1]["user"]["id"]
    binding = "%s" if env["backend"] == "postgres" else "?"
    attribution = fetch_row(env, "SELECT principal, api_key_id, project_id FROM interaction_observations WHERE id=" + binding,
                            (observed["id"],))
    assert attribution == (f"cli:{len(user.encode())}:{user}:{project}", None, project)
    detail = _wait_for("CLI observation", lambda: _finished_detail(env, observed["id"]))
    run, = detail["runs"]
    assert run["ingress_protocol"] == "cli" and run["status"] == "completed"
    assert not any(event["kind"] in ("model_turn_started", "target_attempt_started") for event in run["events"])
    event, = [event for event in run["events"] if event["kind"] == "platform_tool_finished"]
    diagnostics = event["payload"]["diagnostics"]
    assert diagnostics["fetch_stage"] == "stage1_builtin_http" and diagnostics["transferred_bytes"] > 0
    assert http_request("POST", base + "/api/v1/cli/logout", headers=cli)[0] == 204
    cli = login(env, project)
    status, other = call(tools(env, "default"), cli, path=cursor)
    assert status == 200 and other["is_error"] and "content" not in other["structured_content"]
    key = admin(env, "POST", "api-keys", {"name": "same owner", "project_id": project})
    auth = {"authorization": "Bearer " + key["key"]}
    assert call(url, {"authorization": "Bearer invalid-project-key"}, path=cursor)[0] == 401
    status, denied = call(tools(env, "default"), auth, path=cursor)
    assert status == 403 and denied["code"] == "project_key_mismatch"
    rejected = key_reader(env, key)(cursor)
    assert rejected == "Artifact is not available", rejected
    assert_limit(call(url, cli, path=origin + "/lines"), "user_rpm_limit")
    # 同一用户的个人 Key 调用也要过 RPM 准入，单独留出第六次调用验证游标隔离。
    assert_limit(call(url, auth, path=cursor), "user_rpm_limit")
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 6})
    status, other = call(url, auth, path=cursor)
    assert status == 200 and other["is_error"] is True
    assert "content" not in other["structured_content"] and lines[210] not in str(other)
    assert_limit(call(url, cli, path=origin + "/lines"), "user_rpm_limit")

    # 两次成功和两次失败的根请求异步落盘；单条已完成的观测不代表统计已齐。
    def settled_sources():
        sources = stats(env, "sources", project_id=project)
        return sources if any(row["usage_source"] == "cli" and row["request_count"] == 4 for row in sources) else None

    before = _wait_for("four CLI reads recorded in the project", settled_sources)
    assert call(url, cli, path=cursor)[1]["structured_content"]["content"] == "".join(lines[210:219])
    admin(env, "PATCH", "projects/" + project, {"is_enabled": False})
    status, result = call(url, cli, path=cursor)
    assert status == 200 and not result["is_error"], result
    last = result["structured_content"]
    assert last["content"] == "".join(lines[210:219]) and not last["has_more"]
    assert last["read_path"] == first["read_path"]
    assert call(url, cli, path=last["read_path"] + ":-1")[1]["structured_content"]["content"] == lines[-1]
    assert stats(env, "sources", project_id=project) == before
    set_fetch(env, project, False)
    assert call(url, cli, path=cursor)[0] == 403
