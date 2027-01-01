from __future__ import annotations

import hashlib
import os
import sqlite3
import subprocess
from contextlib import contextmanager
from pathlib import Path
from typing import Any
from urllib.parse import urlencode

import pytest

from tests.common.helpers import (
    SERVER_STARTUP_TIMEOUT, find_free_port, initialize_server, start_stravia_server, stop_stravia_server,
    wait_for_setup_token, wait_until_ready,
)
from tests.e2e.storage.conftest import REPO_ROOT, storage_harness_binary
from tests.e2e.storage.test_cost_and_billing import admin

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


@contextmanager
def fixture_database(backend, sqlite_path, dsn):
    if backend == "postgres":
        import psycopg
        with psycopg.connect(dsn, autocommit=True) as connection:
            yield connection
    else:
        with sqlite3.connect(sqlite_path) as connection:
            yield connection


def install_failure(connection, backend, model, name, message):
    # Faults belong only to isolated legacy fixtures. Startup and recovery use
    # the real migrator; PostgreSQL also guards against replay of committed batches.
    if backend == "sqlite":
        connection.execute(f"""CREATE TRIGGER {name} BEFORE UPDATE ON provider_models
            WHEN OLD.model_id = '{model}' AND json_extract(OLD.snapshot_state,'$.type') = 'edited'
            BEGIN SELECT RAISE(ABORT, '{message}'); END""")
    else:
        connection.execute(f"""CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN IF OLD.model_id = '{model}' AND OLD.snapshot_state->>'type' = 'edited'
            THEN RAISE EXCEPTION '{message}'; END IF; RETURN NEW; END $$""")
        connection.execute(f"""CREATE TRIGGER {name} BEFORE UPDATE ON provider_models
            FOR EACH ROW EXECUTE FUNCTION {name}()""")


def remove_failure(connection, backend, name):
    connection.execute(f"DROP TRIGGER {name}" + (" ON provider_models" if backend == "postgres" else ""))
    if backend == "postgres":
        connection.execute(f"DROP FUNCTION {name}()")


