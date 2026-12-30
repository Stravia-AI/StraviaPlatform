"""Observe handoff through the native CLI, real Server and a gated upstream."""

import base64
import json
import os
import signal
import threading

import pytest

from tests.common.helpers import create_scoped_project, http_request, stop_stravia_server
from tests.e2e.admin.test_cli_session import devices
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_files import Relay
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import call, rejected, success
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.storage.test_cli_catalog import catalog_host
from tests.e2e.storage.test_cli_task_results import ORIGIN, configure_media_task, pages, restarted  # noqa: F401
from tests.e2e.storage.test_cli_tools import call as http_call, login, set_fetch, tools
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_usage_statistics import PNG, _run_sql, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def test_queued_download_returns_a_fresh_grant_not_a_background_task(cli, usage_env, stravia_binary, tmp_path):
    authorize(cli, usage_env)
    source = tmp_path / "notes.txt"
    source.write_bytes(b"private file")
    ref = success(cli("read", "--file", source))["files"][0]["path"]
    with catalog_host(usage_env, stravia_binary, "--test-tool-wait-elapsed"):
        # 另一台设备拿到的也应是短期授权，而不是含授权的持久任务。
        status, result = http_call(tools(usage_env, "default"), login(usage_env), path=ref + ":download")
        assert status == 200 and not result["is_error"]
        delivery = result["structured_content"]
        state = delivery.get("status")
        assert state not in ("pending", "running")
        assert delivery["path"] == ref and delivery["size"] == source.stat().st_size
        output = tmp_path / "saved.txt"
        success(cli("download", ref, "--output", output))
        assert output.read_bytes() == source.read_bytes()


def test_fast_read_and_handed_off_read_use_the_same_call_once(cli, usage_env, stravia_binary, pages):
    entered, release, requests = pages
    set_fetch(usage_env, "default", True)
    authorize(cli, usage_env)
    release["ok"].set()
    fast = success(cli("read", ORIGIN + "ok", "--wait"))["structured_content"]
    assert fast["content"] == "retained page" and "status" not in fast
    stop_stravia_server(usage_env["process"], [])
    with restarted(usage_env, stravia_binary) as env:
        authorize(cli, env)
        release["ok"].clear()
        entered["ok"].clear()
        task = success(cli(*call(ORIGIN + "ok")))["structured_content"]
        path = task["path"]
        assert path.startswith("stravia://tool-executions/") and task["status"] in ("pending", "running")
        assert entered["ok"].wait(10)
        current = success(cli("tasks", path))
        assert current["structured_content"] == {"path": path, "status": "running"}
        assert success(cli(*call(path))) == current == success(cli("read", path))
        generic = ("tools", "call", "StraviaRead", "--args", json.dumps({"path": path, "body": {"wait": 0}}))
        assert success(cli(*generic)) == current
        rejected(cli(*generic, "--wait"), 2)
        for seconds in ("0", "-1", "901", "0.5"):
            rejected(cli("tasks", path, f"--wait={seconds}"), 2)
        rejected(cli("tasks", ORIGIN + "failure"), 2)
        release["ok"].set()
        completed = success(cli("tasks", path, "--wait"))
        assert completed["structured_content"]["status"] == "completed"
        assert completed["structured_content"]["path"] == path
        assert completed["structured_content"]["result"]["content"] == fast["content"]
        assert completed == success(cli("tools", "call", "StraviaRead", "--args",
                                        json.dumps({"path": path, "body": {"wait": 120}})))
        assert requests == ["ok", "ok"]


