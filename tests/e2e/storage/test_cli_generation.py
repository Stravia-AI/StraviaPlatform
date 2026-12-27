"""Project-scoped OAuth generation against the same loopback vendor as real clients."""

import pytest
import requests

from tests.common.helpers import save_setting
from tests.common.helpers import create_scoped_project, http_bytes, http_request, stop_stravia_server
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.storage.test_cli_files import download, frame
from tests.e2e.storage.test_cli_task_results import restarted
from tests.e2e.storage.test_cli_tools import call, login, tools as catalog
from tests.e2e.storage.test_cost_and_billing import admin, fetch_row, money
from tests.e2e.storage.test_omp_client import _encoded, _png, gateway, tools, upstream  # noqa: F401
from tests.e2e.storage.test_usage_statistics import _run_sql, stats

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def generate(url, cli, model, **inputs):
    return http_request("POST", url + "/StraviaGenerate", {
        "arguments": {"type": "image", "model": model, "input": inputs},
    }, cli, timeout=60)


def test_sqlite_cli_generation_catalog_rechecks_project_and_parameters(gateway, tools, upstream):
    project = create_scoped_project(gateway["admin"], gateway["auth"], [tools["Studio"]])
    url, cli = catalog(gateway, project), login(gateway)
    path = f"projects/{project}"

    def describe(model):
        status, listing = http_request("GET", url, headers=cli)
        assert status == 200
        status, response = http_request("GET", url + "/StraviaGenerate", headers=cli)
        if model is None:
            assert status == 404 and not any(t["name"] == "StraviaGenerate" for t in listing["tools"])
            return
        assert status == 200 and response["tool"] in listing["tools"]
        tool = response["tool"]
        props = tool["input_schema"]["properties"]
        assert props["type"]["enum"] == ["image"] and props["model"]["enum"] == [model]
        assert "reference_images" in props["input"]["properties"] and "voice" not in props["input"]["properties"]
        assert model in tool["description"] and "speech" not in tool["description"]
        assert ("Draw" if model == "Studio" else "Studio") not in tool["description"]

    describe("Studio")
    admin(gateway, "PATCH", path, {"model_ids": [tools["Draw"]], "allow_all_models": False})
    describe("Draw")
    for model, inputs in (("Studio", {}), ("draw", {}), (tools["Draw"], {}),
                          ("Draw", {"voice": "stale"}), ("Draw", {"aspect_ratio": "bad"})):
        status, result = generate(url, cli, model, prompt="not authorized", **inputs)
        assert status == 200 and result["is_error"] and "path" not in result["structured_content"]
    admin(gateway, "PUT", path + "/features/media-generation/image", {
        "mode": "override", "config": {"enabled": False},
    })
    describe(None)
    assert generate(url, cli, "Draw", prompt="disabled")[0] == 403
    assert not upstream.images


def test_sqlite_cli_image_edit_uses_explicit_slots_and_bills_each_generation_once(gateway, tools, upstream):
    project = create_scoped_project(gateway["admin"], gateway["auth"], [tools["Studio"]])
    url, cli = catalog(gateway, project), login(gateway)
    assert admin(gateway, "GET", "api-keys")["items"] == []

    def check_image(result):
        assert not result["is_error"], result["structured_content"].get("error")
        image = result["structured_content"]
        assert image["media"] == {"width": 1, "height": 1} and image["mime_type"] == "image/png"
        assert image["size"] == len(_png(255))
        assert http_bytes("GET", image["download_url"])[2] == _png(255)
        return image["path"]

    status, generated = generate(url, cli, "Studio", prompt="create")
    assert status == 200
    path = check_image(generated)
    assert upstream.images[0]["prompt"] == "create" and not upstream.images[0]["references"]
    other = catalog(gateway, "default")
    assert call(other, cli, path=path + ":download")[1]["is_error"]
    assert generate(other, cli, "Studio", prompt="foreign", reference_images=[path])[1]["is_error"]
    assert len(upstream.images) == 1

    def send(inputs, files, data):
        args = {"type": "image", "model": "Studio", "input": inputs}
        return requests.post(url + "/StraviaGenerate", data=frame(args, files, data), timeout=60,
                             headers={**cli, "Content-Type": "application/vnd.stravia.tool-files"})

    # The metadata order differs from the requested image order. Keep the existing result in the middle.
    inputs = {"prompt": "edit", "reference_images": [None, path, None]}
    files = [{"pointer": f"/input/reference_images/{slot}", "mime_type": "image/png", "size": len(_png(red))}
             for slot, red in ((2, 10), (0, 20))]
    payload = _png(10) + _png(20)
    edited = send(inputs, files, payload)
    assert edited.status_code == 200
    result = edited.json()
    output = check_image(result)
    assert upstream.images[1]["prompt"] == "edit"
    assert [r["bytes"] for r in upstream.images[1]["references"]] == [_encoded(20), _encoded(255), _encoded(10)]
    assert [download(url, cli, f["path"]) for f in result["files"]] == [_png(10), _png(20)]
    # A file cannot replace a prompt, even though its artifact path would be a valid string.
    wrong = send({"prompt": None}, [{**files[0], "pointer": "/input/prompt"}], _png(10))
    assert wrong.status_code == 400 and "files" not in wrong.json()
    assert send(inputs, files, payload[:-1]).status_code == 400
    assert send(inputs, [{**files[0], "suffix": ":download"}, files[1]], payload).status_code == 400

    _wait_for("CLI image charges", lambda: admin(gateway, "GET", "user-quota/spend")["spend"]["spent"] == "0.04")
    assert admin(gateway, "GET", f"projects/{project}")["spend"]["spent"] == "0.04"
    def charged():
        rows = stats(gateway, "sources", project_id=project)
        return rows if rows and rows[0]["request_count"] == 2 else None

    row, = _wait_for("two CLI root requests", charged)
    assert row["usage_source"] == "cli"
    money(row["billing"], "0.04", 2)
    admin(gateway, "PUT", "user-quota/spend", {"spend_limit": "0.04"})
    assert generate(url, cli, "Studio", prompt="blocked") == (429, {"error": "user_spend_limit"})
    admin(gateway, "PATCH", f"projects/{project}", {"spend_limit": "0.04"})
    assert send(inputs, files, payload).json() == {"error": "project_spend_limit"}
    assert download(url, login(gateway, project), output) == _png(255)
    assert len(upstream.images) == 2 and admin(gateway, "GET", "api-keys")["items"] == []


