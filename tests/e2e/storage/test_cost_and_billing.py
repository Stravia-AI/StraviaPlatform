from __future__ import annotations

import base64
import json
import sqlite3
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from decimal import ROUND_HALF_UP, Decimal
from http.client import HTTPConnection
from pathlib import Path
from typing import Any
from urllib.parse import urlencode
from uuid import uuid4

import pytest

from tests.common.observation_contents import attempt_finishes, attempt_starts
from tests.common.helpers import (
    create_scoped_project,
    WebSession, find_free_port, http_bytes, http_request, initialize_server,
    start_stravia_server, stop_stravia_server, upload_artifact, wait_for_setup_token, wait_until_ready,
)
from tests.e2e.admin.test_observations import (
    _client_errors, _detail, _proxy, _route_interactions, _wait_for,
)
from tests.e2e.storage.test_usage_statistics import (  # noqa: F401
    PNG, _run_sql, clear, provider, stats, usage_env, usage_upstream,
)

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def admin(env: dict[str, Any], method: str, path: str, payload: Any = None) -> Any:
    status, body = http_request(
        method, f"{env['admin']}/api/v1/{path}", payload=payload, headers=env["auth"],
    )
    assert 200 <= status < 300, (status, body)
    assert "error" not in body, body
    if method == "DELETE":
        if path.startswith(("models/", "providers/")):
            assert status == 204 and body == "", (status, body)
        else:
            assert body == {"ok": True}, body
        return None
    return body["data"]


def test_user_spend_configuration_reset_and_currency(usage_env):
    env = usage_env
    path = "user-quota/spend"
    before = admin(env, "GET", path)
    assert before["spend_limit"] is None and before["spend"]["spent"] == "0"
    policy = {"type": "interval_days", "days": 7, "first_reset_date": "2099-01-01",
              "time": "00:15", "timezone": "Asia/Shanghai"}
    updated = admin(env, "PUT", path, {"spend_limit": "5", "spend_reset_policy": policy})
    assert updated["spend_available"] == "5"
    assert updated["spend"]["next_reset_at"] == "2098-12-31T16:15:00Z"
    for invalid in [{"spend_limit": "-1"}, {"spend_limit": None, "spend_reset_policy": policy},
                    {"user_id": "other", "spend_limit": "1"}, {"rpm_limit": 1}]:
        status, body = http_request("PUT", f"{env['admin']}/api/v1/{path}",
                                    payload=invalid, headers=env["auth"])
        assert 400 <= status < 500 or "error" in body
        assert admin(env, "GET", path) == updated
    admin(env, "PUT", "currency", {"symbol": "¥", "usd_rate": "7.2"})
    admin(env, "PUT", "currency", {"symbol": "¥", "usd_rate": "8"})
    assert admin(env, "GET", path)["spend_limit"] == "36"
    reset = admin(env, "POST", f"{path}/reset")
    assert reset["spend"]["reset_at"] and reset["spend_reset_policy"] == policy
    assert reset["spend"]["next_reset_at"] == updated["spend"]["next_reset_at"]
    unlimited = admin(env, "PUT", path, {"spend_limit": None})
    assert unlimited["spend_available"] is None and unlimited["spend_reset_policy"] is None


def test_first_currency_converts_limits_once_and_cannot_be_bypassed(usage_env):
    env = usage_env
    key = admin(env, "POST", "api-keys", {"name": "currency-limit", "spend_limit": "5"})
    currency = admin(env, "PUT", "currency", {"symbol": "¥", "usd_rate": "7.2"})
    assert currency["custom"]["first_rate"] == "7.2"
    first_configured_at = currency["custom"]["configured_at"]
    updated = admin(env, "GET", f"api-keys/{key['id']}")
    assert Decimal(updated["spend_limit"]) == Decimal("36")
    assert updated["spend"]["spent"] == "0"
    assert updated["spend"]["reset_at"] is None
    assert updated["spend"]["next_reset_at"] is None

    currency = admin(env, "PUT", "currency", {"symbol": "RMB", "usd_rate": "8"})
    assert currency["custom"]["first_rate"] == "7.2"
    assert currency["custom"]["configured_at"] == first_configured_at
    assert currency["custom"]["usd_rate"] == "8"
    assert Decimal(admin(env, "GET", f"api-keys/{key['id']}")["spend_limit"]) == Decimal("36")

    status, body = http_request(
        "PUT", f"{env['admin']}/api/v1/settings/custom_currency",
        payload={"value": None}, headers=env["auth"],
    )
    assert status >= 400 or "error" in body, body
    status, _ = http_request("DELETE", f"{env['admin']}/api/v1/currency", headers=env["auth"])
    assert status in (404, 405)
    assert admin(env, "GET", "currency") == currency


def priced_route(env, name, *, billing=None, spend_limit=None, rpm_limit=None, retry_budget=0,
                 input_modalities=("text",)):
    provider = admin(env, "POST", "providers", {
        "name": f"{name}-provider",
        "source": {"type": "custom", "vendor": "custom", "channel": "default",
                   "protocol": "openai-compatible", "base_url": env["mock"]},
        "credential": {"type": "api_key", "value": "local-upstream-key"},
        "vendor_options": {},
    })
    admin(env, "POST", f"providers/{provider['id']}/models", {
        "model_id": "gpt-4o-mini", "metadata": {
            "name": name, "modalities": {"input": list(input_modalities), "output": ["text"]},
            "reasoning_efforts": ["medium"],
            "cost": {"input": "1", "output": "2", "cache_read": "0.2"},
        },
    })
    route = admin(env, "POST", "models", {
        "model_id": name, "purpose": "inference", "billing": billing,
        "targets": [{"backend_kind": "provider", "provider_id": provider["id"], "model": "gpt-4o-mini",
                     "target_retry_budget": retry_budget, "target_cooldown_ms": 0}],
    })
    key = admin(env, "POST", "api-keys", {
        "name": f"{name}-key",
        "project_id": create_scoped_project(env["admin"], env["auth"], [route["id"]]),
        "spend_limit": spend_limit, "rpm_limit": rpm_limit,
    })
    return provider, route, key


def call(env, key, route, scenario="known"):
    status, body = _proxy(env, key["key"], route["model_id"], [{"role": "user", "content": scenario}])
    assert status == 200, body
    return body


def wait_spent(env, key, expected):
    def credited():
        current = admin(env, "GET", f"api-keys/{key['id']}")
        return current if Decimal(current["spend"]["spent"]) == Decimal(expected) else None
    return _wait_for(f"charged amount {expected}", credited)


def money(value, amount, known, unknown=0):
    assert Decimal(value["amount"]) == Decimal(amount), value
    assert value["known_count"] == known, value
    assert value["unknown_count"] == unknown, value


