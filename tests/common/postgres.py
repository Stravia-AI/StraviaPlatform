"""PG 18 测试库选择与隔离；只接受测试运行器提供的数据库。"""

import json
import os
import secrets
from collections.abc import Iterator
from contextlib import contextmanager
from urllib.parse import parse_qs, urlsplit

import psycopg
from psycopg import sql


def load_pg_url() -> str | None:
    """Select the runner's worker database, or preserve standalone DB_URL behavior."""
    mapping_json = os.environ.get("STRAVIA_STORAGE_TEST_POSTGRES_URLS")
    if mapping_json is None:
        return os.environ.get("DB_URL")
    worker = os.environ.get("PYTEST_XDIST_WORKER", "master")
    try:
        mapping = json.loads(mapping_json)
    except (ValueError, TypeError):
        raise RuntimeError("STRAVIA_STORAGE_TEST_POSTGRES_URLS must be a valid JSON object") from None
    if not isinstance(mapping, dict):
        raise TypeError("STRAVIA_STORAGE_TEST_POSTGRES_URLS must be a JSON object")
    url = mapping.get(worker)
    if not isinstance(url, str) or not url:
        raise RuntimeError(f"STRAVIA_STORAGE_TEST_POSTGRES_URLS has no valid URL for worker {worker}")
    try:
        parsed = urlsplit(url)
        valid = (
            parsed.scheme in {"postgres", "postgresql"}
            and bool(parsed.hostname)
            and bool(parsed.path.strip("/"))
            and (parsed.port is None or 0 < parsed.port <= 65535)
        )
    except ValueError:
        valid = False
    if not valid:
        raise RuntimeError(f"STRAVIA_STORAGE_TEST_POSTGRES_URLS has an invalid PostgreSQL URL for worker {worker}")
    return url


@contextmanager
def isolated_postgres(*, builtin_locale: bool = False) -> Iterator[dict[str, str]]:
    """每次首次设置独占一个库，避免扩展和迁移记录随其他用例的 schema 一起删除。"""
    url = load_pg_url() or os.environ.get("STRAVIA_TEST_POSTGRES_URL")
    if not url:
        raise RuntimeError("Set DB_URL or STRAVIA_TEST_POSTGRES_URL to an isolated PostgreSQL 18 with CREATEDB")
    parsed = urlsplit(url)
    query = parse_qs(parsed.query)
    if parsed.scheme not in ("postgres", "postgresql") or "dbname" in query:
        raise ValueError("Expected a PostgreSQL test URL with the database in the path")
    if not parsed.hostname:
        # setup 要求 URL 有主机；显式的 Unix socket 目录仍由 host 查询参数指定。
        if parsed.netloc or not query.get("host", [""])[0].startswith("/"):
            raise ValueError("Expected an explicit test host or Unix socket directory")
        parsed = parsed._replace(netloc="localhost")
    name = "stravia_e2e_" + secrets.token_hex(12)
    target = parsed._replace(path="/" + name).geturl()
    with psycopg.connect(url, autocommit=True) as admin:
        if admin.info.server_version // 10000 != 18:
            raise RuntimeError("E2E requires PostgreSQL 18")
        create = ("CREATE DATABASE {} TEMPLATE template0 LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8'"
                  if builtin_locale else "CREATE DATABASE {}")
        admin.execute(sql.SQL(create).format(sql.Identifier(name)))
        try:
            yield {"backend": "postgres", "url": target}
        finally:
            admin.execute(sql.SQL("DROP DATABASE {}").format(sql.Identifier(name)))


def suspend_provider_allowance(env, provider: str) -> None:
    """为测试新建的供应商写入无结束时间的暂停窗口。"""
    with psycopg.connect(env["dsn"]) as connection:
        connection.execute(
            "INSERT INTO provider_allowance_suspensions(provider_id, suspended_at, evidence_at, effective_range) "
            "VALUES (%s, now(), now(), tstzrange(now(), NULL))",
            (provider,),
        )
