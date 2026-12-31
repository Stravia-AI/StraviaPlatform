"""Single-request CLI file calls over the same OAuth catalog as JSON tools."""

import base64
import io
import json
import wave
import zipfile

import pytest
import requests

from tests.common.helpers import (
    create_scoped_project, http_bytes, http_request, start_stravia_server, stop_stravia_server,
    upload_artifact, wait_until_ready,
)
from tests.e2e.admin.test_observations import _wait_for
from tests.e2e.storage.test_cli_tools import assert_limit, call, login, tools
from tests.e2e.storage.test_cost_and_billing import admin, key_reader, money, priced_route
from tests.e2e.storage.test_usage_statistics import PNG, stats, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def frame(arguments, files, data):
    metadata = json.dumps({"arguments": arguments, "files": files}).encode()
    return len(metadata).to_bytes(4, "big") + metadata + data


def send(url, cli, data):
    return requests.post(url + "/StraviaRead", headers={**cli, "Content-Type": "application/vnd.stravia.tool-files"},
                         data=data, timeout=60)


def submit(url, cli, data, mime, *, suffix="", **options):
    file = {"pointer": "/path", "mime_type": mime, "size": len(data), "suffix": suffix}
    response = send(url, cli, frame({"path": None, **options}, [file], data))
    assert response.status_code == 200, response.text
    result = response.json()
    assert not result["is_error"], result["structured_content"]
    source, = result["files"]
    assert source["size"] == len(data) and source["mime_type"] == mime
    assert source["path"].startswith("stravia://artifacts/")
    return source["path"], result["structured_content"]


def download(url, cli, path):
    status, result = call(url, cli, path=path + ":download")
    assert status == 200 and not result["is_error"], result
    grant = result["structured_content"]
    status, _, data = http_bytes("GET", grant["download_url"])
    assert status == 200 and len(data) == grant["size"]
    return data


def test_cli_text_file_ranges_cursors_and_download_without_keys(usage_env):
    env = usage_env
    url, cli = tools(env, "default"), login(env)
    lines = [f"第 {n} 行\r\n" for n in range(210)]
    text = "".join(lines).encode()
    source, page = submit(url, cli, text, "text/plain", suffix=":raw:3-207")
    assert page["content"] == "".join(lines[2:202]) and page["has_more"]
    status, result = call(url, cli, path=page["next_path"])
    assert status == 200 and result["structured_content"]["content"] == "".join(lines[202:207])
    assert download(url, cli, source) == text
    assert download(url, cli, page["read_path"]) == text
    assert call(url, cli, path=source + ":-2")[1]["structured_content"]["content"] == "".join(lines[-2:])
    assert admin(env, "GET", "api-keys")["items"] == [] and not env["attempts"]
    status, info = http_request("GET", url + "/StraviaRead", headers=cli)
    assert status == 200 and ":download" in info["tool"]["description"]
    assert "HTTP(S)" not in info["tool"]["description"]


def test_cli_files_require_explicit_complete_bounded_inputs(usage_env):
    env = usage_env
    url, cli = tools(env, "default"), login(env)
    data = b"./not-an-instruction.txt"
    file = {"pointer": "/path", "mime_type": "text/plain", "size": len(data)}
    args = {"path": None}
    message = frame(args, [file], data)
    assert send(url, {}, message).status_code == 401
    assert send(url, env["auth"], message).status_code == 401
    for malformed in (
        message[:2], message[:9], message[:-1], message + b"trailing",
        (2 * 1024 * 1024 + 1).to_bytes(4, "big"),
        frame(args, [], b""), frame(args, [file, file], data * 2),
        frame(args, [{**file, "size": 100 * 1024 * 1024 + 1}], b""),
        frame({"path": "./private"}, [file], data),
        *[frame(args, [{**file, "mime_type": mime}], data) for mime in (
            "", "not-mime", "text/@invalid", "text/plain\r\n", "text/plain\r\nX: 1", "application/x-www-form-urlencoded",
            "multipart/form-data", "application/vnd.stravia.read-snapshot; version=2",
        )],
    ):
        rejected = send(url, cli, malformed)
        assert rejected.status_code == 400 and "files" not in rejected.json(), rejected.text
    for count, size in ((17, 1), (5, 100 * 1024 * 1024)):
        files = [{**file, "pointer": f"/body/attachments/{i}", "size": size} for i in range(count)]
        envelope = {"path": "stravia://turns/" + "a" * 28, "body": {"attachments": [None] * count, "question": "read"}}
        assert send(url, cli, frame(envelope, files, b"")).status_code == 400
    for path in ("./private", "@private", "file:///tmp/private", str(env["data_dir"])):
        assert call(url, cli, path=path)[0] == 400
    # 声明长度后正常关闭分块流，模拟在文件中间停止生产数据；不能把前缀当作完整文件。
    assert send(url, cli, iter([message[:2], message[2:-1]])).status_code == 400
    result = send(url, cli, iter([message[:1], message[1:6], message[6:-3], message[-3:]]))
    assert result.status_code == 200 and result.json()["structured_content"]["content"] == data.decode()
    assert not env["attempts"]


