"""Exercise the runnable CLI examples published in the five domain skills."""

import json
import re
import shlex
import time
import uuid

import pytest

from tests.common.helpers import create_scoped_project, http_request
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_files import piped
from tests.e2e.admin.test_stravia_cli_resources import upstream
from tests.e2e.admin.test_stravia_cli_tools import success
from tests.e2e.storage.test_cost_and_billing import admin, call, priced_route
from tests.e2e.storage.test_usage_statistics import usage_upstream, wait_usage_rollups

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


@pytest.fixture
def measured_route(admin_env):
    with usage_upstream() as (server, _, _, _):
        yield priced_route({**admin_env, "mock": f"http://127.0.0.1:{server.server_port}"}, f"skill-{uuid.uuid4().hex[:12]}")


def test_skill_visibility_and_incremental_pull(cli, admin_env, measured_route, tmp_path):
    _, _, key = measured_route
    project = key["project_id"]
    basic = {"stravia-cli-workspace", "stravia-cli-tools"}
    managed = {"stravia-cli-stats", "stravia-cli-diagnostics", "stravia-cli-providers"}

    def check_help(visible):
        for args in ((), ("--help",), ("help",)):
            result = cli(*args, timeout=3)
            assert result.returncode == 0, result.stderr
            assert set(re.findall(r"stravia-cli-[a-z]+", result.stdout)) == visible

    check_help(set())
    authorize(cli, admin_env, project)
    check_help(basic | managed)
    assert {item["slug"] for item in success(cli("skills", "list"))} == basic | managed
    dest = tmp_path / "skills"
    pull = ("skills", "pull", "--all", "--dir", str(dest))
    assert success(cli(*pull))["changed"] == 5
    assert success(cli(*pull))["changed"] == 0
    name = "stravia-cli-workspace"
    assert success(cli("skills", "show", name))["content"] == (dest / name / "SKILL.md").read_text()
    login = piped(cli, key["key"], "auth", "login", "--with-key", "--instance", admin_env["admin"],
                  "--project", project, "--profile", "project")
    assert login.returncode == 0, login.stderr
    success(cli("auth", "switch", "project"))
    check_help(basic)
    other = create_scoped_project(admin_env["admin"], admin_env["auth"], [])
    status, body = http_request("GET", f"{admin_env['admin']}/api/v1/cli/projects/{other}/skills",
                                headers={"Authorization": f"Bearer {key['key']}"})
    assert status == 403 and body["code"] == "project_key_mismatch"
    assert cli("skills", "show", "stravia-cli-stats").returncode != 0
    cli.route_http_to("http://127.0.0.1:1", include_loopback=True)
    check_help(set())


def test_skill_examples_against_instance(cli, admin_env, measured_route, repo_root, tmp_path):
    # 只取行内的完整命令；按已知动作逐条执行，不交给 shell，也不展开环境变量。
    examples = {}
    for skill in ("workspace", "stats", "diagnostics", "providers", "tools"):
        path = repo_root / ".agents" / "skills" / f"stravia-cli-{skill}" / "SKILL.md"
        examples[skill] = [shlex.split(line) for line in re.findall(r"`stravia ([^`\n]+)`", path.read_text())]

    def example(skill, *prefix, **values):
        args, = [argv for argv in examples[skill] if argv[:len(prefix)] == list(prefix)]
        examples[skill].remove(args)
        return [str(values[arg[1:]]) if arg.startswith("$") else arg for arg in args]

    provider, route, key = measured_route
    project = key["project_id"]
    assert cli(*example("workspace", "auth", "login", ORIGIN=admin_env["admin"], PROFILE="test"), "--help").returncode == 0
    authorize(cli, admin_env, project)
    status = success(cli(*example("workspace", "status")))
    assert status["project"]["id"] == project and status["project_source"] == "login"
    projects = success(cli(*example("workspace", "project", "list")))["data"]["items"]
    assert any(row["id"] == project and row["name"] for row in projects)
    assert cli(*example("workspace", "init", ID=project)).returncode == 0

    start = (int(time.time()) // 900 - 1) * 900000
    stats = example("stats", "stats", "overview", START=start, END=start + 2700000)
    empty = success(cli(*stats))["data"]
    assert empty["total_requests"] == 0 and empty["total_input_tokens"] is None and empty["total_output_tokens"] is None
    call(admin_env, key, route)
    wait_usage_rollups(admin_env["dsn"])
    usage = success(cli(*stats))
    raw = success(cli("stats", "overview"))["data"]
    assert usage["project_id"] == project and usage["data"]["total_requests"] == 1
    for field in ("total_input_tokens", "total_output_tokens", "billing"):
        assert usage["data"][field] == raw[field] and raw[field] is not None

    success(cli("stats", "series", "--bucket", "900"))
    worker = admin(admin_env, "POST", "workers", {"name": "telemetry-fixture"})["worker"]["id"]
    for window in ("1h", "6h", "24h", "7d"):
        success(cli("worker", "telemetry", worker, "--window", window, "--dry-run"))

    pid = provider["id"]
    providers = success(cli(*example("providers", "provider", "list")))["data"]["items"]
    assert any(row["id"] == pid and row["name"] == provider["name"] for row in providers)
    assert success(cli(*example("providers", "provider", "model-list", ID=pid)))["data"]["items"]
    request_id = str(uuid.uuid4())
    source = tmp_path / "copy.json"
    source.write_text(json.dumps({"copy_targets": False, "input": upstream(admin_env, "copy", uuid.uuid4().hex)}))
    preview = success(cli(*example("providers", "provider", "copy", ID=pid, FILE=source, UUID=request_id)))
    assert preview["body"]["request_id"] == request_id
    reset_id = str(uuid.uuid4())
    reset = success(cli("provider", "allowance-reset", pid, "--body", '{"grant_id":"example"}',
                        "--idempotency-key", reset_id, "--dry-run"))
    assert reset["body"]["request_id"] == reset_id
    for action in ("copy-status", "allowance-get"):
        success(cli(*example("providers", "provider", action, ID=pid, UUID=request_id), "--dry-run"))

    page = success(cli(*example("diagnostics", "logs", "platform-errors")))["data"]
    assert "items" in page and "next_cursor" in page
    assert success(cli(*example("diagnostics", "logs", "platform-error-bundle", ID="example")))["body"] == "[redacted]"
    for action in ("snapshot", "timeline", "export"):
        success(cli(*example("diagnostics", "performance", action)))

    name = "StraviaRead"
    assert any(tool["name"] == name for tool in success(cli(*example("tools", "tools", "list")))["tools"])
    assert success(cli(*example("tools", "tools", "describe", NAME=name)))["tool"]["name"] == name
    file = tmp_path / "sample.txt"
    file.write_text("sample text")
    reference = success(cli(*example("tools", "read", FILE=file)))["structured_content"]["read_path"]
    read = success(piped(cli, json.dumps({"path": reference}), *example("tools", "tools", "call", NAME=name)))
    assert read["structured_content"]["content"] == file.read_text()
    assert not any(examples.values())
