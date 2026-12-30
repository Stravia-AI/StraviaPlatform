"""Use the installed CLI unchanged as project capabilities and preferences change."""

import base64
import json

import pytest

from tests.common.helpers import upload_artifact
from tests.e2e.admin.test_observations import _create_route, _proxy, _wait_for
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_tools import rejected, success
from tests.e2e.storage.test_cli_search_history import ARTICLE, INVALID_PAGE, bind_search
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_history_search import ROOT, hit_paths, interaction_paths
from tests.e2e.storage.test_search_billing import search_gateway  # noqa: F401
from tests.e2e.storage.test_usage_statistics import PNG, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def generic(path, **body):
    arguments = {"path": path}
    if body:
        arguments["body"] = body
    return "tools", "call", "StraviaRead", "--args", json.dumps(arguments)


def test_search_and_source_pages_follow_live_capabilities_without_reinstall(cli, search_gateway, tmp_path):
    env, upstream, route, key = search_gateway
    project = key["project_id"]
    authorize(cli, env, project)
    assert "search" not in success(cli("commands", "--all"))["commands"]
    feature = bind_search(env, upstream, route, project)
    assert "search" in success(cli("commands", "--all"))["commands"]
    help_text = cli("search", "--help").stdout
    assert "--domain" in help_text and "--wait" in help_text
    global_config = tmp_path / "home/.stravia-cli/config.toml"
    local = global_config
    global_config.write_text("[tools]\nsearch = false\n")
    # 历史检索仍使用 question，不能把此参数的可见性当作发起搜索的授权。
    assert "--question" in cli("read", "--help").stdout
    rejected(cli("read", "stravia://search", "--question", "denied"), 4)
    local.write_text("[tools]\nsearch = true\nStraviaRead = false\n")
    assert {"search", "read", "history"}.isdisjoint(success(cli("commands", "--all"))["commands"])
    rejected(cli("search", "denied"), 4)
    rejected(cli(*generic("stravia://search", question="denied")), 4)
    local.write_text("[tools]\nsearch = true\ntasks = false\nhistory = false\n")
    assert "--wait" not in cli("search", "--help").stdout
    assert "history" not in success(cli("commands", "--all"))["commands"]
    question = "CLI evidence + 100%"
    shortcut = ("search", question, "--domain", "example.org", "--domain", "docs.rs")
    direct = generic("stravia://search", question=question, allowed_domains=["example.org", "docs.rs"])
    rejected(cli(*shortcut, "--wait"), 4)
    rejected(cli("search", question, "--domain", "bad domain"), 2)
    assert not upstream.requests
    for search, read in [(shortcut, lambda path: ("read", path)), (direct, generic)]:
        data = success(cli(*search))["structured_content"]
        report = data["report"]
        source, = report["sources"]
        assert source["url"] == ARTICLE and source["title"] == "Article"
        assert report["answer"].startswith("Evidence ") and source["path"] in report["answer"]
        assert report["limitations"] == ["Only one source"]
        cursor = data["pagination"]["next_path"]
        assert success(cli(*read(cursor)))["structured_content"]["content"].strip() == "Second line."
        page = success(cli(*read(source["path"])))["structured_content"]
        assert page["content"] == "Evidence from the cited page.\n" * 200
        assert success(cli(*read(page["next_path"])))["structured_content"]["content"].strip() == "Evidence from the cited page."
    assert [req["query"] for req in upstream.requests] == [question, question]
    assert [req["allowed_domains"] for req in upstream.requests] == [["example.org", "docs.rs"]] * 2
    local.write_text("[tools]\nsearch = true\nweb_fetch = false\n")
    assert "search" in success(cli("commands", "--all"))["commands"]
    assert "sources/" not in cli("read", "--help").stdout
    assert success(cli("read", cursor))["structured_content"]["content"].strip() == "Second line."
    rejected(cli("read", source["path"]), 4)
    rejected(cli(*generic(page["next_path"])), 4)
    local.write_text("[tools]\nsearch = false\nhistory = false\n")
    for server_disabled in [False, True]:
        if server_disabled:
            admin(env, "PUT", feature, {"mode": "inherit"})
            local.write_text("[tools]\nsearch = true\nhistory = false\n")
        assert "search" not in success(cli("commands", "--all"))["commands"]
        rejected(cli("search", "--help"), 4)
        info = success(cli("tools", "describe", "StraviaRead"))["tool"]
        assert info in success(cli("tools", "list"))["tools"]
        for text in [json.dumps(info), cli("read", "--help").stdout]:
            assert "stravia://search" not in text and "allowed_domains" not in text and "sources/" not in text
            assert "HTTP(S)" in text and "question" not in text
        for command in [shortcut, direct]:
            rejected(cli(*command), 4)
        rejected(cli("read", "stravia://search", "--question", question), 2)
        for path in [source["path"], cursor, page["next_path"], page["read_path"] + ":download"]:
            rejected(cli("read", path), 4)
            rejected(cli(*generic(path)), 4)
        rejected(cli(*generic(data["path"], question="continue")), 4)
        assert success(cli("read", ARTICLE + ":1-1"))["structured_content"]["content"].strip() == "Evidence from the cited page."
    assert len(upstream.requests) == 2 and upstream.pages == [ARTICLE] * 4


