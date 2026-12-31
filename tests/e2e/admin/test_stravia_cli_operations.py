"""Cross-check operational reports from the native CLI with the console."""

import json
import os

import pytest

from tests.common.helpers import http_request
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_projects import _data, _input
from tests.e2e.storage.test_cost_and_billing import admin, call, priced_route, wait_spent
from tests.e2e.storage.test_usage_statistics import wait_usage_rollups

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def test_diagnostics_use_cli_oauth_and_public_download_is_not_a_command(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    assert _data(cli, "logs", "debug")["always_on"]
    assert isinstance(_data(cli, "logs", "platform-errors")["items"], list)
    assert cli("logs", "debug-bundles").returncode == 2
    assert cli("logs", "clear-history").returncode != 0
    for enabled in (True, False):
        path = _input(tmp_path, {"enabled": enabled})
        receipt = _data(cli, "performance", "set-recording", "--input", path, "--yes")
        assert receipt["enabled"] is enabled
        assert _data(cli, "performance", "recording")["enabled"] is enabled
    assert _data(cli, "performance", "export")["bytes"] > 22
    assert _data(cli, "performance", "snapshot")["bytes"] > 0
    assert _data(cli, "performance", "timeline")["events"] >= 0
    assert _data(cli, "logs", "clear-debug", "--yes")["pinned_error_count"] == 0
    assert _data(cli, "logs", "clear-history", "--yes")["deleted_interactions"] == 0


def test_static_reports_run_through_native_cli_oauth(cli, admin_env):
    authorize(cli, admin_env)
    for name in ("status", "capabilities", "instance-window"):
        assert _data(cli, "system", name) == http_request(
            "GET", admin_env["admin"] + "/api/v1/" + name, headers=admin_env["auth"],
        )[1]
    for view in ("overview", "series", "models", "api-keys", "sources"):
        assert json.loads(cli("stats", view).stdout)["project_id"] == "default"
        assert json.loads(cli("stats", view, "--global").stdout)["project_id"] is None
    for view in ("projects", "providers", "workers"):
        assert cli("stats", view).returncode == 2
        assert _data(cli, "stats", view, "--global") == admin(admin_env, "GET", "stats/" + view)
    assert cli("stats", "runtime-resources", "--range", "hour").returncode == 0
    assert cli("stats", "overview", "--project", "default", "--global").returncode == 2
    assert cli("stats", "overview", "--project-ids", "default").returncode == 2
    for flag in ("--start-at", "--end-at"):
        assert cli("stats", "series", flag, "900000", "--dry-run").returncode == 2
    assert cli("stats", "series", "--start-at", "900000", "--end-at", "1800000", "--dry-run").returncode == 0
    for query in ("Bearer fixture-diagnostic", "/private/fixture-diagnostic", "fixture-diagnostic"):
        dry = cli("stats", "overview", "--provider-ids", query, "--dry-run")
        assert dry.returncode == 0 and "fixture-diagnostic" not in dry.stdout + dry.stderr
    for name in ("runtime", "usage"):
        assert cli(name).returncode != 0


def test_runtime_and_scoped_logs_remain_available_after_disabling_project(cli, admin_env, tmp_path):
    env = admin_env
    _, route, key = priced_route(env, "log-scope")
    project = key["project_id"]
    authorize(cli, env)
    call(env, key, route)
    admin(env, "PATCH", "projects/" + project, {"is_enabled": False})
    assert cli("init", "--project", project, "--no-key").returncode == 0
    logs = "observations/interactions"
    row = _wait_for("completed project log", lambda: next((
        item for root in admin(env, "GET", logs + "?project_id=" + project)["roots"]
        for item in root["interactions"] if item["status"] == "completed"
    ), None))
    result = cli("logs", "interactions", "--limit", "1")
    assert result.returncode == 0, result.stderr
    report = json.loads(result.stdout)
    assert report["instance"] == env["admin"] and report["project_id"] == project
    assert report["data"]["roots"][0]["interactions"] == [row]
    assert row["usage_source"] == "personal_key"
    bundle = ("logs", "interaction-bundle", row["id"], "--input", _input(tmp_path, {}), "--yes")
    assert cli(*bundle).returncode == 2
    for scope in ((), ("--global",)):
        output = tmp_path / ("global.json" if scope else "project.json")
        issued = cli(*bundle, *scope, "--to-file", output)
        assert issued.returncode == 0
        assert "debug-bundles/" not in issued.stdout + issued.stderr
        assert json.loads(output.read_text())["data"]["download_url"].startswith("/api/v1/observations/debug-bundles/")
    assert key["key"] not in result.stdout + result.stderr
    for model in ("org//model#v1", "组织//model#v1", "Search // Docs", "basic", "工具/一"):
        preview = cli("logs", "interactions", "--model", model, "--dry-run")
        assert preview.returncode == 0 and ["model", model] in json.loads(preview.stdout)["query"]
    for model in ("X-Auth-Token private", "(//host/one)two#private", "说明，//host/path//more?private"):
        preview = cli("logs", "interactions", "--model", model, "--dry-run")
        assert preview.returncode == 2 and "private" not in preview.stdout + preview.stderr
    detail = ("logs", "interaction", row["id"])
    assert _data(cli, *detail)["interaction"]["id"] == row["id"]
    assert _data(cli, "logs", "events", row["id"])["runs"]
    content_id = str(row["input"]["refs"][0]["content_id"])
    missing_scope = cli("logs", "contents", content_id, "--json")
    assert missing_scope.returncode == 2 and not missing_scope.stdout
    error = json.loads(missing_scope.stderr)
    assert error["code"] == "usage_error" and error["field"].split()[0] == "--interaction-ids"
    contents = ("logs", "contents", content_id, "--interaction-ids", row["id"])
    assert _data(cli, *contents)["contents"][0]["body"] == "known"
    assert not _data(cli, *contents, "--project", "default")["contents"]
    assert cli(*detail, "--project", "default").returncode == 1
    assert cli(*detail, "--project", "unknown").returncode == 4
    assert cli(*detail, "--project", project, "--global").returncode == 2
    assert _data(cli, *detail, "--global")["interaction"]["id"] == row["id"]
    status, runtime = http_request("GET", env["admin"] + "/api/v1/status", headers=env["auth"])
    assert status == 200 and runtime["status"] == "running"
    assert json.loads(cli("system", "status").stdout) == {"instance": env["admin"], "project_id": None, "data": runtime}
    assert cli("system", "status", "--project", project).returncode == 2
    assert http_request("POST", env["proxy"] + "/v1/chat/completions", {
        "model": route["model_id"], "messages": [{"role": "user", "content": "denied"}],
    })[0] == 401
    failure = _wait_for("global rejection", lambda: next((
        item for item in admin(env, "GET", "observations/client-errors")["items"]
        if item["error"]["status_code"] == 401
    ), None))
    errors = _data(cli, "logs", "client-errors", "--global")
    assert failure["id"] in {item["id"] for item in errors["items"]}
    request = _data(cli, "logs", "--global", "client-error", failure["kind"], failure["id"])["request"]
    assert request["request_id"] == failure["request_id"]


def test_global_user_limits_and_reset_are_confirmed_and_independent(cli, admin_env, tmp_path):
    env = admin_env
    _, route, key = priced_route(env, "personal-limit", billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    project = key["project_id"]
    authorize(cli, env, project)
    config = tmp_path / "home/.stravia-cli/config.toml"
    config.write_text("[invalid")
    spend, rpm = "user-quota/spend", "user-quota/rpm"
    policy = {"type": "interval_days", "days": 7, "first_reset_date": "2099-01-01",
              "time": "00:15", "timezone": "Asia/Shanghai"}
    limit = {"spend_limit": "0.02", "spend_reset_policy": policy}
    source = _input(tmp_path, limit)
    edit = ("quota", "set-spend", "--input", source)
    before = admin(env, "GET", spend)
    blocked = cli(*edit)
    assert blocked.returncode == 1 and not blocked.stdout
    assert all(s in blocked.stderr for s in (env["admin"], "current_user", spend, "0.02", "interval_days", "--yes"))
    assert cli(*edit, "--project", project, "--yes").returncode == 2
    assert cli("quota", "set-spend", "--input", "-").returncode == 2
    assert admin(env, "GET", spend) == before
    saved = _data(cli, *edit, "--yes")
    assert saved == admin(env, "GET", spend) and saved["can_manage"]
    assert limit.items() <= saved.items() and saved["spend"]["next_reset_at"] == "2098-12-31T16:15:00Z"
    _input(tmp_path, {"rpm_limit": 27})
    set_rpm = ("quota", "set-rpm", "--input", source)
    if os.name == "posix":
        import pty

        master, slave = pty.openpty()
        try:
            for answer, expected in ((b"n\n", None), (b"yes\n", 27)):
                os.write(master, answer)
                result = cli(*set_rpm, stdin=slave)
                assert (result.returncode == 0) is (expected is not None)
                assert all(s in result.stderr for s in (env["admin"], "current_user", rpm, "27"))
                assert admin(env, "GET", rpm) == {"rpm_limit": expected}
        finally:
            os.close(slave)
            os.close(master)
    else:
        _data(cli, *set_rpm, "--yes")
    assert _data(cli, "quota", "spend") == saved
    assert _data(cli, "quota", "rpm") == {"rpm_limit": 27}
    for command, invalid in ((edit, {"rpm_limit": 8}), (set_rpm, {"spend_limit": "1"}),
                             (edit, {"model_ids": [], "spend_limit": "1"}), (set_rpm, {"tools": [], "rpm_limit": 8})):
        _input(tmp_path, invalid)
        assert cli(*command, "--yes").returncode != 0
    assert admin(env, "GET", spend) == saved and admin(env, "GET", rpm) == {"rpm_limit": 27}
    config.unlink()
    admin(env, "PATCH", "projects/" + project, {"spend_limit": "0.01"})
    call(env, key, route)
    wait_spent(env, key, "0.02")
    wait_usage_rollups(env["dsn"])
    assert _data(cli, "stats", "overview")["billing"]["amount"] == "0.02"
    assert _data(cli, "quota", "spend")["spend"]["spent"] == "0.02"
    assert cli("quota", "reset-spend").returncode == 1
    assert admin(env, "GET", spend)["spend"]["spent"] == "0.02"
    reset = _data(cli, "quota", "reset-spend", "--yes")
    assert reset == admin(env, "GET", spend) and reset["spend"]["spent"] == "0"
    assert reset["spend"]["reset_at"] and reset["spend_reset_policy"] == policy
    assert _data(cli, "project", "get")["spend"]["spent"] == "0.02"
    assert _data(cli, "api-key", "get", key["id"])["spend"]["spent"] == "0.02"
    _input(tmp_path, {"spend_limit": None})
    assert _data(cli, *edit, "--yes")["spend_reset_policy"] is None
    assert admin(env, "GET", rpm) == {"rpm_limit": 27}
    _input(tmp_path, {"rpm_limit": None})
    with source.open() as body:
        assert cli("quota", "set-rpm", "--input", "-", "--yes", stdin=body).returncode == 0
    assert admin(env, "GET", rpm) == {"rpm_limit": None}
    assert cli("logout").returncode == 0
    _input(tmp_path, limit)
    assert cli(*edit, "--yes").returncode == 3
    assert admin(env, "GET", spend)["spend_limit"] is None
