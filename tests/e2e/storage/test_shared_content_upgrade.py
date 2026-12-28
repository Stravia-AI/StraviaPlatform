"""ADR-0089 升级验收（SQLite 与 PostgreSQL）：旧版本录制的数据库 → 新版本服务端。

fixture 由 ``tests.common.record_shared_content_upgrade_fixture`` 用 ADR-0089 之前的服务端
（``aecfc21e``）经 HTTP 录制：真实的 Turn 链、受保护思考 Marker、可逆脱敏映射、原生压缩与
Observation 事件，外加少量由真实行克隆的“未发布 / 续期 / 已过期”依赖行。这里只做两件事：

1. 由存储 harness 安装真实的迁移 1..36，再写入 fixture（时间列整体平移，使最新事件落在当下）；
2. 启动**新**服务端，通过 HTTP 验证升级行为，并在清扫完成后核对 Marker 的期限和载荷。

保留期的验证方式（HTTP 没有“指定时间点清扫”的钩子）：升级后保存一次 ``log_retention_days``
会立即触发保留清扫（见 ``test_retention_*``），以真实时钟执行；fixture 里的续期依赖在旧库中
还有几天才过期，所以续期 Marker 必须仍可从存储还原，但旧签发域的签名不得出站；
已过期 Marker 必须被回收。凭据映射则遵循 0053：已发布映射按创建时间初始化最近检出时间，
旧 ``expires_at`` 不再决定其寿命；未发布映射仍受 pending 期限约束。
"""

# SQLite 仅用于旧版本离线升级源或历史二进制录制，不是新实例的首次设置默认值。
from __future__ import annotations

import json
import os
import re
import subprocess
import time
import urllib.parse
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path
from typing import Any, Iterator

import pytest

from tests.common.helpers import save_setting
from tests.common.helpers import (
    http_request, initialize_server, start_stravia_server, stop_stravia_server,
    configure_sqlite_upgrade, wait_for_setup_token, wait_until_ready, find_free_port,
)
from tests.common.scale_upgrade_fixture import codec_decode
from tests.common.shared_content_upgrade_fixture import (
    COMPACTION_REMOVED_HISTORY, COMPACTION_STATE, insert_postgres, insert_sqlite, load_fixture,
    native_responses_upstream,
)
from tests.common.observation_contents import (
    assert_summary_has_only_refs, attempt_finishes, input_text, output_text,
)
from tests.e2e.admin.test_credential_protection import discovery_hit, discoveries
from tests.e2e.admin.test_observations import _detail
from tests.e2e.admin.test_reversible_redaction import REFERENCE, SECRET, echo_provider
from tests.e2e.storage.conftest import (
    REPO_ROOT, load_pg_url, make_isolated_schema, postgres_dsn_for_schema, storage_harness_binary,
)
from tests.e2e.storage.test_interaction_continuation import continuation_provider, replay_round

# 原生压缩的 Target 指纹把 Provider 的 base_url 算进了命名空间，fixture 因此固定使用
# COMPACTION_UPSTREAM_PORT；同一时刻只能有一个测试占用它。并行（xdist ``--dist loadgroup``）时
# 用同一个 xdist_group 把本文件的用例串行到同一个 worker 上。
pytestmark = [pytest.mark.e2e, pytest.mark.storage, pytest.mark.xdist_group("shared-content-upgrade-fixed-port")]

FOLLOW_UP = "Follow-up question asked after the upgrade."
BACKENDS = pytest.mark.parametrize("backend", ["sqlite", "postgres"], ids=["sqlite", "postgres"])


@pytest.fixture(scope="module")
def fixture() -> dict[str, Any]:
    return load_fixture()


@contextmanager
def upgraded_server(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str,
    fixture: dict[str, Any], pg_upgrade,
) -> Iterator[dict[str, Any]]:
    with migrated_server(stravia_binary, storage_runtime, tmp_path, backend, fixture, pg_upgrade) as env:
        with ExitStack() as stack:
            env["received"] = attach_upstreams(env, fixture["expectations"], stack)
            yield env