@pytest.mark.skipif(os.name != "posix", reason="SIGINT and PTY")
def test_wait_delivers_reference_before_interrupt_and_observes_terminal_failure(cli, usage_env, stravia_binary, pages):
    entered, release, requests = pages
    set_fetch(usage_env, "default", True)
    stop_stravia_server(usage_env["process"], [])
    with restarted(usage_env, stravia_binary) as env:
        authorize(cli, env)
        with cli.running(*call(ORIGIN + "ok"), "--wait", "--json") as process:
            progress = process.stderr.readline()
            assert "stravia://tool-executions/" in progress and "default" in progress, progress
            path = next(word for word in progress.split() if word.startswith("stravia://"))
            assert entered["ok"].wait(10)
            process.send_signal(signal.SIGINT)
            stdout, stderr = process.communicate(timeout=5)
            assert process.returncode == 1 and not stdout and "interrupt" in stderr.lower()
        assert path in cli.terminal("tasks", path)
        timeout = cli("tasks", path, "--wait=1")
        rejected(timeout, 1)
        assert path in timeout.stderr and "timed out" in timeout.stderr
        release["ok"].set()
        completed = success(cli("tasks", path, "--wait"))["structured_content"]
        assert completed["path"] == path and completed["result"]["content"] == "retained page"
        terminal = cli.terminal("tasks", path)
        assert path in terminal and "completed" in terminal and "retained page" in terminal
        with cli.running("read", ORIGIN + "failure", "--wait") as process:
            progress = process.stderr.readline()
            assert "stravia://tool-executions/" in progress
            failed = next(word for word in progress.split() if word.startswith("stravia://"))
            release["failure"].set()
            stdout, stderr = process.communicate(timeout=10)
            assert process.returncode == 1 and not stdout and "failed" in stderr and failed in stderr
        for command in (("tasks", failed), call(failed)):
            result = cli(*command)
            rejected(result, 1)
            assert "failed" in result.stderr and failed in result.stderr
        pending = success(cli("read", ORIGIN + "pending"))["structured_content"]["path"]
        assert entered["pending"].wait(10)
    with restarted(usage_env, stravia_binary) as env:
        release["pending"].set()
        authorize(cli, env)
        interrupted = cli("tasks", pending, "--wait")
        rejected(interrupted, 1)
        assert "interrupted" in interrupted.stderr and pending in interrupted.stderr
        assert success(cli("tasks", path))["structured_content"] == completed
        assert requests == ["ok", "failure", "pending"]


@pytest.mark.skipif(os.name != "posix", reason="SIGINT")
def test_wait_keeps_interrupt_during_identity_recheck(cli, usage_env, stravia_binary, pages):
    entered, release, requests = pages
    set_fetch(usage_env, "default", True)
    submitted = threading.Event()
    checking = threading.Event()
    resume = threading.Event()

    class Recheck(Relay):
        base = usage_env["admin"]

        def do_POST(self):
            if "/tools/" in self.path:
                submitted.set()
            super().do_POST()

        def do_GET(self):
            if submitted.is_set() and self.path.endswith("/cli/me"):
                checking.set()
                assert resume.wait(10)
            super().do_GET()

    with catalog_host(usage_env, stravia_binary, "--test-tool-wait-elapsed"), loopback(Recheck) as instance:
        authorize(cli, usage_env, instance=instance)
        with cli.running("read", ORIGIN + "ok", "--wait") as process:
            try:
                progress = process.stderr.readline()
                path = next(word for word in progress.split() if word.startswith("stravia://tool-executions/"))
                assert checking.wait(10)
                process.send_signal(signal.SIGINT)
            finally:
                resume.set()
            stdout, stderr = process.communicate(timeout=5)
            assert process.returncode == 1 and not stdout and "interrupt" in stderr.lower() and path in stderr
        assert entered["ok"].wait(10)
        release["ok"].set()
        completed = success(cli("tasks", path, "--wait"))["structured_content"]
        assert completed["result"]["content"] == "retained page" and requests == ["ok"]


def test_lost_response_distinguishes_unknown_submission_from_lost_wait(cli, usage_env, stravia_binary, pages):
    entered, release, requests = pages
    set_fetch(usage_env, "default", True)
    stop_stravia_server(usage_env["process"], [])
    with restarted(usage_env, stravia_binary) as env:
        posts = []
        references = []

        class Drop(Relay):
            base = env["admin"]

            def do_POST(self):
                if self.path.endswith("/cli/token"):
                    return super().do_POST()
                body = self.rfile.read(int(self.headers["Content-Length"]))
                arguments = json.loads(body)["arguments"]
                posts.append(arguments)
                if "body" in arguments:
                    release["failure"].set()
                response = self.forward(body)
                references.append(response.json()["structured_content"]["path"])
                if arguments["path"] == ORIGIN + "failure":
                    return self.reply(response)
                if arguments["path"] == ORIGIN + "ok":
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(response.content)))
                    self.end_headers()
                    self.wfile.write(response.content[:-1])
                self.close_connection = True

        with loopback(Drop) as instance:
            authorize(cli, env, instance=instance)
            lost = cli("read", ORIGIN + "ok", "--wait")
            rejected(lost, 1)
            assert "unknown" in lost.stderr and "No task reference" in lost.stderr
            assert "stravia://" not in lost.stderr and entered["ok"].wait(10)
            release["ok"].set()
            known = cli(*call(ORIGIN + "failure"), "--wait=30")
            rejected(known, 1)
            first, second, query = references
            assert second == query and second in known.stderr and first not in known.stderr
            assert "unknown" not in known.stderr and "No task reference" not in known.stderr
            assert posts == [{"path": ORIGIN + "ok"}, {"path": ORIGIN + "failure"},
                             {"path": second, "body": {"wait": 30}}]
            assert requests == ["ok", "failure"]