def test_cli_file_rpm_and_disabled_project_distinguish_results_from_uploads(usage_env):
    env = usage_env
    project = create_scoped_project(env["admin"], env["auth"], [])
    url, cli = tools(env, project), login(env)
    admin(env, "PATCH", f"projects/{project}", {"rpm_limit": 1})
    admin(env, "PUT", "user-quota/rpm", {"rpm_limit": 1})
    data = b"first\nsecond\n"
    source, page = submit(url, cli, data, "text/plain")
    # 查不到当前主体的快照也只是取回失败，不应进入新执行或返回额度错误。
    status, missing = call(tools(env, "default"), cli, path=page["read_path"])
    assert status == 200 and missing["is_error"] and "content" not in missing["structured_content"]
    upload = frame({"path": None}, [{"pointer": "/path", "mime_type": "text/plain", "size": len(data)}], data)
    for status in (429, 403):
        if status == 403:
            admin(env, "PATCH", f"projects/{project}", {"is_enabled": False})
        assert send(url, cli, upload).status_code == status
        assert download(url, cli, source) == data
        for path in (page["read_path"], source):
            assert call(url, cli, path=path + ":2")[1]["structured_content"]["content"] == "second\n"
    assert not env["attempts"]


def test_cli_file_ownership_survives_restart(usage_env, stravia_binary):
    env = usage_env
    project = create_scoped_project(env["admin"], env["auth"], [])
    url = tools(env, project)
    first, second = login(env, project), login(env)
    text = b"owner only\n" * 201
    source, page = submit(url, first, text, "text/plain")
    assert http_request("POST", env["admin"] + "/api/v1/cli/logout", headers=first)[0] == 204
    key = admin(env, "POST", "api-keys", {"name": "same owner", "project_id": project,
                                          "transparent_injection_enabled": False})
    auth = {"Authorization": "Bearer " + key["key"]}
    status, personal = upload_artifact(env["proxy"], auth, text, "text/plain")
    assert status == 201 and personal["path"] != source
    stop_stravia_server(env["process"], [])
    args = ["--data-dir", str(env["data_dir"]), "--host", "127.0.0.1", "--port", env["admin"].rsplit(":", 1)[1],
            *env["storage_runtime"]["server_args"](env["backend"])]
    process, logs = start_stravia_server(stravia_binary=stravia_binary, args=args)
    try:
        wait_until_ready(env["admin"] + "/readyz")
        assert download(url, second, source) == text
        assert call(url, second, path=page["next_path"])[1]["structured_content"]["content"] == "owner only\n"
        assert call(url, first, path=source)[0] == 401
        assert call(url, {"authorization": "Bearer invalid-project-key"}, path=source)[0] == 401
        # 同项目个人 Key 能调用工具，但不拥有 OAuth 上传的文件或续读游标。
        for path in (source, source + ":download", page["next_path"]):
            status, denied = call(url, auth, path=path)
            assert status == 200 and denied["is_error"] is True
            assert denied["structured_content"] == {
                "error": {"code": "read_failed", "message": "Artifact is not available"},
            }
            assert "owner only" not in json.dumps(denied) and "download_url" not in json.dumps(denied)
        for target, path in ((tools(env, "default"), source), (tools(env, "default"), source + ":download"),
                             (tools(env, "default"), page["next_path"]), (url, personal["path"])):
            status, result = call(target, second, path=path)
            assert status == 200 and result["is_error"] and "owner only" not in json.dumps(result)
            assert "download_url" not in result["structured_content"]
        read = key_reader(env, key)
        for path in (source, source + ":download", page["next_path"]):
            result = read(path)
            assert result == "Artifact is not available", result
    finally:
        stop_stravia_server(process, logs)


def audio(frames=1600):
    buffer = io.BytesIO()
    with wave.open(buffer, "wb") as wav:
        wav.setparams((1, 2, 16000, 0, "NONE", ""))
        wav.writeframes(b"\x01\x00" * frames)
    return buffer.getvalue()


def document():
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr("[Content_Types].xml", '''<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
            <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
            <Default Extension="xml" ContentType="application/xml"/>
            <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
        </Types>''')
        archive.writestr("_rels/.rels", '''<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
        </Relationships>''')
        archive.writestr("word/document.xml", '''<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:body><w:p><w:r><w:t>Quarterly revenue increased.</w:t></w:r></w:p></w:body>
        </w:document>''')
    return buffer.getvalue()