@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
@pytest.mark.parametrize("interrupted", [False, True], ids=["upgrade", "resume"])
def test_legacy_edited_models_keep_pins_and_resume_committed_batches(
    stravia_binary: Path, tmp_path: Path,
    backend: str, interrupted: bool, pg_upgrade,
):
    dsn = None
    process = None
    logs: list[str] = []
    sqlite_path = tmp_path / "db" / "gateway.db"
    sqlite_path.parent.mkdir(parents=True)
    prepare_env = {
        **os.environ, "STRAVIA_STORAGE_USAGE_UPGRADE_FIXTURE": "cost-and-billing",
        "STRAVIA_STORAGE_BACKEND": backend,
    }
    database: dict[str, Any] = {"backend": backend}
    try:
        if backend == "postgres":
            dsn, migrate = pg_upgrade
            prepare_env["STRAVIA_STORAGE_PG_URL"] = dsn
        else:
            prepare_env["STRAVIA_STORAGE_SQLITE_PATH"] = str(sqlite_path)
        result = subprocess.run([str(storage_harness_binary())], env=prepare_env, cwd=REPO_ROOT,
                                capture_output=True, text=True, timeout=120, check=False)
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert "usage_upgrade_fixture=cost-and-billing" in result.stdout
        with fixture_database(backend, sqlite_path, dsn) as connection:
            connection.execute("""INSERT INTO providers(id,name,vendor,protocol,base_url,api_key,is_enabled)
                VALUES ('legacy-provider','Legacy Provider','custom','openai-compatible','http://127.0.0.1:1','local-test-key',FALSE)""")
            for index in range(201):
                model = f"legacy-{index:03}"
                connection.execute(f"""INSERT INTO provider_models
                    (provider_id,model_id,source_kind,presence,name,metadata_json,snapshot_state)
                    VALUES ('legacy-provider','{model}','discovered','present','Administrator model',
                    '{{"name":"Administrator model","cost":{{"input":"1","output":"2"}}}}',
                    '{{"type":"edited","source":{{"type":"discovery"}}}}')""")
            connection.execute("""INSERT INTO provider_models
                (provider_id,model_id,source_kind,presence,name,metadata_json,snapshot_state)
                VALUES ('legacy-provider','local','manual','present','Local model',
                '{"name":"Local model"}','{"type":"edited","source":null}')""")
            if interrupted:
                install_failure(connection, backend, "legacy-100", "cost_upgrade_fault", "injected billing upgrade failure")

        if backend == "sqlite":
            (tmp_path / "server.toml").write_text('[database]\nbackend = "sqlite"\n', encoding="utf-8")
        base = f"http://127.0.0.1:{find_free_port()}"
        args = ["--data-dir", str(tmp_path), "--host", "127.0.0.1", "--port", base.rsplit(":", 1)[1]]
        if interrupted:
            if backend == "postgres":
                with pytest.raises(RuntimeError, match="injected billing upgrade failure"):
                    migrate()
            else:
                # SQLite upgrades a disposable snapshot, not the original database.
                connection.close()
                before = hashlib.sha256(sqlite_path.read_bytes()).digest()
                failed = subprocess.run(
                    [str(stravia_binary), *args], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                    text=True, timeout=SERVER_STARTUP_TIMEOUT, env={**os.environ, "NO_COLOR": "1"},
                )
                assert failed.returncode != 0
                assert "Incompatible SQLite history or failed upgrade to 0112." in failed.stdout
                assert f"sqlite_code={sqlite3.SQLITE_CONSTRAINT_TRIGGER}" in failed.stdout
                assert "injected billing upgrade failure" not in failed.stdout
                assert hashlib.sha256(sqlite_path.read_bytes()).digest() == before
                assert not (tmp_path / "pg-state.json").exists()
                assert not (tmp_path / "pg-data/18").exists()
                assert not list(tmp_path.glob(".stravia-migrate-*"))
                # Preserve the failed fixture's backup separately: removing the trigger
                # changes the source, so the next snapshot requires its own archive.
                (tmp_path / "stravia.db.v1.bak").rename(tmp_path / "faulted.db.v1.bak")
            with fixture_database(backend, sqlite_path, dsn) as connection:
                remove_failure(connection, backend, "cost_upgrade_fault")
                if backend == "postgres":
                    install_failure(connection, backend, "legacy-000", "cost_upgrade_replay_guard", "committed batch was retried")

        if backend == "postgres":
            database = migrate()
            with fixture_database(backend, sqlite_path, database["url"]) as connection:
                assert connection.execute(
                    "SELECT rpm_limit FROM providers WHERE id = 'legacy-provider'"
                ).fetchone() == (None,)
        process, logs = start_stravia_server(stravia_binary=stravia_binary, args=args)
        wait_until_ready(base + "/api/v1/auth/state")
        session = initialize_server(base, wait_for_setup_token(logs, process), database)
        env = {"admin": base, "auth": session.auth_headers()}
        models = ["legacy-000", "legacy-100", "legacy-200"]
        if interrupted and backend == "sqlite":
            assert (tmp_path / "pg-data/18/PG_VERSION").read_text().strip() == "18"
            models = [f"legacy-{index:03}" for index in range(201)]
            inventory = admin(env, "GET", "providers/legacy-provider/models")["items"]
            assert sorted(row["id"] for row in inventory) == [*models, "local"]
        for model in models:
            detail = admin(env, "GET", "providers/legacy-provider/model?" + urlencode({"model_id": model}))
            assert detail["metadata"]["name"] == "Administrator model"
            assert {"name", "reasoning_efforts", "cost.input", "cost.output", "cost.tiers"}.issubset(detail["pinned_fields"])
            assert detail["restorable_fields"] == []
            if interrupted and backend == "sqlite":
                cost = detail["metadata"]["cost"]
                assert (cost["input"], cost["output"]) == ("1", "2")
        local = admin(env, "GET", "providers/legacy-provider/model?model_id=local")
        assert local["metadata"]["name"] == "Local model"
        assert local["pinned_fields"] == []
        assert local["restorable_fields"] == []
        assert all("committed batch was retried" not in line for line in logs)
    finally:
        if process is not None:
            stop_stravia_server(process, logs)
