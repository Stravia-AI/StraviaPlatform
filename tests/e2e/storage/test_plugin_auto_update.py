from __future__ import annotations

import hashlib
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from threading import Event
from time import monotonic
from typing import Any, Callable, Iterator

import pytest

from tests.common.helpers import (
    WebSession,
    find_free_port,
    http_request,
    initialize_server,
    start_stravia_server,
    stop_stravia_server,
    wait_for_setup_token,
    wait_until_ready,
)
from tests.common.plugin_marketplace import MarketplaceFixture, REPOSITORY, RequestGate
from tests.e2e.storage.test_vendor_plugins import (
    LIFECYCLE_VENDOR,
    _create_api_key,
    _create_connection,
    _install_plugin,
    _invoke,
    _plugins,
    _provider_fact,
    _route_fact,
)

MARKET = "/api/v1/plugin-marketplace"


def _data(session: WebSession, method: str, path: str, payload: Any = None) -> Any:
    status, body = session.request(method, path, payload, timeout=30)
    assert status == 200, (status, body)
    return body.get("data")


def _auto_update(session: WebSession, source_id: str, enabled: bool) -> None:
    source = _data(session, "PATCH", f"/api/v1/plugin-sources/{source_id}", {"auto_update": enabled})
    # 关闭时响应省略该字段，与既存来源行的序列化一致。
    assert source.get("auto_update", False) == enabled


def _source_state(session: WebSession, source_id: str) -> dict[str, Any]:
    return next(item for item in _data(session, "GET", MARKET)["sources"] if item["id"] == source_id)


def _wait_until(check: Callable[[], bool], timeout: float = 15) -> None:
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        if check():
            return
        Event().wait(0.05)
    raise AssertionError("background automatic update did not settle before the deadline")


def _refresh(session: WebSession, source_id: str) -> dict[str, Any]:
    return _data(session, "POST", f"{MARKET}/refresh", {"source_id": source_id})


def _source(session: WebSession) -> str:
    preview = _data(session, "POST", "/api/v1/plugin-sources/preview", {"url": f"https://github.com/{REPOSITORY}"})
    assert preview["repository_id"] == 424242
    return _data(session, "POST", "/api/v1/plugin-sources", {"preview_id": preview["preview_id"]})["id"]


def _entry(view: dict[str, Any], source_id: str) -> dict[str, Any]:
    return next(item for item in view["entries"] if item["source_id"] == source_id and item["vendor_id"] == LIFECYCLE_VENDOR)


def _auto_status(view: dict[str, Any], source_id: str) -> dict[str, Any]:
    return next(item for item in view["auto_updates"] if item["source_id"] == source_id and item["vendor_id"] == LIFECYCLE_VENDOR)


def _installation(plugin: dict[str, Any]) -> dict[str, Any]:
    # Preview availability is transient UI state, not part of the installed revision.
    return {key: plugin[key] for key in (
        "vendor_id", "version", "source", "origin", "digest", "installed_at", "status",
    )}


def _installed(session: WebSession) -> dict[str, Any]:
    return _installation(_plugins(session)[LIFECYCLE_VENDOR])


def _manual_install(session: WebSession, source_id: str) -> dict[str, Any]:
    release = _entry(_refresh(session, source_id), source_id)["latest"]
    preview = _data(session, "POST", f"{MARKET}/preview-install", {
        "source_id": source_id,
        "release_id": release["release_id"],
        "vendor_id": LIFECYCLE_VENDOR,
        "version": release["version"],
        "catalog_sha256": release["catalog_sha256"],
    })
    return _installation(_data(session, "POST", "/api/v1/vendor-plugins/confirm", {
        "preview_id": preview["id"], "allow_data_discard": False,
    }))


@dataclass
class _Node:
    process: Any
    logs: list[str]
    session: WebSession
    data_dir: Path
    upstream: MarketplaceFixture


