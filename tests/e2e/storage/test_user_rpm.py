from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import pytest

from tests.common.helpers import http_bytes
from tests.e2e.admin.test_observations import _create_route, _proxy
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_omp_client import _principal, _route, upstream  # noqa: F401
from tests.e2e.storage.test_usage_statistics import usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def test_user_rpm_is_atomic_across_projects_and_excludes_shared_keys(usage_env):
    env = usage_env
    route, first = _create_route(env, "rpm-user", retry_budget=1)
    project = admin(env, "POST", "projects", {
        "name": "Other", "allow_all_models": False, "model_ids": [route], "rpm_limit": 2,
    })

    def key(name, ownership):
        return admin(env, "POST", "api-keys", {
            "name": name, "project_id": project["id"], "ownership": ownership, "rpm_limit": 1,
        })["key"]

    second = key("Other personal", "personal")
    shared = key("Team", "shared")
    another = key("Another", "shared")

    def infer(token, prompt):
        status, body = _proxy(env, token, "rpm-user", [{"role": "user", "content": prompt}])
        if status == 200:
            return "accepted"
        assert status == 429, body
        return body["error"]["type"]

    assert admin(env, "GET", "user-quota/rpm") == {"rpm_limit": None}
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 1})
    # 上游先 503 再成功：两次发送只占一个根请求的用户名额。
    assert infer(first, "recovered") == "accepted"
    assert infer(second, "other project") == "STRAVIA_USER_RPM_LIMIT"
    assert env["attempts"] == {"recovered": 2}
    assert infer(shared, "team") == "accepted"
    assert infer(shared, "same key") == "STRAVIA_RPM_LIMIT"
    # 用户和 Key 拒绝都不得挤占项目名额，增大有限值也不清空旧窗口。
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 2})
    assert infer(second, "personal") == "accepted"
    assert infer(another, "same project") == "STRAVIA_PROJECT_RPM_LIMIT"
    assert infer(first, "still full") == "STRAVIA_USER_RPM_LIMIT"
    assert env["attempts"] == {"recovered": 2, "team": 1, "personal": 1}

    admin(env, "PATCH", f"projects/{project['id']}", {"rpm_limit": None})
    concurrent = key("Concurrent", "personal")
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": None})
    assert infer(first, "unlimited") == "accepted"
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 1})
    barrier = Barrier(2)

    def race(token):
        barrier.wait(timeout=10)
        return infer(token, "race")

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(race, [first, concurrent]))
    assert sorted(results) == ["STRAVIA_USER_RPM_LIMIT", "accepted"]
    assert env["attempts"]["race"] == 1


def test_user_rpm_counts_hidden_tool_round_as_one_root(usage_env, upstream):
    env = usage_env
    route = _route(env, upstream, "hidden-rpm")
    key = _principal(env, "hidden", route, transparent=True)
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 1})
    upstream.pending_tools.append(("StraviaRead", {"path": "stravia://artifacts/nonexistent"}))

    def infer():
        return http_bytes("POST", f"{env['proxy']}/v1/responses", headers={
            "Authorization": f"Bearer {key['key']}",
        }, payload={"model": "hidden-rpm", "input": "Read the file", "stream": True})

    status, _, raw = infer()
    assert status == 200 and b"Answer from upstream-hidden-rpm" in raw
    assert not upstream.pending_tools and len(upstream.chat) == 2
    status, headers, _ = infer()
    assert status == 429 and 0 < int(headers["retry-after"]) <= 60
    assert len(upstream.chat) == 2
