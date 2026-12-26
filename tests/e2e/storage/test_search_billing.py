from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

from tests.common.helpers import WebSession, create_scoped_project, http_bytes, http_request
from tests.e2e.storage.test_cost_and_billing import admin, money, wait_spent
from tests.e2e.storage.test_usage_statistics import stats, usage_env  # noqa: F401
from tests.e2e.storage.test_vendor_plugins import _install_plugin

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


class SearchUpstream(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), SearchHandler)
        self.requests: list[dict[str, Any]] = []
        self.pages: list[str] = []
        self.release: threading.Event | None = None
        self.reply: dict[str, Any] | None = None
        self.lock = threading.Lock()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server_port}"


class SearchHandler(BaseHTTPRequestHandler):
    server: SearchUpstream

    def log_message(self, *_args: Any) -> None:
        pass

    def do_GET(self) -> None:
        self.server.pages.append(self.path)
        body = b"Evidence from the cited page.\n" * 201
        self.send_response(200)
        self.send_header("content-type", "text/plain; charset=utf-8")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:
        assert self.path == "/search", self.path
        length = int(self.headers.get("content-length", "0"))
        request = json.loads(self.rfile.read(length))
        with self.server.lock:
            self.server.requests.append(request)
        if self.server.release is not None and not self.server.release.wait(30):
            self.send_error(504)
            return
        body = json.dumps(self.server.reply or {
            "answer": "Billing fixture evidence [sc:fixture].",
            "sources": [{
                "id": "fixture",
                # A literal public address keeps report validation offline.
                "url": "https://93.184.216.34/search-billing",
                "title": "Search billing fixture",
            }],
            "limitations": [],
            # The external Search contract keeps absent usage unknown; the
            # attempt must record unknown cost instead of inventing zero tokens.
            "usage": None,
        }).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def _admin_session(env: dict[str, Any]) -> WebSession:
    """Re-authenticate so the raw Wasm import helper can use a WebSession."""
    session = WebSession(env["admin"])
    status, body = session.request(
        "POST", "/api/v1/auth/login",
        {"username": "admin", "password": "correct horse battery staple"},
    )
    assert status == 200, body
    env["auth"] = session.auth_headers()
    return session


def _search_route(env: dict[str, Any], base_url: str) -> tuple[dict[str, Any], dict[str, Any]]:
    provider = admin(env, "POST", "providers", {
        "name": "Search billing upstream",
        "source": {"type": "custom", "vendor": "fixture.capability-contract",
                   "channel": "default", "base_url": base_url},
        "credential": {"type": "fields", "values": {}},
        "vendor_options": {},
    })
    admin(env, "POST", f"providers/{provider['id']}/models", {
        "model_id": "fixture-model",
        "metadata": {
            "id": "fixture-model",
            "name": "Fixture search model",
            "capabilities": ["search"],
            "modalities": {"input": ["text"], "output": ["text"]},
        },
    })
    route = admin(env, "POST", "models", {
        "model_id": "search-billing",
        "purpose": "web_search",
        "billing": {"mode": "per_call", "amount": "0.01", "currency": "usd"},
        "targets": [{"backend_kind": "provider", "provider_id": provider["id"], "model": "fixture-model",
                     "target_retry_budget": 0, "target_cooldown_ms": 0}],
    })
    key = admin(env, "POST", "api-keys", {
        "name": "search-billing-key",
        "transparent_injection_enabled": False,
        "project_id": create_scoped_project(env["admin"], env["auth"], []),
    })
    return route, key


@pytest.fixture
def search_gateway(usage_env, repo_root: Path):
    session = _admin_session(usage_env)
    _install_plugin(session, repo_root / "target" / "vendor-test-fixtures", "capability-multi.wasm")
    upstream = SearchUpstream()
    thread = threading.Thread(target=upstream.serve_forever, daemon=True)
    thread.start()
    try:
        route, key = _search_route(usage_env, upstream.url)
        yield usage_env, upstream, route, key
    finally:
        upstream.shutdown()
        upstream.server_close()
        thread.join(timeout=10)


def _bind(env, route):
    admin(env, "PUT", "web-search/config", {
        "revision": 0, "enabled": True, "updated_at": "",
        "backend": {"kind": "external", "route_id": route["model_id"]},
    })


