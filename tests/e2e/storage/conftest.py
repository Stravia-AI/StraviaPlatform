from __future__ import annotations

import json
import os
import secrets
import socket
import subprocess
import tempfile
import threading
import time
from contextlib import contextmanager, nullcontext
from datetime import UTC, datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from queue import Empty, Queue
from typing import Any
from urllib.parse import urlsplit

import psycopg
import pytest
from psycopg import sql

from tests.common.postgres import isolated_postgres, load_pg_url

REPO_ROOT = Path(__file__).resolve().parents[3]


@pytest.fixture
def enforce_instance_window(monkeypatch):
    """在 usage_env 启动服务及其重启进程前显式启用实例限流。"""
    monkeypatch.setenv("STRAVIA_INSTANCE_WINDOW_MODE", "enforce")


@pytest.fixture
def count_only_instance_window(monkeypatch):
    monkeypatch.setenv("STRAVIA_INSTANCE_WINDOW_MODE", "count-only")


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def make_isolated_schema(prefix: str = "stravia_storage_e2e", *, max_len: int = 63) -> str:
    suffix = f"{int(time.time())}_{secrets.token_hex(3)}"
    keep = max(1, max_len - len(suffix) - 1)
    return f"{prefix[:keep]}_{suffix}"


def postgres_redis_url() -> str:
    url = os.environ.get("STRAVIA_TEST_REDIS_URL")
    if not url:
        raise RuntimeError(
            "PostgreSQL E2E requires STRAVIA_TEST_REDIS_URL pointing to an isolated "
            "Redis 6.2+ service with maxmemory-policy=noeviction"
        )
    try:
        parsed = urlsplit(url)
        valid = (
            parsed.scheme in {"redis", "rediss"}
            and bool(parsed.hostname)
            and (parsed.port is None or 0 < parsed.port <= 65535)
        )
    except ValueError:
        valid = False
    if not valid:
        raise RuntimeError("STRAVIA_TEST_REDIS_URL must be a valid isolated Redis URL")
    return url


def storage_server_args(backend: str) -> list[str]:
    return ["--test-redis-url", postgres_redis_url()] if backend == "postgres" else []


@pytest.fixture(autouse=True)
def postgres_prerequisites(request: pytest.FixtureRequest) -> None:
    callspec = getattr(request.node, "callspec", None)
    backend = callspec.params.get("backend") if callspec is not None else None
    if backend != "postgres" and not request.node.name.startswith("test_postgres_"):
        return
    if not load_pg_url():
        pytest.fail("PostgreSQL E2E requires an explicitly injected DB_URL", pytrace=False)
    try:
        postgres_redis_url()
    except RuntimeError as error:
        pytest.fail(str(error), pytrace=False)


class _MockHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: object) -> None:
        return

    def _write_json(self, status: int, payload: dict[str, object]) -> None:
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.send_header("connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.wfile.flush()

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        body = json.loads(raw) if raw else {}
        if self.path.split("?")[0] != "/v1/chat/completions":
            self._write_json(404, {"error": "not found"})
            return
        model = str(body.get("model", "mock"))
        self._write_json(
            200,
            {
                "id": "chatcmpl-storage-e2e",
                "object": "chat.completion",
                "model": model,
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop",
                    }
                ],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4},
            },
        )


def start_mock(port: int) -> ThreadingHTTPServer:
    server = ThreadingHTTPServer(("127.0.0.1", port), _MockHandler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


class LifecycleUpstream(ThreadingHTTPServer):
    """Local upstream that exposes each real vendor-component request to a test."""

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), _LifecycleHandler)
        self.requests: Queue[dict[str, Any]] = Queue()

    @property
    def base_url(self) -> str:
        host, port = self.server_address
        return f"http://{host}:{port}"

    def next_request(self) -> dict[str, Any]:
        try:
            return self.requests.get(timeout=10)
        except Empty as error:
            raise AssertionError("vendor component did not reach the local upstream") from error


