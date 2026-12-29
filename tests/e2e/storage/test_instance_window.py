"""实例根额度：真实 HTTP、WS 与 CLI 共用同一个隔离数据库。"""
import json
import os
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor

import pytest

from tests.common.helpers import (
    WebSession, find_free_port, http_bytes, http_request, responses_websocket_completed,
    start_stravia_server, stop_stravia_server, wait_until_ready, websocket_read_json,
)
from tests.e2e.admin.test_observation_items import _websocket_connection, _websocket_send
from tests.e2e.admin.test_observations import _client_errors, _create_route, _proxy, _wait_for
from tests.e2e.storage.test_cli_task_results import restarted
from tests.e2e.storage.test_cli_tools import call, login, set_fetch, tools
from tests.e2e.storage.test_usage_statistics import _run_sql, stats, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def test_sqlite_invalid_instance_window_mode_creates_no_files(stravia_binary, tmp_path):
    root = tmp_path / "startup"
    root.mkdir()
    result = subprocess.run(
        [stravia_binary, "--data-dir", root / "data", "--host", "127.0.0.1", "--port", "0"],
        cwd=root, env={**os.environ, "STRAVIA_INSTANCE_WINDOW_MODE": "invalid"},
        capture_output=True, timeout=15,
    )
    assert result.returncode != 0 and b"STRAVIA_INSTANCE_WINDOW_MODE" in result.stderr
    assert not list(root.iterdir())


def window(env, *, enforce):
    status, data = http_request("GET", env["admin"] + "/api/v1/instance-window", headers=env["auth"])
    assert status == 200, data
    assert_window_snapshot(data, enforce=enforce)
    return data


def assert_window_snapshot(data, *, enforce):
    total = data["total"]
    assert type(total) is int and total >= 0
    release = data["earliest_release_at_ms"]
    if enforce:
        assert type(data["limit"]) is int and data["limit"] == 10000
        assert type(data["available"]) is int and data["available"] == max(0, data["limit"] - total)
        if total:
            assert type(release) is int and release > 0
        else:
            assert release is None
    else:
        assert data["limit"] is None and data["available"] is None and release is None


@pytest.mark.parametrize("enforce,limit,available,release", [(True, None, None, None), (False, 10000, 0, 1234)])
def test_window_snapshot_rejects_opposite_mode(enforce, limit, available, release):
    snapshot = {"total": 10000, "limit": limit, "available": available, "earliest_release_at_ms": release}
    with pytest.raises(AssertionError):
        assert_window_snapshot(snapshot, enforce=enforce)


def seed(env, count):
    start = int(time.time() * 1000) - 3600000
    _run_sql(env, [("""INSERT INTO instance_window_counts(instance_id,started_at,cumulative)
        SELECT value,to_timestamp(%s / 1000.0),2 FROM settings WHERE name='instance_id'
        UNION ALL SELECT value,to_timestamp(%s / 1000.0),%s FROM settings WHERE name='instance_id'""",
        (start, start + 1000, count))])
    return start + 86400000


