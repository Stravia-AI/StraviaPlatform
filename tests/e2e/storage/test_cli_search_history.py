"""OAuth 项目历史与搜索。真实 Server、双库、隔离上游。"""

import base64
import threading

import pytest

from tests.common.helpers import http_request, stop_stravia_server, upload_artifact
from tests.e2e.admin.test_observations import _create_route, _forest, _proxy, _wait_for
from tests.e2e.admin.test_reversible_redaction import REFERENCE, SECRET, set_enabled
from tests.e2e.storage.test_cli_task_results import restarted
from tests.e2e.storage.test_cli_tools import call, login, set_fetch, set_fetch_proxy, tools
from tests.e2e.storage.test_search_billing import search_gateway  # noqa: F401
from tests.e2e.storage.test_cost_and_billing import admin, money
from tests.e2e.storage.test_history_search import ROOT, hit_paths, interaction_paths
from tests.e2e.storage.test_usage_statistics import PNG, _run_sql, stats, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


ARTICLE = "http://93.184.216.34/evidence"


def bind_search(env, upstream, route, project):
    upstream.reply = {
        "answer": "Evidence [sc:article].\n" + "Second line.\n" * 200,
        "sources": [{"id": "article", "title": "Article", "url": ARTICLE}],
        "limitations": ["Only one source"],
    }
    set_fetch_proxy(env, upstream.url)
    set_fetch(env, project, True)
    feature = f"projects/{project}/features/web-search"
    binding = {"mode": "override", "config": {
        "enabled": True, "backend": {"kind": "external", "route_id": route["model_id"]},
    }}
    admin(env, "PUT", feature, binding)
    return feature


def test_cli_search_report_and_sources_follow_project_access(search_gateway):
    env, upstream, route, key = search_gateway
    project = key["project_id"]
    url = tools(env, project)
    cli = login(env)
    feature = bind_search(env, upstream, route, project)
    args = {"path": "stravia://search", "body": {"question": "CLI evidence"}}
    info = http_request("GET", url + "/StraviaRead", headers=cli)[1]["tool"]
    assert all(path in info["description"] for path in (
        "stravia://search", "stravia://turns/", "stravia://history/", "stravia://tool-executions/", ":download",
    ))
    fields = info["input_schema"]["properties"]["body"]["properties"]
    assert {"question", "allowed_domains", "wait"} <= fields.keys() and "attachments" not in fields
    other = tools(env, "default")
    assert call(other, cli, **args)[0] == 403
    assert call(url, cli, path="stravia://search", body={"question": ""})[0] == 400
    assert not upstream.requests
    no_fetch = {**cli, "X-Stravia-Disabled-Capabilities": "web_fetch"}
    limited = http_request("GET", url + "/StraviaRead", headers=no_fetch)[1]["tool"]
    assert "HTTP(S)" not in limited["description"] and "/sources/<n>" not in limited["description"]
    assert all(path in limited["description"] for path in (
        "stravia://search", "stravia://history/", "stravia://tool-executions/", ":download",
    ))
    assert limited["input_schema"] == info["input_schema"]
    status, result = call(url, no_fetch, **args)
    assert status == 200 and not result["is_error"], result
    report = result["structured_content"]
    assert report["completion"] == "complete" and report["report"]["limitations"] == ["Only one source"]
    source, = report["report"]["sources"]
    assert source["url"] == ARTICLE and source["path"] == report["path"] + "/sources/1"
    assert source["path"] in report["report"]["answer"]
    cursor = report["pagination"]["next_path"]
    assert call(url, cli, path=cursor)[1]["structured_content"]["content"].strip() == "Second line."
    bind_search(env, upstream, route, "default")
    assert call(other, cli, path=source["path"])[1]["is_error"]
    assert call(url, cli, path=report["path"] + "/sources/2")[1]["is_error"]
    assert call(url, no_fetch, path=source["path"])[0] == 403
    assert call(url, no_fetch, path=ARTICLE)[0] == 403
    assert call(url, no_fetch, path=cursor)[1]["structured_content"]["content"].strip() == "Second line."
    assert not upstream.pages
    page = call(url, cli, path=source["path"])[1]["structured_content"]
    assert call(url, no_fetch, path=page["next_path"])[0] == 403
    assert call(url, cli, path=page["next_path"])[1]["structured_content"]["content"].strip() == "Evidence from the cited page."
    assert upstream.pages == [ARTICLE]
    set_fetch(env, project, False)
    assert call(url, cli, path=source["path"])[0] == 403
    assert call(url, cli, path=cursor)[1]["structured_content"]["content"].strip() == "Second line."
    set_fetch(env, project, True)
    admin(env, "PUT", feature, {"mode": "inherit"})
    info = http_request("GET", url + "/StraviaRead", headers=cli)[1]["tool"]
    assert "stravia://search" not in info["description"] and "stravia://history/" in info["description"]
    fields = info["input_schema"]["properties"]["body"]["properties"]
    assert "allowed_domains" not in fields and {"wait", "question"} <= fields.keys()
    assert call(url, cli, **args)[0] == 403
    follow_up = call(url, cli, path=report["path"], body={"question": "continue"})
    assert follow_up[0] == 403 or follow_up[1]["is_error"]
    assert call(url, cli, path=source["path"])[0] == 403
    assert call(url, cli, path=cursor)[0] == 403
    assert call(url, cli, path=ARTICLE + ":1-1")[1]["structured_content"]["content"].strip() == "Evidence from the cited page."
    assert upstream.pages == [ARTICLE, ARTICLE]
    assert [request["query"] for request in upstream.requests] == ["CLI evidence"]


