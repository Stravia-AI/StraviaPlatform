"""Exercise explicit local inputs and authorized artifact delivery through the native CLI."""

import base64
from http.server import BaseHTTPRequestHandler
import json
import os
import platform
import socket
import struct
import subprocess
import threading
import time

import pytest
import requests

from tests.common.helpers import create_scoped_project, upload_artifact
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import rejected, success
from tests.e2e.storage.test_cli_files import audio, document
from tests.e2e.storage.test_cost_and_billing import admin, priced_route
from tests.e2e.storage.test_usage_statistics import PNG, usage_upstream

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def piped(cli, text, *args):
    reader, writer = os.pipe()
    with os.fdopen(reader, "rb") as pipe:
        with os.fdopen(writer, "wb") as stream:
            stream.write(text.encode())
        return cli(*args, stdin=pipe)


def test_pipe_text_and_read_explicit_local_ranges(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    variable = "first\r\n第二行 % +\r\nlast"
    page = success(piped(cli, variable, "read", "-", "--range", "2-2"))
    assert page["structured_content"]["content"] == "第二行 % +\r\n"
    file, = page["files"]
    assert file["size"] == len(variable.encode()) and file["mime_type"] == "text/plain"
    local = tmp_path / "repo/notes.txt"
    local.write_bytes(variable.encode())
    result = success(cli("read", "--file", "notes.txt"))
    assert result["structured_content"]["content"] == variable and result["files"] == [file]
    generic = piped(cli, variable, "tools", "call", "StraviaRead", "--args", '{"path":null}', "--file", "/path=-")
    assert success(generic) == result
    rejected(cli("read", "--file", local, "--range", "download"), 2)
    if os.name == "posix":
        alias = tmp_path / "repo/alias.txt"
        alias.symlink_to(local)
        rejected(cli("read", "--file", alias), 1)
        named_pipe = tmp_path / "repo/input.txt"
        os.mkfifo(named_pipe)
        rejected(cli("read", "--file", named_pipe), 1)
    assert file["path"] in cli("read", "--file", local, "--text").stdout


class Relay(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def forward(self, data=None):
        headers = {key: self.headers[key] for key in ("Authorization", "Content-Type") if key in self.headers}
        return requests.request(self.command, self.base + self.path, headers=headers, data=data, timeout=10)

    def reply(self, response):
        self.send_response(response.status_code)
        self.end_headers()
        self.wfile.write(response.content)

    def do_GET(self):
        self.reply(self.forward())

    def do_POST(self):
        self.reply(self.forward(self.rfile.read(int(self.headers["Content-Length"]))))


def test_media_and_multiple_attachments_use_one_tool_request(cli, admin_env, tmp_path):
    posts = []

    class Capture(Relay):
        base = admin_env["admin"]

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if not self.path.endswith("/cli/token"):
                posts.append((self.path, self.headers["Content-Type"], body))
            self.reply(self.forward(body))

    with usage_upstream() as (provider, _, _, attempts), loopback(Capture) as instance:
        env = {**admin_env, "mock": f"http://127.0.0.1:{provider.server_port}"}
        _, route, key = priced_route(env, "cli-files", input_modalities=("text", "image", "audio"))
        project = key["project_id"]
        admin(env, "DELETE", f"api-keys/{key['id']}")
        for kind in ("image", "audio"):
            admin(env, "PUT", f"projects/{project}/features/media-understanding/{kind}", {
                "mode": "override", "config": {"enabled": True, "model_id": route["id"], "thinking_level": "medium"},
            })
        authorize(cli, env, project, instance=instance)

        def check(*command, data):
            result = success(cli(*command))
            (path, mime, body), = posts
            posts.clear()
            assert path == f"/api/v1/cli/projects/{project}/tools/StraviaRead"
            assert mime == "application/vnd.stravia.tool-files"
            end = 4 + int.from_bytes(body[:4], "big")
            assert body[end:] == b"".join(data)
            assert [item["size"] for item in result["files"]] == list(map(len, data))
            return result

        for name, payload in (("report.docx", document()), ("picture.PNG", base64.b64decode(PNG)), ("sample.wav", audio())):
            (tmp_path / "repo" / name).write_bytes(payload)
            result = check("read", "--file", name, data=[payload])
            content = result["structured_content"]
            if name.endswith(".docx"):
                assert "Quarterly revenue increased." in content["content"]
            else:
                assert result["files"][0]["path"] in content["report"]["answer"]
        clips = [audio(1800), audio(2100)]
        for i, data in enumerate(clips):
            (tmp_path / f"repo/{i}.wav").write_bytes(data)
        question = "Compare these recordings"
        args = {"path": content["path"], "body": {"question": question, "attachments": [None, None]}}
        result = check("tools", "call", "StraviaRead", "--args", json.dumps(args),
                       "--file", "/body/attachments/0=0.wav", "--file", "/body/attachments/1=1.wav", data=clips)
        assert all(file["path"] in result["structured_content"]["report"]["answer"] for file in result["files"])
        assert sum(attempts.values()) == 3
        assert all(base64.b64encode(data).decode() in " ".join(attempts) for data in clips)
        assert admin(env, "GET", "api-keys") == []


def test_only_explicit_valid_file_slots_allow_local_reads(cli, admin_env, tmp_path):
    posted = []
    local = tmp_path / "repo/secret.txt"
    local.write_text("never send this")
    output = tmp_path / "repo/implicit.txt"

    class Literal(Relay):
        base = admin_env["admin"]

        def do_POST(self):
            if self.path.endswith("/cli/token"):
                return super().do_POST()
            posted.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps({"name": "dynamic", "project_id": "default", "is_error": False,
                                         "content": [], "structured_content": {"path": str(local), "output": str(output),
                                         "download_url": "http://127.0.0.1:1/never-call"}}).encode())

    with loopback(Literal) as instance:
        authorize(cli, admin_env, instance=instance)
        args = {"path": str(local), "files": ["@secret.txt", "./secret.txt", "-"], "output": str(output)}
        call = ("tools", "call", "dynamic", "--args")
        for result in (cli(*call, json.dumps(args)), piped(cli, json.dumps(args), *call, "-")):
            assert success(result)["structured_content"]["path"] == str(local)
            assert not output.exists() and local.read_text() == "never send this"
        assert posted == [{"arguments": args}] * 2
        (tmp_path / "repo/bad.xyz").write_bytes(b"unknown")
        for argv, hint, code in (
            (("read", "--file", "missing.txt"), "input", 1),
            (("read", "--file", "bad.xyz"), "type", 2),
            ((*call, json.dumps(args), "--file", "/path=secret.txt"), "null", 2),
            ((*call, '{"a":null}', "--file", "/a=secret.txt", "--file", "/a=secret.txt"), "duplicate", 2),
            ((*call, "-", "--file", "/a=-"), "stdin", 2),
            ((*call, '[ ]', "--file", "/a=-"), "object", 2),
            ((*call, '{"a":null,"b":null}', "--file", "/a=-", "--file", "/b=-"), "stdin", 2),
        ):
            result = cli(*argv)
            rejected(result, code)
            assert hint in result.stderr.lower(), result.stderr
        assert len(posted) == 2


def _socket_diag(conn):
    info = {"rcvbuf": conn.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)}
    tcp_info = getattr(socket, "TCP_INFO", None)
    if tcp_info is not None:
        raw = conn.getsockopt(socket.IPPROTO_TCP, tcp_info, 104)
        if len(raw) >= 104:
            fields = struct.unpack("8B24I", raw[:104])
            info.update(
                state=fields[0],
                ato_us=fields[9],
                snd_mss=fields[10],
                rcv_mss=fields[11],
                rtt_us=fields[23],
                snd_cwnd=fields[26],
                rcv_space=fields[30],
                retrans=fields[31],
            )
    return info