def test_cli_understands_project_media_and_only_charges_new_calls(usage_env):
    env = usage_env
    _, route, key = priced_route(env, "cli-media", input_modalities=("text", "image", "audio"),
                                 billing={"mode": "per_call", "amount": "0.03", "currency": "usd"})
    project = key["project_id"]
    admin(env, "DELETE", f"api-keys/{key['id']}")
    assert admin(env, "GET", "api-keys")["items"] == []
    cli, url = login(env), tools(env, project)
    doc = document()
    ref, page = submit(url, cli, doc, "application/vnd.openxmlformats-officedocument.wordprocessingml.document")
    assert page["representation"] == "markdown" and "Quarterly revenue increased." in page["content"]
    assert download(url, cli, ref) == doc
    assert not env["attempts"]
    for kind in ("image", "audio"):
        admin(env, "PUT", f"projects/{project}/features/media-understanding/{kind}", {
            "mode": "override", "config": {"enabled": True, "model_id": route["id"], "thinking_level": "medium"},
        })
    info = http_request("GET", url + "/StraviaRead", headers=cli)[1]["tool"]
    assert "question" in info["description"] and "body" in info["input_schema"]["properties"]
    fields = info["input_schema"]["properties"]["body"]["properties"]
    assert {"question", "attachments", "wait"} <= fields.keys() and "allowed_domains" not in fields
    assert "stravia://history/" in info["description"]
    for mime in ("image/png", "audio/wav"):
        response = send(url, cli, frame({"path": None}, [{"pointer": "/path", "mime_type": mime, "size": 4}], b"oops"))
        assert response.status_code == 200 and response.json()["is_error"] and "files" not in response.json()
    assert not env["attempts"]
    refs = []
    for mime, data in (("image/png", base64.b64decode(PNG)), ("audio/wav", audio())):
        source, report = submit(url, cli, data, mime)
        assert source in report["report"]["answer"] and report["report"]["artifacts"] == [{"path": source}]
        assert report["path"].startswith("stravia://turns/")
        assert download(url, cli, source) == data
        refs.append(source)
    requests_seen = " ".join(env["attempts"])
    assert "data:image/jpeg;base64," in requests_seen and base64.b64encode(audio()).decode() in requests_seen
    assert sum(env["attempts"].values()) == 2

    def check_spend(amount, calls):
        _wait_for("media spend", lambda: admin(env, "GET", "user-quota/spend")["spend"]["spent"] == amount)
        assert admin(env, "GET", f"projects/{project}")["spend"]["spent"] == amount
        money(stats(env)["billing"], amount, calls)
        assert sum(env["attempts"].values()) == calls

    check_spend("0.06", 2)
    # 模态不一致不能启动新轮次；同一请求中的两个合法附件应按各自长度切分，不得重发。
    turn = report["path"]
    question = "Compare these recordings"
    invalid = call(url, cli, path=turn, body={"question": question, "attachments": [refs[0]]})
    assert invalid[0] == 200 and invalid[1]["is_error"]
    assert sum(env["attempts"].values()) == 2
    recordings = [audio(1800), audio(2000)]
    pointers = [{"pointer": f"/body/attachments/{i}", "mime_type": "audio/wav", "size": len(value)}
                for i, value in enumerate(recordings)]
    args = {"path": turn, "body": {"question": question, "attachments": [None, None]}}
    payload = frame(args, pointers, b"".join(recordings))
    assert send(url, cli, payload[:-1]).status_code == 400
    assert sum(env["attempts"].values()) == 2
    response = send(url, cli, payload)
    assert response.status_code == 200 and not response.json()["is_error"], response.text
    result = response.json()
    assert result["structured_content"]["path"] != turn
    for file, value in zip(result["files"], recordings, strict=True):
        assert file["path"] in result["structured_content"]["report"]["answer"]
        assert download(url, cli, file["path"]) == value
    check_spend("0.09", 3)
    admin(env, "PUT", "user-quota/spend", {"spend_limit": "0.09"})
    for source in refs:
        assert_limit(call(url, cli, path=source), "user_spend_limit")
        assert call(url, cli, path=source, body={"question": "new question"})[0] == 429
    assert send(url, cli, payload).status_code == 429
    assert download(url, cli, refs[0]) == base64.b64decode(PNG)
    assert download(url, cli, refs[1]) == audio()
    assert send(url, cli, frame({"path": None}, [{"pointer": "/path", "mime_type": "text/plain", "size": 1}], b"x")).status_code == 429
    assert "Quarterly revenue increased." in call(url, cli, path=ref)[1]["structured_content"]["content"]
    check_spend("0.09", 3)