def test_cli_background_report_rechecks_search_not_webpage_permission(search_gateway, stravia_binary):
    initial, upstream, route, key = search_gateway
    project = key["project_id"]
    feature = bind_search(initial, upstream, route, project)
    stop_stravia_server(initial["process"], [])
    with restarted(initial, stravia_binary) as env:
        url, cli = tools(env, project), login(env)
        no_tasks = {**cli, "X-Stravia-Disabled-Capabilities": "tasks"}
        info = http_request("GET", url + "/StraviaRead", headers=no_tasks)[1]["tool"]
        assert all(path in info["description"] for path in (
            "HTTP(S)", "stravia://search", "/sources/<n>", "stravia://history/", ":download",
        ))
        assert "tool-executions" not in info["description"]
        fields = info["input_schema"]["properties"]["body"]["properties"]
        assert {"question", "allowed_domains"} <= fields.keys() and "wait" not in fields
        upstream.release = threading.Event()
        try:
            status, result = call(url, no_tasks, path="stravia://search", body={"question": "background evidence"})
            assert status == 200 and not result["is_error"], result
            path = result["structured_content"]["path"]
            assert path.startswith("stravia://tool-executions/")
        finally:
            upstream.release.set()
        assert call(url, no_tasks, path=path)[0] == 403
        status, completed = call(url, cli, path=path, body={"wait": 30})
        assert status == 200 and completed["structured_content"]["status"] == "completed", completed
        report = completed["structured_content"]["result"]
        assert report["report"]["sources"][0]["url"] == ARTICLE
        no_search = {**cli, "X-Stravia-Disabled-Capabilities": "search"}
        assert call(url, no_search, path=path)[0] == 403
        assert call(url, no_search, path=report["pagination"]["next_path"])[0] == 403
        set_fetch(env, project, False)
        admin(env, "PUT", f"projects/{project}", {"is_enabled": False})
        assert call(url, cli, path=path)[1] == completed
        admin(env, "PUT", feature, {"mode": "inherit"})
        assert call(url, cli, path=path)[0] == 403
        assert call(url, cli, path=report["pagination"]["next_path"])[0] == 403
        assert [r["query"] for r in upstream.requests] == ["background evidence"]


def test_cli_paid_report_and_source_pages_do_not_use_new_rpm(search_gateway):
    env, upstream, route, key = search_gateway
    project = key["project_id"]
    url = tools(env, project)
    cli = login(env)
    bind_search(env, upstream, route, project)
    # 两个名额分别用于搜索和首次抓取来源。中间的续读不能耗掉第二个名额。
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 2})
    result = call(url, cli, path="stravia://search", body={"question": "RPM evidence"})[1]
    report = result["structured_content"]
    cursor = report["pagination"]["next_path"]
    source = report["report"]["sources"][0]["path"]
    assert call(url, cli, path=cursor)[1]["structured_content"]["content"].strip() == "Second line."
    page = call(url, cli, path=source)[1]["structured_content"]["next_path"]
    assert call(url, cli, path=source) == (429, {"error": "user_rpm_limit"})
    for enabled in (True, False):
        if not enabled:
            admin(env, "PUT", f"projects/{project}", {"is_enabled": False})
            assert call(url, cli, path=source)[0] == 403
        assert call(url, cli, path=cursor)[1]["structured_content"]["content"].strip() == "Second line."
        assert call(url, cli, path=page)[1]["structured_content"]["content"].strip() == "Evidence from the cited page."
    assert [request["query"] for request in upstream.requests] == ["RPM evidence"]
    assert upstream.pages == [ARTICLE]


