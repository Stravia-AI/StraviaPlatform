"""Daily management uses the user's current rights, not the browser session or model API key."""

import pytest

from tests.common.helpers import http_request
from tests.e2e.admin.test_cli_oauth import approve, exchange
from tests.e2e.admin.test_observations import _wait_for

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def _login(env, project_id="default"):
    base = env["admin"]
    response = exchange(base, approve(base, env["auth"], project_id))
    assert response.status_code == 200
    return {"authorization": "Bearer " + response.json()["access_token"]}


def test_command_discovery_checks_cli_oauth_and_project_access(admin_env):
    base = admin_env["admin"] + "/api/v1/cli"
    cli = _login(admin_env)
    for path, expected in (("/v2/catalog", "project list"), ("/projects/default/commands", "read")):
        for headers in ({}, admin_env["auth"]):
            assert http_request("GET", base + path, headers=headers)[0] == 401
        status, catalog = http_request("GET", base + path, headers=cli)
        assert status == 200 and catalog["version"] == 2
        assert expected in {cmd.get("path") or " ".join(cmd["command_path"]) for cmd in catalog["commands"]}
    assert http_request("GET", base + "/v2/catalog?scope=group%2Freports", headers=cli)[0] == 400
    assert http_request("GET", admin_env["admin"] + "/api/v1/projects?scope=group%2Freports", headers=cli)[0] == 400
    restricted = {**cli, "X-Stravia-Disabled-Capabilities": "tasks"}
    status, catalog = http_request("GET", base + "/projects/default/commands", headers=restricted)
    assert status == 200
    commands = {cmd["path"]: cmd.get("args", []) for cmd in catalog["commands"]}
    assert {"read", "tools call"} <= commands.keys() and "tasks" not in commands
    assert not any(arg["name"] == "wait" for args in commands.values() for arg in args)
    assert http_request("GET", base + "/projects/missing/commands", headers=cli)[0] == 403
    assert http_request("POST", base + "/logout", headers=cli)[0] == 204
    for path in ("/v2/catalog", "/projects/default/commands"):
        assert http_request("GET", base + path, headers=cli)[0] == 401


def test_cli_can_repair_disabled_project_and_manage_after_default_deleted(admin_env):
    console = admin_env["admin"] + "/api/v1"
    daily = console
    cli = _login(admin_env)
    status, result = http_request("POST", daily + "/projects", {"name": "repair"}, cli)
    assert status == 200
    project_id = result["data"]["id"]
    path = "/projects/" + project_id
    login = _login(admin_env, project_id)
    for enabled in (False, True):
        assert http_request("PATCH", daily + path, {"is_enabled": enabled}, login)[0] == 200
        for prefix, auth in ((console, admin_env["auth"]), (daily, login)):
            status, project = http_request("GET", prefix + path, headers=auth)
            assert status == 200 and project["data"]["is_enabled"] is enabled
    assert http_request("DELETE", daily + path, headers=login)[0] == 200
    assert http_request("GET", daily + path, headers=login)[0] == 403
    status, projects = http_request("GET", daily + "/projects", headers=login)
    assert status == 200
    assert "default" in {p["id"] for p in projects["data"]["items"]}
    assert project_id not in {p["id"] for p in projects["data"]["items"]}