@pytest.mark.usefixtures("enforce_instance_window")
def test_instance_window_last_slot_and_restart(usage_env, stravia_binary):
    env = usage_env
    assert window(env, enforce=True)["earliest_release_at_ms"] is None
    pairs = [(model, _create_route(env, model)[1]) for model in ("window-a", "window-b")]
    expires = seed(env, 9999)

    def send(pair, origin=None):
        model, key = pair
        return http_bytes("POST", (origin or env["proxy"]) + "/v1/chat/completions", {
            "model": model, "messages": [{"role": "user", "content": model}], "stream": True,
        }, {"Authorization": "Bearer " + key})

    def compete(peer):
        with ThreadPoolExecutor(max_workers=2) as executor:
            return sorted(executor.map(send, pairs, [env["proxy"], peer]), key=lambda result: result[0])

    if env["backend"] == "postgres":
        # 数据目录各自独占；两个真实进程连接同一份隔离实例配置。
        with restarted({**env, "data_dir": env["data_dir"] / "peer"}, stravia_binary,
                       "--config", str(env["data_dir"] / "server.toml")) as peer:
            assert window(peer, enforce=True)["available"] == 1
            results = compete(peer["proxy"])
    else:
        results = compete(env["proxy"])
    assert [result[0] for result in results] == [200, 429], results
    _, headers, body = results[1]
    error = json.loads(body)["error"]
    assert error["code"] == "instance_window_exhausted" and error["earliest_release_at_ms"] == expires
    assert int(headers["retry-after"]) == error["retry_after_seconds"] > 0
    assert sum(env["attempts"].values()) == 1
    assert window(env, enforce=True)["total"] == 10000
    stop_stravia_server(env["process"], [])
    base = f"http://127.0.0.1:{find_free_port()}"
    process, logs = start_stravia_server(stravia_binary=stravia_binary, args=[
        "--data-dir", str(env["data_dir"]), "--host", "127.0.0.1", "--port", base.rsplit(":", 1)[1],
        *env["storage_runtime"]["server_args"](env["backend"]),
    ])
    try:
        wait_until_ready(base + "/readyz")
        session = WebSession(base)
        assert session.request("POST", "/api/v1/auth/login", {
            "username": "admin", "password": "correct horse battery staple",
        })[0] == 200
        env.update(admin=base, proxy=base, auth=session.auth_headers())
        assert window(env, enforce=True)["total"] == 10000
        assert send(pairs[0])[0] == 429
        set_fetch(env, "default", True)
        cli = login(env)
        url = tools(env, "default")
        assert http_request("GET", url, headers=cli)[0] == 200
        assert http_request("GET", base + "/api/v1/instance-window")[0] == 401
        assert http_request("GET", base + "/api/v1/instance-window", headers=cli) == (200, window(env, enforce=True))
        assert call(url, cli, path="stravia://history/")[0] == 200
        status, body = call(url, cli, path="http://127.0.0.1/")
        assert status == 429 and body["error"] == "instance_window_exhausted", body
        set_fetch(env, "default", False)
        assert call(url, cli, path="http://127.0.0.1/")[0] == 403
        assert call(url, cli, path="stravia://search", body={"question": "q"})[0] == 403
        assert http_request("POST", url + "/StraviaGenerate", {"arguments": {}}, cli)[0] == 403
        assert call(url, {**cli, "x-stravia-disabled-capabilities": "history"},
                    path="stravia://history/", body={"question": "q"})[0] == 403
        assert window(env, enforce=True)["total"] == 10000
        model, key = pairs[0]
        with _websocket_connection(env, key) as connection:
            frame = {"type": "response.create", "model": model, "input": [{"role": "user", "content": "new"}]}
            background = {**frame, "background": True}
            code, rejected = http_request("POST", base + "/v1/responses", {k: v for k, v in background.items() if k != "type"},
                                          {"Authorization": "Bearer " + key})
            assert code == 400 and rejected["error"]["param"] == "background", rejected
            _websocket_send(connection, background)
            event = websocket_read_json(connection)
            assert event["status"] == code and event["error"] == rejected["error"], event
            _websocket_send(connection, frame)
            denied = websocket_read_json(connection)
            assert denied["status"] == 429 and denied["error"]["code"] == "instance_window_exhausted", denied
            assert denied["error"]["earliest_release_at_ms"] == expires, denied
            assert denied["error"]["retry_after_seconds"] > 0 and denied["error"]["type"] == "rate_limit_error", denied
            _websocket_send(connection, {**frame, "generate": False})
            responses_websocket_completed(connection)
            assert window(env, enforce=True)["total"] == 10000
            _run_sql(env, [("UPDATE instance_window_counts SET started_at='epoch' WHERE cumulative=2", ())])
            assert window(env, enforce=True)["available"] == 2
            assert window(env, enforce=True)["earliest_release_at_ms"] == expires + 1000
            for _ in range(2):
                _websocket_send(connection, frame)
                responses_websocket_completed(connection)
            assert window(env, enforce=True)["total"] == 10000
    finally:
        stop_stravia_server(process, logs)