def test_sqlite_cli_upstream_failure_and_direct_media_authorization(gateway, tools, upstream):
    cli = login(gateway)
    url = catalog(gateway, "default")
    status, result = generate(url, cli, "Studio", prompt="empty")
    assert status == 200 and result["is_error"]
    assert result["structured_content"]["error"]["code"] == "invalid_generation_output"
    assert "download_url" not in result["structured_content"]
    assert [r["prompt"] for r in upstream.images] == ["empty"]
    current = admin(gateway, "GET", "media-generation/config")
    admin(gateway, "PUT", "media-generation/config", {
        "revision": current["revision"],
        "image": {"enabled": False},
        "speech": current["config"]["speech"],
    })
    key = admin(gateway, "POST", "api-keys", {"name": "direct", "transparent_injection_enabled": False})
    auth = {"authorization": "Bearer " + key["key"]}
    assert generate(url, auth, "Studio", prompt="wrong credential")[0] == 401
    direct = gateway["proxy"] + "/v1/images/generations"
    inputs = {"model": "Studio", "prompt": "direct"}
    assert http_request("POST", direct, inputs, cli)[0] == 401
    assert http_request("POST", gateway["proxy"] + "/v1/audio/speech", {
        "model": "speech", "input": "hello", "voice": "af_heart",
    }, cli)[0] == 401
    status, result = http_request("POST", direct, inputs, auth)
    assert status == 200 and result["data"][0]["b64_json"] == _encoded(255)
    assert [r["prompt"] for r in upstream.images] == ["empty", "direct"]


def test_sqlite_cli_image_task_rechecks_generation_access_without_rebilling(gateway, tools, upstream, stravia_binary):
    project = create_scoped_project(gateway["admin"], gateway["auth"], [tools["Studio"]])
    stop_stravia_server(gateway["process"], [])
    with restarted(gateway, stravia_binary) as env:
        url, cli = catalog(env, project), login(env)
        upstream.image_gate = env["entered"], env["release"]
        try:
            status, result = generate(url, cli, "Studio", prompt="background")
            assert status == 200 and not result["is_error"]
            task = result["structured_content"]
            path = task["path"]
            assert path.startswith("stravia://tool-executions/") and task["status"] in ("pending", "running")
            assert env["entered"].wait(10)
            assert call(url, cli, path=path)[1]["structured_content"]["status"] == "running"
        finally:
            env["release"].set()
        status, completed = call(url, cli, path=path, body={"wait": 30})
        assert status == 200 and completed["structured_content"]["status"] == "completed"
        image = completed["structured_content"]["result"]
        assert image["path"].startswith("stravia://artifacts/") and image["size"] == len(_png(255))
        assert call(catalog(env, "default"), cli, path=path)[1]["is_error"]
        assert http_request("POST", env["admin"] + "/api/v1/cli/logout", headers=cli)[0] == 204
        assert call(url, cli, path=path)[0] == 401
        cli = login(env, project)
        _wait_for("background charge", lambda: admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.02")
        admin(env, "PUT", "user-quota/spend", {"spend_limit": "0.02"})
        assert generate(url, cli, "Studio", prompt="blocked")[0] == 429
        assert call(url, cli, path=path)[1] == completed
        def replace_config(value):
            _run_sql(env, [("UPDATE settings SET value=%s WHERE name='media_generation_config'", (value,))])
            # 直接改库绕过运行时缓存；通过正常配置写入使宿主重新读取设置。
            assert save_setting(env["admin"] + "/api/v1/settings/platform_tool_display", "auto", env["auth"])[0] == 200

        config, = fetch_row(env, "SELECT value FROM settings WHERE name='media_generation_config'")
        replace_config("invalid private config")
        assert call(url, cli, path=path) == (503, {"error": "configuration_unavailable"})
        replace_config(config)
        assert call(url, cli, path=path) == (200, completed)
        admin(env, "PATCH", f"projects/{project}", {"is_enabled": False})
        assert call(url, cli, path=path)[1] == completed
        admin(env, "PUT", f"projects/{project}/features/media-generation/image", {
            "mode": "override", "config": {"enabled": False},
        })
        assert call(url, cli, path=path)[0] == 403
        assert admin(env, "GET", f"projects/{project}")["spend"]["spent"] == "0.02"
        assert admin(env, "GET", "user-quota/spend")["spend"]["spent"] == "0.02"
        assert [r["prompt"] for r in upstream.images] == ["background"]