@pytest.mark.parametrize("change", ["expire", "rotate", "replace", "revoke", "subject", "project"])
def test_wait_revalidates_only_the_original_login_and_project(cli, usage_env, stravia_binary, pages, change, tmp_path):
    entered, release, requests = pages
    env = usage_env
    set_fetch(env, "default", True)
    posts = []
    delivered = []

    class DuringHandoff(Relay):
        base = env["admin"]

        def do_GET(self):
            response = self.forward()
            if delivered and self.path.endswith("/cli/me") and change in ("subject", "project"):
                identity = response.json()
                if change == "subject":
                    identity["user"]["id"] = "different-user"
                else:
                    identity["projects"] = []
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(identity).encode())
                return
            self.reply(response)

        def do_POST(self):
            if "/tools/" not in self.path:
                return super().do_POST()
            body = self.rfile.read(int(self.headers["Content-Length"]))
            posts.append(json.loads(body)["arguments"]["path"])
            response = self.forward(body)
            if len(posts) == 1:
                assert entered["ok"].wait(10)
                device, = devices(env)
                if change in ("expire", "rotate"):
                    slot = "%s" if env["backend"] == "postgres" else "?"
                    _run_sql(env, [("UPDATE cli_grants SET access_expires_at='epoch' WHERE id=" + slot, (device,))])
                    if change == "rotate":
                        success(cli("status"))
                elif change == "replace":
                    authorize(cli, env, instance=instance)
                elif change == "revoke":
                    assert http_request("DELETE", self.base + "/api/v1/cli/devices/" + device, headers=env["auth"])[0] == 204
                delivered.append(response.json()["structured_content"]["path"])
                index = tmp_path / "home/.stravia-cli/profiles.json"
                profiles = json.loads(index.read_text())
                profiles["bindings"] = [{"anchor": str((tmp_path / "repo").resolve()), "local": True,
                                         "profile": "default", "project_id": "not-the-original", "instance": instance}]
                index.write_text(json.dumps(profiles))
                release["ok"].set()
            self.reply(response)

    with catalog_host(env, stravia_binary, "--test-tool-wait-elapsed"), loopback(DuringHandoff) as instance:
        authorize(cli, env, instance=instance)
        result = cli("read", ORIGIN + "ok", "--wait")
        task, = delivered
        assert task in result.stderr
        if change in ("expire", "rotate"):
            assert result.returncode == 0 and json.loads(result.stdout)["structured_content"]["result"]["content"] == "retained page"
            assert posts == [ORIGIN + "ok", task]
        else:
            rejected(result, {"replace": 1, "revoke": 3, "subject": 1, "project": 4}[change])
            assert posts == [ORIGIN + "ok"]
        assert requests == ["ok"]
        if change == "replace":
            recovered = success(cli("tasks", task, "--project", "default", "--wait"))
            assert recovered["structured_content"]["result"]["content"] == "retained page"