@contextmanager
def migrated_server(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str,
    fixture: dict[str, Any], pg_upgrade,
) -> Iterator[dict[str, Any]]:
    """先在 0036 写入录制数据，再运行后续迁移，最后启动新服务端。"""
    process = None
    logs: list[str] = []
    database: dict[str, Any] = {"backend": "sqlite"}
    prepare_env = os.environ.copy()
    prepare_env["STRAVIA_STORAGE_USAGE_UPGRADE_FIXTURE"] = "shared-content-history"
    prepare_env["STRAVIA_STORAGE_BACKEND"] = backend
    try:
        if backend == "postgres":
            source, migrate = pg_upgrade
            prepare_env["STRAVIA_STORAGE_PG_URL"] = source
        else:
            configure_sqlite_upgrade(tmp_path)
            sqlite_path = tmp_path / "db" / "gateway.db"
            sqlite_path.parent.mkdir(parents=True)
            prepare_env["STRAVIA_STORAGE_SQLITE_PATH"] = str(sqlite_path)
        prepared = subprocess.run(
            [str(storage_harness_binary())], env=prepare_env, cwd=REPO_ROOT,
            text=True, encoding="utf-8", capture_output=True, check=False, timeout=120,
        )
        assert prepared.returncode == 0, (prepared.stdout, prepared.stderr)
        assert "usage_upgrade_fixture=shared-content-history" in prepared.stdout

        now_ms = int(time.time() * 1000)
        if backend == "postgres":
            insert_postgres(source, fixture, now_ms)
            database = migrate()
        else:
            insert_sqlite(sqlite_path, fixture, now_ms)

        base = f"http://127.0.0.1:{find_free_port()}"
        args = ["--data-dir", str(tmp_path), "--host", "127.0.0.1",
                "--port", base.rsplit(":", 1)[1], *storage_runtime["server_args"](backend)]
        process, logs = start_stravia_server(stravia_binary=stravia_binary, args=args)
        wait_until_ready(f"{base}/api/v1/auth/state")
        try:
            session = initialize_server(base, wait_for_setup_token(logs, process), database)
        except AssertionError as error:
            stop_stravia_server(process, logs)
            raise AssertionError(f"{error}\n" + "\n".join(logs[-40:])) from error
        env: dict[str, Any] = {"admin": base, "proxy": base, "auth": session.auth_headers(), "data_dir": tmp_path,
                               "backend": backend, "now_ms": now_ms, "database": database}
        yield env
    finally:
        if process is not None:
            stop_stravia_server(process, logs)


def repoint_provider(env: dict[str, Any], name: str, upstream: str) -> None:
    """录制库里的 Provider 指向已不存在的 mock 端口：改为本次测试的上游，其余配置与 id 保持升级后原样。"""
    status, body = http_request("GET", f"{env['admin']}/api/v1/providers", headers=env["auth"])
    assert status == 200, body
    provider = next(item for item in body["data"]["items"] if item["name"] == name)
    status, body = http_request(
        "PATCH", f"{env['admin']}/api/v1/providers/{provider['id']}", payload={"base_url": upstream},
        headers=env["auth"],
    )
    assert status == 200, body


def attach_upstreams(env: dict[str, Any], expectations: dict[str, Any], stack: ExitStack) -> dict[str, list[dict[str, Any]]]:
    """每个录制场景的上游换成本次测试的 mock，收集上游实际收到的请求。"""
    received: dict[str, list[dict[str, Any]]] = {}
    for scenario, protocol, provider in (
        ("gemini", "google-gemini", "fixture-gemini-provider"),
        ("openai", "openai-compatible", "fixture-openai-provider"),
    ):
        upstream, received[scenario] = stack.enter_context(continuation_provider(protocol))
        repoint_provider(env, provider, upstream)
    upstream, received["redaction"] = stack.enter_context(echo_provider())
    repoint_provider(env, "fixture-redaction-provider", upstream)
    # 原生压缩绑定了录制时的 base_url（固定端口），不改写 Provider。
    _, received["compaction"] = stack.enter_context(native_responses_upstream())
    return received


def continue_conversation(env: dict[str, Any], spec: dict[str, Any], scenario: str) -> dict[str, Any]:
    """向新服务端续接旧会话，返回上游实际收到的请求体。"""
    received = env["received"][scenario]
    before = len(received)
    history = [*spec["history"], {"role": "user", "content": FOLLOW_UP}]
    replay_round(env, spec["key"], spec["model"], history, False)
    assert len(received) == before + 1, "exactly one upstream request per continuation"
    return received[-1]