def assert_subscription_multiple(subscription):
    """价值倍数 = 等价按量成本 / 摊销订阅费用，Core 保留 4 位小数。"""
    cost = Decimal(subscription["cost"]["amount"])
    equivalent = Decimal(subscription["usage_equivalent_cost"]["amount"])
    if cost == 0:
        assert subscription["multiple"] is None, subscription
        return
    expected = (equivalent / cost).quantize(Decimal("0.0001"), rounding=ROUND_HALF_UP)
    assert Decimal(subscription["multiple"]) == expected, subscription


def test_frozen_money_survives_rate_changes_reset_and_detail_deletion(usage_env):
    env = usage_env
    provider, route, key = priced_route(
        env, "frozen-money", billing={"mode": "per_call", "amount": "0.02", "currency": "usd"},
    )
    call(env, key, route)
    wait_spent(env, key, "0.02")
    # 15 ordinary inputs + 5 cache reads + 7 outputs => USD 0.00003.
    money(stats(env)["actual_cost"], "0.00003", 1)
    money(stats(env, "models")[0]["billing"], "0.02", 1)
    admin(env, "PUT", "currency", {"symbol": "¥", "usd_rate": "7"})
    wait_spent(env, key, "0.14")
    money(stats(env)["actual_cost"], "0.00021", 1)
    admin(env, "PUT", "currency", {"symbol": "¥", "usd_rate": "8"})
    call(env, key, route, "second")
    wait_spent(env, key, "0.3")
    overview = stats(env)
    assert overview["currency"] == {"kind": "custom", "symbol": "¥"}
    money(overview["actual_cost"], "0.00045", 2)
    for view in ("models", "api-keys"):
        row = stats(env, view)[0]
        money(row["cost"], "0.00045", 2)
        money(row["billing"], "0.3", 2)
    money(stats(env, "providers")[0]["cost"], "0.00045", 2)
    # 按量 Provider 的分摊成本即窗口内的实际按量成本。
    money(stats(env, "providers")[0]["allocated_cost"], "0.00045", 2)
    money(stats(env, "series")[0]["actual_cost"], "0.00045", 2)

    reset = admin(env, "POST", f"api-keys/{key['id']}/spend/reset")
    assert reset["spent"] == "0"
    assert reset["reset_at"] is not None
    money(stats(env, "api-keys")[0]["billing"], "0.3", 2)
    clear(env)
    money(stats(env)["actual_cost"], "0.00045", 2)
    admin(env, "DELETE", f"models/{route['model_id']}")
    admin(env, "DELETE", f"providers/{provider['id']}")
    admin(env, "DELETE", f"api-keys/{key['id']}")
    for view in ("models", "api-keys"):
        row = stats(env, view)[0]
        assert row["deleted"] is True
        money(row["cost"], "0.00045", 2)
        money(row["billing"], "0.3", 2)
    assert stats(env, "providers")[0]["deleted"] is True
    money(stats(env, "providers")[0]["allocated_cost"], "0.00045", 2)
    money(stats(env)["actual_cost"], "0.00045", 2)


def test_user_spend_across_projects_and_independent_resets(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "user-budget", spend_limit="0.04",
                                billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    first = key["project_id"]
    second = create_scoped_project(env["admin"], env["auth"], [route["id"]])
    shared = admin(env, "POST", "api-keys", {"name": "shared", "ownership": "shared", "project_id": first})
    other = admin(env, "POST", "api-keys", {"name": "other", "project_id": first})
    user = "user-quota/spend"
    policy = {"type": "monthly", "day": 1, "timezone": "UTC",
              "time": f"{(time.gmtime().tm_hour + 12) % 24:02}:00"}
    owner = admin(env, "PUT", user, {"spend_limit": "0.03", "spend_reset_policy": policy})["user_id"]
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 4})
    key_path = f"api-keys/{key['id']}"
    project = f"projects/{second}"
    admin(env, "PATCH", project, {"spend_limit": "0.02"})
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(call, env, key, route, "blocked")
        assert env["entered"].wait(10)
        try:
            admin(env, "POST", key_path + "/rebind", {"project_id": second})
            call(env, other, route)
            wait_spent(env, other, "0.02")
        finally:
            env["release"].set()
        pending.result(timeout=15)
    wait_spent(env, key, "0.02")

    def spent(path):
        return admin(env, "GET", path)["spend"]["spent"]

    def reject(subject):
        status, body = _proxy(env, subject["key"], route["model_id"], [{"role": "user", "content": "over"}])
        assert status == 429, body
        return body["error"]

    assert spent(user) == "0.04" and spent(project) == "0"
    assert reject(key)["code"] == "user_spend_limit_reached"
    assert reject(other)["code"] == "user_spend_limit_reached"
    call(env, shared, route)
    wait_spent(env, shared, "0.02")
    assert spent(user) == "0.04" and spent(f"projects/{first}") == "0.06"
    _run_sql(env, [("UPDATE spend_ledgers SET next_reset_at='epoch' WHERE owner_kind=3", ())])
    assert spent(user) == "0" and spent(key_path) == "0.02"
    call(env, key, route)
    wait_spent(env, key, "0.04")
    assert spent(user) == spent(project) == "0.02"
    reject(key)
    admin(env, "POST", f"{project}/spend/reset")
    assert spent(user) == "0.02" and spent(key_path) == "0.04"
    assert reject(key)["code"] == "api_key_spend_limit_reached"
    admin(env, "POST", f"{key_path}/spend/reset")
    assert spent(user) == "0.02" and spent(project) == "0"
    call(env, key, route)
    wait_spent(env, key, "0.02")
    assert spent(user) == "0.04"
    admin(env, "POST", f"{user}/reset")
    assert spent(user) == "0" and spent(project) == spent(key_path) == "0.02"
    assert reject(key)["type"] == "STRAVIA_PROJECT_SPEND_LIMIT"
    # 只有四次个人根请求占用了 RPM；共享请求与消费拒绝不计，重置消费不清空窗口。
    assert reject(other)["type"] == "STRAVIA_USER_RPM_LIMIT"
    admin(env, "DELETE", key_path)
    clear(env)
    keys = {r["api_key_id"]: r for r in stats(env, "api-keys")}
    assert keys[key["id"]]["owner_user_id"] == keys[other["id"]]["owner_user_id"] == owner
    assert keys[shared["id"]]["owner_user_id"] is None
    money(keys[shared["id"]]["billing"], "0.02", 1)
    money(keys[key["id"]]["billing"], "0.06", 3)
    projects = {r["project_id"]: r for r in stats(env, "projects")}
    money(projects[first]["billing"], "0.06", 3)
    money(projects[second]["billing"], "0.04", 2)
    money(stats(env)["billing"], "0.10", 5)