def test_history_transcript_page_link_is_bound_to_original_project(cli, usage_env):
    env = usage_env
    _, key = _create_route(env, "history-link")
    project = admin(env, "GET", "api-keys")["items"][0]["project_id"]
    prompt = [{"role": "user", "content": "pageprobe\n" + "line\n" * 210 + "final-line"}]
    assert _proxy(env, key, "history-link", prompt)[0] == 200
    authorize(cli, env, project)
    transcript, = _wait_for("transcript", lambda: interaction_paths(success(cli("history", "pageprobe"))["structured_content"]))
    link = success(cli("read", transcript))["structured_content"]["next_path"]
    for command in [("read", link), generic(link)]:
        assert "final-line" in success(cli(*command, "--json"))["structured_content"]["content"]
        for mode in ("--text", "--json"):
            bad = cli(*command, "--project", "default", mode)
            rejected(bad, 1)
            # 管道错误使用结构化信封，--text 仅改变成功输出。
            error = json.loads(bad.stderr)
            assert error["code"] == "command_failed" and error["retryable"] is False
            assert error["message"] == f"history_unavailable: {INVALID_PAGE}"
    # 原来由目录返回的 v1 位置，不再是 CLI 的可用翻页链接。
    old = base64.urlsafe_b64encode(json.dumps({"v": 1, "path": ROOT, "at": 1, "id": "old"}).encode()).decode().rstrip("=")
    for command in [("read", ROOT + ":cursor=" + old), generic(ROOT + ":cursor=" + old)]:
        bad = cli(*command)
        rejected(bad, 1)
        assert INVALID_PAGE in bad.stderr


def test_history_discovers_only_current_project_conversations_not_private_files(cli, usage_env, tmp_path):
    env = usage_env
    model = "archive-probe"
    _, key = _create_route(env, model)
    project = admin(env, "GET", "api-keys")["items"][0]["project_id"]
    status, artifact = upload_artifact(env["proxy"], {"Authorization": f"Bearer {key}"}, base64.b64decode(PNG), "image/png")
    assert status == 201
    message = "zebranote in the archive\n" + artifact["path"]
    assert _proxy(env, key, model, [{"role": "user", "content": message}])[0] == 200
    authorize(cli, env, project)
    local = tmp_path / "home/.stravia-cli/config.toml"
    local.write_text("[tools]\nsearch = false\nweb_fetch = false\n")
    assert "history" in success(cli("commands", "--all"))["commands"]
    help_text = cli("history", "--help").stdout
    assert "query" in help_text and "--wait" not in help_text

    def read(*command):
        return success(cli(*command))["structured_content"]

    def indexed():
        results = read("history", "zebranote")
        return results if interaction_paths(results) else None

    page = _wait_for("indexed conversation", indexed)
    transcript, = interaction_paths(page)
    assert interaction_paths(read(*generic(ROOT, question="zebranote"))) == [transcript]
    chain = transcript.rsplit("/", 1)[0] + "/"
    assert chain in read("history")["content"]
    assert transcript in read("read", chain)["content"]
    assert "zebranote" in read("read", hit_paths(page)[0])["content"]
    assert artifact["path"] in read("read", transcript)["content"]
    rejected(cli("read", artifact["path"]), 1)
    rejected(cli(*generic(artifact["path"] + ":download")), 1)
    assert "zebranote" not in read("history", "--project", "default")["content"]
    assert not interaction_paths(read("history", "zebranote", "--project", "default"))
    rejected(cli("read", transcript, "--project", "default"), 1)
    admin(env, "PATCH", f"projects/{project}", {"is_enabled": False})
    assert "history" not in success(cli("commands", "--all"))["commands"]
    rejected(cli(*generic(transcript)), 4)
    admin(env, "PATCH", f"projects/{project}", {"is_enabled": True})
    assert message in read("read", transcript)["content"]
    local.write_text("[tools]\nhistory = false\n")
    assert "history" not in success(cli("commands", "--all"))["commands"]
    assert "--question" not in cli("read", "--help").stdout
    assert ROOT not in cli("tools", "describe", "StraviaRead").stdout
    for command in [("history",), ("read", transcript), generic(ROOT, question="zebranote"), generic(chain)]:
        rejected(cli(*command), 4)