def test_cli_key_management_stays_in_scope_and_never_authenticates_with_a_key(admin_env):
    console = admin_env["admin"] + "/api/v1"
    daily = console
    cli = _login(admin_env)
    _, project = http_request("POST", console + "/projects", {"name": "key-owner"}, admin_env["auth"])
    project_id = project["data"]["id"]
    scope = "?project_id=" + project_id
    keys = daily + "/api-keys"
    status, created = http_request("POST", keys + scope, {"name": "personal"}, cli)
    assert status == 200
    key = created["data"]
    assert key["ownership"] == "personal" and key["project_id"] == project_id
    item = keys + "/" + key["id"]
    for path in (keys, item):
        status, body = http_request("GET", path + scope, headers=cli)
        assert status == 200 and key["id"] in str(body) and key["key"] not in str(body)
    assert http_request("GET", keys, headers=cli)[0] == 400
    for method, payload in (("GET", None), ("PATCH", {"name": "wrong"}), ("DELETE", None)):
        assert http_request(method, item + "?project_id=default", payload, cli)[0] == 404
    assert http_request("POST", item + "/spend/reset?project_id=default", headers=cli)[0] == 404
    assert http_request("PATCH", item + scope, {"project_id": "default"}, cli)[0] == 422
    status, edited = http_request("PATCH", item + scope, {"name": "edited"}, cli)
    assert status == 200 and "key" not in edited["data"]
    dest = item + "/rebind"
    status, moved = http_request("POST", dest, {"project_id": "default"}, cli)
    assert status == 200 and moved["data"]["owner_user_id"] == key["owner_user_id"]
    assert http_request("GET", item + scope, headers=cli)[0] == 404
    current = item + "?project_id=default"
    assert http_request("GET", current, headers=cli)[1]["data"]["name"] == "edited"
    project_key = {"authorization": "Bearer " + key["key"]}
    commands = console + "/cli/projects/default/commands"
    status, catalog = http_request("GET", commands, headers=project_key)
    assert status == 200 and catalog["project_id"] == "default" and catalog["version"] == 2
    status, denied = http_request("GET", console + f"/cli/projects/{project_id}/commands", headers=project_key)
    assert status == 403 and denied["code"] == "project_key_mismatch"
    assert denied["message"] and denied["hint"] and denied["retryable"] is False
    assert key["key"] not in str(denied)
    for invalid in ({}, {"authorization": "Bearer invalid"}):
        assert http_request("GET", commands, headers=invalid)[0] == 401
    for invalid in ({}, project_key):
        assert http_request("GET", current, headers=invalid)[0] == 401
        assert http_request("GET", console + "/cli/v2/catalog", headers=invalid)[0] == 401
        assert http_request("DELETE", current, headers=invalid)[0] == (401 if invalid else 403)
    assert http_request("POST", console + "/cli/logout", headers=cli)[0] == 204
    assert http_request("GET", current, headers=cli)[0] == 401
    assert http_request("DELETE", current, headers=cli)[0] == 401
    assert http_request("GET", console + "/api-keys/" + key["id"], headers=admin_env["auth"])[0] == 200
    assert http_request("DELETE", current, headers=_login(admin_env))[0] == 200


def test_cli_user_quotas_match_global_console_and_reject_project_scope(admin_env):
    console = admin_env["admin"] + "/api/v1"
    path = "/user-quota/spend"
    cli = _login(admin_env)
    daily = console + path
    rpm = console + "/user-quota/rpm"
    console_rpm = console + "/user-quota/rpm"
    for headers in (cli, admin_env["auth"]):
        for name in ("project_id", "project_ids", "project", "scope"):
            assert http_request("GET", rpm + f"?{name}=default", headers=headers)[0] == 400
    status, saved = http_request("PUT", daily, {"spend_limit": "4"}, cli)
    assert status == 200 and saved["data"]["can_manage"]
    assert http_request("PUT", rpm, {"rpm_limit": 3}, cli)[0] == 200
    assert http_request("GET", console_rpm, headers=admin_env["auth"])[1]["data"]["rpm_limit"] == 3
    assert http_request("PUT", rpm + "?project_id=default", {"rpm_limit": 6}, cli)[0] == 400
    assert http_request("GET", console + path, headers=admin_env["auth"])[1]["data"]["spend_limit"] == "4"
    assert http_request("PUT", daily + "?project_id=default", {"spend_limit": "6"}, cli)[0] == 400
    assert http_request("GET", daily, headers=cli)[1]["data"]["spend_limit"] == "4"
    status, reset = http_request("POST", daily + "/reset", headers=cli)
    assert status == 200 and reset["data"]["spend"]["reset_at"]
    assert http_request("PUT", console + path, {"spend_limit": None}, admin_env["auth"])[0] == 200
    assert http_request("GET", daily, headers=cli)[1]["data"]["spend_limit"] is None
    assert http_request("GET", rpm, headers=cli)[1]["data"]["rpm_limit"] == 3
    assert http_request("PUT", console_rpm, {"rpm_limit": None}, admin_env["auth"])[0] == 200
    assert http_request("GET", rpm, headers=cli)[1]["data"]["rpm_limit"] is None