@dataclass
class _Environment:
    binary: Path
    root: Path
    runtime: dict[str, Any]
    backend: str
    database: dict[str, Any]
    upstream: MarketplaceFixture
    fixtures: Path
    nodes: list[_Node] = field(default_factory=list)

    def start(self, *, upstream: MarketplaceFixture | None = None, data_dir: Path | None = None) -> _Node:
        port = find_free_port()
        source = upstream or self.upstream
        directory = data_dir or self.root / f"node-{len(self.nodes)}"
        args = ["--data-dir", str(directory), "--host", "127.0.0.1", "--port", str(port),
                "--test-plugin-marketplace-url", source.base_url]
        initialized = bool(self.nodes)
        if initialized:
            args += ["--config", str(self.nodes[0].data_dir / "server.toml")]
        process, logs = start_stravia_server(
            stravia_binary=self.binary, args=args + self.runtime["server_args"](self.backend),
        )
        origin = f"http://127.0.0.1:{port}"
        session = WebSession(origin)
        node = _Node(process, logs, session, directory, source)
        self.nodes.append(node)
        wait_until_ready(f"{origin}/readyz" if initialized else f"{origin}/api/v1/auth/state")
        if initialized:
            _data(session, "POST", "/api/v1/auth/login", {
                "username": "admin", "password": "correct horse battery staple",
            })
        else:
            node.session = initialize_server(origin, wait_for_setup_token(logs, process), self.database)
        return node

    def stop(self, node: _Node) -> None:
        if node.process is not None:
            stop_stravia_server(node.process, node.logs)
            node.process = None


@pytest.fixture
def auto_update_env(
    stravia_binary: Path, repo_root: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str,
) -> Iterator[_Environment]:
    fixtures = repo_root / "target/vendor-test-fixtures"
    assert (fixtures / "marketplace/v3/stravia-plugin-catalog.json").is_file(), "run task build:vendor-fixtures"
    upstream = MarketplaceFixture(fixtures / "marketplace")
    upstream.start()
    schema = None
    database: dict[str, Any] = {"backend": "sqlite"}
    env = _Environment(stravia_binary, tmp_path, storage_runtime, backend, database, upstream, fixtures)
    try:
        if backend == "postgres":
            schema = storage_runtime["make_isolated_schema"]("stravia_auto_update")
            storage_runtime["run_schema_action"]("create", pg_url=storage_runtime["pg_url"], schema=schema)
            database.update(backend="postgres", url=storage_runtime["postgres_dsn_for_schema"](storage_runtime["pg_url"], schema))
        env.start()
        yield env
    finally:
        upstream.close()
        for node in reversed(env.nodes):
            env.stop(node)
        if schema is not None:
            storage_runtime["run_schema_action"]("drop", pg_url=storage_runtime["pg_url"], schema=schema)


def _connection(session: WebSession, upstream: Any) -> tuple[dict[str, str], dict[str, str]]:
    connection = _create_connection(
        session, vendor=LIFECYCLE_VENDOR, name="auto update account", model_id="auto-update-route",
        base_url=upstream.base_url, secret="auto-update-isolated-secret",
    )
    key = _create_api_key(session, [connection["route_id"]])
    return connection, key


def _call(session: WebSession, upstream: Any, connection: dict[str, str], key: dict[str, str], version: str, state: int) -> None:
    _invoke(session.origin, upstream, key["key"], connection["model_id"], version=version,
            vendor=LIFECYCLE_VENDOR, state_before=state, secret="auto-update-isolated-secret")


def _unavailable_calls_do_not_redownload(
    session: WebSession, source: MarketplaceFixture,
    connection: dict[str, str], key: dict[str, str],
) -> None:
    downloads = source.request_count()
    # The fixture fails immediately; duplicate retries are counted, not hidden by a long gate.
    for _ in range(2):
        status, body = http_request(
            "POST", f"{session.origin}/v1/responses",
            payload={"model": connection["model_id"], "input": "unavailable revision cannot execute old code"},
            headers={"authorization": f"Bearer {key['key']}"}, timeout=3,
        )
        assert status >= 400, body
        assert source.request_count() == downloads, "new calls retried a revision still in recovery backoff"