class _LifecycleHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: object) -> None:
        return

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("content-length", "0"))
        body = self.rfile.read(length) if length else b""
        server = self.server
        assert isinstance(server, LifecycleUpstream)
        server.requests.put(
            {
                "method": "POST",
                "path": self.path,
                "headers": {key.lower(): value for key, value in self.headers.items()},
                "body": body,
            }
        )
        payload = json.dumps(
            {
                "id": "fixture-response",
                "model": "fixture-model",
                "items": [{"role": "assistant", "content": "fixture-ok"}],
                "stop_reason": "stop",
                "usage": {
                    "prompt_tokens": 1,
                    "completion_tokens": 1,
                    "total_tokens": 2,
                    "required_components_known": True,
                },
                "error": None,
                "vendor": {"ingress": {}, "egress": {}, "passthrough_safe": {}},
            }
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.send_header("connection", "close")
        self.end_headers()
        self.wfile.write(payload)
        self.wfile.flush()


@pytest.fixture
def pg_upgrade(backend):
    with pg_upgrade_databases(backend) as upgrade:
        yield upgrade


@contextmanager
def pg_upgrade_databases(backend):
    """旧版迁移和 v2 投影都以 public 为边界，不能用同库 search_path 代替隔离库。"""
    if backend != "postgres":
        yield None
        return
    with isolated_postgres() as source, isolated_postgres(builtin_locale=True) as target:
        def migrate():
            result = subprocess.run(
                [str(storage_harness_binary())], cwd=REPO_ROOT, capture_output=True, timeout=120,
                env={**os.environ, "STRAVIA_STORAGE_PG_URL": source["url"],
                     "STRAVIA_STORAGE_UPGRADE_TARGET": target["url"]},
            )
            if result.returncode:
                error = result.stderr.decode(errors="replace").replace(source["url"], "<source>").replace(target["url"], "<target>")
                raise RuntimeError(f"offline v1 upgrade failed: {error}")
            return target

        yield source["url"], migrate


def storage_harness_binary() -> Path:
    override = os.environ.get("STRAVIA_STORAGE_HARNESS_BINARY")
    binary = (
        Path(override).resolve()
        if override
        else REPO_ROOT / "target" / "debug" / (
            "stravia-storage-test-harness.exe" if os.name == "nt" else "stravia-storage-test-harness"
        )
    )
    if not binary.is_file():
        raise RuntimeError(
            f"storage test harness binary not found: {binary}; build with "
            "cargo build --locked -p stravia-server -p stravia-devtools "
            "--features stravia-server/test-harness, or set STRAVIA_STORAGE_HARNESS_BINARY"
        )
    return binary


def run_harness(
    backend: str,
    *,
    upstream_port: int,
    work_dir: Path,
) -> str:
    env = os.environ.copy()
    env["STRAVIA_STORAGE_BACKEND"] = backend
    env["STRAVIA_STORAGE_UPSTREAM"] = f"http://127.0.0.1:{upstream_port}"
    env["STRAVIA_STORAGE_SERVER_PORT"] = str(find_free_port())
    env["STRAVIA_STORAGE_DATA_DIR"] = str(work_dir / f"{backend}-data")

    # harness 自建 schema 并安装数据库级扩展，退出后整个测试库一并回收。
    with isolated_postgres() if backend == "postgres" else nullcontext() as database:
        if database:
            env["STRAVIA_TEST_REDIS_URL"] = postgres_redis_url()
            env["STRAVIA_STORAGE_PG_URL"] = database["url"]
            env["STRAVIA_STORAGE_PG_SCHEMA"] = make_isolated_schema()
        proc = subprocess.run(
            [str(storage_harness_binary())],
            env=env,
            cwd=str(REPO_ROOT),
            text=True,
            encoding="utf-8",
            capture_output=True,
            check=False,
        )
    if proc.returncode != 0:
        raise RuntimeError(
            f"backend={backend} harness failed\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    return proc.stdout


def postgres_dsn_for_schema(pg_url: str, schema: str) -> str:
    options = f"options=-csearch_path%3D{schema}%20-csynchronous_commit%3Doff"
    separator = "&" if "?" in pg_url else "?"
    return f"{pg_url}{separator}{options}"


def run_schema_action(action: str, *, pg_url: str, schema: str) -> str:
    env = os.environ.copy()
    env["STRAVIA_STORAGE_SCHEMA_ACTION"] = action
    env["STRAVIA_STORAGE_PG_URL"] = pg_url
    env["STRAVIA_STORAGE_PG_SCHEMA"] = schema

    proc = subprocess.run(
        [str(storage_harness_binary())],
        env=env,
        cwd=str(REPO_ROOT),
        text=True,
        encoding="utf-8",
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"schema action={action} failed\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    return proc.stdout


def age_observations(env, days: int, interaction_ids: list[str], rejection_ids: list[str] | None = None) -> None:
    """按真实外键顺序把指定观测树迁到历史日分区，不移动独立的统计和计费事实。"""
    old = datetime.now(UTC) - timedelta(days=days)
    day = old.date()
    tables = json.loads(run_schema_action(
        f"prepare-observation-day:{day}", pg_url=env["dsn"], schema=env.get("schema", "public"),
    ))
    with psycopg.connect(env["dsn"]) as db:
        # 保留原始 ID 与事件序号。整树复制完成后再级联删除原分区的行，避免父行跨分区
        # UPDATE 触发 ON DELETE CASCADE，提前删掉本应由被测清扫路径回收的事件。
        for table in tables:
            where = "interaction_id = ANY(%(ids)s)"
            changes = "'partition_day', %(day)s::date"
            if table == "interaction_observations":
                where = "id = ANY(%(ids)s)"
            if table in ("interaction_observations", "inference_run_observations"):
                changes += ", 'last_active_at', %(old)s::timestamptz"
            if table == "rejected_request_observations":
                where = "id = ANY(%(rejections)s)"
                changes += ", 'occurred_at', %(old)s::timestamptz"
            if table == "observation_events":
                where += " OR rejection_id = ANY(%(rejections)s)"
            db.execute(sql.SQL(
                "INSERT INTO {table} OVERRIDING SYSTEM VALUE "
                "SELECT (jsonb_populate_record(src, jsonb_build_object({changes}))).* "
                "FROM {table} src WHERE {where}"
            ).format(table=sql.Identifier(table), changes=sql.SQL(changes), where=sql.SQL(where)),
                {"ids": interaction_ids, "rejections": rejection_ids or [], "day": day, "old": old})
        db.execute("UPDATE observation_tail_source_index SET partition_day=%s WHERE run_id IN "
                   "(SELECT id FROM inference_run_observations WHERE interaction_id=ANY(%s))", (day, interaction_ids))
        for table, ids in (("interaction_observations", interaction_ids), ("rejected_request_observations", rejection_ids or [])):
            deleted = db.execute(sql.SQL("DELETE FROM {} WHERE id=ANY(%s) AND partition_day<>%s").format(
                sql.Identifier(table)), (ids, day))
            assert deleted.rowcount == len(ids)


@pytest.fixture
def lifecycle_upstream() -> LifecycleUpstream:
    server = LifecycleUpstream()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()


@pytest.fixture(scope="module")
def storage_runtime() -> dict[str, object]:
    storage_harness_binary()
    upstream_port = find_free_port()
    mock_server = start_mock(upstream_port)

    try:
        with tempfile.TemporaryDirectory(prefix="stravia-storage-e2e-") as tmp:
            tmpdir = Path(tmp)
            yield {
                "upstream_port": upstream_port,
                "work_dir": tmpdir,
                "pg_url": load_pg_url(),
                "server_args": storage_server_args,
                "make_isolated_schema": make_isolated_schema,
                "run_harness": run_harness,
                "postgres_dsn_for_schema": postgres_dsn_for_schema,
                "run_schema_action": run_schema_action,
            }
    finally:
        mock_server.shutdown()
        mock_server.server_close()
