"""Run the native client with a private home and a separate working tree."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import psycopg
import subprocess
import sys
import time
import tomllib
from urllib.parse import parse_qsl, urlsplit

import pytest
import requests

from tests.common.helpers import create_scoped_project, http_request, resolve_stravia_binary

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


@pytest.fixture
def cli(repo_root, tmp_path):
    server = resolve_stravia_binary(repo_root)
    binary = Path(os.environ.get("STRAVIA_CLI_BINARY", server.with_name("stravia" + server.suffix)))
    home, repo = tmp_path / "home", tmp_path / "repo"
    home.mkdir()
    repo.mkdir()
    (repo / ".git").mkdir()
    return isolated_cli(binary, home, repo)


def isolated_cli(binary, home, repo):
    """用指定的隔离登录和工作目录执行同一个原生客户端，包括 PTY 与管道。"""
    env = {
        key: value
        for key, value in os.environ.items()
        if key.lower() not in ("http_proxy", "https_proxy", "all_proxy", "no_proxy")
    }
    env.update(
        HOME=str(home),
        USERPROFILE=str(home),
        NO_PROXY="localhost,127.0.0.1,::1,*",
        no_proxy="localhost,127.0.0.1,::1,*",
    )

    class Client:
        def route_http_to(self, proxy, *, include_loopback=False, no_proxy=None):
            # 只有故障注入用的独立终端才代理本机宿主；浏览器回跳始终直连。
            direct = ("" if include_loopback else "127.0.0.1") if no_proxy is None else no_proxy
            env.update(HTTP_PROXY=proxy, http_proxy=proxy, NO_PROXY=direct, no_proxy=direct)

        def __call__(self, *args, cwd=repo, stdin=subprocess.DEVNULL, timeout=15):
            return subprocess.run([binary, *args], cwd=cwd, env=env, stdin=stdin,
                                  capture_output=True, text=True, timeout=timeout)

        @contextmanager
        def running(self, *args):
            with subprocess.Popen([binary, *args], cwd=repo, env=env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as process:
                try:
                    yield process
                finally:
                    if process.poll() is None:
                        process.kill()

        def terminal(self, *args):
            import pty
            import select

            master, slave = pty.openpty()
            try:
                run = subprocess.run([binary, *args], cwd=repo, env=env, stdout=slave,
                                     stderr=subprocess.PIPE, timeout=10, check=True)
                assert not run.stderr and select.select([master], [], [], 2)[0]
                return os.read(master, 4096).decode().replace("\r\n", "\n")
            finally:
                os.close(slave)
                os.close(master)

        @contextmanager
        def confirming(self, *args):
            import pty

            master, slave = pty.openpty()
            try:
                with subprocess.Popen([binary, *args], cwd=repo, env=env, stdin=slave,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as process:
                    try:
                        for line in process.stderr:
                            if "[y/N]" in line:
                                break
                        else:
                            pytest.fail("Missing confirmation prompt")
                        yield process
                        os.write(master, b"y\n")
                        process.wait(timeout=5)
                    finally:
                        if process.poll() is None:
                            process.kill()
            finally:
                os.close(slave)
                os.close(master)

        @contextmanager
        def device_terminal(self, instance, slave, *options, timeout=20, **overrides):
            terminal_env = {**env, "TERM": "xterm-256color"}
            terminal_env.pop("NO_COLOR", None)
            terminal_env.update(overrides)
            with subprocess.Popen(
                [binary, "login", "--instance", instance, "--device", "--timeout", str(timeout), *options],
                cwd=repo, env=terminal_env, stdin=slave, stdout=subprocess.PIPE, stderr=slave,
            ) as process:
                try:
                    yield process
                finally:
                    if process.poll() is None:
                        process.kill()

        @contextmanager
        def device(self, instance):
            with subprocess.Popen(
                [binary, "login", "--instance", instance, "--device", "--timeout", "20"],
                cwd=repo, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            ) as process:
                try:
                    prompt = []
                    for line in process.stderr:
                        prompt.append(line)
                        if line.startswith("Code: "):
                            break
                    else:
                        pytest.fail("Missing device code prompt")
                    assert instance + "/cli/authorize?device\n" in prompt
                    code = line.split()[1]
                    prompt.append(process.stderr.readline())
                    yield process, code, "".join(prompt)
                finally:
                    if process.poll() is None:
                        process.kill()

        @contextmanager
        def login(self, instance, *options, stdin=subprocess.DEVNULL, launcher_dir=None, timeout=10):
            browser = ["--no-browser"] if launcher_dir is None else []
            login_env = env if launcher_dir is None else {**env, "PATH": str(launcher_dir)}
            with subprocess.Popen(
                [binary, "login", "--instance", instance, *browser, "--timeout", str(timeout), *options],
                cwd=repo, env=login_env, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            ) as process:
                try:
                    lines = []
                    for line in process.stderr:
                        lines.append(line)
                        if line.startswith(instance + "/cli/authorize?"):
                            break
                    else:
                        pytest.fail("Missing authorization URL")
                    yield process, dict(parse_qsl(urlsplit(lines[-1]).query)), "".join(lines)
                finally:
                    if process.poll() is None:
                        process.kill()

    return Client()


def test_help_and_explicit_output(cli):
    help_text = cli("--help").stdout
    assert all(option in help_text for option in ("login", "logout", "status", "--json", "--text"))
    login = cli("login", "--help").stdout
    assert all(option in login for option in ("--instance", "--no-browser", "--device", "--timeout"))
    assert "paste the full callback URL" in " ".join(login.split())
    assert cli("login", "--device", "--no-browser").returncode == 2
    result = cli("status", "--json", "--text")
    assert result.returncode == 2 and not result.stdout and result.stderr


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
def test_output_follows_stdout_unless_overridden(cli, admin_env):
    stdout, _ = authorize(cli, admin_env)
    terminal = cli.terminal("status")
    assert terminal == cli("--text", "status").stdout
    assert not terminal.lstrip().startswith("{")
    assert all(value in terminal for value in (admin_env["admin"], "admin", "default", "login"))
    assert json.loads(cli.terminal("status", "--json")) == json.loads(stdout)
    logout = cli("logout", "--text")
    assert logout.returncode == 0 and admin_env["admin"] in logout.stdout and not logout.stdout.startswith("{")


def test_status_needs_login(cli):
    result = cli("status")
    assert result.returncode == 3
    assert not result.stdout and "login" in result.stderr


def finish_login(process, timeout=5):
    # 登录只输出短提示和身份。沿用读取提示的文本流，避免 communicate 跳过已预读的数据。
    process.wait(timeout=timeout)
    return process.stdout.read(), process.stderr.read()


@pytest.fixture
def login_terminal():
    import pty
    import termios

    master, slave = pty.openpty()
    original = termios.tcgetattr(slave)
    try:
        yield master, slave
        assert termios.tcgetattr(slave) == original
    finally:
        os.close(master)
        os.close(slave)


def wait_for_paste(process):
    for line in process.stderr:
        if "Input is hidden" in line:
            return
    pytest.fail("Missing callback URL prompt")


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
def test_paste_callback_retries_invalid_input_and_preserves_json(cli, admin_env, login_terminal):
    import select

    master, slave = login_terminal
    base = admin_env["admin"]
    with cli.login(base, "--json", stdin=slave) as (process, params, prompt):
        wait_for_paste(process)
        status, response = http_request("POST", base + "/api/v1/cli/authorize", {
            **params, "approved": True, "project_id": "default",
        }, admin_env["auth"])
        assert status == 200
        callback = response["redirect_uri"]
        code = dict(parse_qsl(urlsplit(callback).query))["code"]
        invalid_urls = (
            callback.replace(params["state"], "wrong"), callback.replace("/callback", "/other"),
            callback + "#fragment", callback + "&error=access_denied", callback + "&code=duplicate",
            callback.replace(code, code[:-1]), callback.replace(code, "!" + code[1:]),
        )
        for invalid in invalid_urls:
            os.write(master, (invalid + "\n").encode())
        os.write(master, (callback + "\n").encode())
        stdout, stderr = finish_login(process)
        assert process.returncode == 0 and stderr.count("Invalid callback URL") == len(invalid_urls)
        assert "Signed in" in stderr and json.loads(stdout) == json.loads(cli("status").stdout)
        assert code not in prompt + stdout + stderr
        assert not select.select([master], [], [], 0)[0]


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
@pytest.mark.parametrize(("reason", "interrupt"), [
    ("cancelled", "SIGINT"), ("cancelled", "SIGTERM"), ("cancelled", "SIGHUP"),
    ("timed out", None), ("denied", None),
])
def test_incomplete_paste_is_discarded_before_returning_to_shell(cli, admin_env, login_terminal, reason, interrupt):
    import select

    master, slave = login_terminal
    timeout = 1 if reason == "timed out" else 10
    with cli.login(admin_env["admin"], stdin=slave, timeout=timeout) as (process, params, _):
        wait_for_paste(process)
        partial = f"{params['redirect_uri']}?state={params['state']}&code=unsubmitted"
        os.write(master, partial.encode())
        if interrupt:
            process.send_signal(getattr(signal, interrupt))
        elif reason == "denied":
            query = {"state": params["state"], "error": "access_denied"}
            assert requests.get(params["redirect_uri"], params=query, timeout=3).status_code == 200
        stdout, stderr = finish_login(process)
        assert not stdout and process.returncode == (4 if reason == "denied" else 1)
        assert reason in stderr and "unsubmitted" not in stderr
        assert not select.select([master], [], [], 0)[0]
        os.write(master, b"next-command\n")
        assert select.select([slave], [], [], 2)[0]
        assert os.read(slave, 4096) == b"next-command\n"


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY and SIGSTOP")
def test_loopback_and_paste_have_one_winner(cli, admin_env, login_terminal):
    master, slave = login_terminal
    base = admin_env["admin"]
    with cli.login(base, stdin=slave) as (process, params, _):
        wait_for_paste(process)
        status, response = http_request("POST", base + "/api/v1/cli/authorize", {
            **params, "approved": True, "project_id": "default",
        }, admin_env["auth"])
        assert status == 200
        callback = urlsplit(response["redirect_uri"])
        with socket.create_connection((callback.hostname, callback.port), timeout=3) as conn:
            # 暂停 CLI，让两个有效结果都在恢复时就绪，不依赖调度先后。
            process.send_signal(signal.SIGSTOP)
            try:
                assert os.WIFSTOPPED(os.waitpid(process.pid, os.WUNTRACED)[1])
                conn.sendall(f"GET {callback.path}?{callback.query} HTTP/1.1\r\nHost: {callback.netloc}\r\n"
                             "Connection: close\r\n\r\n".encode())
                os.write(master, f"{params['redirect_uri']}?state={params['state']}&error=access_denied\n".encode())
            finally:
                process.send_signal(signal.SIGCONT)
            stdout, stderr = finish_login(process)
            try:
                response_line = conn.makefile("rb").readline()
            except ConnectionResetError:
                response_line = b""
        if process.returncode == 0:
            assert b" 200 " in response_line and json.loads(stdout) == json.loads(cli("status").stdout)
        else:
            assert process.returncode == 4 and "denied" in stderr and not stdout
            assert b" 200 " not in response_line and cli("status").returncode == 3


@pytest.mark.skipif(os.name != "nt", reason="Windows console via ConPTY")
def test_windows_paste_hides_callback(cli, admin_env, repo_root, tmp_path):
    from winpty import PtyProcess

    server = resolve_stravia_binary(repo_root)
    binary = os.environ.get("STRAVIA_CLI_BINARY", str(server.with_name("stravia.exe")))
    env = dict(os.environ, HOME=str(tmp_path / "home"), USERPROFILE=str(tmp_path / "home"), NO_PROXY="*")
    terminal = PtyProcess.spawn([binary, "login", "--instance", admin_env["admin"], "--no-browser", "--timeout", "10"],
                                env=env, dimensions=(40, 160))
    deadline = time.monotonic() + 15

    def until(prompt):
        output = ""
        while prompt not in output:
            terminal.fileobj.settimeout(max(0.01, deadline - time.monotonic()))
            output += terminal.read()
        return output

    try:
        until("paste the full callback URL")
        terminal.write("http://127.0.0.1:1234/callback?code=hidden-input-marker\r")
        assert "hidden-input-marker" not in until("Invalid callback URL")
    finally:
        terminal.close(force=True)


@pytest.mark.skipif(sys.platform != "linux", reason="xdg-open")
@pytest.mark.parametrize("present", [True, False])
def test_browser_launcher_failure_allows_paste(cli, admin_env, login_terminal, tmp_path, present):
    master, slave = login_terminal
    if present:
        (tmp_path / "xdg-open").symlink_to(shutil.which("false"))
    with cli.login(admin_env["admin"], stdin=slave, launcher_dir=tmp_path) as (process, params, _):
        wait_for_paste(process)
        os.write(master, f"{params['redirect_uri']}?state={params['state']}&error=access_denied\n".encode())
        stdout, stderr = finish_login(process)
        assert not stdout and process.returncode == 4 and "denied" in stderr


def test_only_matching_browser_can_finish_login(cli, admin_env):
    with cli.login(admin_env["admin"]) as (process, params, _):
        callback = params["redirect_uri"]
        assert urlsplit(callback).hostname == "127.0.0.1"
        query = {"state": params["state"], "error": "access_denied"}
        assert requests.get(callback + "/other", params=query, timeout=3).status_code == 404
        assert requests.get(callback, params={**query, "state": "wrong"}, timeout=3).status_code == 400
        assert requests.get(callback, params=query, timeout=3).status_code == 200
        stdout, stderr = finish_login(process)
        assert not stdout and stderr and process.returncode == 4
        assert "paste the full callback URL" not in stderr
        assert f"stravia login --device --instance {admin_env['admin']}" in stderr
    assert cli("status").returncode == 3


def authorize(cli, admin_env, project="default", *, instance=None, options=()):
    base = admin_env["admin"]
    with cli.login(instance or base, *options) as (process, params, prompt):
        status, response = http_request("POST", base + "/api/v1/cli/authorize", {
            **params, "approved": project is not None, "project_id": project,
        }, admin_env["auth"])
        assert status == 200
        callback = response["redirect_uri"]
        result = requests.get(callback, timeout=3)
        assert result.status_code == 200
        stdout, stderr = finish_login(process)
        if project is None:
            assert process.returncode == 4 and not stdout
        else:
            assert process.returncode == 0, stderr
            code = dict(parse_qsl(urlsplit(callback).query))["code"]
            assert code not in stdout + stderr + prompt + result.text
        return stdout, prompt + stderr


def advance_idle(env, device, days):
    # Move the isolated login's two deadlines instead of sleeping or changing the host clock.
    with psycopg.connect(env["dsn"]) as db:
        db.execute("UPDATE cli_grants SET access_expires_at=date_trunc('second', now()), expires_at=date_trunc('second', now())+make_interval(secs => %s) WHERE id=%s",
                   ((30 - days) * 86400, device))


def test_login_text_aligns_summary_without_terminal_controls(cli, admin_env):
    stdout, prompt = authorize(cli, admin_env, options=("--text",))
    assert "\x1b" not in prompt + stdout
    rows = stdout.splitlines()
    assert [line.split(":", 1)[0].strip() for line in rows] == ["Instance", "User", "Project", "Source"]
    assert len({line.index(line.split(":", 1)[1].strip()) for line in rows}) == 1


def read_until(master, marker):
    import select

    output = bytearray()
    deadline = time.monotonic() + 5
    while marker not in output:
        assert select.select([master], [], [], max(0, deadline - time.monotonic()))[0], marker
        output.extend(os.read(master, 4096))
    return bytes(output)


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
@pytest.mark.parametrize(("options", "overrides", "approve"), [
    (("--json",), {}, True), (("--json",), {}, False),
    ((), {"NO_COLOR": "1"}, False), ((), {"TERM": "dumb"}, False),
])
def test_device_plain_terminal(cli, admin_env, login_terminal, options, overrides, approve):
    master, slave = login_terminal
    with cli.device_terminal(admin_env["admin"], slave, *options, **overrides) as process:
        prompt = read_until(master, b"Waiting for approval")
        if approve:
            code = re.search(rb"Code: ([A-Z0-9]{5}-[A-Z0-9]{5})", prompt)
            assert code
            decide_device(admin_env, code[1].decode(), True)
            assert process.wait(timeout=15) == 0
            assert json.loads(process.stdout.read()) == json.loads(cli("status").stdout)
            output = prompt + read_until(master, admin_env["admin"].encode() + b".\r\n")
            assert b"Signed in" in output
        else:
            process.send_signal(signal.SIGINT)
            assert process.wait(timeout=5) == 1 and not process.stdout.read()
            output = prompt + read_until(master, b"Login cancelled.\r\n")
    assert not re.search(rb"[\x00-\x1f\x7f]", output.replace(b"\r\n", b""))


def decide_device(admin_env, code, approved, project="default"):
    endpoint = admin_env["admin"] + "/api/v1/cli/device"
    headers = admin_env["auth"]
    status, consent = http_request("POST", endpoint + "/verify", {"user_code": code}, headers)
    assert status == 200
    decision = {"user_code": code, "request_id": consent["request_id"], "approved": approved}
    if approved:
        decision["project_id"] = project
    assert http_request("POST", endpoint + "/authorize", decision, headers)[0] == 204
    return consent


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
@pytest.mark.parametrize(("outcome", "exit_code", "message"), [
    ("SIGINT", 1, b"Login cancelled."), ("SIGTERM", 1, b"Login cancelled."), ("SIGHUP", 1, b"Login cancelled."),
    ("success", 0, b"Signed in"), ("denied", 4, b"Access denied."), ("timeout", 1, b"timed out"),
])
def test_device_terminal_cleanup(cli, admin_env, login_terminal, outcome, exit_code, message):
    import termios

    master, slave = login_terminal
    termios.tcsetwinsize(slave, (24, 40))
    timeout = 1 if outcome == "timeout" else 20
    with cli.device_terminal(admin_env["admin"], slave, timeout=timeout) as process:
        prompt = read_until(master, b"\r\x1b[36m")
        code = re.search(rb"\x1b\[1;7m ([A-Z0-9]{5}-[A-Z0-9]{5}) \x1b\[0m", prompt)
        assert code
        if outcome.startswith("SIG"):
            process.send_signal(getattr(signal, outcome))
        elif outcome != "timeout":
            decide_device(admin_env, code[1].decode(), outcome == "success")
        assert process.wait(timeout=15) == exit_code
        stdout = process.stdout.read()
        if exit_code == 0:
            assert json.loads(stdout) == json.loads(cli("status").stdout)
        else:
            assert not stdout
        output = prompt + read_until(master, message)
    hide, clear = b"\x1b[?25l", b"\r\x1b[2K\x1b[?25h"
    assert output.count(hide) == output.count(clear) == 1
    assert output.index(hide) < output.index(clear) < output.index(message)
    frames = re.sub(rb"\x1b\[[0-9;]*m", b"", output.split(hide)[1].split(clear)[0]).decode()
    assert "Waiting for approval" in frames and "\n" not in frames
    assert all(len(frame) < 40 for frame in frames.split("\r"))


@pytest.mark.skipif(sys.platform != "linux", reason="Linux PTY hangup")
def test_device_terminal_hangup_preserves_timeout_exit(cli, admin_env):
    import pty

    master, slave = pty.openpty()
    with os.fdopen(slave, "wb") as terminal, os.fdopen(master, "rb") as reader:
        with cli.device_terminal(admin_env["admin"], terminal, timeout=1) as process:
            read_until(master, b"\r\x1b[36m")
            reader.close()
            assert process.wait(timeout=5) == 1 and not process.stdout.read()

def test_device_login_waits_for_approval_and_uses_selected_project(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    project = create_scoped_project(base, admin_env["auth"], [])
    with cli.device(base) as (process, code, prompt):
        assert cli("status").returncode == 3
        consent = decide_device(admin_env, code, True, project)
        stdout, stderr = finish_login(process, timeout=15)
        assert process.returncode == 0, stderr
    assert "one-time code" in prompt and "Waiting for approval" in prompt and "Signed in" in stderr
    assert re.fullmatch(r"[A-Z0-9]{5}-[A-Z0-9]{5}", code)
    assert "\x1b" not in prompt + stdout + stderr
    identity = json.loads(stdout)
    assert identity == json.loads(cli("status").stdout)
    assert identity["instance"] == base and identity["user"]["username"] == consent["username"]
    assert identity["project"]["id"] == identity["default_project_id"] == project
    assert identity["project_source"] == "login"
    path = tmp_path / "home/.stravia-cli/credentials.json"
    saved = json.loads(path.read_bytes())
    assert all(saved[key] not in prompt + stdout + stderr for key in ("access_token", "refresh_token"))
    advance_idle(admin_env, saved["device_id"], 29)
    assert json.loads(cli("status").stdout) == identity
    if os.name == "posix":
        assert path.stat().st_mode & 0o777 == 0o600
    assert cli("logout").returncode == 0 and not path.exists()


@pytest.mark.skipif(os.name != "posix", reason="POSIX SIGINT")
def test_device_interruption_does_not_replace_previous_login(cli, admin_env):
    previous, _ = authorize(cli, admin_env)
    with cli.device(admin_env["admin"]) as (process, _, _):
        process.send_signal(signal.SIGINT)
        stdout, stderr = finish_login(process)
        assert process.returncode == 1 and not stdout and "cancel" in stderr.lower()
    assert json.loads(cli("status").stdout) == json.loads(previous)


def test_device_denial_and_timeout_do_not_sign_in(cli, admin_env):
    base = admin_env["admin"]
    with cli.device(base) as (process, code, _):
        decide_device(admin_env, code, False)
        stdout, stderr = finish_login(process, timeout=15)
        assert process.returncode == 4 and not stdout and "denied" in stderr.lower()
    assert cli("status").returncode == 3
    result = cli("login", "--instance", base, "--device", "--timeout", "1")
    assert result.returncode == 1 and not result.stdout and "timed out" in result.stderr
    assert cli("status").returncode == 3


def test_browser_login_status_and_logout(cli, admin_env, tmp_path):
    base = admin_env["admin"]
    project = create_scoped_project(base, admin_env["auth"], [])
    stdout, prompt = authorize(cli, admin_env, project)
    status = cli("status")
    assert status.returncode == 0 and not status.stderr
    identity = json.loads(status.stdout)
    assert identity == json.loads(stdout)
    assert identity["instance"] == base
    assert identity["user"] == {"id": "instance-admin", "username": "admin"}
    assert identity["project"]["id"] == identity["default_project_id"] == project
    assert identity["project_source"] == "login"
    path = tmp_path / "home/.stravia-cli/credentials.json"
    saved = path.read_bytes()
    token = json.loads(saved)["access_token"]
    assert token not in stdout + prompt + status.stdout
    assert list((tmp_path / "repo").iterdir()) == [tmp_path / "repo/.git"]
    if os.name == "posix":
        assert path.stat().st_mode & 0o777 == 0o600
        assert path.parent.stat().st_mode & 0o777 == 0o700
    authorize(cli, admin_env, None)
    assert json.loads(cli("status").stdout) == identity
    assert http_request("DELETE", base + "/api/v1/projects/" + project, headers=admin_env["auth"])[0] == 200
    denied = cli("status")
    assert denied.returncode == 4 and not denied.stdout and denied.stderr
    # The lost login default does not invalidate this user's access to other projects.
    selected = json.loads(cli("status", "--project", "default").stdout)
    assert selected["project"]["id"] == "default" and selected["default_project_id"] == project
    logout = cli("logout")
    assert logout.returncode == 0 and json.loads(logout.stdout)["instance"] == base
    assert token not in logout.stdout + logout.stderr and not path.exists()
    assert cli("status").returncode == 3
    assert http_request("GET", base + "/api/v1/cli/me", headers={"authorization": "Bearer " + token})[0] == 401
    # A stale copy is not a valid session, even when its local metadata still looks valid.
    with path.open("xb") as stale:
        if os.name == "posix":
            path.chmod(0o600)
        stale.write(saved)
    rejected = cli("status")
    assert rejected.returncode == 3 and not rejected.stdout and token not in rejected.stderr


def test_nearest_project_config_stops_at_repository_or_home(cli, admin_env, tmp_path):
    other = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    authorize(cli, admin_env)
    repo, home = tmp_path / "repo", tmp_path / "home"
    child = repo / "src"
    child.mkdir()
    binding = f'project_id = "{other}"\n'
    (tmp_path / ".stravia.toml").write_text(binding)
    for directory in (child, home):
        assert json.loads(cli("status", cwd=directory).stdout)["project"]["id"] == "default"
    (home / ".stravia.toml").write_text(binding)
    assert json.loads(cli("status", cwd=home).stdout)["project"]["id"] == other
    (repo / ".stravia.toml").write_text(binding)
    status = json.loads(cli("status", cwd=child).stdout)
    assert status["instance"] == admin_env["admin"] and status["user"]["username"] == "admin"
    assert status["project"]["id"] == other and status["project_source"] == "directory"
    assert status["default_project_id"] == "default"
    nested = child / "worktree"
    nested.mkdir()
    (nested / ".git").write_text("gitdir: ../.git/worktrees/nested\n")
    assert json.loads(cli("status", cwd=nested).stdout)["project_source"] == "login"


def test_parallel_project_choices_and_temporary_override(cli, admin_env, tmp_path):
    other = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    authorize(cli, admin_env)
    parent = tmp_path / "repo"
    child = parent / "app"
    child.mkdir()
    binding = f'project_id = "{other}"\n'
    (parent / ".stravia.toml").write_text(binding)
    (child / ".stravia.toml").write_text("[tools]\nsearch = false\n")
    with ThreadPoolExecutor(2) as pool:
        a, b = pool.map(lambda d: json.loads(cli("status", cwd=d).stdout), (parent, child))
    assert (a["project"]["id"], a["project_source"]) == (other, "directory")
    assert (b["project"]["id"], b["project_source"]) == ("default", "login")
    override = cli("status", "--project", "default")
    assert override.returncode == 0, override.stderr
    selected = json.loads(override.stdout)
    assert (selected["project"]["id"], selected["project_source"]) == ("default", "explicit")
    text = cli("--project", other, "status", "--text", cwd=child).stdout
    assert all(value in text for value in (admin_env["admin"], "admin", other, "explicit"))
    assert (parent / ".stravia.toml").read_text() == binding
    assert json.loads(cli("status").stdout) == a
    assert json.loads(cli("status", cwd=child).stdout) == b


def test_untrusted_directory_cannot_change_login_or_fall_back(cli, admin_env, tmp_path):
    path = tmp_path / "repo/.stravia.toml"
    path.write_text('instance = "http://127.0.0.1:1"\n')
    stdout, _ = authorize(cli, admin_env)
    assert json.loads(stdout)["instance"] == admin_env["admin"]
    for content in (
        'instance = "http://127.0.0.1:1"', 'user = "other"', 'access_token = "sensitive-value"',
        'credentials = "sensitive-value"', 'project_id = "sensitive-value', 'project_id = "  "',
        'project_id = 42', '[tools]\nsearch = "sensitive-value"', "#" * 65537,
    ):
        path.write_text(content)
        blocked = cli("status")
        assert blocked.returncode == 1 and not blocked.stdout
        assert ".stravia.toml" in blocked.stderr and "sensitive-value" not in blocked.stderr
    if os.name == "posix":
        path.unlink()
        outside = tmp_path / "settings"
        path.symlink_to(outside)
        assert cli("status").returncode == 1
        outside.write_text('project_id = "default"')
        assert cli("status").returncode == 1
        path.unlink()
        os.mkfifo(path)
        assert cli("status").returncode == 1
        path.unlink()
    path.write_text('project_id = "missing"')
    blocked = cli("status")
    assert blocked.returncode == 4 and not blocked.stdout and "project" in blocked.stderr.lower()
    assert json.loads(cli("status", "--project", "default").stdout)["project_source"] == "explicit"
    path.write_text('project_id = "default"')
    denied = cli("status", "--project", "not-readable")
    assert denied.returncode == 4 and not denied.stdout and denied.stderr
    path.write_text("[invalid")
    assert cli("status", "--project", "default").returncode == 1
    assert cli("logout").returncode == 0


def test_bind_checks_target_and_preserves_local_preferences(cli, admin_env, tmp_path):
    other = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    authorize(cli, admin_env)
    repo = tmp_path / "repo"
    parent = tmp_path / ".stravia.toml"
    parent.write_text('project_id = "default"')
    path = repo / ".stravia.toml"
    bind = ("project", "bind", other)
    assert "--yes" in cli("project", "bind", "--help").stdout
    assert cli("project", "bind", "missing", "--yes").returncode == 4 and not path.exists()
    created = cli(*bind)
    assert created.returncode == 0, created.stderr
    assert json.loads(created.stdout) == json.loads(cli("status").stdout)
    assert tomllib.loads(path.read_text()) == {"project_id": other}
    assert parent.read_text() == 'project_id = "default"'
    preferences = '[tools]\nsearch = false\n"extension.example" = true\n'
    path.write_text(preferences)
    cancelled = cli(*bind)
    assert cancelled.returncode != 0 and not cancelled.stdout and "--yes" in cancelled.stderr
    assert path.read_text() == preferences
    updated = cli(*bind, "--yes")
    assert updated.returncode == 0 and json.loads(updated.stdout)["project"]["id"] == other
    assert tomllib.loads(path.read_text()) == {"project_id": other, **tomllib.loads(preferences)}
    assert json.loads(cli("status").stdout)["project_source"] == "directory"
    replacement = 'project_id = "stale" # team project\n' + preferences
    path.write_text(replacement)
    assert cli(*bind, "--yes").returncode == 0
    assert path.read_text() == replacement.replace("stale", other)
    if os.name == "posix":
        path.unlink()
        path.symlink_to(parent)
        assert cli(*bind, "--yes").returncode == 1
        assert path.is_symlink() and parent.read_text() == 'project_id = "default"'
        path.unlink()
    path.write_text("[bad")
    assert cli(*bind, "--yes").returncode == 1 and path.read_text() == "[bad"


@pytest.mark.skipif(os.name != "posix", reason="POSIX PTY")
def test_interactive_bind_confirms_replacing_a_binding(cli, admin_env, tmp_path):
    import pty

    other = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    authorize(cli, admin_env)
    path = tmp_path / "repo/.stravia.toml"
    path.write_text('project_id = "default"')
    master, slave = pty.openpty()
    try:
        for answer, expected in ((b"n\n", "default"), (b"y\n", other)):
            os.write(master, answer)
            result = cli("project", "bind", other, stdin=slave)
            assert all(s in result.stderr for s in (admin_env["admin"], other, ".stravia.toml"))
            assert (result.returncode == 0) == (expected == other)
            assert tomllib.loads(path.read_text())["project_id"] == expected
    finally:
        os.close(slave)
        os.close(master)


def test_expired_or_invalid_flow_does_not_sign_in(cli, admin_env):
    result = cli("login", "--instance", admin_env["admin"], "--no-browser", "--timeout", "1")
    assert result.returncode == 1 and not result.stdout and "timed out" in result.stderr
    with cli.login(admin_env["admin"]) as (process, params, _):
        # Real token endpoint rejects an unissued code just like an expired code (invalid_grant).
        code = "x" * 43
        response = requests.get(params["redirect_uri"], params={"state": params["state"], "code": code}, timeout=3)
        assert response.status_code == 200
        stdout, stderr = finish_login(process)
        assert process.returncode == 1 and not stdout and "expired" in stderr and code not in stderr
    assert cli("status").returncode == 3


def test_switch_origin_over_plain_http_warns_without_blocking(cli, admin_env, tmp_path):
    _, prompt = authorize(cli, admin_env)
    assert "warning" not in prompt
    path = tmp_path / "home/.stravia-cli/credentials.json"
    previous = json.loads(path.read_bytes())["access_token"]
    cli.route_http_to(admin_env["admin"])
    origin = "http://stravia.test"
    stdout, prompt = authorize(cli, admin_env, instance=origin)
    assert "warning" in prompt and "HTTP" in prompt
    assert json.loads(stdout)["instance"] == origin
    status = cli("status")
    assert json.loads(status.stdout)["instance"] == origin and "warning" in status.stderr
    assert all(previous.encode() not in entry.read_bytes() for entry in path.parent.iterdir())
    if os.name == "posix":
        path.chmod(0o644)
        unsafe = cli("status")
        assert unsafe.returncode == 1 and not unsafe.stdout and unsafe.stderr
        path.chmod(0o600)
    assert cli("logout").returncode == 0
    assert cli("status").returncode == 3


def test_wildcard_no_proxy_bypasses_http_proxy_for_loopback_ip(cli, admin_env):
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import threading

    authorize(cli, admin_env)
    proxied = []

    class RejectProxy(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            proxied.append(self.requestline)
            self.send_error(502)

    with ThreadingHTTPServer(("127.0.0.1", 0), RejectProxy) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        try:
            proxy_url = f"http://127.0.0.1:{proxy.server_port}"
            cli.route_http_to(proxy_url, include_loopback=True)
            # 先确认开启代理且无 NO_PROXY 时确实命中代理，再用 NO_PROXY=* 验证绕过本机 IP。
            blocked = cli("status")
            assert blocked.returncode == 1 and proxied
            proxied.clear()
            cli.route_http_to(proxy_url, no_proxy="*")
            result = cli("status")
            assert result.returncode == 0, result.stderr
            assert json.loads(result.stdout)["instance"] == admin_env["admin"]
            assert not proxied
        finally:
            proxy.shutdown()
            thread.join()