@pytest.mark.usefixtures("count_only_instance_window")
def test_instance_window_preserves_spend_error(usage_env):
    from tests.e2e.storage.test_cost_and_billing import call as bill, priced_route, wait_spent

    env = usage_env
    _, route, key = priced_route(env, "window-spend", spend_limit="0.02",
                                 billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    bill(env, key, route)
    wait_spent(env, key, "0.02")
    body = {"model": route["model_id"], "input": [{"role": "user", "content": "blocked"}]}
    status, denied = http_request("POST", env["proxy"] + "/v1/responses", body,
                                  {"Authorization": "Bearer " + key["key"]})
    assert status == 429 and denied["error"]["type"] == "insufficient_quota", denied
    with _websocket_connection(env, key["key"]) as connection:
        _websocket_send(connection, {"type": "response.create", **body})
        event = websocket_read_json(connection)
        assert event["status"] == 429 and event["error"]["type"] == "insufficient_quota", event
        assert event["error"]["code"] == denied["error"]["code"] == "api_key_spend_limit_reached"
    assert window(env, enforce=False)["total"] == 1


@pytest.mark.usefixtures("enforce_instance_window")
def test_cli_window_rejections_are_not_executions(usage_env):
    env = usage_env
    url, cli = tools(env, "default"), login(env)
    set_fetch(env, "default", True)
    seed(env, 10000)
    for status, code in [(429, "instance_window_exhausted"), (503, "instance_clock_anomaly")]:
        if status == 503:
            _run_sql(env, [("UPDATE instance_window_shard_state SET last_clock_at=last_clock_at+interval '24 hours'", ())])
        result, body = call(url, cli, path="http://127.0.0.1/")
        assert result == status and body["error"] == code
        error = _wait_for(code, lambda: next((item for item in _client_errors(env)["items"]
                                            if item["error"]["code"] == code), None))
        assert error["kind"] == "rejection" and error["run_id"] is None
        assert error["error"]["status_code"] == status and error["error"]["source"] == "platform"
        view = stats(env)
        assert view["terminal_request_count"] == view["failed_request_count"] == 0
    _run_sql(env, [("UPDATE instance_window_shard_state SET last_clock_at=last_clock_at-interval '24 hours'", ()),
                   ("UPDATE instance_window_counts SET started_at=started_at-interval '24 hours'", ())])
    assert window(env, enforce=True)["total"] == 0
    assert call(url, cli, path="http://127.0.0.1/")[1]["is_error"]
    _wait_for("accepted fetch failed", lambda: stats(env)["failed_request_count"] == 1)
    assert stats(env)["terminal_request_count"] == 1 and window(env, enforce=True)["total"] == 1


@pytest.mark.usefixtures("count_only_instance_window")
def test_instance_window_unaccepted_inference_and_cli(usage_env):
    env = usage_env
    _, key = _create_route(env, "prompt")
    cli, url = login(env), tools(env, "default")
    set_fetch(env, "default", False)
    assert call(url, cli, path="http://127.0.0.1/")[0] == 403
    assert call(url, cli, path="stravia://search", body={"question": "q"})[0] == 403
    assert _proxy(env, key, "absent", [{"role": "user", "content": "unknown"}])[0] == 404
    if env["backend"] == "postgres":
        failure = "ALTER TABLE prompt_admissions ADD CONSTRAINT reject_prompt CHECK (false) NOT VALID"
        restore = "ALTER TABLE prompt_admissions DROP CONSTRAINT reject_prompt"
    else:
        failure = "CREATE TRIGGER reject_prompt BEFORE INSERT ON prompt_admissions BEGIN SELECT RAISE(ABORT, 'rejected'); END"
        restore = "DROP TRIGGER reject_prompt"
    _run_sql(env, [(failure, ())])
    try:
        status, _ = _proxy(env, key, "prompt", [{"role": "user", "content": "unwritten"}])
        assert status == 500
        assert not env["attempts"] and window(env, enforce=False)["total"] == 0
    finally:
        _run_sql(env, [(restore, ())])
    set_fetch(env, "default", True)
    assert call(url, cli, path="http://127.0.0.1/")[1]["is_error"]
    assert window(env, enforce=False)["total"] == 1
    assert _proxy(env, key, "prompt", [{"role": "user", "content": "written"}])[0] == 200
    assert window(env, enforce=False)["total"] == 2


@pytest.mark.usefixtures("count_only_instance_window")
def test_instance_window_failure_retry_and_clock(usage_env):
    env = usage_env
    _, key = _create_route(env, "window", retry_budget=1)

    def send(prompt, stream=False):
        return _proxy(env, key, "window", [{"role": "user", "content": prompt}], body_extra={"stream": stream})

    assert send("recovered")[0] == 200
    assert env["attempts"]["recovered"] == 2
    assert window(env, enforce=False)["total"] == 1
    assert send("invalid-parameter")[0] >= 400
    assert window(env, enforce=False)["total"] == 2
    status, body = send("stream-error", True)
    assert status == 200 and "partial" in body, body
    assert window(env, enforce=False)["total"] == 3
    _run_sql(env, [("UPDATE instance_window_shard_state SET last_clock_at=last_clock_at+interval '24 hours'", ())])
    assert http_request("GET", env["admin"] + "/api/v1/instance-window", headers=env["auth"]) == (
        503, {"code": "instance_clock_anomaly", "message": "Check the system clock.",
              "retryable": True, "commit_state": "none"},
    )
    assert send("clock")[0] == 503 and "clock" not in env["attempts"]
    assert http_request("GET", env["admin"] + "/api/v1/capabilities", headers=env["auth"])[0] == 200
    _run_sql(env, [("UPDATE instance_window_shard_state SET last_clock_at=last_clock_at-interval '24 hours'", ())])
    assert window(env, enforce=False)["total"] == 3
    assert send("recalibrated")[0] == 200
    assert window(env, enforce=False)["total"] == 4