def restored(env: dict[str, Any], key: str, model: str, text: str) -> str:
    status, body = http_request(
        "POST", f"{env['proxy']}/v1/chat/completions",
        payload={"model": model, "messages": [{"role": "user", "content": text}]},
        headers={"authorization": f"Bearer {key}"}, timeout=15.0,
    )
    assert status == 200, body
    return body["choices"][0]["message"]["content"]


def marker_signature_reaches_upstream(env: dict[str, Any], spec: dict[str, Any], marker: dict[str, str]) -> bool:
    """客户端回放含该 Marker 的推理项：上游 Gemini 请求里能否还原出受保护签名。"""
    received = env["received"]["gemini"]
    history = [
        {"role": "user", "content": f"marker probe {marker['reference']}"},
        {"type": "reasoning", "summary": [],
         "content": [{"type": "reasoning_text", "text": f"<!--sh:{marker['reference']}-->\n"}]},
        {"type": "function_call", "call_id": "probe", "name": "local_probe", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "probe", "output": "ok"},
    ]
    before = len(received)
    replay_round(env, spec["key"], spec["model"], history, False)
    assert len(received) == before + 1
    return marker["signature"] in json.dumps(received[-1])


def gemini_content_parts(body: dict[str, Any]) -> list[dict[str, Any]]:
    """Ignore only grouping of consecutive user function responses, not their order or contents."""
    contents = []
    for content in body["contents"]:
        parts = content.get("parts", [])
        if (set(content) == {"role", "parts"} and content["role"] == "user" and parts
                and all("functionResponse" in part for part in parts)):
            contents.extend({"role": "user", "parts": [part]} for part in parts)
        else:
            contents.append(content)
    return contents


def _is_empty_thought_signature_carrier(part: dict[str, Any]) -> bool:
    return (
        set(part) == {"text", "thought", "thoughtSignature"}
        and part["text"] == ""
        and part["thought"] is True
        and isinstance(part["thoughtSignature"], str)
    )


def expected_gemini_content_parts(body: dict[str, Any]) -> list[dict[str, Any]]:
    """将录制于连续 model 合并之前的旧 fixture 期望投影到当前 Gemini wire 形态。

    编码器会把同一轮连续的 `role: model` 合并为单个 content；对实际请求 `actual`
    不做此合并，以确保实际输出严格满足新 wire 契约。
    """
    merged: list[dict[str, Any]] = []
    for content in gemini_content_parts(body):
        if (
            merged
            and set(content) == {"role", "parts"}
            and set(merged[-1]) == {"role", "parts"}
            and content["role"] == "model"
            and merged[-1]["role"] == "model"
        ):
            merged[-1]["parts"].extend(dict(part) for part in content["parts"])
        elif content.get("role") == "model":
            merged.append({**content, "parts": [dict(part) for part in content.get("parts", [])]})
        else:
            merged.append(content)

    for content in merged:
        if content.get("role") != "model":
            continue
        parts = content.get("parts", [])
        # 旧 fixture 的 authority 不含供应商/通道，升级后按签发域规则仅回放可读部分。
        content["parts"] = [
            {k: v for k, v in part.items() if k != "thoughtSignature"}
            for part in parts
            if not _is_empty_thought_signature_carrier(part)
        ]
    return merged


