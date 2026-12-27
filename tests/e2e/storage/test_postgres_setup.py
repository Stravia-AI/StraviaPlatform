"""不依赖服务端二进制，直接验证首次设置的隔离和清理。"""

import psycopg
import pytest

from tests.common.postgres import isolated_postgres, load_pg_url


@pytest.mark.e2e
@pytest.mark.storage
def test_setup_requires_explicit_database(monkeypatch):
    for key in ("DB_URL", "STRAVIA_TEST_POSTGRES_URL", "STRAVIA_STORAGE_TEST_POSTGRES_URLS"):
        monkeypatch.delenv(key, raising=False)
    with pytest.raises(RuntimeError, match="isolated PostgreSQL 18"), isolated_postgres():
        pytest.fail("unexpected implicit database")


@pytest.mark.e2e
@pytest.mark.storage
def test_postgres_setup_is_isolated_and_cleaned_on_failure():
    with psycopg.connect(load_pg_url(), autocommit=True) as admin:
        with (
            pytest.raises(RuntimeError, match="fixture interruption"),
            isolated_postgres() as database,
        ):
            assert database["backend"] == "postgres"
            with psycopg.connect(database["url"]) as connection:
                name = connection.info.dbname
                assert name != admin.info.dbname
                assert connection.info.server_version // 10000 == 18
                connection.execute("CREATE TABLE setup_probe (id integer)")
            raise RuntimeError("fixture interruption")
        assert not admin.execute("SELECT 1 FROM pg_database WHERE datname = %s", (name,)).fetchone()
