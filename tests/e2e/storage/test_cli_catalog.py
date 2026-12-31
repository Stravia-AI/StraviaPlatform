"""Real OAuth calls against the opt-in server host, not an inbound MCP session."""

import base64
import json
import socket
from contextlib import contextmanager

import pytest
import requests

from tests.common.helpers import (
    create_scoped_project, http_request, start_stravia_server, stop_stravia_server, wait_until_ready,
)
from tests.e2e.storage.test_cli_files import frame
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.storage.test_cli_task_results import restarted
from tests.e2e.storage.test_cli_tools import assert_limit, assert_tool_error, call, login, tools
from tests.e2e.storage.test_cost_and_billing import admin, priced_route
from tests.e2e.storage.test_usage_statistics import usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


@contextmanager
def catalog_host(env, binary, *flags):
    stop_stravia_server(env["process"], [])
    args = ["--data-dir", str(env["data_dir"]), "--host", "127.0.0.1", "--port", env["admin"].rsplit(":", 1)[1],
            *env["storage_runtime"]["server_args"](env["backend"]), *flags]
    process, logs = start_stravia_server(stravia_binary=binary, args=args)
    try:
        wait_until_ready(env["admin"] + "/readyz")
        yield
    finally:
        stop_stravia_server(process, logs)


def test_cli_extension_refresh_scope_and_admission(usage_env, stravia_binary):
    env = usage_env
    project = create_scoped_project(env["admin"], env["auth"], [])
    url, cli = tools(env, project), login(env)
    # A scope the host never registered must not silently fall back to the unified catalog.
    assert_tool_error(http_request("GET", url + "?scope=missing", headers=cli), 404, "scope_not_found")
    catalog = env["data_dir"] / "test-catalog.json"
    user = http_request("GET", env["admin"] + "/api/v1/cli/me", headers=cli)[1]["user"]["id"]
    entry = {"name": "extension.count", "parameter": "text", "project_id": project, "user_id": user}

    def publish(*entries):
        pending = catalog.with_suffix(".tmp")
        pending.write_text(json.dumps(entries), encoding="utf-8")
        pending.replace(catalog)

    def post(name="extension.count", suffix="", **arguments):
        return http_request("POST", f"{url}/{name}{suffix}", {"arguments": arguments}, cli)

    def names(suffix=""):
        status, body = http_request("GET", url + suffix, headers=cli)
        assert status == 200, body
        return {tool["name"] for tool in body["tools"]}

    publish()
    admin(env, "PATCH", f"projects/{project}", {"rpm_limit": 4})
    with catalog_host(env, stravia_binary, "--test-cli-catalog", str(catalog)):
        assert "extension.count" not in names()
        publish(entry)
        assert "extension.count" in names()
        assert http_request("GET", tools(env, "default") + "/extension.count", headers=cli)[0] == 404
        assert http_request("POST", tools(env, "default") + "/extension.count",
                            {"arguments": {"text": "abc"}}, cli)[0] == 404
        assert post(text="中文abc")[1]["structured_content"] == {"characters": 5}
        publish({**entry, "parameter": "sentence"})
        status, info = http_request("GET", url + "/extension.count", headers=cli)
        assert status == 200 and info["tool"]["input_schema"]["required"] == ["sentence"]
        assert post(text="old")[0] == 400
        assert post(sentence="./not-a-file")[1]["structured_content"] == {"characters": 12}
        scoped = "?scope=group%2Freports"
        publish({**entry, "scope": "group/reports"})
        assert "extension.count" not in names() and names(scoped) == {"extension.count"}
        commands = url.removesuffix("/tools") + "/commands" + scoped
        status, directory = http_request("GET", commands, headers=cli)
        assert status == 200
        actions = {item["path"]: item.get("args", []) for item in directory["commands"]}
        assert "read" not in actions and "tasks" not in actions
        assert not any(arg["name"] == "wait" for arg in actions["tools call"])
        assert post(text="wrong scope")[0] == 404
        assert post(suffix=scoped, text="abcd")[1]["structured_content"] == {"characters": 4}
        assert_limit(post(suffix=scoped, text="again"), "project_rpm_limit")
        publish({**entry, "user_id": "another-user"})
        assert "extension.count" not in names() and post(text="revoked")[0] == 404
        assert_tool_error(http_request("GET", commands, headers=cli), 404, "scope_not_found")
        publish({**entry, "name": "extension.renamed"})
        assert "extension.renamed" in names() and post(text="removed")[0] == 404
        publish()
        assert "extension.renamed" not in names() and post("extension.renamed", text="removed")[0] == 404


