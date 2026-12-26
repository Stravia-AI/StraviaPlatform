"""Real-server CLI sessions survive upgrades and restarts, independently of WebUI cookies."""

import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import hashlib
import os
import secrets
import sqlite3
import subprocess
import time

import pytest

from tests.common.helpers import (
    create_scoped_project, find_free_port, http_request, initialize_server, start_stravia_server,
    configure_sqlite_upgrade, stop_stravia_server, wait_for_setup_token, wait_until_ready,
)
from tests.e2e.admin.test_cli_device import poll, start
from tests.e2e.admin.test_cli_oauth import approve, bearer, exchange, refresh
from tests.e2e.storage.conftest import storage_harness_binary

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def seed_access_only_login(env):
    token = secrets.token_urlsafe(32)
    digest = base64.urlsafe_b64encode(hashlib.sha256(token.encode()).digest()).decode().rstrip("=")
    query = ("INSERT INTO cli_grants (id,auth_mode,user_id,credential_revision,default_project_id,token_hash,expires_at) "
             "VALUES ('legacy','single_admin','instance-admin',1,'default',?,?)")
    values = (digest, int(time.time()) + 900)
    if env["STRAVIA_STORAGE_BACKEND"] == "postgres":
        import psycopg

        with psycopg.connect(env["STRAVIA_STORAGE_PG_URL"]) as connection:
            connection.execute(query.replace("?", "%s"), values)
    else:
        with closing(sqlite3.connect(env["STRAVIA_STORAGE_SQLITE_PATH"])) as connection, connection:
            connection.execute(query, values)
    return token


def exercise_rotation_and_revoke(base, browser, devices):
    endpoint = "/api/v1/cli/devices"
    status, active = browser.request("GET", endpoint)
    assert status == 200
    assert {item["id"] for item in active} == {pair["device_id"] for pair in devices}
    assert all(item.keys() == {"id", "default_project_id", "issued_at", "last_used_at"} for item in active)
    assert all(item["last_used_at"] >= item["issued_at"] > 0 for item in active)
    target = endpoint + "/" + devices[0]["device_id"]
    assert http_request("GET", base + endpoint, headers=bearer(devices[0]))[0] == 401
    assert http_request("DELETE", base + target, headers={"cookie": browser.auth_headers()["cookie"]})[0] == 403
    with ThreadPoolExecutor(2) as pool:
        responses = list(pool.map(lambda _: refresh(base, devices[0]["refresh_token"]), range(2)))
        assert sorted(r.status_code for r in responses) == [200, 400]
        winner = next(r.json() for r in responses if r.ok)
        assert winner["device_id"] == devices[0]["device_id"]
        assert http_request("GET", base + "/api/v1/cli/me", headers=bearer(devices[0]))[0] == 401
        rotation = pool.submit(refresh, base, winner["refresh_token"])
        assert browser.request("DELETE", target)[0] == 204
        result = rotation.result()
    assert result.status_code in (200, 400)
    invalid = [devices[0], winner]
    if result.ok:
        invalid.append(result.json())
    for pair in invalid:
        assert http_request("GET", base + "/api/v1/cli/me", headers=bearer(pair))[0] == 401
        assert refresh(base, pair["refresh_token"]).status_code == 400
    assert {item["id"] for item in browser.request("GET", endpoint)[1]} == {pair["device_id"] for pair in devices[1:]}
    return invalid