def assert_swept_markers(env: dict[str, Any], fixture: dict[str, Any]) -> None:
    markers = fixture["expectations"]["synthetic"]["markers"]
    variants = {marker["reference"]: variant for variant, marker in markers.items()}
    # LEFT JOIN 保证丢失正文的过期行也会被发现，不能把断链误判为回收。
    database = env["database"]
    timestamps = ("(extract(epoch FROM m.published_at)*1000)::bigint, "
                  "(extract(epoch FROM m.pending_until)*1000)::bigint"
                  if database["backend"] == "postgres" else "m.published_at, m.pending_until")
    query = f"""SELECT m.reference, {timestamps}, m.segment_payload,
                      r.ordinal, c.format, c.body
               FROM history_markers m
               LEFT JOIN history_marker_contents r ON r.reference = m.reference
               LEFT JOIN contents c ON c.id = r.content_id
               WHERE m.reference """
    if database["backend"] == "postgres":
        import psycopg

        with psycopg.connect(database["url"]) as conn:
            rows = conn.execute(query + "= ANY(%s)", (list(variants),)).fetchall()
    else:
        import sqlite3

        placeholders = ",".join("?" for _ in variants)
        with closing(sqlite3.connect(env["data_dir"] / "db" / "gateway.db")) as conn:
            rows = conn.execute(query + f"IN ({placeholders})", tuple(variants)).fetchall()

    assert sorted(variants[row[0]] for row in rows) == ["pending_live", "renewed"]
    table = fixture["tables"]["history_markers"]
    records = (dict(zip(table["columns"], values, strict=True)) for values in table["rows"])
    legacy = {row["reference"]: row for row in records if row["reference"] in variants}
    delta = env["now_ms"] - fixture["recorded_at"]
    window = int(fixture["settings"]["log_retention_days"]) * 86_400_000
    for reference, published, pending, envelope, ordinal, format_id, body in rows:
        old = legacy[reference]
        variant = variants[reference]
        expiry = old["expires_at"] + delta
        if variant == "pending_live":
            assert (published, pending) == (None, expiry)
        else:
            # 原发布窗口已经结束，0039 必须把发布时刻推到恰好覆盖旧续期期限的位置。
            original = old["published_at"] + delta
            assert original + window < env["now_ms"] < expiry
            assert (published, pending) == (expiry - window, None)

        descriptor = json.loads(codec_decode(envelope))
        assert descriptor["slots"] == [["/block/thinking", ordinal, "t"]]
        assert (ordinal, format_id) == (0, 0)
        segment = descriptor["data"]
        assert segment["block"]["thinking"] is None
        segment["block"]["thinking"] = codec_decode(body).decode()
        assert segment == json.loads(old["segment_payload"]), variant


def assert_turn_content_and_markers(env: dict[str, Any], fixture: dict[str, Any]) -> None:
    """Turn 内容与 Marker 回放：保留可读内容、工具结果和顺序；旧签发域指纹不匹配时不回放受保护签名。"""
    expectations = fixture["expectations"]
    for scenario in ("gemini", "openai"):
        spec = expectations[scenario]
        actual = continue_conversation(env, spec, scenario)
        expected = spec["follow_up_upstream"]
        if scenario == "gemini":
            assert {k: v for k, v in actual.items() if k != "contents"} == {
                k: v for k, v in expected.items() if k != "contents"
            }
            assert gemini_content_parts(actual) == expected_gemini_content_parts(expected), scenario
            gemini = json.dumps(actual)
        else:
            assert actual == expected, scenario
    # 6000 字符的长问题和嵌套工具结果仍在续接请求里还原；旧签发域指纹失效的签名不再出站。
    assert expectations["gemini"]["question"] in gemini
    assert "synthetic-protected-" not in gemini and "nested synthetic result 1-0" in gemini


def assert_dependency_resolution(env: dict[str, Any], fixture: dict[str, Any]) -> None:
    """映射按 0053 的创建时间初始化检出时间；Marker 仍按其发布状态与保留期回收，但旧签发域签名不再出站。"""
    expectations = fixture["expectations"]
    synthetic = expectations["synthetic"]
    # 四个映射均在录制前五分钟创建；旧 expires_at 已不再决定已发布映射的寿命。
    resolvable = {"pending_live": True, "pending_expired": False, "renewed": True, "lapsed": True}
    redaction = expectations["redaction"]
    for variant, expected in resolvable.items():
        mapping = synthetic["mappings"][variant]
        content = restored(env, redaction["key"], redaction["model"], f"x {mapping['reference']}")
        assert content == (f"x {mapping['plaintext']}" if expected else f"x {mapping['reference']}"), variant
    gemini = expectations["gemini"]
    # 旧 fixture 的 authority 不含供应商/通道（且克隆行 issued 未重算），均不得把签名发往上游。
    for variant in ("pending_live", "pending_expired", "renewed", "lapsed"):
        assert marker_signature_reaches_upstream(env, gemini, synthetic["markers"][variant]) is False, variant