def test_public_agent_files_continuation_and_private_references(usage_env, stravia_binary):
    env = usage_env
    _, route, key = priced_route(env, "agent-research", input_modalities=("text", "file"))
    project = key["project_id"]
    other = create_scoped_project(env["admin"], env["auth"], [route["id"]])
    unbound = create_scoped_project(env["admin"], env["auth"], [])
    cli, second = login(env, project), login(env, other)
    url = tools(env, project)
    name = "agent_accounting"

    def run(target, **arguments):
        return http_request("POST", tools(env, target) + "/" + name,
                            {"arguments": {"prompt": "continue", "artifacts": [], **arguments}}, second, timeout=60)

    with catalog_host(env, stravia_binary, "--test-cli-accounting", route["id"]):
        status, listing = http_request("GET", url, headers=cli)
        assert status == 200 and [t["name"] for t in listing["tools"] if t["name"].startswith("agent_")] == [name]
        info = http_request("GET", url + "/" + name, headers=cli)[1]["tool"]
        assert set(info["input_schema"]["properties"]) == {"prompt", "artifacts", "previous_path"}
        for private in ("agent_media_understanding", "agent_audio_understanding"):
            assert http_request("GET", url + "/" + private, headers=cli)[0] == 404
            assert http_request("POST", url + "/" + private,
                                {"arguments": {"prompt": "direct", "artifacts": []}}, cli)[0] == 404
        assert http_request("GET", tools(env, unbound) + "/" + name, headers=cli)[0] == 404
        assert run(unbound)[0] == 404
        assert run(project, previous_path="bad")[0] == 400
        data = b"proof of an explicit attachment"
        file = {"pointer": "/artifacts/0/path", "mime_type": "text/plain", "size": len(data)}
        headers = {**cli, "Content-Type": "application/vnd.stravia.tool-files"}
        assert requests.post(url + "/" + name, headers=headers, data=frame(
            {"prompt": None, "artifacts": []}, [{**file, "pointer": "/prompt"}], data,
        ), timeout=60).status_code == 400
        response = requests.post(url + "/" + name, headers=headers, data=frame(
            {"prompt": "first question", "artifacts": [{"path": None}]}, [file], data,
        ), timeout=60)
        assert response.status_code == 200 and not response.json()["is_error"], response.text
        first = response.json()["structured_content"]
        asset = response.json()["files"][0]["path"]
        assert first["path"].startswith("stravia://turns/") and first["output"] == "ok"
        message, = env["attempts"]
        assert "first question" in message and base64.b64encode(data).decode() in message
        for params in ({"previous_path": first["path"]}, {"artifacts": [{"path": asset}]}):
            status, denied = run(other, **params)
            assert status == 200 and denied["is_error"] and "output" not in denied["structured_content"], denied
            assert denied["structured_content"]["error"]["code"] == "reference_unavailable"
        assert sum(env["attempts"].values()) == 1
        assert http_request("POST", env["admin"] + "/api/v1/cli/logout", headers=cli)[0] == 204
        status, result = run(project, previous_path=first["path"])
        assert status == 200 and not result["is_error"], result
        answer = result["structured_content"]
        assert answer["path"] != first["path"] and answer["output"] == "ok"
        assert sum(env["attempts"].values()) == 2