@contextmanager
def _held_call(upstream: Any) -> Iterator[RequestGate]:
    # Keep the real lifecycle HTTP responder; only delay its response with an event.
    original = upstream.RequestHandlerClass
    gate = RequestGate()

    class Handler(original):
        def do_POST(self) -> None:  # noqa: N802
            gate.entered.set()
            if not gate.released.wait(30):
                self.send_error(504, "test did not release lifecycle call")
                return
            super().do_POST()

    upstream.RequestHandlerClass = Handler
    try:
        yield gate
    finally:
        gate.release()
        upstream.RequestHandlerClass = original


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
def test_source_switch_defaults_off_validates_persists_and_scopes_to_its_source(auto_update_env: _Environment) -> None:
    env = auto_update_env
    node = env.nodes[0]
    session = node.session
    source_id = _source(session)
    assert _source_state(session, source_id).get("auto_update", False) is False
    original = _manual_install(session, source_id)
    env.upstream.versions = [2, 1]
    downloads = env.upstream.request_count()
    view = _refresh(session, source_id)
    assert "auto_update_policy" not in view
    assert _entry(view, source_id)["update"]["version"] == "2.0.0"
    assert _installed(session) == original
    assert env.upstream.request_count() == downloads
    for invalid in ("on", 1):
        status, body = session.request("PATCH", f"/api/v1/plugin-sources/{source_id}", {"auto_update": invalid})
        assert status == 422, body
        assert _source_state(session, source_id).get("auto_update", False) is False
    # Another source's switch never authorizes this source's installations.
    official = next(item for item in view["sources"] if item["official"])
    _auto_update(session, official["id"], True)
    view = _refresh(session, source_id)
    assert _installed(session) == original
    assert view["auto_updates"] == []
    assert env.upstream.request_count() == downloads
    _auto_update(session, official["id"], False)
    # GET never acquires authorization to download, even with a known candidate.
    for _ in range(2):
        _data(session, "GET", MARKET)
    assert env.upstream.request_count() == downloads
    # The removed instance-wide setting neither reports nor grants anything.
    status, _ = session.request("GET", "/api/v1/settings/vendor_plugin_auto_update")
    assert status == 400
    status, body = session.request("PUT", "/api/v1/settings/vendor_plugin_auto_update", {"value": "all"})
    assert status == 422 and body["code"] == "HTTP_422" and body["commit_state"] == "none", body
    assert _installed(session) == original
    assert env.upstream.request_count() == downloads
    _auto_update(session, source_id, True)
    _wait_until(lambda: _plugins(session)[LIFECYCLE_VENDOR]["version"] == "2.0.0")
    assert _plugins(session)["base"]["source"] == "builtin"
    env.stop(node)
    restarted = env.start(data_dir=node.data_dir)
    assert _source_state(restarted.session, source_id)["auto_update"] is True
    assert _plugins(restarted.session)[LIFECYCLE_VENDOR]["version"] == "2.0.0"
    downloads = env.upstream.request_count()
    _auto_update(restarted.session, source_id, False)
    view = _data(restarted.session, "GET", MARKET)
    assert [item for item in view["auto_updates"] if item["source_id"] == source_id] == []
    assert _installed(restarted.session)["version"] == "2.0.0"
    assert env.upstream.request_count() == downloads


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
def test_enabled_source_updates_same_origin_across_major_preserving_state_credentials_bindings_and_inflight_call(
    auto_update_env: _Environment, lifecycle_upstream: Any,
) -> None:
    env = auto_update_env
    node = env.nodes[0]
    session = node.session
    source_id = _source(session)
    original = _manual_install(session, source_id)
    connection, key = _connection(session, lifecycle_upstream)
    provider = _provider_fact(session, connection["provider_id"])
    route = _route_fact(session, connection["model_id"])
    _call(session, lifecycle_upstream, connection, key, "1.0.0", 0)
    env.upstream.versions = [2, 1]
    _refresh(session, source_id)  # Discover a candidate while authorization is still off.
    download_gate = env.upstream.gate(version=2)
    with ThreadPoolExecutor(max_workers=1) as pool:
        with _held_call(lifecycle_upstream) as gate:
            pending = pool.submit(_call, session, lifecycle_upstream, connection, key, "1.0.0", 1)
            gate.wait_until_entered()
            try:
                _auto_update(session, source_id, True)
                # Saving alone schedules known candidates; no refresh or GET may be necessary.
                download_gate.wait_until_entered()
                downloads = env.upstream.request_count()
                preparing = _data(session, "GET", MARKET)
                assert _auto_status(preparing, source_id)["state"] == "preparing"
                _data(session, "GET", MARKET)
                assert env.upstream.request_count() == downloads
            finally:
                download_gate.release()
            view = _refresh(session, source_id)
            installed = _plugins(session)[LIFECYCLE_VENDOR]
            assert installed["version"] == "2.0.0"
            assert installed["source"] == "marketplace"
            assert installed["origin"]["source_id"] == original["origin"]["source_id"]
            assert installed["origin"]["repository_id"] == original["origin"]["repository_id"]
            assert installed["digest"] == hashlib.sha256((env.fixtures / "lifecycle-v2.wasm").read_bytes()).hexdigest()
            assert not pending.done(), "automatic update interrupted the old model call"
            assert _auto_status(view, source_id)["state"] == "up_to_date"
            gate.release()
            pending.result(timeout=15)
    _call(session, lifecycle_upstream, connection, key, "2.0.0", 2)
    assert _provider_fact(session, connection["provider_id"]) == provider
    assert _route_fact(session, connection["model_id"]) == route
    downloads = env.upstream.request_count()
    _refresh(session, source_id)
    assert env.upstream.request_count() == downloads
    env.stop(node)
    restarted = env.start(data_dir=node.data_dir)
    assert _source_state(restarted.session, source_id)["auto_update"] is True
    assert _plugins(restarted.session)[LIFECYCLE_VENDOR]["version"] == "2.0.0"
    _call(restarted.session, lifecycle_upstream, connection, key, "2.0.0", 3)
    assert _provider_fact(restarted.session, connection["provider_id"]) == provider
    assert _route_fact(restarted.session, connection["model_id"]) == route


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
@pytest.mark.parametrize("has_connection", [False, True], ids=["empty-data", "saved-data"])
def test_data_incompatible_update_requires_manual_confirmation_even_without_data(
    auto_update_env: _Environment, lifecycle_upstream: Any, has_connection: bool,
) -> None:
    env = auto_update_env
    session = env.nodes[0].session
    source_id = _source(session)
    original = _manual_install(session, source_id)
    connection, key, provider, route = None, None, None, None
    if has_connection:
        connection, key = _connection(session, lifecycle_upstream)
        _call(session, lifecycle_upstream, connection, key, "1.0.0", 0)
        provider = _provider_fact(session, connection["provider_id"])
        route = _route_fact(session, connection["model_id"])
    _auto_update(session, source_id, True)
    env.upstream.versions = [3, 1]
    view = _refresh(session, source_id)
    state = _auto_status(view, source_id)
    assert state["installed_version"] == "1.0.0"
    assert state["target_version"] == "3.0.0"
    assert state["state"] == "manual_required"
    assert state["reason"]["code"] and state["reason"]["message"]
    assert _installed(session) == original
    if has_connection:
        assert connection is not None and key is not None
        _call(session, lifecycle_upstream, connection, key, "1.0.0", 1)
        assert _provider_fact(session, connection["provider_id"]) == provider
        assert _route_fact(session, connection["model_id"]) == route
    # A blocked automatic task must not consume or bypass manual preview authorization.
    release = _entry(view, source_id)["update"]
    preview = _data(session, "POST", f"{MARKET}/preview-install", {
        "source_id": source_id, "release_id": release["release_id"], "vendor_id": LIFECYCLE_VENDOR,
        "version": release["version"], "catalog_sha256": release["catalog_sha256"],
    })
    assert preview["new_version"] == "3.0.0"
    assert preview["cancels_active_operations"] is True
    if not has_connection:
        assert preview["discarded_data"] == []
    assert _installed(session) == original


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
@pytest.mark.parametrize("change", ["switch-off", "disable", "remove", "rotate-key"])
def test_download_cannot_commit_after_authorization_is_revoked(
    auto_update_env: _Environment, lifecycle_upstream: Any, change: str,
) -> None:
    env = auto_update_env
    session = env.nodes[0].session
    source_id = _source(session)
    original = _manual_install(session, source_id)
    connection, key = _connection(session, lifecycle_upstream)
    _auto_update(session, source_id, True)
    policy_revoked = change == "switch-off"
    env.upstream.versions = [3, 2, 1] if policy_revoked else [2, 1]
    gate = env.upstream.gate(version=3 if policy_revoked else 2)
    # Another authenticated admin session can revoke authorization while refresh awaits preparation.
    other = WebSession(session.origin)
    _data(other, "POST", "/api/v1/auth/login", {"username": "admin", "password": "correct horse battery staple"})
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(_refresh, session, source_id)
        try:
            gate.wait_until_entered()
            state = _auto_status(_data(other, "GET", MARKET), source_id)
            assert state["state"] == "preparing"
            downloads = env.upstream.request_count()
            lower_downloads = env.upstream.request_count(version=2)
            if policy_revoked:
                _auto_update(other, source_id, False)
            elif change == "disable":
                _data(other, "PATCH", f"/api/v1/plugin-sources/{source_id}", {"enabled": False})
            elif change == "remove":
                _data(other, "DELETE", f"/api/v1/plugin-sources/{source_id}")
            else:
                env.upstream.rotated = True
                # Trust preview discovers the replacement key without joining the gated refresh.
                trust = _data(other, "POST", f"/api/v1/plugin-sources/{source_id}/trust-preview", {})
                _data(other, "POST", f"/api/v1/plugin-sources/{source_id}/trust-confirm", {"preview_id": trust["preview_id"]})
            gate.release()
            result = pending.result(timeout=15)
        finally:
            gate.release()
    assert _installed(session) == original
    _call(session, lifecycle_upstream, connection, key, "1.0.0", 0)
    if policy_revoked:
        # Revocation ends the whole evaluation, not merely the held highest candidate.
        assert env.upstream.request_count() == downloads
        assert env.upstream.request_count(version=2) == lower_downloads == 0
        for view in (result, _data(session, "GET", MARKET)):
            for state in view["auto_updates"]:
                if state["source_id"] == source_id:
                    assert state["state"] != "preparing", state
                    assert (state.get("reason") or {}).get("code") != "policy_changed", state
    if change == "rotate-key":
        # New trust requires new preparation; old verified bytes may not be resurrected.
        before = env.upstream.request_count(version=2)
        _refresh(session, source_id)
        assert env.upstream.request_count(version=2) > before
        assert _plugins(session)[LIFECYCLE_VENDOR]["version"] == "2.0.0"
        _call(session, lifecycle_upstream, connection, key, "2.0.0", 1)


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
def test_resaving_the_switch_discards_a_held_preparation(auto_update_env: _Environment) -> None:
    env = auto_update_env
    session = env.nodes[0].session
    source_id = _source(session)
    original = _manual_install(session, source_id)
    env.upstream.versions = [2, 1]
    _refresh(session, source_id)
    downloads = env.upstream.request_count(version=2)
    gate = env.upstream.gate(version=2)
    other = WebSession(session.origin)
    _data(other, "POST", "/api/v1/auth/login", {"username": "admin", "password": "correct horse battery staple"})
    _auto_update(session, source_id, True)
    try:
        gate.wait_until_entered()
        assert _auto_status(_data(session, "GET", MARKET), source_id)["state"] == "preparing"
        # 同值重存同样推进授权代际：被扣住的下载不得提交，必须重新准备。
        _auto_update(other, source_id, True)
        assert _installed(session) == original
    finally:
        gate.release()
    _wait_until(lambda: _plugins(session)[LIFECYCLE_VENDOR]["version"] == "2.0.0")
    assert env.upstream.request_count(version=2) == downloads + 2
    assert _auto_status(_data(session, "GET", MARKET), source_id)["state"] == "up_to_date"


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
def test_enabled_source_respects_its_release_channel(auto_update_env: _Environment) -> None:
    env = auto_update_env
    session = env.nodes[0].session
    source_id = _source(session)
    original = _manual_install(session, source_id)
    _auto_update(session, source_id, True)
    env.upstream.versions = [2, 1]
    env.upstream.prerelease_versions = {2}
    downloads = env.upstream.request_count()
    _refresh(session, source_id)
    assert _installed(session) == original
    assert env.upstream.request_count() == downloads
    _data(session, "PATCH", f"/api/v1/plugin-sources/{source_id}", {"include_prerelease": True})
    _refresh(session, source_id)
    assert _installed(session)["version"] == "2.0.0"
    # Moving discovery back to v1 must never downgrade the committed installation.
    env.upstream.versions = [1]
    downloads = env.upstream.request_count()
    _refresh(session, source_id)
    assert _installed(session)["version"] == "2.0.0"
    assert env.upstream.request_count() == downloads


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
def test_local_import_is_not_adopted_and_an_enabled_source_does_not_first_install(auto_update_env: _Environment) -> None:
    env = auto_update_env
    session = env.nodes[0].session
    source_id = _source(session)
    _auto_update(session, source_id, True)
    env.upstream.versions = [2, 1]
    before = env.upstream.request_count()
    _refresh(session, source_id)
    assert LIFECYCLE_VENDOR not in _plugins(session)
    original = _installation(_install_plugin(session, env.fixtures, "lifecycle-v1.wasm"))
    _refresh(session, source_id)
    assert _installed(session) == original
    assert _plugins(session)["base"]["source"] == "builtin"
    assert env.upstream.request_count() == before


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
@pytest.mark.parametrize("failure", ["network", "digest"])
def test_failed_update_preserves_old_execution_and_can_recover(
    auto_update_env: _Environment, lifecycle_upstream: Any, failure: str,
) -> None:
    env = auto_update_env
    session = env.nodes[0].session
    source_id = _source(session)
    original = _manual_install(session, source_id)
    connection, key = _connection(session, lifecycle_upstream)
    provider = _provider_fact(session, connection["provider_id"])
    route = _route_fact(session, connection["model_id"])
    _auto_update(session, source_id, True)
    env.upstream.versions = [2, 1]
    env.upstream.artifact_status = 503 if failure == "network" else None
    env.upstream.corrupt_artifact = failure == "digest"
    state = _auto_status(_refresh(session, source_id), source_id)
    assert state["state"] == "failed"
    assert state["installed_version"] == "1.0.0" and state["target_version"] == "2.0.0"
    assert state["reason"]["code"] and state["reason"]["message"]
    assert _installed(session) == original
    _call(session, lifecycle_upstream, connection, key, "1.0.0", 0)
    env.upstream.artifact_status = None
    env.upstream.corrupt_artifact = False
    _refresh(session, source_id)
    assert _plugins(session)[LIFECYCLE_VENDOR]["version"] == "2.0.0"
    _call(session, lifecycle_upstream, connection, key, "2.0.0", 1)
    assert _provider_fact(session, connection["provider_id"]) == provider
    assert _route_fact(session, connection["model_id"]) == route


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["sqlite", "postgres"])
def test_incompatible_highest_release_does_not_hide_a_lower_admissible_update(
    auto_update_env: _Environment, lifecycle_upstream: Any,
) -> None:
    env = auto_update_env
    session = env.nodes[0].session
    source_id = _source(session)
    _manual_install(session, source_id)
    connection, key = _connection(session, lifecycle_upstream)
    _auto_update(session, source_id, True)
    env.upstream.variants[4] = "host-incompatible"
    env.upstream.versions = [4, 2, 1]
    state = _auto_status(_refresh(session, source_id), source_id)
    assert state["state"] == "host_incompatible", state
    assert state["installed_version"] == "2.0.0" and state["target_version"] == "4.0.0"
    _call(session, lifecycle_upstream, connection, key, "2.0.0", 0)
    downloads = env.upstream.request_count()
    _refresh(session, source_id)
    assert env.upstream.request_count() == downloads


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["postgres"])
def test_postgres_configuration_change_before_install_commit_invalidates_preparation(
    auto_update_env: _Environment, lifecycle_upstream: Any,
) -> None:
    import psycopg

    env = auto_update_env
    first = env.nodes[0]
    env.upstream.variants = {1: "network-field-v1", 2: "network-field-v2"}
    source_id = _source(first.session)
    original = _manual_install(first.session, source_id)
    connection, key = _connection(first.session, lifecycle_upstream)
    second = env.start()
    _auto_update(first.session, source_id, True)
    env.upstream.versions = [2, 1]
    gate = env.upstream.gate(version=2)
    with ThreadPoolExecutor(max_workers=1) as pool:
        refresh = pool.submit(_refresh, first.session, source_id)
        try:
            gate.wait_until_entered()
            # 仅用隔离数据库的锁调度事务窗口；断言仍通过管理接口与真实 Wasm 调用。
            # 下载入口已进入，来源刷新与目录记账已完成，下一次插件门锁即安装提交。
            with psycopg.connect(env.database["url"], autocommit=True) as database:
                database.execute("SELECT pg_advisory_lock(7342179085017261)")
                blocker = database.execute("SELECT pg_backend_pid()").fetchone()[0]
                try:
                    gate.release()
                    deadline = monotonic() + 5
                    while monotonic() < deadline:
                        waiting = database.execute(
                            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity "
                            "WHERE %s = ANY(pg_blocking_pids(pid)) "
                            "AND query LIKE '%%pg_advisory_xact_lock%%')",
                            (blocker,),
                        ).fetchone()[0]
                        if waiting:
                            break
                        Event().wait(0.01)
                    else:
                        raise AssertionError("automatic installation did not reach its commit transaction")
                    _data(second.session, "PATCH", f"/api/v1/providers/{connection['provider_id']}", {
                        "name": "changed by the other instance before commit",
                        "vendor_options": {"targetUrl": "https://newly-authorized.example"},
                    })
                finally:
                    database.execute("SELECT pg_advisory_unlock(7342179085017261)")
            refresh.result(timeout=15)
        finally:
            gate.release()
    assert _installed(first.session) == original
    provider = _data(second.session, "GET", f"/api/v1/providers/{connection['provider_id']}")
    assert provider["name"] == "changed by the other instance before commit"
    _call(first.session, lifecycle_upstream, connection, key, "1.0.0", 0)
    # 下一次正常刷新必须重新计算配置护栏，而非盲重放旧准备。
    state = _auto_status(_refresh(first.session, source_id), source_id)
    assert state["state"] == "manual_required" and state["reason"]["code"] == "network_permission_expansion"
    assert _installed(first.session) == original
    _data(second.session, "PATCH", f"/api/v1/providers/{connection['provider_id']}", {"vendor_options": {}})
    _refresh(first.session, source_id)
    assert _installed(first.session)["version"] == "2.0.0"
    _call(first.session, lifecycle_upstream, connection, key, "2.0.0", 1)


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["postgres"])
def test_postgres_revision_race_and_exact_artifact_repair_do_not_serve_stale_code(
    auto_update_env: _Environment, lifecycle_upstream: Any,
) -> None:
    env = auto_update_env
    first = env.nodes[0]
    source_id = _source(first.session)
    original = _manual_install(first.session, source_id)
    connection, key = _connection(first.session, lifecycle_upstream)
    other_source = MarketplaceFixture(env.fixtures / "marketplace")
    other_source.start()
    try:
        second = env.start(upstream=other_source)
        _call(second.session, lifecycle_upstream, connection, key, "1.0.0", 0)
        _auto_update(first.session, source_id, True)
        env.upstream.versions = [2, 1]
        other_source.versions = [2, 1]
        first_gate = env.upstream.gate(version=2)
        second_gate = other_source.gate(version=2)
        first_refresh = second_refresh = None
        try:
            with ThreadPoolExecutor(max_workers=2) as pool:
                try:
                    first_refresh = pool.submit(_refresh, first.session, source_id)
                    first_gate.wait_until_entered()
                    second_refresh = pool.submit(_refresh, second.session, source_id)
                    second_gate.wait_until_entered()
                    first_gate.release()
                    first_refresh.result(timeout=15)
                    second_gate.release()
                    second_refresh.result(timeout=15)
                finally:
                    first_gate.release()
                    second_gate.release()
        except (AssertionError, TimeoutError) as error:
            # 两个门均已释放，线程池已等待所有已提交的刷新结束，包含超时后才暴露的异常。
            for node, refresh, source in (
                ("A", first_refresh, env.upstream), ("B", second_refresh, other_source),
            ):
                state = "not submitted"
                if refresh is not None:
                    failure = refresh.exception()
                    state = "succeeded" if failure is None else f"exception={failure!r}"
                error.add_note(f"{node}: {state}, v2 requests={source.request_count(version=2)}")
            raise
        expected = _plugins(first.session)[LIFECYCLE_VENDOR]
        assert expected["version"] == "2.0.0"
        assert expected["origin"]["source_id"] == original["origin"]["source_id"]
        assert _plugins(second.session)[LIFECYCLE_VENDOR] == expected
        _call(first.session, lifecycle_upstream, connection, key, "2.0.0", 1)
        _call(second.session, lifecycle_upstream, connection, key, "2.0.0", 2)

        # Repair of an already committed revision is required even with future updates off.
        _auto_update(first.session, source_id, False)
        # Replace node 2 with an empty, independent artifact directory, not a shared cache.
        env.stop(second)
        other_source.versions = [3]
        other_source.artifact_status = 503
        before_v2 = other_source.request_count(version=2)
        before_v3 = other_source.request_count(version=3)
        repaired = env.start(upstream=other_source)
        unavailable = _plugins(repaired.session)[LIFECYCLE_VENDOR]
        assert unavailable["version"] == "2.0.0" and unavailable["digest"] == expected["digest"]
        assert unavailable["status"] == "unavailable"
        assert other_source.request_count(version=2) > before_v2
        assert other_source.request_count(version=3) == before_v3
        _unavailable_calls_do_not_redownload(repaired.session, other_source, connection, key)
        other_source.artifact_status = None
        _refresh(repaired.session, source_id)
        _call(repaired.session, lifecycle_upstream, connection, key, "2.0.0", 3)
        ready = _plugins(repaired.session)[LIFECYCLE_VENDOR]
        assert ready["version"] == "2.0.0" and ready["digest"] == expected["digest"]
        assert ready["status"] == "ready"
        assert other_source.request_count(version=3) == before_v3
        assert _route_fact(repaired.session, connection["model_id"])["targets"][0]["provider_id"] == connection["provider_id"]
    finally:
        other_source.close()