def assert_mapping_and_hit_detail(env: dict[str, Any], fixture: dict[str, Any]) -> None:
    """已录制的映射：复用同一引用；缺少 finalize 收据的旧库命中详情按收紧策略 fail-closed。"""
    redaction = fixture["expectations"]["redaction"]
    content = restored(env, redaction["key"], redaction["model"], f"Again {SECRET} please.")
    assert content == f"Again {SECRET} please."
    any_reference = re.compile(rf"(?:{REFERENCE.pattern}|<!--sr:[a-z]{{28}}-->)")
    reference = any_reference.search(
        json.dumps(env["received"]["redaction"][-1]["body"], ensure_ascii=False)
    )
    assert reference is not None and reference.group() == redaction["reference"], (
        "the upgraded mapping must be reused for the same plaintext"
    )
    items = discoveries(env, limit=100)["items"]
    created = [item for item in items if item["api_key_name"] == f"{redaction['model']}-key"]
    assert created, items
    # 旧库在引入 credential_publication_finished 不可变收据之前录制，无收据时按 c2960aca7 策略 fail-closed，
    # 不在缺少完整覆盖证明时暴露正文或明文。
    revealed = discovery_hit(env, created[-1]["id"], reveal=True)
    assert revealed["state"] == "unavailable" and revealed["reason"] == "missing", revealed
    assert SECRET not in json.dumps(revealed)


def converted_kinds(old_kinds: list[str]) -> list[str]:
    """旧库逐行事件在升级后的预期事件种类（顺序无关，按多重集比较）。

    - ``input_preview_recorded`` 改名 ``user_input_recorded``；
    - 每个 Model Turn 的首个 ``target_attempt_started`` 并入 ``model_turn_started``；
    - 每个 Model Turn 的最后一个 ``target_attempt_finished`` 并入 ``model_turn_finished``
      （被取代的中间 attempt 保留各自的行）；
    - ``client_tool_result`` 旧库每条结果一行，升级逐行转换为只含一条结果的批（不跨行合并）。
    """
    out: list[str] = []
    turn: list[str] = []
    in_turn = False
    for kind in old_kinds:
        if kind == "model_turn_started":
            in_turn, turn = True, []
        if in_turn and kind not in ("model_turn_started", "model_turn_finished"):
            turn.append(kind)
        if kind == "model_turn_finished":
            starts = [i for i, item in enumerate(turn) if item == "target_attempt_started"]
            finishes = [i for i, item in enumerate(turn) if item == "target_attempt_finished"]
            drop = {starts[0], finishes[-1]} if starts and finishes else set()
            out.extend(item for i, item in enumerate(turn) if i not in drop)
            in_turn = False
        if not in_turn or kind in ("model_turn_started", "model_turn_finished"):
            out.append(kind)
    out = ["user_input_recorded" if kind == "input_preview_recorded" else kind for kind in out]
    return out