def test_agent_handoff_rechecks_route_without_new_usage(usage_env, stravia_binary):
    env = usage_env
    _, route, key = priced_route(env, "handoff", billing={"mode": "per_call", "amount": "0.03", "currency": "usd"})
    project = key["project_id"]
    admin(env, "DELETE", f"api-keys/{key['id']}")
    stop_stravia_server(env["process"], [])
    with restarted(env, stravia_binary, "--test-cli-accounting", route["id"]) as host:
        cli, url = login(host), tools(host, project)
        host["upstream"].block_media = True
        try:
            status, response = http_request("POST", url + "/agent_accounting",
                                            {"arguments": {"prompt": "blocked", "artifacts": []}}, cli, timeout=30)
            assert status == 200 and not response["is_error"], response
            task = response["structured_content"]["path"]
            assert task.startswith("stravia://tool-executions/") and host["entered"].wait(10)
        finally:
            host["release"].set()
        status, result = call(url, cli, path=task, body={"wait": 30})
        assert status == 200 and not result["is_error"], result
        original = result["structured_content"]["result"]
        assert original["output"] == "ok" and original["path"].startswith("stravia://turns/")
        assert call(tools(host, "default"), cli, path=task)[1]["is_error"]
        _wait_for("one Agent charge", lambda: admin(host, "GET", "user-quota/spend")["spend"]["spent"] == "0.03")
        admin(host, "PATCH", f"projects/{project}", {"is_enabled": False})
        assert call(url, cli, path=task) == (200, result)
        admin(host, "PATCH", f"projects/{project}", {"allow_all_models": False, "model_ids": []})
        assert call(url, cli, path=task)[0] == 403
        assert admin(host, "GET", f"projects/{project}")["spend"]["spent"] == "0.03"
        assert sum(host["attempts"].values()) == 1


@pytest.mark.parametrize("outcome", ["completed", "failed"])
def test_host_handoff_keeps_original_scope_and_checks_revocation(usage_env, stravia_binary, outcome):
    env = usage_env
    cli = login(env)
    user = http_request("GET", env["admin"] + "/api/v1/cli/me", headers=cli)[1]["user"]["id"]
    catalog = env["data_dir"] / "extensions.json"
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 1})
    stop_stravia_server(env["process"], [])
    with socket.create_server(("127.0.0.1", 0)) as barrier:
        barrier.settimeout(10)
        entry = {"name": "extension.count", "parameter": "text", "scope": "group/a", "project_id": "default",
                 "user_id": user, "barrier_port": barrier.getsockname()[1]}
        catalog.write_text(json.dumps([entry]), encoding="utf-8")
        with restarted(env, stravia_binary, "--test-cli-catalog", str(catalog)) as host:
            url = tools(host, "default")
            endpoint = url + "/extension.count?scope=group%2Fa"
            status, response = http_request("POST", endpoint, {"arguments": {"text": "abc"}}, cli, timeout=30)
            assert status == 200 and not response["is_error"], response
            task = response["structured_content"]["path"]
            with barrier.accept()[0] as connection:
                if outcome == "completed":
                    connection.sendall(b"1")
            status, terminal = call(url, cli, path=task, body={"wait": 15})
            assert status == 200 and terminal["structured_content"]["status"] == outcome, terminal
            if outcome == "completed":
                assert terminal["structured_content"]["result"] == {"characters": 3}
            else:
                assert terminal["structured_content"]["error"]["code"] == "test_barrier_failed"
            assert call(url, cli, path=task) == (200, terminal)
            assert http_request("POST", endpoint, {"arguments": {"text": "abc"}}, cli)[0] == 429
            catalog.write_text("invalid private catalog", encoding="utf-8")
            assert_tool_error(call(url, cli, path=task), 503, "configuration_unavailable")
            catalog.write_text(json.dumps([entry]), encoding="utf-8")
            assert call(url, cli, path=task) == (200, terminal)
            catalog.write_text(json.dumps([{**entry, "scope": "unified"}]), encoding="utf-8")
            assert call(url, cli, path=task)[0] == 403