def test_spend_limit_rejects_every_protocol_without_rpm_or_retry_after(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "spend-admission", spend_limit="0.02", rpm_limit=2,
                                billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    call(env, key, route)
    wait_spent(env, key, "0.02")
    protocols = [
        ("/v1/chat/completions", {"model": route["model_id"], "messages": [{"role": "user", "content": "blocked"}]},
         {"authorization": f"Bearer {key['key']}"}, "insufficient_quota"),
        ("/v1/responses", {"model": route["model_id"], "input": "blocked"},
         {"authorization": f"Bearer {key['key']}"}, "insufficient_quota"),
        ("/v1/messages", {"model": route["model_id"], "max_tokens": 10, "messages": [{"role": "user", "content": "blocked"}]},
         {"x-api-key": key["key"], "anthropic-version": "2023-06-01"}, "rate_limit_error"),
        (f"/v1beta/models/{route['model_id']}:generateContent", {"contents": [{"role": "user", "parts": [{"text": "blocked"}]}]},
         {"x-goog-api-key": key["key"]}, "RESOURCE_EXHAUSTED"),
    ]
    for path, payload, auth, kind in protocols:
        status, headers, raw = http_bytes("POST", env["proxy"] + path, payload, auth)
        assert status == 429, (path, status, raw)
        assert "retry-after" not in headers
        error = json.loads(raw)["error"]
        assert error.get("type", error.get("status")) == kind, error
        if kind == "insufficient_quota":
            assert error["code"] == "api_key_spend_limit_reached"

    def rejected():
        rows = _client_errors(env, type="rejected")["items"]
        return rows if len(rows) == len(protocols) else None
    rejections = _wait_for("spend-limit rejected request records", rejected)
    assert all(row["error"]["code"] == "spend_limit" for row in rejections)

    # Protocol rejections must not consume the second RPM slot.
    raised = admin(env, "PATCH", f"api-keys/{key['id']}", {"spend_limit": "0.04"})
    assert raised["is_enabled"] is True
    call(env, key, route, "after-raise")
    wait_spent(env, key, "0.04")
    admin(env, "PATCH", f"api-keys/{key['id']}", {"rpm_limit": None})
    admin(env, "POST", f"api-keys/{key['id']}/spend/reset")
    call(env, key, route, "after-reset")
    assert wait_spent(env, key, "0.02")["is_enabled"] is True


def test_token_billing_unknown_usage_and_peak_rule_coverage(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "token-billing", billing={
        "mode": "per_token", "price": {
            "input": "2", "output": "4", "cache_read": "0.4",
            "peak": {"timezone": "Asia/Shanghai", "weekdays": [1, 2, 3, 4, 5, 6, 7],
                     "ranges": [{"start": "00:00", "end": "24:00"}], "multiplier": "2"},
        },
    })
    call(env, key, route)
    wait_spent(env, key, "0.00012")
    call(env, key, route, "unknown")
    def unknown_accounted():
        row = stats(env, "models")[0]
        return row if row["billing"]["unknown_count"] == 1 else None
    row = _wait_for("unknown token billing coverage", unknown_accounted)
    money(row["cost"], "0.00003", 1, 1)
    money(row["billing"], "0.00012", 1, 1)
    wait_spent(env, key, "0.00012")

    # Per-call charges do not need known token usage.
    admin(env, "PATCH", f"models/{route['model_id']}", {
        "billing": {"mode": "per_call", "amount": "0.02", "currency": "usd"},
    })
    call(env, key, route, "unknown")
    wait_spent(env, key, "0.02012")
    money(stats(env, "models")[0]["billing"], "0.02012", 2, 1)


def test_billing_validation_preserves_configuration_and_null_clears_it(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "billing-validation", billing={
        "mode": "per_call", "amount": "0.02", "currency": "usd",
    })
    path = f"models/{route['model_id']}"
    invalid = [
        {"mode": "per_call", "amount": "-1", "currency": "usd"},
        {"mode": "per_call", "amount": "1", "currency": "custom"},
        {"mode": "per_token", "price": {"input": "1", "peak": {
            "timezone": "Asia/Shanghai", "weekdays": [1],
            "ranges": [{"start": "23:00", "end": "01:00"}], "multiplier": "2",
        }}},
    ]
    for billing in invalid:
        status, body = http_request("PATCH", f"{env['admin']}/api/v1/{path}",
                                    {"billing": billing}, env["auth"])
        assert status >= 400 or "error" in body, body
        assert admin(env, "GET", path)["billing"] == route["billing"]
    admin(env, "PATCH", path, {"display_name": "Updated without billing"})
    call(env, key, route)
    wait_spent(env, key, "0.02")
    assert admin(env, "PATCH", path, {"billing": None})["billing"] is None
    call(env, key, route, "after-clear")
    clear(env)
    wait_spent(env, key, "0.02")
    row = stats(env, "models")[0]
    money(row["cost"], "0.00006", 2)
    money(row["billing"], "0.02", 1)


def test_connect_copy_commits_once_and_refresh_never_replays(usage_env):
    env = usage_env
    provider, route, _ = priced_route(env, "copy-atomic")
    path = f"providers/{provider['id']}"
    model = admin(env, "GET", f"{path}/model?model_id=gpt-4o-mini")
    disabled = admin(env, "PATCH", f"{path}/model/selection", {
        "model_id": "gpt-4o-mini", "revision": model["revision"], "policy": "force_disabled",
    })
    request_id = str(uuid4())
    payload = {"request_id": request_id, "copy_targets": True, "input": {
        "name": "atomic-copy",
        "source": {"type": "custom", "vendor": "custom", "channel": "default",
                   "protocol": "openai-compatible", "base_url": env["mock"]},
        "credential": {"type": "api_key", "value": "local-copy-key"}, "vendor_options": {},
    }}
    status, body = http_request("POST", f"{env['admin']}/api/v1/{path}/connect-copy", payload, env["auth"])
    assert status == 409 and body["code"] == "PROVIDER_MODEL_UNAVAILABLE", body
    assert [row["id"] for row in admin(env, "GET", "providers")["items"]] == [provider["id"]]
    assert len(admin(env, "GET", f"models/{route['model_id']}")["targets"]) == 1
    admin(env, "PATCH", f"{path}/model/selection", {
        "model_id": "gpt-4o-mini", "revision": disabled["revision"], "policy": "auto",
    })
    result = admin(env, "POST", f"{path}/connect-copy", payload)
    assert result["published"] is True
    copied = result["provider"]
    assert admin(env, "GET", f"{path}/copies/{request_id}")["provider"]["id"] == copied["id"]
    assert len(admin(env, "GET", f"models/{route['model_id']}")["targets"]) == 2
    admin(env, "POST", "models", {
        "model_id": "late-source", "purpose": "inference",
        "targets": [{"backend_kind": "provider", "provider_id": provider["id"], "model": "gpt-4o-mini"}],
    })
    status, _ = http_request("POST", f"{env['admin']}/api/v1/providers/actions/publish-bindings", headers=env["auth"])
    assert status == 204
    assert len(admin(env, "GET", "models/late-source")["targets"]) == 1
    assert admin(env, "POST", f"{path}/connect-copy", payload)["provider"]["id"] == copied["id"]
    assert len(admin(env, "GET", "models/late-source")["targets"]) == 1
    unchecked = {**payload, "copy_targets": False, "request_id": str(uuid4()),
                 "input": {**payload["input"], "name": "unchecked-copy"}}
    saved = admin(env, "POST", f"{path}/connect-copy", unchecked)["provider"]
    assert admin(env, "GET", f"{path}/copies/{unchecked['request_id']}")["provider"]["id"] == saved["id"]
    assert len(admin(env, "GET", "models/late-source")["targets"]) == 1
    conflict = {**unchecked, "input": {**unchecked["input"], "name": "another"}}
    status, _ = http_request("POST", f"{env['admin']}/api/v1/{path}/connect-copy", conflict, env["auth"])
    assert status == 409
    admin(env, "DELETE", f"providers/{saved['id']}")
    status, _ = http_request("POST", f"{env['admin']}/api/v1/{path}/connect-copy", unchecked, env["auth"])
    assert status == 404
    assert all(row["id"] != saved["id"] for row in admin(env, "GET", "providers")["items"])


def test_subscription_history_stops_at_delete_and_copy_is_usage(usage_env):
    env = usage_env
    provider, route, key = priced_route(env, "subscription", billing={
        "mode": "per_call", "amount": "0.02", "currency": "usd",
    })
    plan = admin(env, "POST", f"providers/{provider['id']}/cost-plans", {
        "basis": "subscription", "period": "month", "price": {"amount": "2628000", "currency": "usd"},
    })
    assert admin(env, "GET", f"providers/{provider['id']}/cost-plans") == {"items": [plan], "total": 1}
    current = admin(env, "GET", f"providers/{provider['id']}")
    assert current["cost_plan"] == plan
    listed = next(row for row in admin(env, "GET", "providers")["items"] if row["id"] == provider["id"])
    assert listed["cost_plan"] == plan
    copy_input = {"request_id": str(uuid4()), "copy_targets": True, "input": {
        "name": "subscription-copy",
        "source": {"type": "custom", "vendor": "custom", "channel": "default",
                   "protocol": "openai-compatible", "base_url": env["mock"]},
        "credential": {"type": "api_key", "value": "local-copy-key"}, "vendor_options": {},
    }}
    before_series = time.time_ns() // 1_000_000
    quarter_hour = 900_000
    window = {
        "start_at": plan["effective_from"] // quarter_hour * quarter_hour,
        "end_at": (before_series // quarter_hour + 1) * quarter_hour,
    }
    series = stats(env, "series", **window)
    after_series = time.time_ns() // 1_000_000
    series_amount = sum(Decimal(row["actual_cost"]["amount"]) for row in series)
    assert Decimal(before_series - plan["effective_from"]) / 1000 <= series_amount
    assert series_amount <= Decimal(after_series - plan["effective_from"]) / 1000
    assert all(row["upstream_request_count"] == 0 for row in series)
    call(env, key, route)
    wait_spent(env, key, "0.02")
    row = next(row for row in stats(env, "providers") if row["provider_id"] == provider["id"])
    # 订阅 Provider 的尝试按等价按量成本计入 cost，并与同窗口摊销费用比较。
    money(row["cost"], "0.00003", 1)
    money(row["subscription"]["usage_equivalent_cost"], "0.00003", 1)
    assert_subscription_multiple(row["subscription"])
    # 订阅 Provider 的分摊成本只含摊销，等价按量成本不再重复计入。
    assert row["allocated_cost"]["known_count"] == 0, row
    assert Decimal(row["allocated_cost"]["amount"]) == Decimal(row["subscription"]["cost"]["amount"]), row
    overview = stats(env)
    money(overview["subscription"]["usage_equivalent_cost"], "0.00003", 1)
    assert_subscription_multiple(overview["subscription"])
    money(stats(env, "models")[0]["cost"], "0.00003", 1)
    copy_url = f"{env['admin']}/api/v1/providers/{provider['id']}/connect-copy"
    status, _ = http_request("POST", copy_url, copy_input, {"Origin": env["admin"], "X-Stravia-CSRF": "1"})
    assert status == 401
    assert len(admin(env, "GET", f"models/{route['model_id']}")["targets"]) == 1
    status, body = http_request("POST", copy_url, copy_input, env["auth"])
    assert status == 200, body
    copied = body["data"]["provider"]
    assert admin(env, "GET", f"providers/{copied['id']}")["cost_plan"] is None
    bound = admin(env, "GET", f"models/{route['model_id']}")
    assert {target["provider_id"] for target in bound["targets"]} == {provider["id"], copied["id"]}
    assert admin(env, "GET", f"providers/{copied['id']}/cost-plans") == {"items": [], "total": 0}
    admin(env, "DELETE", f"models/{route['model_id']}")
    before_delete = time.time_ns() // 1_000_000
    admin(env, "DELETE", f"providers/{provider['id']}")
    after_delete = time.time_ns() // 1_000_000
    actual = Decimal(stats(env)["actual_cost"]["amount"])
    # A 365/12-day subscription priced at 2,628,000 USD costs exactly 1 USD/s.
    assert Decimal(before_delete - plan["effective_from"]) / 1000 <= actual
    assert actual <= Decimal(after_delete - plan["effective_from"]) / 1000
    clear(env)
    assert Decimal(stats(env)["actual_cost"]["amount"]) == actual
    deleted = next(row for row in stats(env, "providers") if row["provider_id"] == provider["id"])
    assert deleted["deleted"] is True
    # 永久统计桶保留订阅尝试的等价按量成本；仅有摊销的 Provider 才显示 0。
    money(deleted["cost"], "0.00003", 1)
    assert Decimal(deleted["subscription"]["cost"]["amount"]) == actual
    assert Decimal(deleted["allocated_cost"]["amount"]) == actual
    assert_subscription_multiple(deleted["subscription"])


def fetch_row(env, sql, params=()):
    """读取隔离数据库中的一行，仅用于断言公开 API 背后的持久化事实。"""
    if env["backend"] == "postgres":
        import psycopg
        runtime = env["storage_runtime"]
        dsn = runtime["postgres_dsn_for_schema"](runtime["pg_url"], env["schema"])
        with psycopg.connect(dsn) as connection, connection.cursor() as cursor:
            cursor.execute(sql, params)
            return cursor.fetchone()
    database = env["data_dir"] / "db" / "gateway.db"
    with closing(sqlite3.connect(database)) as connection:
        return connection.execute(sql, params).fetchone()


def test_none_cost_basis_records_no_cost_until_basis_returns(usage_env):
    env = usage_env
    provider, route, key = priced_route(env, "untracked-cost")
    admin(env, "POST", f"providers/{provider['id']}/cost-plans", {"basis": "none"})
    call(env, key, route)

    def attempt_counted():
        current = stats(env)
        return current if current["upstream_request_count"] == 1 else None

    _wait_for("untracked attempt", attempt_counted)
    overview = stats(env)
    money(overview["actual_cost"], "0", 0)
    assert overview["subscription"] is None
    row = next(row for row in stats(env, "providers") if row["provider_id"] == provider["id"])
    assert row["cost"] is None, row
    assert row["subscription"] is None, row
    assert row["allocated_cost"] is None, row
    money(stats(env, "models")[0]["cost"], "0", 0)

    def finished_attempt():
        interactions = _route_interactions(env, route["id"])
        if not interactions:
            return None
        detail = _detail(env, interactions[0]["id"])
        finished = [
            attempt for run in detail["runs"] for attempt in attempt_finishes(run["events"])
        ]
        return finished[0] if finished else None

    payload = _wait_for("untracked attempt amounts", finished_attempt)
    assert payload["cost_basis"] is None, payload
    assert payload["cost"] is None, payload
    placeholder = "%s" if env["backend"] == "postgres" else "?"
    stored = fetch_row(
        env,
        "SELECT cost_basis, cost_usd_nanos, cost_custom_nanos FROM "
        f"target_attempt_observations WHERE id = {placeholder}",
        (payload["attempt_id"],),
    )
    # 不计算成本的 Provider：不写基准、不写金额，也不计入未知成本。
    assert stored == (None, None, None), stored

    admin(env, "POST", f"providers/{provider['id']}/cost-plans", {"basis": "usage"})
    call(env, key, route, "after-usage")

    def usage_row():
        current = next(
            (row for row in stats(env, "providers") if row["provider_id"] == provider["id"]),
            None,
        )
        return current if current and current["cost"] and current["cost"]["known_count"] == 1 else None

    row = _wait_for("usage cost after basis switch", usage_row)
    money(row["cost"], "0.00003", 1)
    money(row["allocated_cost"], "0.00003", 1)
    assert row["subscription"] is None, row

    admin(env, "POST", f"providers/{provider['id']}/cost-plans", {
        "basis": "subscription", "period": "month",
        "price": {"amount": "2628000", "currency": "usd"},
    })
    call(env, key, route, "after-subscription")

    def subscription_row():
        current = next(
            (row for row in stats(env, "providers") if row["provider_id"] == provider["id"]),
            None,
        )
        return current if current and current["subscription"] and current["cost"]["known_count"] == 2 else None

    row = _wait_for("subscription value after basis switch", subscription_row)
    money(row["cost"], "0.00006", 2)
    money(row["subscription"]["usage_equivalent_cost"], "0.00003", 1)
    assert_subscription_multiple(row["subscription"])
    overview = stats(env)
    assert overview["subscription"] is not None
    money(overview["subscription"]["usage_equivalent_cost"], "0.00003", 1)
    assert_subscription_multiple(overview["subscription"])


def test_api_key_spend_available_tracks_limit_and_spend(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "spend-available", spend_limit="0.05",
                                billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    assert admin(env, "GET", f"api-keys/{key['id']}")["spend_available"] == "0.05"
    call(env, key, route)
    wait_spent(env, key, "0.02")
    assert admin(env, "GET", f"api-keys/{key['id']}")["spend_available"] == "0.03"
    unlimited = admin(env, "POST", "api-keys", {
        "name": "unlimited-spend", "project_id": key["project_id"],
    })
    assert admin(env, "GET", f"api-keys/{unlimited['id']}")["spend_available"] is None
    # 限额降到已用金额以下时可用余额钳到 0，不出现负余额。
    admin(env, "PATCH", f"api-keys/{key['id']}", {"spend_limit": "0.01"})
    assert admin(env, "GET", f"api-keys/{key['id']}")["spend_available"] == "0"


def test_spend_reset_independent_windows_concurrent_credit_and_cancellation(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "periodic", spend_limit="0.02",
                                billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    key_path = f"api-keys/{key['id']}"
    project_path = f"projects/{key['project_id']}"
    call(env, key, route)
    wait_spent(env, key, "0.02")
    # 选取远离当前时刻的重置时间；回拨隔离库里的到期点模拟跨过多个周期。
    clock = f"{(time.gmtime().tm_hour + 12) % 24:02}:00"
    weekly = {"type": "interval_days", "days": 7, "first_reset_date": "2020-01-01",
              "time": clock, "timezone": "UTC"}
    monthly = {"type": "monthly", "day": 31, "time": clock, "timezone": "UTC"}
    for path, policy in [(key_path, weekly), (project_path, monthly)]:
        configured = admin(env, "PATCH", path, {"spend_limit": "0.02", "spend_reset_policy": policy})
        assert configured["spend_available"] == "0" and configured["spend_reset_policy"] == policy
        assert configured["spend"]["reset_at"] is None
    expire = "UPDATE spend_ledgers SET next_reset_at='epoch' WHERE owner_kind=%s AND owner_id=%s"
    expire_key = (expire, (1, key["id"]))
    expire_project = (expire, (2, key["project_id"]))
    _run_sql(env, [expire_key])
    renewed = admin(env, "GET", key_path)
    assert renewed["spend_available"] == "0.02" and renewed["spend"]["reset_at"]
    assert next(k for k in admin(env, "GET", "api-keys")["items"] if k["id"] == key["id"])["spend"] == renewed["spend"]
    status, _ = _proxy(env, key["key"], route["model_id"], [{"role": "user", "content": "project-full"}])
    assert status == 429
    assert admin(env, "GET", project_path)["spend_available"] == "0"
    _run_sql(env, [expire_project])
    # 两层都要从已耗尽恢复；首笔入账不能沿用旧消费，也不能被第二笔清掉。
    call(env, key, route, "renewed")
    assert wait_spent(env, key, "0.02")["spend"]["reset_at"] == renewed["spend"]["reset_at"]
    assert admin(env, "GET", project_path)["spend"]["spent"] == "0.02"
    for path in [key_path, project_path]:
        raised = admin(env, "PATCH", path, {"spend_limit": "1"})
        assert raised["spend_available"] == "0.98"
    _run_sql(env, [expire_project, expire_key])
    with ThreadPoolExecutor(max_workers=4) as executor:
        list(executor.map(lambda i: call(env, key, route, f"parallel-{i}"), range(4)))
    current = wait_spent(env, key, "0.08")
    assert current["spend_reset_policy"] == weekly
    assert admin(env, "GET", project_path)["spend"]["spent"] == "0.08"
    cleared = admin(env, "POST", f"{key_path}/spend/reset")
    assert cleared["spent"] == "0" and cleared["next_reset_at"] == current["spend"]["next_reset_at"]
    fixed = admin(env, "PATCH", project_path, {"spend_reset_policy": None})
    assert fixed["spend_available"] == "0.92" and fixed["spend"]["next_reset_at"] is None
    unlimited = admin(env, "PATCH", key_path, {"spend_limit": None})
    assert unlimited["spend_reset_policy"] is None and unlimited["spend_available"] is None
    money(stats(env, "api-keys")[0]["billing"], "0.12", 6)


def test_retry_failure_and_disconnect_never_add_successful_billing(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "terminal-money", retry_budget=1,
                                billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    call(env, key, route, "recovered")
    wait_spent(env, key, "0.02")
    status, _ = _proxy(env, key["key"], route["model_id"], [{"role": "user", "content": "failed"}])
    assert status >= 500
    connection = HTTPConnection("127.0.0.1", int(env["proxy"].rsplit(":", 1)[1]), timeout=15)
    try:
        connection.request("POST", "/v1/chat/completions", json.dumps({
            "model": route["model_id"], "messages": [{"role": "user", "content": "cancelled"}], "stream": True,
        }), {"Authorization": f"Bearer {key['key']}", "Content-Type": "application/json"})
        response = connection.getresponse()
        assert response.status == 200
        assert response.readline().startswith(b"data: ")
        assert env["entered"].wait(10)
        response.close()
        connection.close()
        def terminal_amounts():
            row = stats(env, "models")[0]
            return row if row["cost"]["unknown_count"] == 4 else None
        row = _wait_for("retry failure and disconnected attempt amounts", terminal_amounts)
    finally:
        connection.close()
        env["release"].set()
    money(row["cost"], "0.00003", 1, 4)
    money(row["billing"], "0.02", 1)
    wait_spent(env, key, "0.02")


def test_deleted_key_does_not_abort_inflight_money_observation(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "deleted-key-money",
                                billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(call, env, key, route, "blocked")
        assert env["entered"].wait(10)
        try:
            admin(env, "DELETE", f"api-keys/{key['id']}")
        finally:
            env["release"].set()
        pending.result(timeout=15)
    def completed_charge():
        rows = stats(env, "api-keys")
        return next((row for row in rows if row["api_key_id"] == key["id"] and row["billing"]["known_count"] == 1), None)
    row = _wait_for("deleted key retained charge", completed_charge)
    assert admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.02"
    assert row["deleted"] is True
    money(row["billing"], "0.02", 1)
    money(stats(env)["actual_cost"], "0.00003", 1)
    # A failed foreign-key credit would poison observation purge and later writes.
    clear(env)
    fresh = admin(env, "POST", "api-keys", {"name": "following-key", "project_id": key["project_id"]})
    call(env, fresh, route)
    wait_spent(env, fresh, "0.02")
    money(stats(env)["actual_cost"], "0.00006", 2)


def test_changed_prices_and_billing_do_not_reprice_past_attempts(usage_env):
    env = usage_env
    provider, route, key = priced_route(env, "frozen-prices",
                                      billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    call(env, key, route)
    wait_spent(env, key, "0.02")
    detail = admin(env, "GET", f"providers/{provider['id']}/model?" + urlencode({"model_id": "gpt-4o-mini"}))
    admin(env, "PATCH", f"providers/{provider['id']}/model", {
        "model_id": "gpt-4o-mini", "revision": detail["revision"],
        "changes": {"cost.input": {"amount": "10", "currency": "usd"}},
    })
    admin(env, "PATCH", f"models/{route['model_id']}", {
        "billing": {"mode": "per_call", "amount": "0.04", "currency": "usd"},
    })
    call(env, key, route, "changed-price")
    wait_spent(env, key, "0.06")
    # Original 0.00003 plus new 0.000165, not two calls at the new price.
    money(stats(env)["actual_cost"], "0.000195", 2)
    money(stats(env, "models")[0]["billing"], "0.06", 2)


def test_spend_read_failure_fails_closed_before_upstream(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "spend-read-error", spend_limit="1",
                                billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    _run_sql(env, [("ALTER TABLE spend_ledgers RENAME TO unavailable_test_spend", ())])
    try:
        status, _ = _proxy(env, key["key"], route["model_id"], [{"role": "user", "content": "must-not-run"}])
        assert status >= 500
    finally:
        _run_sql(env, [("ALTER TABLE unavailable_test_spend RENAME TO spend_ledgers", ())])
    assert stats(env)["upstream_request_count"] == 0
    admin(env, "PUT", "user-quota/spend", {"spend_limit": "1"})
    _run_sql(env, [("ALTER TABLE spend_ledgers RENAME TO unavailable_test_spend", ())])
    try:
        status, _ = _proxy(env, key["key"], route["model_id"], [{"role": "user", "content": "must-not-run"}])
        assert status >= 500
    finally:
        _run_sql(env, [("ALTER TABLE unavailable_test_spend RENAME TO spend_ledgers", ())])
    assert stats(env)["upstream_request_count"] == 0
    call(env, key, route)
    wait_spent(env, key, "0.02")


def key_reader(env, key, route_ids=(), *, explicit=True):
    """通过真实模型轮次以 Key 使用 StraviaRead；仅控制回环上游发出的工具调用。"""
    pid = provider(env, "key-reader", env["mock"])
    parent = admin(env, "POST", "models", {
        "model_id": "key-reader", "purpose": "inference",
        "targets": [{"backend_kind": "provider", "provider_id": pid, "model": "gpt-4o-mini"}],
    })
    admin(env, "PATCH", "projects/" + key["project_id"], {"model_ids": [*route_ids, parent["id"]]})

    def read(path):
        extra = {} if not explicit else {"tools": [{"type": "function", "function": {
            "name": "StraviaRead", "parameters": {"type": "object"},
        }}]}
        status, response = _proxy(env, key["key"], parent["model_id"], [
            {"role": "user", "content": "key-read " + path},
        ], body_extra=extra)
        assert status == 200, response
        return response["choices"][0]["message"]["content"]

    return read


def test_injected_internal_model_uses_called_route_billing_and_root_key(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "injected-media-billing", input_modalities=("text", "image"),
                                billing={"mode": "per_call", "amount": "0.03", "currency": "usd"})
    understanding = admin(env, "GET", "media-understanding")
    admin(env, "PUT", "media-understanding/image", {
        "revision": understanding["image"]["revision"],
        "enabled": True, "model_id": route["id"], "thinking_level": "medium",
    })
    admin(env, "PATCH", f"api-keys/{key['id']}", {
        "transparent_injection_enabled": True,
    })
    auth = {"Authorization": f"Bearer {key['key']}"}
    image = base64.b64decode(PNG)
    status, artifact = upload_artifact(env["proxy"], auth, image, "image/png")
    assert status == 201, artifact
    reader = key_reader(env, key, [route["id"]], explicit=False)
    result = json.loads(reader(artifact["path"]))
    assert result["report"]["artifacts"] == [{"path": artifact["path"]}], result
    wait_spent(env, key, "0.03")
    assert admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.03"
    rows = stats(env, "api-keys")
    assert [row["api_key_id"] for row in rows] == [key["id"]]
    money(rows[0]["billing"], "0.03", 1)
    route_stats, = [row for row in stats(env, "models") if row["model_id"] == route["id"]]
    money(route_stats["cost"], "0.00003", 1)
    money(route_stats["billing"], "0.03", 1)


def test_user_spend_survives_restart_without_replaying_history(usage_env, stravia_binary: Path):
    env = usage_env
    _, route, key = priced_route(env, "restart-budget",
                                 billing={"mode": "per_call", "amount": "0.02", "currency": "usd"})
    path = "user-quota/spend"
    call(env, key, route)
    wait_spent(env, key, "0.02")
    admin(env, "POST", f"{path}/reset")
    admin(env, "PUT", path, {"spend_limit": "0.02"})
    call(env, key, route)
    wait_spent(env, key, "0.04")
    before = admin(env, "GET", path)
    assert before["spend"]["spent"] == "0.02"
    stop_stravia_server(env["process"], [])
    base = f"http://127.0.0.1:{find_free_port()}"
    args = ["--data-dir", str(env["data_dir"]), "--host", "127.0.0.1", "--port", base.rsplit(":", 1)[1],
            *env["storage_runtime"]["server_args"](env["backend"])]
    process, logs = start_stravia_server(stravia_binary=stravia_binary, args=args)
    try:
        wait_until_ready(base + "/readyz")
        session = WebSession(base)
        status, _ = session.request("POST", "/api/v1/auth/login", {
            "username": "admin", "password": "correct horse battery staple",
        })
        assert status == 200
        restarted = {**env, "admin": base, "proxy": base, "auth": session.auth_headers()}
        assert admin(restarted, "GET", path) == before
        status, body = _proxy(restarted, key["key"], route["model_id"], [{"role": "user", "content": "over"}])
        assert status == 429 and body["error"]["code"] == "user_spend_limit_reached"
        money(stats(restarted)["billing"], "0.04", 2)
    finally:
        stop_stravia_server(process, logs)


def test_crash_during_priced_attempt_preserves_basis_without_settlement(
    usage_env, stravia_binary: Path,
):
    env = usage_env
    _, route, key = priced_route(
        env, "crash-recovery",
        billing={"mode": "per_call", "amount": "0.02", "currency": "usd"},
    )
    outcome: list[object] = []

    def blocked_request() -> None:
        try:
            outcome.append(_proxy(
                env, key["key"], route["model_id"],
                [{"role": "user", "content": "blocked"}],
            ))
        except Exception as error:  # The real server is deliberately killed mid-request.
            outcome.append(error)

    worker = threading.Thread(target=blocked_request)
    worker.start()
    try:
        assert env["entered"].wait(timeout=10.0), "upstream did not receive the priced attempt"
        interaction = _wait_for(
            "running interaction before crash",
            lambda: next(
                (
                    item for item in _route_interactions(env, route["id"])
                    if item["status"] == "running"
                ),
                None,
            ),
        )

        def started_attempt() -> dict[str, Any] | None:
            detail = _detail(env, interaction["id"])
            if not detail["runs"]:
                return None
            run = detail["runs"][0]
            started = any(
                attempt.get("cost_basis") == "usage" for attempt in attempt_starts(run["events"])
            )
            return detail if run["status"] == "running" and started else None

        _wait_for("priced attempt start before crash", started_attempt)
        # The attempt is still running, so it is neither a known nor unknown cost yet.
        money(stats(env)["actual_cost"], "0", 0)
        spend = admin(env, "GET", f"api-keys/{key['id']}")["spend"]
        assert spend["spent"] == "0" and spend["reset_at"] is None
    finally:
        # Kill without a graceful terminal; only restart recovery may close the attempt.
        if env["process"].poll() is None:
            try:
                env["process"].kill()
            except ProcessLookupError:
                pass
            env["process"].wait(timeout=10.0)
        env["release"].set()
    worker.join(timeout=15.0)
    assert outcome, "the blocked request must end when the process crashes"

    restarted = None
    restarted_logs: list[str] = []
    try:
        port = find_free_port()
        base = f"http://127.0.0.1:{port}"
        args = [
            "--data-dir", str(env["data_dir"]),
            "--host", "127.0.0.1", "--port", str(port),
            *env["storage_runtime"]["server_args"](env["backend"]),
        ]
        restarted, restarted_logs = start_stravia_server(
            stravia_binary=stravia_binary, args=args,
        )
        wait_until_ready(f"{base}/readyz")
        session = WebSession(base)
        status, body = session.request(
            "POST", "/api/v1/auth/login",
            {"username": "admin", "password": "correct horse battery staple"},
        )
        assert status == 200, body
        restarted_env = {
            **env, "admin": base, "proxy": base, "auth": session.auth_headers(),
        }
        # 恢复只关闭中断的观测，不得抢占迟到结算的幂等键。先等租约过期，
        # 否则零金额可能只是恢复尚未执行。并发重放由 pg18_billing_recovery_before_concurrent_replay 验证。
        def interrupted_attempt():
            row = fetch_row(
                restarted_env,
                "SELECT status, cost_basis, error_code, cost_usd_nanos, billing_state "
                "FROM target_attempt_observations WHERE interaction_id=%s",
                (interaction["id"],),
            )
            return row if row and row[0] == "interrupted" else None

        attempt = _wait_for("interrupted priced attempt", interrupted_attempt, timeout=60.0)
        assert attempt == ("interrupted", "usage", "process_restarted", None, None)
        assert fetch_row(restarted_env, "SELECT count(*) FROM billing_entries") == (0,)
        money(stats(restarted_env)["actual_cost"], "0", 0)
        model_row = stats(restarted_env, "models")[0]
        money(model_row["cost"], "0", 0)
        # Recovery leaves billing untouched: no charge and no unknown charge.
        money(model_row["billing"], "0", 0)
        api_row = stats(restarted_env, "api-keys")[0]
        money(api_row["billing"], "0", 0)
        spend = admin(restarted_env, "GET", f"api-keys/{key['id']}")["spend"]
        assert spend["spent"] == "0" and spend["reset_at"] is None

        def recovered_interrupted_run() -> dict[str, Any] | None:
            detail = _detail(restarted_env, interaction["id"])
            if not detail["runs"]:
                return None
            return detail if detail["runs"][0]["status"] == "interrupted" else None

        recovered = _wait_for("recovered interrupted run", recovered_interrupted_run)
        assert recovered["runs"][0]["terminal_reason"] == "process_restarted"
    finally:
        if restarted is not None:
            stop_stravia_server(restarted, restarted_logs)


def test_postgres_peer_currency_refresh_uses_snapshot_and_converted_limit(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path,
) -> None:
    pg_url = storage_runtime["pg_url"]
    assert isinstance(pg_url, str) and pg_url, "PostgreSQL peer test requires isolated DB_URL"
    schema = storage_runtime["make_isolated_schema"]("stravia_peer_currency")
    storage_runtime["run_schema_action"]("create", pg_url=pg_url, schema=schema)
    dsn = storage_runtime["postgres_dsn_for_schema"](pg_url, schema)
    node_a = tmp_path / "node-a"
    node_b = tmp_path / "node-b"
    node_a.mkdir()
    node_b.mkdir()
    process_a = None
    process_b = None
    logs_a: list[str] = []
    logs_b: list[str] = []
    try:
        with usage_upstream() as (upstream, _, _, _):
            port_a = find_free_port()
            base_a = f"http://127.0.0.1:{port_a}"
            process_a, logs_a = start_stravia_server(
                stravia_binary=stravia_binary,
                args=[
                    "--data-dir", str(node_a),
                    "--host", "127.0.0.1", "--port", str(port_a),
                    *storage_runtime["server_args"]("postgres"),
                ],
            )
            wait_until_ready(f"{base_a}/api/v1/auth/state")
            session_a = initialize_server(
                base_a, wait_for_setup_token(logs_a, process_a),
                {"backend": "postgres", "url": dsn},
            )
            env_a = {
                "admin": base_a, "proxy": base_a, "auth": session_a.auth_headers(),
                "mock": f"http://127.0.0.1:{upstream.server_port}",
            }
            _, route, key = priced_route(
                env_a, "peer-currency",
                billing={"mode": "per_call", "amount": "10", "currency": "usd"},
                spend_limit="5",
            )

            port_b = find_free_port()
            base_b = f"http://127.0.0.1:{port_b}"
            process_b, logs_b = start_stravia_server(
                stravia_binary=stravia_binary,
                args=[
                    "--data-dir", str(node_b),
                    "--config", str(node_a / "server.toml"),
                    "--host", "127.0.0.1", "--port", str(port_b),
                    "--config-poll-interval", "1",
                    *storage_runtime["server_args"]("postgres"),
                ],
            )
            wait_until_ready(f"{base_b}/readyz")
            session_b = WebSession(base_b)
            status, body = session_b.request(
                "POST", "/api/v1/auth/login",
                {"username": "admin", "password": "correct horse battery staple"},
            )
            assert status == 200, body
            env_b = {"admin": base_b, "proxy": base_b, "auth": session_b.auth_headers(),
                     "backend": "postgres", "dsn": dsn}
            assert stats(env_b)["currency"] == {"kind": "usd", "symbol": "$"}

            # Prove B consumed an epoch published after startup before changing
            # currency, removing the poller-initialization ordering race.
            admin(env_a, "PATCH", f"models/{route['model_id']}", {
                "display_name": "peer-currency refreshed",
            })

            def peer_cache_refreshed() -> dict[str, Any] | None:
                status, body = http_request(
                    "GET", f"{base_b}/v1/models",
                    headers={"authorization": f"Bearer {key['key']}"},
                )
                assert status == 200, body
                model = next(
                    (item for item in body["data"] if item["id"] == route["model_id"]),
                    None,
                )
                return model if model and model["display_name"] == "peer-currency refreshed" else None

            _wait_for("peer model cache epoch refresh", peer_cache_refreshed, timeout=15.0)

            currency = admin(env_a, "PUT", "currency", {"symbol": "¥", "usd_rate": "7.2"})
            assert currency["custom"]["first_rate"] == "7.2"
            # The first currency write converted the stored limit exactly once.
            assert Decimal(
                admin(env_a, "GET", f"api-keys/{key['id']}")["spend_limit"]
            ) == Decimal("36")
            assert Decimal(
                admin(env_b, "GET", f"api-keys/{key['id']}")["spend_limit"]
            ) == Decimal("36")

            def peer_currency_refreshed() -> dict[str, Any] | None:
                view = stats(env_b)
                return view if view["currency"] == {"kind": "custom", "symbol": "¥"} else None

            _wait_for("peer config epoch currency refresh", peer_currency_refreshed, timeout=15.0)

            # B prices this attempt with the currency it observed, not USD.
            status, body = _proxy(
                env_b, key["key"], route["model_id"],
                [{"role": "user", "content": "peer-currency"}],
            )
            assert status == 200, body
            # The call is charged at B's frozen custom rate. Wait on A's
            # already-refreshed snapshot so the 429 below isolates B's compare.
            wait_spent(env_a, key, "72")

            # 72 CNY of spend already exceeds the converted 36 CNY limit; a
            # stale USD-only peer snapshot would still admit this request.
            status, body = _proxy(
                env_b, key["key"], route["model_id"],
                [{"role": "user", "content": "peer-currency-blocked"}],
            )
            assert status == 429, body
            assert body["error"]["type"] == "insufficient_quota", body
            assert body["error"]["code"] == "api_key_spend_limit_reached", body

            # The same snapshot drives B's display of the charged amount.
            wait_spent(env_b, key, "72")
            peer_row = next(
                row for row in stats(env_b, "models") if row["model_id"] == route["id"]
            )
            money(peer_row["billing"], "72", 1)
    finally:
        if process_b is not None:
            stop_stravia_server(process_b, logs_b)
        if process_a is not None:
            stop_stravia_server(process_a, logs_a)
        storage_runtime["run_schema_action"]("drop", pg_url=pg_url, schema=schema)