@pytest.mark.e2e
@pytest.mark.storage
@pytest.mark.parametrize("backend", ["postgres"])
def test_postgres_failed_revision_repair_invalidates_loaded_old_component(
    auto_update_env: _Environment, lifecycle_upstream: Any,
) -> None:
    env = auto_update_env
    first = env.nodes[0]
    source_id = _source(first.session)
    _manual_install(first.session, source_id)
    connection, key = _connection(first.session, lifecycle_upstream)
    other_source = MarketplaceFixture(env.fixtures / "marketplace")
    other_source.start()
    try:
        second = env.start(upstream=other_source)
        _call(first.session, lifecycle_upstream, connection, key, "1.0.0", 0)
        _call(second.session, lifecycle_upstream, connection, key, "1.0.0", 1)
        provider = _provider_fact(first.session, connection["provider_id"])
        route = _route_fact(first.session, connection["model_id"])
        other_source.artifact_status = 503
        _auto_update(first.session, source_id, True)
        env.upstream.versions = [2, 1]
        _refresh(first.session, source_id)
        expected = _installed(first.session)
        assert expected["version"] == "2.0.0"
        _auto_update(first.session, source_id, False)
        # Discovery now offers v3, but node 2 must repair the committed v2, not latest.
        other_source.versions = [3]
        unavailable = _installed(second.session)
        assert unavailable["version"] == "2.0.0"
        assert unavailable["digest"] == expected["digest"]
        assert unavailable["origin"] == expected["origin"]
        assert unavailable["status"] == "unavailable"
        assert other_source.request_count(version=2) > 0
        assert other_source.request_count(version=3) == 0
        _unavailable_calls_do_not_redownload(second.session, other_source, connection, key)
        other_source.artifact_status = None
        _refresh(second.session, source_id)
        _call(second.session, lifecycle_upstream, connection, key, "2.0.0", 2)
        assert _installed(second.session) == expected
        assert _provider_fact(second.session, connection["provider_id"]) == provider
        assert _route_fact(second.session, connection["model_id"]) == route
        assert other_source.request_count(version=3) == 0
    finally:
        other_source.close()