@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
@pytest.mark.parametrize("fixture", ["legacy-credential-mappings", "cli-before-rotation"])
def test_cli_login_is_per_device_and_revocation_survives_restart(stravia_binary, storage_runtime, tmp_path, backend, fixture):
    schema = None
    database = {"backend": backend}
    env = {**os.environ, "STRAVIA_STORAGE_USAGE_UPGRADE_FIXTURE": fixture,
           "STRAVIA_STORAGE_BACKEND": backend}
    if backend == "postgres":
        schema = storage_runtime["make_isolated_schema"]("cli_grants")
        pg_url = storage_runtime["pg_url"]
        storage_runtime["run_schema_action"]("create", pg_url=pg_url, schema=schema)
        database["url"] = pg_url + ("&" if "?" in pg_url else "?") + f"options=-csearch_path%3D{schema}"
        env["STRAVIA_STORAGE_PG_URL"] = database["url"]
    else:
        configure_sqlite_upgrade(tmp_path)
        (tmp_path / "db").mkdir()
        env["STRAVIA_STORAGE_SQLITE_PATH"] = str(tmp_path / "db" / "gateway.db")
    try:
        subprocess.run([str(storage_harness_binary())], env=env, check=True, timeout=120)
        legacy = seed_access_only_login(env) if fixture == "cli-before-rotation" else None
        base = f"http://127.0.0.1:{find_free_port()}"
        args = ["--host", "127.0.0.1", "--port", base.rsplit(":", 1)[1], "--data-dir", str(tmp_path),
                *storage_runtime["server_args"](backend)]
        devices = []
        invalid = []
        for boot in range(3):
            process, logs = start_stravia_server(stravia_binary=stravia_binary, args=args)
            try:
                wait_until_ready(base + "/api/v1/auth/state")
                if boot == 0:
                    browser = initialize_server(base, wait_for_setup_token(logs, process), database)
                    if legacy:
                        old = {"authorization": "Bearer " + legacy}
                        assert http_request("GET", base + "/api/v1/cli/me", headers=old)[0] == 200
                        assert refresh(base, legacy).status_code == 400
                        assert browser.request("DELETE", "/api/v1/cli/devices/legacy")[0] == 204
                        assert http_request("GET", base + "/api/v1/cli/me", headers=old)[0] == 401
                    project = create_scoped_project(base, browser.auth_headers(), [])
                    for project_id in ("default", project):
                        code = approve(base, browser.auth_headers(), project_id)
                        issued = exchange(base, code)
                        assert issued.status_code == 200
                        devices.append(issued.json())
                    device = start(base)
                    code = {"user_code": device["user_code"]}
                    status, consent = browser.request("POST", "/api/v1/cli/device/verify", code)
                    assert status == 200
                    assert browser.request("POST", "/api/v1/cli/device/authorize", {
                        **code, "request_id": consent["request_id"], "approved": True, "project_id": project,
                    })[0] == 204
                    issued = poll(base, device["device_code"])
                    assert issued.status_code == 200
                    devices.append(issued.json())
                    signed_out = exchange(base, approve(base, browser.auth_headers())).json()
                    assert http_request("POST", base + "/api/v1/cli/logout", headers=bearer(signed_out))[0] == 204
                    invalid = exercise_rotation_and_revoke(base, browser, devices)
                    invalid.append(signed_out)
                    assert browser.request("POST", "/api/v1/auth/logout")[0] == 204
                    for i, original in enumerate(devices[1:], 1):
                        rotated = refresh(base, original["refresh_token"])
                        assert rotated.status_code == 200
                        devices[i] = rotated.json()
                        assert devices[i]["device_id"] == original["device_id"]
                        invalid.append(original)
                for revoked in invalid:
                    assert http_request("GET", base + "/api/v1/cli/me", headers=bearer(revoked))[0] == 401
                    assert refresh(base, revoked["refresh_token"]).status_code == 400
                for i, pair in enumerate(devices):
                    status, identity = http_request("GET", base + "/api/v1/cli/me", headers=bearer(pair))
                    if not i or boot == 2:
                        assert refresh(base, pair["refresh_token"]).status_code in (400, 401)
                        assert status == 401
                        continue
                    assert status == 200
                    assert identity["instance"] == base
                    assert identity["user"] == {"id": "instance-admin", "username": "admin"}
                    assert identity["default_project_id"] == (project if i else "default")
                    assert {p["id"] for p in identity["projects"]} == {project, "default"}
                if boot == 1:
                    password = "correct horse battery staple"
                    assert browser.request("POST", "/api/v1/auth/login", {"username": "admin", "password": password})[0] == 200
                    assert browser.request("DELETE", "/api/v1/projects/" + project)[0] == 200
                    assert browser.request("PUT", "/api/v1/auth/credentials", {"current_password": password, "username": "renamed"})[0] == 200
                    devices[1] = refresh(base, devices[1]["refresh_token"]).json()
                    status, identity = http_request("GET", base + "/api/v1/cli/me", headers=bearer(devices[1]))
                    assert status == 200
                    assert identity["user"] == {"id": "instance-admin", "username": "renamed"}
                    assert identity["default_project_id"] == project
                    assert [p["id"] for p in identity["projects"]] == ["default"]
                    pending = approve(base, browser.auth_headers())
                    assert browser.request("PUT", "/api/v1/auth/credentials", {"current_password": password, "password": "replacement password"})[0] == 204
                    for pair in devices[1:]:
                        assert http_request("GET", base + "/api/v1/cli/me", headers=bearer(pair))[0] == 401
                        assert refresh(base, pair["refresh_token"]).status_code == 401
                    assert exchange(base, pending).status_code == 401
            finally:
                stop_stravia_server(process, logs)
                assert not any(pair[key] in line for pair in devices + invalid
                               for key in ("access_token", "refresh_token") for line in logs)
    finally:
        if schema:
            storage_runtime["run_schema_action"]("drop", pg_url=pg_url, schema=schema)