def assert_observation_converted(env: dict[str, Any], fixture: dict[str, Any]) -> None:
    """旧库的 Observation 经升级后在管理面读到的时间线、批量工具结果与全文。"""
    problems: list[str] = []

    def masked(text: str) -> str:
        # 旧预览里是明文凭据；管理面按当前有效映射把它遮蔽为 ***（占位符原样保留）。
        return re.sub(r"ghp_[A-Za-z0-9]{36}", "***", text)

    for interaction_id, expected in fixture["expectations"]["observation"].items():
        detail = _detail(env, interaction_id)
        try:
            assert_summary_has_only_refs(detail["interaction"])
            # 旧的 4096 字符截断预览升级后原样保留：没有可恢复的更长正文，也不凭空补全。
            assert detail["input_text"] == masked(expected["input_preview"]), interaction_id
            assert input_text(env, detail["interaction"]) == masked(expected["input_preview"])
            # 详情的 output_text 是整条 Interaction 的可见输出，与旧 visible_tail 同口径；
            # 摘要按顺序引用全部可见块，因此展开后与详情可见输出内容一致（块间统一以空行分隔）。
            tail = masked(expected["visible_tail"]).strip()
            summary_output = output_text(env, detail["interaction"]).strip()
            assert detail["output_text"].strip() == tail, (interaction_id, detail["output_text"], tail)
            assert bool(summary_output) == bool(tail), interaction_id
            assert re.sub(r"\s+", "", summary_output) == re.sub(r"\s+", "", tail), (
                interaction_id,
                summary_output,
                tail,
            )
        except AssertionError as error:
            problems.append(f"{interaction_id}: {error!r}"[:900])

        runs = {run["id"]: run for run in detail["runs"]}
        assert set(runs) == set(expected["runs"]), interaction_id
        for run_id, spec in expected["runs"].items():
            try:
                events = sorted(runs[run_id]["events"], key=lambda event: event["sequence"])
                kinds = [event["kind"] for event in events]
                want = converted_kinds(spec["kinds"])
                # 启动时的对账会把仍在等待客户端的 Run 再记一次 run_state_changed，其余种类必须与旧库逐一对应。
                assert [k for k in sorted(kinds) if k != "run_state_changed"] == [
                    k for k in sorted(want) if k != "run_state_changed"], (run_id, " ".join(kinds), " ".join(want))
                assert kinds.count("run_state_changed") >= want.count("run_state_changed"), (run_id, kinds)
                assert not {"input_preview_recorded", "usage_confirmed"} & set(kinds)
                if "model_turn_started" in kinds:
                    assert kinds.index("model_turn_started") < kinds.index("model_turn_finished")
                # 合并后的结束行带最后一个 attempt。
                finishes = [event for event in events if event["kind"] == "model_turn_finished"]
                assert all(event["payload"].get("attempt") for event in finishes), (run_id, finishes)
                starts = [event for event in events if event["kind"] == "model_turn_started"]
                assert all(event["payload"].get("attempt") for event in starts), (run_id, starts)
                # failover：被取代的 attempt 保留各自的结束行，最后一个 attempt 的结束并入 model_turn_finished。
                recorded = [{"status": a["status"], "error_code": a.get("error_code")} for a in attempt_finishes(events)]
                assert recorded == spec.get("attempts", recorded), (run_id, recorded, spec.get("attempts"))
                if len(spec.get("attempts", [])) > 1:
                    standalone = [e for e in events if e["kind"] == "target_attempt_finished"]
                    assert len(standalone) == len(spec["attempts"]) - 1, (run_id, [e["kind"] for e in events])
                batches = [event for event in events if event["kind"] == "client_tool_result"]
                expected_results = spec["tool_results"]
                if expected_results:
                    # 升级只逐行转换，不跨行合并：每条旧结果仍是一行、一条结果的批。
                    assert all(len(batch["payload"]["results"]) == 1 for batch in batches), (run_id, batches)
                    assert [batch["payload"]["results"][0] for batch in batches] == expected_results, run_id
                else:
                    assert not batches
                texts = [
                    {"kind": event["kind"], "text": event["payload"]["text"], "block_id": event["payload"]["block_id"]}
                    for event in events if event["kind"] in ("model_thinking", "client_visible_content")
                ]
                assert texts == [{**item, "text": masked(item["text"])} for item in spec["texts"]], (run_id, texts)
            except AssertionError as error:
                problems.append(f"{interaction_id}/{run_id}: {error!r}"[:900])
    # 汇总所有 Run 的差异一次性报告，避免第一处差异掩盖其余转换问题。
    assert not problems, "\n".join(problems)


