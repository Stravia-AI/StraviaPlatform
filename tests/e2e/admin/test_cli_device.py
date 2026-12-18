"""Headless clients never receive browser credentials or another device's decision."""

from concurrent.futures import ThreadPoolExecutor

import pytest
import requests

from tests.common.helpers import http_request

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def start(base):
    response = requests.post(base + "/api/v1/cli/device/code", data={"client_id": "stravia-cli"}, timeout=15)
    assert response.status_code == 200
    assert not response.cookies
    assert response.headers["cache-control"] == "no-store"
    device = response.json()
    assert device["verification_uri"] == base + "/cli/authorize?device"
    assert 0 < device["interval"] < device["expires_in"]
    return device


def poll(base, code):
    return requests.post(base + "/api/v1/cli/device/token", data={
        "client_id": "stravia-cli", "grant_type": "urn:ietf:params:oauth:grant-type:device_code", "device_code": code,
    }, timeout=15)


def test_reject_only_the_matching_device(admin_env):
    base, headers = admin_env["admin"], admin_env["auth"]
    first, second = start(base), start(base)
    assert first["user_code"] != second["user_code"]
    assert poll(base, first["device_code"]).json() == {"error": "authorization_pending"}
    endpoint = base + "/api/v1/cli/device"
    code = {"user_code": first["user_code"]}
    assert http_request("POST", endpoint + "/verify", code, {"cookie": headers["cookie"]})[0] == 403
    status, consent = http_request("POST", endpoint + "/verify", code, headers)
    assert status == 200
    assert consent["username"] == "admin"
    assert "default" in {p["id"] for p in consent["projects"]}
    assert consent["user_code"] == first["user_code"]
    assert first["device_code"] not in str(consent)
    decision = {**code, "request_id": consent["request_id"], "approved": False}
    assert http_request("POST", endpoint + "/authorize", decision, headers)[0] == 204
    assert poll(base, first["device_code"]).json() == {"error": "access_denied"}
    assert poll(base, second["device_code"]).json() == {"error": "authorization_pending"}
    assert http_request("POST", endpoint + "/verify", code, headers)[0] == 400


def test_approval_is_bound_to_the_verified_request_and_redeemed_once(admin_env):
    base, headers = admin_env["admin"], admin_env["auth"]
    first, second = start(base), start(base)
    endpoint = base + "/api/v1/cli/device"
    me = base + "/api/v1/cli/me"
    for value in (first["device_code"], first["user_code"]):
        assert http_request("GET", me, headers={"authorization": "Bearer " + value})[0] == 401
    assert poll(base, first["device_code"]).json() == {"error": "authorization_pending"}
    code = {"user_code": first["user_code"]}
    browser = {"origin": base, "x-stravia-csrf": "1"}
    assert http_request("POST", endpoint + "/verify", code, browser)[0] == 401
    assert http_request("POST", endpoint + "/verify", {"user_code": "00000-00000"}, headers)[0] == 400
    status, consent = http_request("POST", endpoint + "/verify", code, headers)
    assert status == 200
    decision = {**code, "request_id": consent["request_id"], "approved": True, "project_id": "default"}
    authorize = endpoint + "/authorize"
    assert http_request("POST", authorize, decision, browser)[0] == 401
    assert http_request("POST", authorize, decision, {"cookie": headers["cookie"]})[0] == 403
    assert http_request("POST", authorize, {**decision, "project_id": "missing"}, headers)[0] == 403
    assert http_request("POST", authorize, {**decision, "user_code": second["user_code"]}, headers)[0] == 400
    assert http_request("POST", authorize, decision, headers)[0] == 204
    assert http_request("POST", authorize, {**decision, "approved": False}, headers)[0] == 400
    assert poll(base, first["user_code"]).status_code == 400
    assert poll(base, consent["request_id"]).status_code == 400
    assert poll(base, second["device_code"]).json() == {"error": "authorization_pending"}
    with ThreadPoolExecutor(2) as pool:
        responses = list(pool.map(lambda _: poll(base, first["device_code"]), range(2)))
    assert sorted(response.status_code for response in responses) == [200, 400]
    issued = next(response for response in responses if response.ok)
    assert not issued.cookies and issued.headers["cache-control"] == "no-store"
    assert issued.json()["token_type"] == "Bearer"
    cli = {"authorization": "Bearer " + issued.json()["access_token"]}
    assert http_request("GET", me, headers=cli)[1]["default_project_id"] == "default"
    assert http_request("POST", base + "/api/v1/cli/logout", headers=cli)[0] == 204
    assert http_request("GET", me, headers=cli)[0] == 401
