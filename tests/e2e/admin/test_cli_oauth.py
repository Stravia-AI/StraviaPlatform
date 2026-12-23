"""CLI OAuth is independent of the browser session and of API key authentication."""

from concurrent.futures import ThreadPoolExecutor
from urllib.parse import parse_qs, urlsplit

import pytest
import requests

from tests.common.helpers import http_request

pytestmark = [pytest.mark.e2e, pytest.mark.admin]

# RFC 7636 Appendix B, public test vector.
VERIFIER = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
AUTHORIZATION = {
    "client_id": "stravia-cli", "response_type": "code",
    "code_challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
    "code_challenge_method": "S256", "state": "original-cli-state",
    "redirect_uri": "http://127.0.0.1:41381/callback",
}


def approve(base, headers, project_id="default"):
    status, body = http_request("POST", base + "/api/v1/cli/authorize", {
        **AUTHORIZATION, "approved": True, "project_id": project_id,
    }, headers)
    assert status == 200
    redirect = urlsplit(body["redirect_uri"])
    assert redirect._replace(query="").geturl() == AUTHORIZATION["redirect_uri"]
    params = parse_qs(redirect.query)
    assert params.keys() == {"state", "code"}
    assert params["state"] == [AUTHORIZATION["state"]]
    return params["code"][0]


def exchange(base, code, **overrides):
    return requests.post(base + "/api/v1/cli/token", data={
        "client_id": "stravia-cli", "grant_type": "authorization_code", "code": code,
        "code_verifier": VERIFIER, "redirect_uri": AUTHORIZATION["redirect_uri"], **overrides,
    }, timeout=15)


def refresh(base, token, **overrides):
    return requests.post(base + "/api/v1/cli/token", data={
        "client_id": "stravia-cli", "grant_type": "refresh_token", "refresh_token": token, **overrides,
    }, timeout=15)


def bearer(tokens):
    return {"authorization": "Bearer " + tokens["access_token"]}


def test_rotation_replaces_both_tokens_without_new_approval(admin_env):
    base, headers = admin_env["admin"], admin_env["auth"]
    issued = exchange(base, approve(base, headers)).json()
    me = base + "/api/v1/cli/me"
    old = issued["refresh_token"]
    assert http_request("GET", me, headers={"authorization": "Bearer " + old})[0] == 401
    assert refresh(base, issued["access_token"]).status_code == 400
    assert refresh(base, old, client_id="other").status_code == 400
    response = refresh(base, old)
    assert response.status_code == 200 and response.headers["cache-control"] == "no-store"
    rotated = response.json()
    assert http_request("GET", me, headers=bearer(issued))[0] == 401
    assert refresh(base, old).status_code == 400
    assert http_request("GET", me, headers=bearer(rotated))[0] == 200
    assert http_request("POST", base + "/api/v1/cli/logout", headers=bearer(rotated))[0] == 204
    assert refresh(base, rotated["refresh_token"]).status_code == 400


def test_only_approved_client_can_exchange_once(admin_env):
    base, headers = admin_env["admin"], admin_env["auth"]
    code = approve(base, headers)
    for invalid in ({"code_verifier": "z" * 43}, {"redirect_uri": "http://127.0.0.1:41382/callback"}):
        assert exchange(base, code, **invalid).status_code == 400
    with ThreadPoolExecutor(2) as pool:
        responses = list(pool.map(lambda _: exchange(base, code), range(2)))
    assert sorted(response.status_code for response in responses) == [200, 400]
    issued = next(response for response in responses if response.ok)
    assert issued.headers["cache-control"] == "no-store"
    assert not issued.cookies
    assert issued.json()["token_type"] == "Bearer"
    assert 0 < issued.json()["expires_in"] <= 900
    assert exchange(base, code).status_code == 400


def test_request_requires_a_trusted_browser_and_exact_loopback(admin_env):
    base, headers = admin_env["admin"], admin_env["auth"]
    endpoint = base + "/api/v1/cli/authorize"
    payload = {**AUTHORIZATION, "approved": True, "project_id": "default"}
    assert http_request("POST", endpoint, payload, {"cookie": headers["cookie"]})[0] == 403
    for invalid in (
        {"code_challenge_method": "plain"}, {"code_challenge": ""}, {"client_id": "other"}, {"state": ""},
        *({"redirect_uri": url} for url in (
            "http://localhost:8100/callback", "http://127.1:8100/callback", "http://[::2]:8100/callback",
            "http://127.0.0.1:8100/other", "http://127.0.0.1:8100/api/../callback", "http://127.0.0.1/callback",
            "https://127.0.0.1:8100/callback", "http://127.0.0.1:8100/callback?a", "http://user@127.0.0.1:8100/callback",
            "http://127.0.0.1:8100/callback#fragment", "http://127.0.0.1:0/callback",
        )),
    ):
        status, error = http_request("POST", endpoint, {**payload, **invalid}, headers)
        assert status == 400 and "redirect_uri" not in error
    status, denied = http_request("POST", endpoint, {
        **payload, "approved": False, "redirect_uri": "http://[::1]:8100/callback",
    }, headers)
    assert status == 200
    assert denied["redirect_uri"] == "http://[::1]:8100/callback?state=original-cli-state&error=access_denied"
    assert http_request("POST", endpoint, {**payload, "project_id": "missing"}, headers)[0] == 403