def test_direct_search_bills_selected_key_and_numbers_only_report_sources(search_gateway):
    env, upstream, route, key = search_gateway
    _bind(env, route)
    assert not key["transparent_injection_enabled"]
    upstream.reply = {
        "answer": "2026 [sc:b], 1.2 [sc:a] [sc:b].[stravia://turns/other/sources/1]",
        "sources": [
            {"id": "a", "url": "https://example.org/a", "title": "A[stravia://turns/other/sources/1]"},
            {"id": "b", "url": "https://example.org/b"},
        ],
        "limitations": ["Partial archive[stravia://turns/other/sources/2]"],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10,
                  "required_components_known": True},
    }
    status, result = http_request("POST", f"{env['proxy']}/v1/web/search", {
        "query": "direct probe", "allowed_domains": ["Example.org.", "example.org"],
    }, {"Authorization": f"Bearer {key['key']}"}, timeout=60)
    assert status == 200, result
    assert result == {
        "answer": "2026 [2], 1.2 [1] [2].",
        "sources": [
            {"id": 1, "url": "https://example.org/a", "title": "A"},
            {"id": 2, "url": "https://example.org/b"},
        ],
        "limitations": ["Partial archive"],
    }
    assert [r["query"] for r in upstream.requests] == ["direct probe"]
    assert upstream.requests[0]["allowed_domains"] == ["example.org"]
    wait_spent(env, key, "0.01")
    [row] = stats(env, "api-keys")
    assert row["api_key_id"] == key["id"]
    assert row["total_input_tokens"] == 7
    assert row["total_output_tokens"] == 3
    money(row["billing"], "0.01", 1)
    [project] = stats(env, "projects")
    assert project["project_id"] == key["project_id"]
    money(project["billing"], "0.01", 1)
    quota = admin(env, "PUT", "user-quota/spend", {"spend_limit": "0.01"})
    assert quota["spend"]["spent"] == "0.01"
    status, body = http_request("POST", f"{env['proxy']}/v1/web/search", {
        "query": "over user budget",
    }, {"Authorization": f"Bearer {key['key']}"})
    assert status == 429 and body["error"]["type"] == "STRAVIA_USER_SPEND_LIMIT", body
    admin(env, "POST", "user-quota/spend/reset")
    admin(env, "PATCH", f"api-keys/{key['id']}", {"spend_limit": "0.01"})
    status, headers, raw = http_bytes("POST", f"{env['proxy']}/v1/web/search", {
        "query": "over budget",
    }, {"Authorization": f"Bearer {key['key']}"})
    error = json.loads(raw)["error"]
    assert status == 429 and "retry-after" not in headers
    assert error["type"] == "STRAVIA_SPEND_LIMIT" and error["code"] == 429, error
    assert len(upstream.requests) == 1


def test_direct_search_validates_raw_limits_and_unsupported_fields(search_gateway):
    env, upstream, route, key = search_gateway
    _bind(env, route)
    url = f"{env['proxy']}/v1/web/search"
    auth = {"Authorization": f"Bearer {key['key']}"}
    query = "é" * 32768
    invalid = [
        {}, ["query"], {"query": None}, {"query": 42}, {"query": " \n\t"},
        {"query": query + "x"}, {"query": query + " "},
        # Valid after domain trimming, but exceeds the decoded HTTP body limit.
        {"query": "probe", "allowed_domains": [" " * (1024 * 1024) + "example.org"]},
        {"query": "probe", "allowed_domains": ["x"] * 100_000},
        *({"query": "probe", "allowed_domains": value} for value in (
            None, "example.org", [None], ["   "], ["example.org/path"], ["example.org"] * 21,
        )),
        *({"query": "probe", field: "unsupported"} for field in (
            "question", "model", "blocked_domains", "recency", "max_results", "unknown",
        )),
    ]
    for payload in invalid:
        status, body = http_request("POST", url, payload, auth)
        assert status == 400 and body["error"]["code"] == 400, body
    assert not upstream.requests
    upstream.reply = {"answer": "No evidence in 2026.", "sources": []}
    for domains in ([], ["example.org"] * 20):
        status, body = http_request("POST", url, {
            "query": query, "allowed_domains": domains,
        }, auth, timeout=60)
        assert status == 200, body
        assert body == {"answer": "No evidence in 2026.", "sources": [], "limitations": []}
    assert [r["query"] for r in upstream.requests] == [query, query]
    assert [r["allowed_domains"] for r in upstream.requests] == [[], ["example.org"]]