def test_task_scope_survives_new_login_but_not_revocation_or_expiry(cli, usage_env, stravia_binary, pages, tmp_path):
    entered, release, requests = pages
    project = create_scoped_project(usage_env["admin"], usage_env["auth"], [])
    set_fetch(usage_env, project, True)
    stop_stravia_server(usage_env["process"], [])
    with restarted(usage_env, stravia_binary) as env:
        authorize(cli, env, project)
        config = tmp_path / "home/.stravia-cli/config.toml"
        config.write_text("[tools]\ntasks = false\n")
        for command in (("read",), ("tools", "call")):
            help_text = cli(*command, "--help")
            assert help_text.returncode == 0 and "--wait" not in help_text.stdout
        rejected(cli("read", ORIGIN + "ok", "--wait"), 4)
        rejected(cli(*call(ORIGIN + "ok"), "--wait=30"), 4)
        assert requests == []
        path = success(cli("read", ORIGIN + "ok"))["structured_content"]["path"]
        assert entered["ok"].wait(10)
        rejected(cli("tasks", path), 4)
        config.unlink()
        for command in (("read",), ("tools", "call"), ("tasks",)):
            assert "--wait" in cli(*command, "--help").stdout
        release["ok"].set()
        expected = success(cli("tasks", path, "--wait"))
        assert expected["structured_content"]["result"]["content"] == "retained page"
        device, = devices(env)
        assert http_request("DELETE", env["admin"] + "/api/v1/cli/devices/" + device, headers=env["auth"])[0] == 204
        revoked = cli("tasks", path)
        rejected(revoked, 3)
        authorize(cli, env)
        other = cli("tasks", path)
        rejected(other, 1)
        unknown = cli("tasks", "stravia://tool-executions/" + "z" * 28)
        assert other.stderr == unknown.stderr and "default" in other.stderr
        task = ("tasks", path, "--project", project)
        config.write_text("[tools]\nweb_fetch = false\n")
        assert success(cli(*task)) == expected
        config.write_text("[tools]\nStraviaRead = false\n")
        rejected(cli(*task), 4)
        config.write_text("[tools]\ntasks = false\n")
        tool = success(cli("tools", "describe", "StraviaRead", "--project", project))["tool"]
        assert "tool-executions" not in tool["description"] and "HTTP(S)" in tool["description"]
        assert "wait" not in tool["input_schema"]["properties"]["body"]["properties"]
        assert tool in success(cli("tools", "list", "--project", project))["tools"]
        config.write_text("[tools]\ntasks = false\nweb_fetch = false\n")
        combined = success(cli("tools", "describe", "StraviaRead", "--project", project))["tool"]
        assert "tool-executions" not in combined["description"] and "HTTP(S)" not in combined["description"]
        assert ":download" in combined["description"]
        assert "stravia://history/" in combined["description"]
        fields = combined["input_schema"]["properties"]["body"]["properties"]
        assert "question" in fields and "wait" not in fields
        for command in (("tasks", path), ("read", path), call(path), ("read", ORIGIN + "ok", "--wait")):
            rejected(cli(*command, "--project", project), 4)
        config.unlink()
        set_fetch(env, project, False)
        denied = cli(*task)
        rejected(denied, 4)
        set_fetch(env, project, True)
        binding = "%s" if env["backend"] == "postgres" else "?"
        _run_sql(env, [("UPDATE public_tool_executions SET expires_at='epoch' WHERE id=" + binding, (path.rsplit("/", 1)[1],))])
        expired = cli(*task)
        rejected(expired, 1)
        assert "execution_unavailable" in expired.stderr and project in expired.stderr
        assert all("retained page" not in result.stderr for result in (revoked, other, denied, expired))
        assert requests == ["ok"]


def test_media_wait_keeps_files_and_never_charges_again_when_limited_or_disabled(cli, usage_env, stravia_binary, tmp_path):
    project, _, _ = configure_media_task(usage_env)
    stop_stravia_server(usage_env["process"], [])
    with restarted(usage_env, stravia_binary) as env:
        authorize(cli, env, project)
        config = tmp_path / "home/.stravia-cli/config.toml"
        config.write_text("[tools]\nweb_fetch = false\ntasks = false\n")
        info = success(cli("tools", "describe", "StraviaRead"))["tool"]
        fields = info["input_schema"]["properties"]["body"]["properties"]
        assert {"question", "attachments"} <= fields.keys() and "wait" not in fields
        assert "body.attachments" in info["description"] and "tool-executions" not in info["description"]
        config.write_text("[tools]\nweb_fetch = false\n")
        source = tmp_path / "repo/pixel.png"
        source.write_bytes(base64.b64decode(PNG))
        env["upstream"].block_media = True
        with cli.running("read", "--file", source, "--wait", "--json") as process:
            try:
                assert env["entered"].wait(10)
                progress = process.stderr.readline()
                assert "stravia://tool-executions/" in progress and project in progress
            finally:
                env["release"].set()
            stdout, stderr = process.communicate(timeout=10)
            assert process.returncode == 0 and not stderr, stderr
        delivery = json.loads(stdout)
        file, = delivery["files"]
        task = delivery["structured_content"]
        assert task["status"] == "completed" and task["path"] in progress
        assert task["result"]["report"]["artifacts"] == [{"path": file["path"]}]
        assert file["size"] == source.stat().st_size and delivery["project_id"] == project
        _wait_for("media charge", lambda: admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.03")
        for method, scope in (("PUT", "user-quota/spend"), ("PATCH", "projects/" + project)):
            admin(env, method, scope, {"spend_limit": "0.03"})
            blocked = cli("read", file["path"], "--wait")
            rejected(blocked, 1)
            assert "limit" in blocked.stderr and "unknown" not in blocked.stderr
            assert success(cli("tasks", task["path"], "--wait"))["structured_content"] == task
            admin(env, method, scope, {"spend_limit": None})
        admin(env, "PATCH", "projects/" + project, {"is_enabled": False})
        rejected(cli(*call(file["path"])), 4)
        assert success(cli(*call(task["path"])))["structured_content"] == task
        assert sum(env["attempts"].values()) == 1
        for scope in ("user-quota/spend", "projects/" + project):
            assert admin(env, "GET", scope)["spend"]["spent"] == "0.03"