def _timeout_diag(source, progress, sock_diag):
    probe_bytes = 16 * 1024 * 1024
    t0 = time.monotonic()
    with source.open("rb") as file:
        left = min(probe_bytes, source.stat().st_size)
        while left > 0 and (chunk := file.read(min(1024 * 1024, left))):
            left -= len(chunk)
    file_s = round(time.monotonic() - t0, 4)

    def _raw_loopback():
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as srv:
            srv.bind(("127.0.0.1", 0))
            srv.listen(1)
            done = []

            def accept_drain():
                conn, _ = srv.accept()
                with conn:
                    buf = bytearray(1024 * 1024)
                    got = 0
                    while got < probe_bytes and (n := conn.recv_into(buf)):
                        got += n
                    done.append(got)

            worker = threading.Thread(target=accept_drain, daemon=True)
            worker.start()
            t1 = time.monotonic()
            with socket.create_connection(("127.0.0.1", srv.getsockname()[1]), timeout=5) as cli_sock:
                block = b"\0" * (1024 * 1024)
                for _ in range(probe_bytes // len(block)):
                    cli_sock.sendall(block)
            worker.join(timeout=5)
            return round(time.monotonic() - t1, 4), done

    sysctls = {}
    for key in (
        "/proc/sys/net/core/rmem_max",
        "/proc/sys/net/ipv4/tcp_rmem",
        "/proc/sys/net/ipv4/tcp_congestion_control",
        "/proc/sys/net/ipv4/tcp_moderate_rcvbuf",
    ):
        try:
            with open(key, encoding="utf-8") as fh:
                sysctls[key.rsplit("/", 1)[-1]] = fh.read().strip()
        except OSError:
            pass
    return (
        f"Upload progress={progress} sock={sock_diag} file_16m_s={file_s} "
        f"st_blocks={source.stat().st_blocks} raw_16m_s={_raw_loopback()} "
        f"kernel={platform.release()} sysctls={sysctls}"
    )


def test_bounded_stream_rejects_excess_and_truncation_without_replaying(cli, admin_env, tmp_path):
    source = tmp_path / "repo/large.txt"
    limit = 100 * 1024 * 1024
    received = []
    truncate = False
    progress = None
    sock_diag = None

    class Sink(Relay):
        base = admin_env["admin"]
        block_size = 1024 * 1024

        def do_POST(self):
            nonlocal progress, sock_diag
            if self.path.endswith("/cli/token"):
                return super().do_POST()
            length = int(self.headers["Content-Length"])
            header = int.from_bytes(self.rfile.read(4), "big")
            self.rfile.read(header)
            if truncate:
                source.write_bytes(b"")
            size = length - 4 - header
            buffer = memoryview(bytearray(min(self.block_size, size)))
            got = 0
            reads = 0
            started = time.monotonic()
            progress = (got, size, 0.0, reads)
            quickack = getattr(socket, "TCP_QUICKACK", None)
            while got < size:
                if quickack is not None:
                    # Linux 发送 ACK 后会恢复延迟确认，按次重设避免回环大流上传被 40ms 定时拖慢。
                    self.connection.setsockopt(socket.IPPROTO_TCP, quickack, 1)
                count = self.rfile.readinto1(buffer[:size - got])
                if not count:
                    break
                got += count
                reads += 1
                progress = (got, size, time.monotonic() - started, reads)
                if reads in (1, 16, 64):
                    sock_diag = _socket_diag(self.connection)
            received.append((size, got))
            if got == size:
                self.send_response(403)
                self.end_headers()

    with loopback(Sink) as instance:
        authorize(cli, admin_env, instance=instance)

        def send(count, size):
            nonlocal progress, sock_diag
            progress = None
            sock_diag = None
            with source.open("wb") as file:
                file.truncate(size)
            args = json.dumps({"a": [None] * count})
            options = [s for i in range(count) for s in ("--file", f"/a/{i}=large.txt")]
            try:
                return cli("tools", "call", "dynamic", "--args", args, *options)
            except subprocess.TimeoutExpired as error:
                error.add_note(_timeout_diag(source, progress, sock_diag))
                raise

        for count, size, hint in ((1, limit + 1, "100 MiB"), (5, limit, "400 MiB"), (17, 1, "16")):
            result = send(count, size)
            rejected(result, 2)
            assert hint in result.stderr
        assert not received
        rejected(send(16, 1), 4)
        rejected(send(4, limit), 4)
        assert received == [(16, 16), (4 * limit, 4 * limit)]
        truncate = True
        result = send(1, limit)
        rejected(result, 1)
        assert "file" in result.stderr.lower()
    assert len(received) == 3 and received[-1][1] < limit


def test_download_requires_the_original_project_and_explicit_destination(cli, admin_env, tmp_path):
    project = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    authorize(cli, admin_env, project)
    doc = document()
    source = tmp_path / "repo/in.docx"
    source.write_bytes(doc)
    result = success(cli("tools", "call", "StraviaRead", "--args", '{"path":null}', "--file", "/path=in.docx"))
    ref = result["files"][0]["path"]
    snapshot = result["structured_content"]["read_path"]
    text = result["structured_content"]["content"].encode()
    assert success(cli("read", ref, "--range", "1"))["structured_content"]["content"].encode() == text
    saved = tmp_path / "repo/saved.docx"
    rejected(cli("download", ref), 2)
    download = ("download", ref, "--output", saved)
    rejected(cli(*download, "--project", "default"), 1)
    success(cli("logout"))
    rejected(cli(*download), 3)
    authorize(cli, admin_env)
    rejected(cli(*download), 1)
    assert not saved.exists()
    result = success(cli(*download, "--project", project))
    assert result["project_id"] == project and result["size"] == len(doc) and saved.read_bytes() == doc
    assert "download_url" not in json.dumps(result)
    key = admin(admin_env, "POST", "api-keys", {"name": "own-key", "project_id": project,
                                              "transparent_injection_enabled": False})
    status, private = upload_artifact(admin_env["proxy"], {"Authorization": "Bearer " + key["key"]}, b"secret", "text/plain")
    assert status == 201
    destination = tmp_path / "repo/page.txt"
    for path in (private["path"], private["path"] + ":download"):
        rejected(cli("read", path, "--project", project, "--output", destination), 1)
        assert not destination.exists()
    for path in (saved, tmp_path / "absent/file", tmp_path / "repo"):
        error = cli("read", snapshot, "--project", project, "--output", path)
        rejected(error, 1)
        assert "output" in error.stderr.lower() and saved.read_bytes() == doc
    success(cli("read", snapshot, "--project", project, "--output", destination))
    assert destination.read_bytes() == text
    other = tmp_path / "repo/generic.docx"
    success(cli("tools", "call", "StraviaRead", "--project", project, "--args", json.dumps({"path": ref + ":download"}),
                "--output", other))
    assert other.read_bytes() == doc
    admin(admin_env, "DELETE", f"api-keys/{key['id']}")


def test_download_grants_are_not_oauth_requests_or_implicit_output(cli, admin_env, tmp_path):
    fetched, redirected, calls = [], [], []
    secret = "fixture-signature"
    content = b"explicit-only\n"
    destination = tmp_path / "repo/download.txt"
    implicit = tmp_path / "repo/server-name.txt"

    class Redirect(BaseHTTPRequestHandler):
        def do_GET(self):
            redirected.append(self.path)
            self.send_response(200)
            self.end_headers()
            self.wfile.write(content)

    class Faults(Relay):
        base = admin_env["admin"]

        def do_GET(self):
            if self.path.startswith("/api/"):
                return super().do_GET()
            fetched.append((mode, "Authorization" in self.headers))
            self.send_response({"denied": 403, "redirect": 302}.get(mode, 200))
            if mode == "redirect":
                self.send_header("Location", other + "/followed")
            self.end_headers()
            self.wfile.write({"short": content[:-1], "long": content + b"x"}.get(mode, content))

        def do_POST(self):
            if self.path.endswith("/cli/token") or not mode:
                return super().do_POST()
            calls.append(mode)
            body = self.rfile.read(int(self.headers["Content-Length"]))
            response = self.forward(body).json()
            data = response["structured_content"]
            data.update(filename=str(implicit), download_url=instance + "/fetch?signature=" + secret)
            if mode == "missing":
                del data["download_url"]
            if mode == "expired":
                data["expires_at"] = 1
            if mode == "tool-error":
                response["is_error"] = True
                data["error"] = {"code": "denied", "message": data["download_url"]}
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(response).encode())

    mode = None
    with loopback(Redirect) as other, loopback(Faults) as instance:
        authorize(cli, admin_env, instance=instance)
        ref = success(piped(cli, content.decode(), "read", "-"))["files"][0]["path"]
        mode = "grant"
        assert success(cli("read", ref + ":download"))["structured_content"]["download_url"]
        assert not fetched and not implicit.exists()
        for mode in ("missing", "expired", "tool-error", "short", "long", "denied", "redirect", "ok"):
            before = len(calls)
            result = cli("download", ref, "--output", "download.txt")
            assert len(calls) == before + 1 and secret not in result.stdout + result.stderr
            assert not implicit.exists() and not redirected
            if mode == "ok":
                assert success(result)["output"] == "download.txt" and destination.read_bytes() == content
            else:
                rejected(result, 4 if mode == "denied" else 1)
                assert not destination.exists()
            if mode in ("missing", "expired", "tool-error"):
                grant = cli("read", ref + ":download")
                rejected(grant, 1)
                assert secret not in grant.stderr
        assert fetched == [(name, False) for name in ("short", "long", "denied", "redirect", "ok")]