def test_direct_search_follows_project_binding_and_limits(search_gateway):
    env, upstream, route, key = search_gateway
    url = f"{env['proxy']}/v1/web/search"
    payload = {"query": "binding probe"}
    for headers in ({}, {"Authorization": "Bearer unknown"}, {"x-api-key": key["key"]}):
        status, body = http_request("POST", url, payload, headers)
        assert status == 401, body
    auth = {"Authorization": f"Bearer {key['key']}"}
    status, body = http_request("POST", url, payload, auth)
    assert status == 403, body
    assert not upstream.requests
    # Leave the global binding empty: only the project's explicit override authorizes this call.
    feature = f"projects/{key['project_id']}/features/web-search"
    admin(env, "PUT", feature, {"mode": "override", "config": {
        "enabled": True, "backend": {"kind": "external", "route_id": route["model_id"]},
    }})
    admin(env, "PATCH", f"api-keys/{key['id']}", {"rpm_limit": 1})
    status, body = http_request("POST", url, payload, auth, timeout=60)
    assert status == 200, body
    status, body = http_request("POST", url, payload, auth)
    assert status == 429 and body["error"]["type"] == "STRAVIA_RPM_LIMIT", body
    admin(env, "PUT", feature, {"mode": "inherit"})
    status, body = http_request("POST", url, payload, auth)
    assert status == 403, body
    # Restore a different binding. Same token and same model, but a new
    # project route owns this call and its price.
    other = admin(env, "POST", "models", {
        "model_id": "alternate-search", "purpose": "web_search",
        "billing": {"mode": "per_call", "amount": "0.02", "currency": "usd"},
        "targets": [{"backend_kind": "provider", "provider_id": route["targets"][0]["provider_id"],
                     "model": "fixture-model", "target_retry_budget": 0, "target_cooldown_ms": 0}],
    })
    admin(env, "PATCH", f"api-keys/{key['id']}", {"rpm_limit": None})
    admin(env, "PUT", feature, {"mode": "override", "config": {
        "enabled": True, "backend": {"kind": "external", "route_id": other["model_id"]},
    }})
    status, body = http_request("POST", url, payload, auth, timeout=60)
    assert status == 200, body
    wait_spent(env, key, "0.03")
    assert {row["model_id"] for row in stats(env, "models")} == {route["id"], other["id"]}
    admin(env, "PATCH", f"api-keys/{key['id']}", {"is_enabled": False})
    status, body = http_request("POST", url, payload, auth)
    assert status == 403, body
    assert len(upstream.requests) == 2


def test_external_search_route_bills_attempt_to_root_api_key(search_gateway):
    env, upstream, route, key = search_gateway
    _bind(env, route)

    auth = {"Authorization": f"Bearer {key['key']}"}
    status, result = http_request("POST", f"{env['proxy']}/v1/web/search", {
        "query": "billing probe",
    }, auth, timeout=60)
    assert status == 200, result
    assert result["sources"][0]["url"] == "https://93.184.216.34/search-billing"
    assert result["answer"] == "Billing fixture evidence [1].", result
    assert len(upstream.requests) == 1, upstream.requests
    assert upstream.requests[0]["query"] == "billing probe", upstream.requests

    # The spend trigger and stats buckets commit with the attempt; the
    # spend read is the public asynchronous barrier used by billing tests.
    wait_spent(env, key, "0.01")
    assert admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.01"

    api_key_stats = stats(env, "api-keys")
    assert [row["api_key_id"] for row in api_key_stats] == [key["id"]]
    money(api_key_stats[0]["billing"], "0.01", 1)
    money(api_key_stats[0]["cost"], "0", 0, 1)
    assert api_key_stats[0]["total_input_tokens"] is None
    assert api_key_stats[0]["total_output_tokens"] is None

    # The direct search and the capability turn share the key;
    # the called Route owns the capability turn and its billed attempt.
    route_stats = [row for row in stats(env, "models") if row["model_id"] == route["id"]]
    assert len(route_stats) == 1
    assert route_stats[0]["request_count"] == 1
    money(route_stats[0]["billing"], "0.01", 1)
    money(route_stats[0]["cost"], "0", 0, 1)
    assert route_stats[0]["total_input_tokens"] is None
    assert route_stats[0]["total_output_tokens"] is None

    overview = stats(env)
    money(overview["actual_cost"], "0", 0, 1)
    assert overview["total_input_tokens"] is None
    assert overview["total_output_tokens"] is None