def assert_error_details_survive(env: dict[str, Any], fixture: dict[str, Any]) -> None:
    """升级前最终失败的请求：客户端错误与上游错误的列表、详情仍给出旧服务端记录的错误对象与归属。"""
    spec = fixture["expectations"]["upstream_failure"]
    now = int(time.time() * 1000)
    window = f"start_at={now - 3_600_000}&end_at={now + 60_000}&limit=100"

    def fetch(path: str) -> Any:
        status, body = http_request("GET", f"{env['admin']}/api/v1/observations/{path}", headers=env["auth"])
        assert status == 200, (path, body)
        return body["data"]

    client = spec["client_error"]
    listed = [item for item in fetch(f"client-errors?{window}&type=failed")["items"] if item["id"] == client["id"]]
    assert len(listed) == 1, client["id"]
    assert listed[0]["error"] == client["error"] and listed[0]["model"] == client["model"]
    request = fetch(f"client-errors/{client['kind']}/{client['id']}")["request"]
    assert request["error"] == client["detail_error"] and request["type"] == client["type"]

    upstream = spec["upstream_error"]
    listed = [item for item in fetch(f"upstream-errors?{window}")["items"] if item["id"] == upstream["id"]]
    assert len(listed) == 1, upstream["id"]
    assert {key: listed[0][key] for key in (
        "outcome", "error", "provider_id", "provider_name", "upstream_model", "model", "api_key_name",
    )} == {key: upstream[key] for key in (
        "outcome", "error", "provider_id", "provider_name", "upstream_model", "model", "api_key_name",
    )}
    detail = fetch(f"upstream-errors/{upstream['id']}")
    assert detail["error"]["id"] == upstream["id"] and detail["error"]["error"] == upstream["error"]
    assert [attempt["status"] for attempt in detail["attempts"]] == upstream["detail_attempt_statuses"]


def assert_native_compaction_survives(env: dict[str, Any], fixture: dict[str, Any]) -> None:
    compaction = fixture["expectations"]["compaction"]
    status, continued = http_request(
        "POST", f"{env['proxy']}/v1/responses",
        payload={"model": compaction["model"], "input": [*compaction["window"], {"role": "user", "content": FOLLOW_UP}]},
        headers={"authorization": f"Bearer {compaction['key']}"},
    )
    assert status == 200, continued
    assert continued["output"][0]["content"][0]["text"] == "continued from compacted window"
    upstream_input = json.dumps(env["received"]["compaction"][-1]["body"]["input"])
    assert COMPACTION_STATE["encrypted_content"] in upstream_input
    assert COMPACTION_REMOVED_HISTORY not in upstream_input


def assert_api_key_injections_converted(env: dict[str, Any]) -> None:
    """Legacy item flags must not disable inherited features or change the master switch."""
    status, body = http_request("GET", f"{env['admin']}/api/v1/projects", headers=env["auth"])
    assert status == 200, body
    default, = [item for item in body["data"]["items"] if item["is_default"]]
    assert default["allow_all_models"] is True and default["feature_overrides"] == {}, default
    status, body = http_request("GET", f"{env['admin']}/api/v1/api-keys", headers=env["auth"])
    assert status == 200, body
    keys = {item["name"]: item for item in body["data"]["items"]}
    for key in keys.values():
        assert key["ownership"] == "shared" and key["owner_user_id"] is None
        assert key["history_recall_enabled"] is False, key
    status, quota = http_request("GET", f"{env['admin']}/api/v1/user-quota/spend", headers=env["auth"])
    assert status == 200 and quota["data"]["spend_limit"] is None
    assert quota["data"]["spend"]["spent"] == "0"
    for suffix in (
        "none", "web", "understanding", "generation", "web-understanding", "web-generation",
        "understanding-generation", "all-disabled", "all-enabled",
    ):
        key = keys[f"upgrade-injection-{suffix}"]
        assert key["transparent_injection_enabled"] is (suffix != "all-disabled"), key
        assert key["project_id"] == default["id"], key
        assert "transparent_injections" not in key and "mcp_access_enabled" not in key, key


@BACKENDS
def test_upgrade_keeps_turn_content_markers_mappings_and_compactions(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str,
    fixture: dict[str, Any], pg_upgrade,
) -> None:
    with upgraded_server(stravia_binary, storage_runtime, tmp_path, backend, fixture, pg_upgrade) as env:
        status, body = http_request("GET", f"{env['admin']}/api/v1/settings/log_retention_days", headers=env["auth"])
        assert status == 200 and str(body["data"]["setting"]["value"]) == fixture["settings"]["log_retention_days"], body
        assert_api_key_injections_converted(env)
        # 先读升级后的原始时间线：随后的续接请求会给同一 Interaction 追加新 Run。
        assert_observation_converted(env, fixture)
        assert_error_details_survive(env, fixture)
        assert_turn_content_and_markers(env, fixture)
        assert_dependency_resolution(env, fixture)
        assert_mapping_and_hit_detail(env, fixture)
        assert_native_compaction_survives(env, fixture)