def test_diagnostic_authorization_matches_browser_and_oauth(admin_env):
    base = admin_env["admin"]
    api = base + "/api/v1"
    cli = bearer(exchange(base, approve(base, admin_env["auth"])).json())
    catalog = requests.get(api + "/cli/v2/catalog", headers=cli, timeout=15).json()
    operations = {(op["method"], op["path_template"]): op for op in catalog["commands"]}
    assert ("GET", "/observations/debug-bundles/{ticket}") not in operations
    assert operations["DELETE", "/observations/debug"]["permissions"][0]["action"] == "delete"
    assert operations["PUT", "/performance/recording"]["permissions"][0]["action"] == "manage_security"
    for headers in (admin_env["auth"], cli):
        for path in ("/observations/debug", "/performance/recording", "/observations/platform-errors"):
            assert requests.get(api + path, headers=headers, timeout=15).status_code == 200
            for alias in ("project_id", "project", "project_ids", "scope"):
                assert requests.get(api + path, params={alias: "default"}, headers=headers, timeout=15).status_code == 400
        path = api + "/observations/rejections/01/debug-bundle-tickets"
        assert requests.post(path, json={}, headers=headers, timeout=15).status_code == 400
        path = api + "/observations/interactions/missing/debug-bundle-tickets"
        assert requests.post(path + "?project_id=missing", json={}, headers=headers, timeout=15).status_code == 403
        assert requests.post(path + "?project_id=default", json={}, headers=headers, timeout=15).status_code == 404
    assert requests.get(api + "/observations/debug-bundles/invalid", timeout=15).status_code == 404

def test_cli_reports_use_static_read_permissions_and_reject_scope_aliases(admin_env):
    base = admin_env["admin"]
    api = base + "/api/v1"
    cli = {"authorization": "Bearer " + exchange(base, approve(base, admin_env["auth"])).json()["access_token"]}
    catalog = requests.get(api + "/cli/v2/catalog", headers=cli, timeout=15).json()
    assert "transitional_commands" not in catalog
    assert {"/observations/interactions", "/user-quota/spend"} <= {
        entry["path_template"] for entry in catalog["commands"] if entry["method"] == "GET"
    }
    commands = {entry["path_template"]: entry for entry in catalog["commands"]}
    scoped = ("overview", "series", "models", "api-keys", "sources")
    views = (*scoped, "providers", "workers", "projects", "runtime-resources")
    for path in [*("/stats/" + view for view in views), "/status", "/capabilities", "/instance-window"]:
        command = commands[path]
        assert command["method"] == "GET" and command["cli_auth_supported"]
        assert command["guard"] == "direct" and [p["action"] for p in command["permissions"]] == ["read"]
        assert "HTTP_422" in command["error_codes"] and "OPERATION_COMMITTED" not in command["error_codes"]
        assert requests.get(api + path, timeout=15).status_code == 401
        result = requests.get(api + path, headers=cli, timeout=15)
        assert result.status_code == 200 and result.headers["Cache-Control"] == "no-store"
        if path.startswith("/stats/"):
            assert "data" in result.json()
        selected = requests.get(api + path, params={"project_id": "default"}, headers=cli, timeout=15)
        if path.removeprefix("/stats/") in scoped:
            assert selected.status_code == 200
            for query in ("project_id=", "project_id=default,other", "project_ids=default", "project=default",
                          "project_id=default&project_id=other", "scope=global"):
                assert requests.get(api + path + "?" + query, headers=cli, timeout=15).status_code == 400
            assert requests.get(api + path + "?project_id=missing", headers=cli, timeout=15).status_code == 403
        else:
            assert selected.status_code == 400
    for path in ("/status", "/stats/overview?project_id=default", "/global/stats/projects"):
        assert requests.get(api + "/cli/admin" + path, headers=cli, timeout=15).status_code == 404


def test_api_keys_browser_and_cli_are_not_interchangeable(admin_env):
    base, headers = admin_env["admin"], admin_env["auth"]
    status, key = http_request("POST", base + "/api/v1/api-keys", {"name": "inference", "project_id": "default"}, headers)
    assert status == 200
    inference = {"authorization": "Bearer " + key["data"]["key"]}
    assert http_request("GET", base + "/v1/models", headers=inference)[0] == 200
    assert http_request("POST", base + "/api/v1/cli/authorize", {
        **AUTHORIZATION, "approved": True, "project_id": "default",
    }, {**inference, "origin": base, "x-stravia-csrf": "1"})[0] == 401
    code = approve(base, headers)
    me = base + "/api/v1/cli/me"
    for invalid in (headers, inference, {"authorization": "Bearer " + code}):
        assert http_request("GET", me, headers=invalid)[0] == 401
    cli = {"authorization": "Bearer " + exchange(base, code).json()["access_token"]}
    assert http_request("GET", me, headers=cli)[0] == 200
    assert http_request("GET", base + "/api/v1/status", headers=cli)[1]["status"] == "running"
    assert http_request("POST", base + "/v1/chat/completions", {"model": "local", "messages": []}, cli)[0] == 401