def test_cli_search_bills_once_and_rejects_over_budget(search_gateway):
    env, upstream, route, key = search_gateway
    project = key["project_id"]
    url = tools(env, project)
    cli = login(env)
    bind_search(env, upstream, route, project)
    args = {"path": "stravia://search", "body": {"question": "CLI evidence"}}
    result = call(url, cli, **args)[1]
    assert not result["is_error"], result
    cursor = result["structured_content"]["pagination"]["next_path"]
    _wait_for("CLI search billed", lambda: admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.01")
    assert admin(env, "GET", f"projects/{project}")["spend"]["spent"] == "0.01"
    assert admin(env, "GET", f"api-keys/{key['id']}")["spend"]["spent"] == "0"
    admin(env, "PUT", "user-quota/spend", {"spend_limit": "0.01"})
    assert call(url, cli, **args) == (429, {"error": "user_spend_limit"})
    assert call(url, cli, path=result["structured_content"]["report"]["sources"][0]["path"]) == (429, {"error": "user_spend_limit"})
    assert not upstream.pages
    admin(env, "PUT", "user-quota/spend", {"spend_limit": None})
    admin(env, "PUT", f"projects/{project}", {"spend_limit": "0.01"})
    assert call(url, cli, **args) == (429, {"error": "project_spend_limit"})
    assert call(url, cli, path=cursor)[1]["structured_content"]["content"].strip() == "Second line."
    assert http_request("GET", url, headers=cli)[0] == 200
    money(stats(env)["billing"], "0.01", 1)
    source, = stats(env, "sources", project_id=project)
    assert source["usage_source"] == "cli"
    assert source["owner_user_id"] == http_request("GET", env["admin"] + "/api/v1/cli/me", headers=cli)[1]["user"]["id"]
    money(source["billing"], "0.01", 1)
    assert [request["query"] for request in upstream.requests] == ["CLI evidence"]
    # 上游返回不合法的报告；失败后不得重放，原报告仍可从快照续读。
    admin(env, "PUT", f"projects/{project}", {"spend_limit": None})
    upstream.reply = {"answer": 42}
    status, error = call(url, cli, path="stravia://search", body={"question": "invalid report"})
    assert status == 200 and error["is_error"], error
    assert call(url, cli, path=cursor)[1]["structured_content"]["content"].strip() == "Second line."
    assert [request["query"] for request in upstream.requests] == ["CLI evidence", "invalid report"]


def test_cli_history_is_project_scoped_read_only_and_expires(usage_env):
    env = usage_env
    model = "archive-probe"
    _, key = _create_route(env, model)
    [first] = admin(env, "GET", "api-keys")
    project = first["project_id"]
    second = admin(env, "POST", "api-keys", {"name": "peer", "project_id": project, "ownership": "shared"})
    assert not first["history_recall_enabled"] and not second["history_recall_enabled"]
    set_fetch(env, project, True)
    status, artifact = upload_artifact(env["proxy"], {"Authorization": f"Bearer {key}"}, base64.b64decode(PNG), "image/png")
    assert status == 201
    set_enabled(env, True)
    for caller, message in [(key, f"cliarchive zebra github_token={SECRET}\n{artifact['path']}"),
                            (second["key"], "cliarchive cobalt https://files.example/v1/artifacts/downloads/privategrant\n"
                             "https://storage.example/report?X-Amz-Signature=signedgrant")]:
        assert _proxy(env, caller, model, [{"role": "user", "content": message}])[0] == 200
    assert not any(SECRET in message for message in env["attempts"])
    assert any(REFERENCE.search(message) for message in env["attempts"])
    set_enabled(env, False)
    cli = login(env)
    url = tools(env, project)
    other = tools(env, "default")

    def read(path, target=url, **arguments):
        status, result = call(target, cli, path=path, **arguments)
        assert status == 200 and not result["is_error"], result
        return result["structured_content"]

    def indexed():
        page = read(ROOT, body={"question": "cliarchive"})
        return page if len(interaction_paths(page)) == 2 else None

    page = _wait_for("two indexed conversations", indexed)
    listing = read(ROOT)
    assert all(label in listing["content"] for label in ("zebra", "cobalt"))
    assert "[redacted]" in listing["content"]
    paths = interaction_paths(page)
    transcripts = [read(path) for path in paths]
    assert any(artifact["path"] in row["content"] for row in transcripts)
    for row in [page, listing, *transcripts, *(read(hit) for hit in hit_paths(page))]:
        assert SECRET not in row["content"] and not REFERENCE.search(row["content"])
        assert "privategrant" not in row["content"] and "signedgrant" not in row["content"]
    for path in paths:
        assert path in read(path.rsplit("/", 1)[0] + "/")["content"]
        denied = call(other, cli, path=path)[1]
        assert denied["is_error"] and "content" not in denied["structured_content"]
    assert not interaction_paths(read(ROOT, other, body={"question": "cliarchive"}))
    assert "cliarchive" not in read(ROOT, other)["content"]
    assert call(url, cli, path=artifact["path"])[1]["is_error"]
    assert http_request("POST", env["proxy"] + "/v1/responses", {
        "model": model, "previous_response_id": paths[0].rsplit("/", 1)[1], "input": "continue",
    }, cli)[0] == 401
    # 工具观测不是对话。即使授权读取正文，也不能转读其他 CLI 的任务、附件或历史检索结果。
    calls = _wait_for("CLI observation", lambda: [
        item for root in _forest(env, project_id=project)["roots"] for item in root["interactions"]
        if item["first_route_id"] == "StraviaRead"
    ])
    latest = read(ROOT)["content"]
    assert all(item["root_id"] not in latest for item in calls)
    param = "%s" if env["backend"] == "postgres" else "?"
    _run_sql(env, [(f"UPDATE interaction_observations SET last_active_at=1 WHERE project_id={param}", (project,))])
    assert not interaction_paths(read(ROOT, body={"question": "cliarchive"}))
    assert "cliarchive" not in read(ROOT)["content"]
    for path in paths:
        assert call(url, cli, path=path)[1]["is_error"]