@BACKENDS
def test_upgrade_does_not_shorten_dependency_expiry_across_retention_sweep(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str,
    fixture: dict[str, Any], pg_upgrade,
) -> None:
    """清扫保留续期 Marker，回收过期 Marker，并遵循 0053 的映射寿命。"""
    with upgraded_server(stravia_binary, storage_runtime, tmp_path, backend, fixture, pg_upgrade) as env:
        status, body = save_setting(f"{env['admin']}/api/v1/settings/log_retention_days", int(fixture["settings"]["log_retention_days"]), env["auth"])
        # 保存设置会 await sweep_history；不依赖启动清扫进度，也不让回放请求改变引用。
        assert status == 200 and body["data"]["setting"] == {
            "key": "log_retention_days", "value": int(fixture["settings"]["log_retention_days"]),
        }, body
        assert_swept_markers(env, fixture)
        assert_dependency_resolution(env, fixture)


def test_postgres_insert_fixture_advances_serial_sequences_regardless_of_plan_order() -> None:
    """隔离 schema 下推进序列不得因优化器先评估跨 schema 表名而触发 UndefinedTable。"""
    import psycopg

    pg_url = load_pg_url()
    assert pg_url, "PostgreSQL regression test requires DB_URL"
    schema = make_isolated_schema("stravia_shared_content_seq")
    with psycopg.connect(pg_url, autocommit=True) as admin:
        admin.execute(f'CREATE SCHEMA "{schema}"')
    try:
        schema_dsn = postgres_dsn_for_schema(pg_url, schema)
        with psycopg.connect(schema_dsn) as conn:
            conn.execute("CREATE TABLE settings (name TEXT PRIMARY KEY, value TEXT)")
            conn.execute("CREATE SEQUENCE observation_event_sequence")
            conn.execute("CREATE TABLE observation_events (sequence BIGINT PRIMARY KEY)")
            conn.execute("CREATE TABLE turn_scopes (id BIGSERIAL PRIMARY KEY, principal TEXT NOT NULL)")
            conn.execute("CREATE TABLE empty_serial (id BIGSERIAL PRIMARY KEY, label TEXT NOT NULL)")
            conn.execute(
                "CREATE TABLE identity_items ("
                "id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, label TEXT NOT NULL)"
            )
            conn.commit()

        mini_fixture = {
            "schema_version": 36,
            "recorded_at": 1000,
            "order": ["observation_events", "turn_scopes", "identity_items"],
            "time_columns": {"observation_events": [], "turn_scopes": [], "identity_items": []},
            "tables": {
                "observation_events": {"columns": ["sequence"], "rows": [[7]]},
                "turn_scopes": {"columns": ["id", "principal"], "rows": [[42, "p1"]]},
                "identity_items": {"columns": ["id", "label"], "rows": [[9, "i1"]]},
            },
            "settings": {"log_retention_days": "30", "reversible_redaction_enabled": "true"},
        }
        # 强制顺序连接路径（pg_class ⋈ pg_attribute 先于 pg_namespace），复现 CI 优化器下推场景。
        forced_opts = urllib.parse.quote(
            f"-csearch_path={schema} -cenable_indexscan=off -cenable_bitmapscan=off",
            safe="",
        )
        separator = "&" if "?" in pg_url else "?"
        insert_postgres(f"{pg_url}{separator}options={forced_opts}", mini_fixture, 2000)

        with psycopg.connect(schema_dsn) as conn:
            next_scope_id = conn.execute(
                "INSERT INTO turn_scopes (principal) VALUES ('p2') RETURNING id"
            ).fetchone()[0]
            first_empty_id = conn.execute(
                "INSERT INTO empty_serial (label) VALUES ('first') RETURNING id"
            ).fetchone()[0]
            next_identity_id = conn.execute(
                "INSERT INTO identity_items (label) VALUES ('i2') RETURNING id"
            ).fetchone()[0]
            next_event_seq = conn.execute("SELECT nextval('observation_event_sequence')").fetchone()[0]
            assert next_scope_id == 43
            assert first_empty_id == 1
            assert next_identity_id == 10
            assert next_event_seq == 8
    finally:
        with psycopg.connect(pg_url, autocommit=True) as admin:
            admin.execute(f'DROP SCHEMA IF EXISTS "{schema}" CASCADE')