def test_cli_configures_and_observes_a_real_request_then_resets_exhausted_project(admin_env):
    console = admin_env["admin"] + "/api/v1"
    cli = _login(admin_env)

    def manage(method, path, payload=None):
        status, body = http_request(method, console + path, payload, cli)
        assert status in (200, 201), (method, path, status)
        return body["data"]

    provider = manage("POST", "/providers", {
        "name": "daily-upstream",
        "source": {"type": "custom", "vendor": "custom", "channel": "default",
                   "protocol": "openai-compatible", "base_url": admin_env["mock"]},
        "credential": {"type": "api_key", "value": "loopback-test-only"}, "vendor_options": {},
    })
    provider_path = "/providers/" + provider["id"]
    assert "loopback-test-only" not in str(provider)
    manage("PATCH", provider_path, {"name": "renamed-upstream"})
    assert "loopback-test-only" not in str(manage("GET", provider_path))
    manage("POST", provider_path + "/models", {
        "model_id": "gpt-4o-mini", "metadata": {"name": "mini", "modalities": {"input": ["text"], "output": ["text"]}},
    })
    route = manage("POST", "/models", {
        "model_id": "daily-route", "purpose": "inference",
        "billing": {"mode": "per_call", "amount": "0.02", "currency": "usd"},
        "targets": [{"backend_kind": "provider", "provider_id": provider["id"], "model": "gpt-4o-mini"}],
    })
    route_path = "/models/" + route["model_id"]
    manage("PATCH", route_path, {"display_name": "daily"})
    project = manage("POST", "/projects", {
        "name": "daily-project", "spend_limit": "0.01", "allow_all_models": False, "model_ids": [route["id"]],
    })
    project_path = "/projects/" + project["id"]
    manage("PUT", project_path + "/features/web-search", {"mode": "override", "config": {"enabled": False}})
    manage("PUT", project_path + "/features/web-fetch", {"mode": "override", "config": {"enabled": True}})
    directory = console + "/cli" + project_path + "/tools"
    status, listing = http_request("GET", directory, headers=cli)
    assert status == 200 and "StraviaRead" in {tool["name"] for tool in listing["tools"]}
    for path, field, expected in (
        (provider_path, "name", "renamed-upstream"), (route_path, "display_name", "daily"),
        (project_path + "/capabilities", "web_search", {"mode": "override", "enabled": False}),
        (project_path + "/capabilities", "web_fetch", {"mode": "override", "enabled": True}),
    ):
        observed = manage("GET", path)[field]
        if isinstance(expected, dict):
            assert observed["mode"] == expected["mode"] and observed["effective"]["enabled"] is expected["enabled"]
        else:
            assert observed == expected
        console_path = path
        assert http_request("GET", console + console_path, headers=admin_env["auth"])[1]["data"][field] == observed

    scope = "?project_id=" + project["id"]
    key = manage("POST", "/api-keys" + scope, {"name": "caller", "ownership": "shared"})
    assert key["ownership"] == "shared"
    inference = {"authorization": "Bearer " + key["key"]}
    payload = {"model": "daily-route", "messages": [{"role": "user", "content": "local"}]}
    endpoint = admin_env["proxy"] + "/v1/chat/completions"
    assert http_request("POST", endpoint, payload, inference)[0] == 200
    _wait_for("charged project", lambda: manage("GET", project_path)["spend"]["spent"] == "0.02")
    assert http_request("POST", endpoint, payload, inference)[0] == 429
    assert http_request("GET", console + "/status", headers=cli)[1]["status"] == "running"
    logs = "/observations/interactions"
    root = _wait_for("project log", lambda: manage("GET", logs + scope)["roots"])[0]
    interaction = root["interactions"][0]
    assert interaction["project_id"] == project["id"]
    detail = logs + "/" + interaction["id"]
    assert manage("GET", detail + scope)["interaction"]["id"] == interaction["id"]
    assert http_request("GET", console + detail + "?project_id=default", headers=cli)[0] == 404
    assert http_request("GET", console + "/cli/admin" + logs + scope, headers=cli)[0] == 404
    for query in (scope + ",default", scope + "&project_ids=default", scope + "&project_id=default"):
        assert http_request("GET", console + logs + query, headers=cli)[0] == 400
    for query in ("?project=default", scope + ",default", scope + "&project_ids=default", scope + "&project_id=default"):
        assert http_request("GET", console + "/stats/overview" + query, headers=cli)[0] == 400
    usage = manage("GET", "/stats/overview" + scope)
    assert usage["billing"]["amount"] == "0.02"
    assert manage("GET", "/stats/overview")["billing"]["amount"] == "0.02"
    assert manage("GET", "/observations/interactions")["roots"][0]["id"] == root["id"]
    assert manage("POST", project_path + "/spend/reset")["spent"] == "0"
    assert http_request("GET", console + project_path, headers=admin_env["auth"])[1]["data"]["spend"]["spent"] == "0"
