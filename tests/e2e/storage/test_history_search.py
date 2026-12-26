"""历史检索 HTTP E2E（SQLite 与 PostgreSQL）：真实 Server、真实后台索引、loopback 假上游。

只通过代理请求与假上游收到的工具结果观察行为：多轮对话检索后按 ``path:L-M`` 回读、链路范围、
发起检索的 Interaction 不出现在结果中、同项目跨 Key 读取、跨项目隔离、清除历史记录，以及升级前无项目历史的隔离。
"""

from __future__ import annotations

import json
import re
import sqlite3
import threading
import uuid
from contextlib import closing, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Iterator

import pytest

from tests.common.helpers import (
    WebSession,
    create_scoped_project,
    find_free_port,
    http_request,
    initialize_server,
    start_stravia_server,
    stop_stravia_server,
    wait_for_setup_token,
    wait_until_ready,
)
from tests.e2e.admin.test_observations import (
    _create_route,
    _finished_detail,
    _proxy,
    _route_interactions,
    _wait_for,
)

pytestmark = [pytest.mark.e2e, pytest.mark.storage]
BACKENDS = pytest.mark.parametrize("backend", ["sqlite", "postgres"], ids=["sqlite", "postgres"])

ROOT = "stravia://history/"
ANSWER = "The earlier conversation has been answered."
NO_HITS = "No hits does not mean"
# 检索结果中每轮一行、每个命中一行（设计文档 §5.6）。
INTERACTION_LINE = re.compile(r"^\d+\. (" + re.escape(ROOT) + r"[A-Za-z0-9_-]+/[A-Za-z0-9_-]+) · ", re.M)
HIT_LINE = re.compile(r"^  (" + re.escape(ROOT) + r"\S+:\d+-\d+) · (user|assistant|tool call) · (.*)$", re.M)
LOOKUP_TOOL = {
    "type": "function",
    "function": {"name": "lookup", "description": "Look up a record.",
                 "parameters": {"type": "object", "properties": {}}},
}


class SearchUpstream(ThreadingHTTPServer):
    """Chat Completions 假上游：按首条用户输入选择脚本，依次发出工具调用，最后回答。

    脚本步骤为 ``{"read": <StraviaRead 参数>}`` 或 ``{"client": <工具名>}``；读取参数中的
    ``path == "{hit}"`` 取上一个检索结果里的第一个命中路径。每次最终回答时记录该轮请求中的全部工具结果。
    """

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), _SearchHandler)
        self.lock = threading.Lock()
        self.scripts: dict[str, list[dict[str, Any]]] = {}
        self.answers: dict[str, str] = {}
        self.results: dict[str, list[str]] = {}

    @property
    def base_url(self) -> str:
        host, port = self.server_address
        return f"http://{host}:{port}"

    def script(self, prompt: str, steps: list[dict[str, Any]], answer: str = ANSWER) -> None:
        with self.lock:
            self.scripts[prompt] = steps
            self.answers[prompt] = answer

    def respond(self, body: dict[str, Any]) -> tuple[dict[str, Any], str]:
        messages = body.get("messages", [])
        prompt = next((m.get("content", "") for m in messages if m.get("role") == "user"), "")
        results = [str(m.get("content", "")) for m in messages if m.get("role") == "tool"]
        with self.lock:
            steps = self.scripts.get(prompt, [])
            answer = self.answers.get(prompt, ANSWER)
            if len(results) >= len(steps):
                self.results[prompt] = results
        if len(results) >= len(steps):
            return {"role": "assistant", "content": answer}, "stop"
        step = steps[len(results)]
        if "client" in step:
            name, arguments = step["client"], {}
        else:
            name, arguments = "StraviaRead", dict(step["read"])
            if arguments.get("path") == "{hit}":
                arguments["path"] = hit_paths(json.loads(results[-1]))[0]
        call = {"id": f"call_{name}_{len(results)}", "type": "function",
                "function": {"name": name, "arguments": json.dumps(arguments)}}
        return {"role": "assistant", "content": None, "tool_calls": [call]}, "tool_calls"


class _SearchHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args: Any) -> None:
        return

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("content-length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        if self.path.split("?", 1)[0] != "/v1/chat/completions":
            self._send(404, "application/json", json.dumps({"error": "not found"}).encode())
            return
        server = self.server
        assert isinstance(server, SearchUpstream)
        message, finish = server.respond(body)
        model = str(body.get("model", "mock"))
        usage = {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        if body.get("stream"):
            delta = dict(message)
            if "tool_calls" in delta:
                delta["tool_calls"] = [{"index": 0, **delta["tool_calls"][0]}]
            chunks = [
                {"id": "chatcmpl-search", "object": "chat.completion.chunk", "model": model,
                 "choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
                {"id": "chatcmpl-search", "object": "chat.completion.chunk", "model": model,
                 "choices": [{"index": 0, "delta": {}, "finish_reason": finish}], "usage": usage},
            ]
            payload = b"".join(f"data: {json.dumps(chunk)}\n\n".encode() for chunk in chunks)
            self._send(200, "text/event-stream", payload + b"data: [DONE]\n\n")
        else:
            self._send(200, "application/json", json.dumps({
                "id": "chatcmpl-search", "object": "chat.completion", "model": model,
                "choices": [{"index": 0, "message": message, "finish_reason": finish}], "usage": usage,
            }).encode())

    def _send(self, status: int, content_type: str, payload: bytes) -> None:
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(payload)))
        self.send_header("connection", "close")
        self.end_headers()
        self.wfile.write(payload)
        self.wfile.flush()


@contextmanager
def search_upstream() -> Iterator[SearchUpstream]:
    upstream = SearchUpstream()
    thread = threading.Thread(target=upstream.serve_forever, daemon=True)
    thread.start()
    try:
        yield upstream
    finally:
        upstream.shutdown()
        upstream.server_close()
        thread.join(timeout=5)


class HistoryServer:
    """一套隔离 Server；PostgreSQL 使用独立 schema 与隔离 Redis。支持停机后在同一份数据上重启。"""

    def __init__(self, stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str) -> None:
        self.binary = stravia_binary
        self.backend = backend
        self.data_dir = tmp_path
        self.base = f"http://127.0.0.1:{find_free_port()}"
        self.args = ["--data-dir", str(tmp_path), "--host", "127.0.0.1",
                     "--port", self.base.rsplit(":", 1)[1], *storage_runtime["server_args"](backend)]
        self.process: Any = None
        self.logs: list[str] = []
        self.dsn: str | None = None
        if backend == "postgres":
            pg_url = storage_runtime["pg_url"]
            if not pg_url:
                pytest.fail("PostgreSQL history search E2E requires isolated DB_URL", pytrace=False)
            self.schema = storage_runtime["make_isolated_schema"]("stravia_history_search")
            storage_runtime["run_schema_action"]("create", pg_url=pg_url, schema=self.schema)
            self.dsn = storage_runtime["postgres_dsn_for_schema"](pg_url, self.schema)

    def start(self) -> None:
        self.process, self.logs = start_stravia_server(stravia_binary=self.binary, args=self.args)
        wait_until_ready(f"{self.base}/api/v1/auth/state")

    def stop(self) -> None:
        if self.process is not None:
            stop_stravia_server(self.process, self.logs)
            self.process = None


@contextmanager
def history_server(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str, upstream: SearchUpstream,
) -> Iterator[tuple[HistoryServer, dict[str, Any]]]:
    server = HistoryServer(stravia_binary, storage_runtime, tmp_path, backend)
    try:
        server.start()
        database = {"backend": "postgres", "url": server.dsn} if server.dsn else {"backend": "sqlite"}
        session = initialize_server(server.base, wait_for_setup_token(server.logs, server.process), database)
        yield server, {"admin": server.base, "proxy": server.base, "auth": session.auth_headers(),
                       "mock": upstream.base_url}
    finally:
        server.stop()
        if server.dsn is not None:
            storage_runtime["run_schema_action"]("drop", pg_url=storage_runtime["pg_url"], schema=server.schema)


def hit_paths(page: dict[str, Any]) -> list[str]:
    return [match.group(1) for match in HIT_LINE.finditer(page["content"])]


def interaction_paths(page: dict[str, Any]) -> list[str]:
    return INTERACTION_LINE.findall(page["content"])


def history_key(env: dict[str, Any], project: str, name: str) -> str:
    status, body = http_request("POST", f"{env['admin']}/api/v1/api-keys", payload={
        "name": name, "project_id": project, "transparent_injection_enabled": True, "history_recall_enabled": True,
    }, headers=env["auth"])
    assert status == 200, body
    return body["data"]["key"]


def turn(
    upstream: SearchUpstream, env: dict[str, Any], key: str, model: str, messages: list[dict[str, Any]],
    steps: list[dict[str, Any]] | None = None, *, answer: str = ANSWER, tools: list[dict[str, Any]] | None = None,
) -> tuple[dict[str, Any], list[str]]:
    """发送一轮请求；返回客户端收到的消息与假上游在最终回答前收到的工具结果。"""
    prompt = next(m["content"] for m in messages if m["role"] == "user")
    upstream.script(prompt, steps or [], answer)
    status, response = _proxy(env, key, model, messages, body_extra={"tools": tools} if tools else None)
    assert status == 200, response
    return response["choices"][0]["message"], upstream.results.get(prompt, [])


def search(
    upstream: SearchUpstream, env: dict[str, Any], key: str, model: str, question: str, path: str = ROOT,
    *, read_hit: bool = False,
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    """用一个不含检索词的新 Interaction 检索，返回检索页与（可选）命中行的读取结果。"""
    steps: list[dict[str, Any]] = [{"read": {"path": path, "body": {"question": question}}}]
    if read_hit:
        steps.append({"read": {"path": "{hit}"}})
    message, results = turn(upstream, env, key, model, [{"role": "user", "content": f"probe {uuid.uuid4().hex}"}], steps)
    assert message["content"] == ANSWER, message
    assert len(results) == len(steps), results
    page = json.loads(results[0])
    assert page["representation"] == "markdown" and page["read_path"] == path, page
    return page, json.loads(results[1]) if read_hit else None


def wait_for_hits(
    upstream: SearchUpstream, env: dict[str, Any], key: str, model: str, question: str, count: int, path: str = ROOT,
) -> dict[str, Any]:
    """后台索引异步追赶：检索到预期轮数为止。"""
    def probe() -> dict[str, Any] | None:
        page, _ = search(upstream, env, key, model, question, path)
        return page if len(interaction_paths(page)) == count else None
    return _wait_for(f"indexed history for {question!r}", probe, timeout=30.0)


def completed(env: dict[str, Any], route: str, count: int) -> list[dict[str, Any]]:
    def probe() -> list[dict[str, Any]] | None:
        items = _route_interactions(env, route)
        done = [item for item in items
                if (detail := _finished_detail(env, item["id"])) and detail["interaction"]["status"] == "completed"]
        return done if len(done) >= count else None
    return _wait_for("persisted history interactions", probe, timeout=20.0)


@BACKENDS
def test_history_search_reads_hits_excludes_issuer_isolates_projects_and_clears(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str,
) -> None:
    tag = uuid.uuid4().hex[:12]
    model = f"history-search-{tag}"
    zebra, cobalt, needle = f"zebra{tag}", f"cobalt{tag}", f"needle{tag}"
    with search_upstream() as upstream, history_server(stravia_binary, storage_runtime, tmp_path, backend, upstream) as (_, env):
        route, _ = _create_route(env, model)
        project = create_scoped_project(env["admin"], env["auth"], [route])
        outside = create_scoped_project(env["admin"], env["auth"], [route])
        owner = history_key(env, project, f"owner-{tag}")
        reader = history_key(env, project, f"reader-{tag}")
        other = history_key(env, outside, f"other-{tag}")

        # 两轮对话在归并窗口内续写，归入同一个 Interaction（ADR-0053），各轮输入都可检索。
        first = [{"role": "user", "content": f"PG 迁移 {zebra} 升级钩子失败"}]
        reply, _ = turn(upstream, env, owner, model, first, answer="Split the backfill into batches.")
        second = [*first, reply, {"role": "user", "content": f"{cobalt} 仍然超时"}]
        turn(upstream, env, owner, model, second)
        completed(env, route, 1)

        page = wait_for_hits(upstream, env, owner, model, f"迁移 {zebra}", 1)
        assert any("Retention" in item for item in page["limitations"]), page
        page, selected = search(upstream, env, owner, model, f"迁移 {zebra}", read_hit=True)
        [transcript] = interaction_paths(page)
        [hit] = HIT_LINE.findall(page["content"])
        assert hit[0].startswith(transcript + ":") and hit[1] == "user", page
        assert "«迁移»" in hit[2] and f"«{zebra}»" in hit[2], page
        assert selected is not None and f"PG 迁移 {zebra} 升级钩子失败" in selected["content"], selected
        first_line = int(hit[0].rsplit(":", 1)[1].split("-")[0])

        chain = transcript.rsplit("/", 1)[0] + "/"
        wait_for_hits(upstream, env, owner, model, cobalt, 1, chain)
        page, selected = search(upstream, env, owner, model, cobalt, chain, read_hit=True)
        assert interaction_paths(page) == [transcript], page
        [later] = HIT_LINE.findall(page["content"])
        assert later[1] == "user" and int(later[0].rsplit(":", 1)[1].split("-")[0]) > first_line, page
        assert selected is not None and f"{cobalt} 仍然超时" in selected["content"], selected

        # 同一个 Interaction 拆成两个 Run：等它被别的轮检索到（已建索引），再在它的续接 Run 中检索。
        issuer = [{"role": "user", "content": f"look up {needle}"}]
        handoff, _ = turn(upstream, env, owner, model, issuer, [{"client": "lookup"}], tools=[LOOKUP_TOOL])
        assert handoff["tool_calls"][0]["function"]["name"] == "lookup", handoff
        [issuer_path] = interaction_paths(wait_for_hits(upstream, env, owner, model, needle, 1))
        resumed = [*issuer, handoff, {"role": "tool", "tool_call_id": handoff["tool_calls"][0]["id"], "content": "record"}]
        message, results = turn(upstream, env, owner, model, resumed,
                                [{"client": "lookup"}, {"read": {"path": ROOT, "body": {"question": needle}}}], tools=[LOOKUP_TOOL])
        assert message["content"] == ANSWER, message
        own = json.loads(results[1])
        assert issuer_path not in own["content"] and not interaction_paths(own), own
        assert any(NO_HITS in item for item in own["limitations"]), own
        # 续接没有新建 Interaction：之后检索仍只命中原来那一轮。
        page, _ = search(upstream, env, owner, model, needle)
        assert interaction_paths(page) == [issuer_path], page

        shared, selected = search(upstream, env, reader, model, f"迁移 {zebra}", read_hit=True)
        assert interaction_paths(shared) == [transcript], shared
        assert selected is not None and f"PG 迁移 {zebra} 升级钩子失败" in selected["content"], selected
        foreign, _ = search(upstream, env, other, model, f"迁移 {zebra}")
        assert not interaction_paths(foreign) and not hit_paths(foreign), foreign
        assert any(NO_HITS in item for item in foreign["limitations"]), foreign

        status, body = http_request("DELETE", f"{env['admin']}/api/v1/observations/history", headers=env["auth"])
        assert status == 200, body
        cleared, _ = search(upstream, env, owner, model, f"迁移 {zebra}")
        assert not interaction_paths(cleared), cleared
        assert any(NO_HITS in item for item in cleared["limitations"]), cleared


def downgrade_to_pre_search_schema(server: HistoryServer) -> None:
    """删除 0051 创建的对象与迁移记录，得到升级前（≤0050）的真实库形态与已有历史。

    迁移历史必须是连续前缀，因此也回退 0052 及以后的迁移。0055 只清理凭据数据，
    该场景不生成凭据映射；0053 会丢弃旧使用时间，所以只允许在映射表为空时重建旧结构；
    0058 会泛化 web_providers 并清理内置本地种子，只允许在 web_providers 为空时重建旧结构；
    0059 仅原地归一化 model_backends.thinking_level_map 中的旧思考控制，不修改表结构；
    0060 将 providers/web_providers 的 use_proxy 迁移为 proxy_mode 并改写代理设置键；
    0061 为 model_backends 增加 config_mode 列并刷新 SQLite 契约触发器；
    0062 为 vendor_atomic_checkpoints / vendor_atomic_lineages 增加分叉跟踪列；
    0063 新增 observation_delivered_markers 叶子表与索引；
    0064 仅原地清理 settings.web_search_config 中的已移除本地搜索字段，不修改表结构；
    0065 幂等升级 PostgreSQL 释放触发器为语句级，SQLite 为空操作；
    0066 为 api_keys 增加 allow_all_models 列并刷新 SQLite 布尔触发器；
    0067 为 media_derivatives 增加 profile_key 列并将主键扩展为 (principal, source_artifact_id, profile_key)；
    0068 刷新统计源视图、回填 api_key 统计检查点并新增独立模型分布窄桶表、视图与触发器；
    0069 为模型分布窄桶表与检查点表增加 Token 汇总列并刷新源视图、函数与触发器；
    0070 新增 provider_account_holds 表；
    0071 新增 turn_nodes 前缀投影局部索引；
    0072 新增 worker 基础表、扩展 models.purpose、model_backends 与 target_attempt_observations 并为 stats_usage_* 增量加列；
    0073 为 turn/attempt 增加 route_purpose 列并增加 tps_excluded_attempt_count；
    0074 新增 worker_telemetry_buckets 表；
    0075 仅原地升级存量 Antigravity ACP 连接配置，不修改表结构；
    0076 新增 worker_telemetry_gpu_buckets 表；
    0077 仅清空非 inference 路由下 model_backends.thinking_level_map 的存量非空数组，不修改表结构；
    0078 为 artifacts 新增 content_digest 列与部分唯一索引；
    0079–0085 新增供应商索引、项目与额度暂停表，回退时将项目路由还原到 Key；
    0086 仅转换媒体生成配置，本场景没有该配置；
    0087 新增 Key 级历史回看开关，回退时映射成旧版透明注入项。
    0088 的项目密钥桶与项目桶一并清理；0089 的统计视图随其他统计来源重建。
    0090 的模型分解事实及归档随 0068 的模型分解一并移除。
    0091–0092 将事件中的块和工具引用还原到旧表，并补回 Run 上的旧列。
    0093 先移除事务批次对象；来源触发器与原有统计一起还原。
    0094 增加项目图标，0095 移除项目有效期，回退时随 projects 表一并清理。
    0096 的项目计划随 project_spend 清理，保留的密钥消费表须移除计划列。
    0097 为密钥增加个人所有者，旧版本不含该归属。
    0098 新增独立 CLI 授权表，回退后由升级重新创建。
    0103 的用户消费触发器、归属视图和累计表须在移除密钥所有者之前清理。
    0104 的独立用户 RPM 配置表由升级重新创建。
    0105 的续期摘要、活动时间与部分唯一索引随 cli_grants 一并移除。
    0107–0108 新增的实例请求窗口表、0109–0110 新增的文本路由空间和工具子交付表与 0111 新增的活动计数部分索引由升级重新创建。
    """
    migrations_dir = Path(__file__).resolve().parents[3] / "backend/crates/stravia-core/migrations"

    def assert_migrations_applied(connection: Any) -> None:
        # 预留编号允许跳号，但每个迁移文件必须且只能成功执行一次。
        versions = sorted(int(path.name.split("_", 1)[0]) for path in (migrations_dir / server.backend).glob("*.sql"))
        applied = connection.execute("SELECT version, success FROM _sqlx_migrations ORDER BY version").fetchall()
        assert applied == [(version, True) for version in versions]

    def pre_observation_facts(backend: str) -> str:
        folder = migrations_dir / backend
        shared = (folder / "0037_shared_content_store.sql").read_text()
        normalized = (folder / "0041_normalize_observation.sql").read_text()
        tools = shared[shared.index("CREATE TABLE observation_tool_results"):shared.index("-- Marker 段载荷")]
        blocks = normalized[normalized.index("CREATE TABLE observation_blocks"):normalized.index("ALTER TABLE interaction_observations")]
        run_columns = "\n".join(
            line for line in normalized.splitlines()
            if line.startswith("ALTER TABLE inference_run_observations ADD COLUMN ") and "grouping_reason" not in line
        )
        run_index = (folder / "0044_observation_blocks_run_index.sql").read_text()
        guards = """
            DROP TRIGGER observation_event_update ON observation_events;
            DROP TRIGGER observation_reference_update ON observation_event_contents;
            DROP TRIGGER observation_reference_insert ON observation_event_contents;
            DROP FUNCTION reject_observation_update(), check_observation_reference();
        """ if backend == "postgres" else """
            DROP TRIGGER observation_event_update;
            DROP TRIGGER observation_reference_update;
            DROP TRIGGER observation_block_insert;
            DROP TRIGGER observation_reference_insert;
        """
        return f"""
            {guards}
            {run_columns}
            {blocks}
            {run_index}
            {tools}
            INSERT INTO observation_blocks
                (sequence,interaction_id,run_id,model_turn_id,attempt_id,item_ordinal,channel,complete,envelope)
                SELECT sequence,interaction_id,run_id,model_turn_id,attempt_id,item_ordinal,
                    CASE kind WHEN 'model_thinking' THEN 'thinking' ELSE 'visible' END,complete,envelope
                FROM observation_events WHERE item_ordinal IS NOT NULL;
            INSERT INTO observation_tool_results(sequence,ordinal,content_id,tool_id,is_error)
                SELECT sequence,ordinal,content_id,tool_id,is_error
                FROM observation_event_contents WHERE tool_id IS NOT NULL;
            DELETE FROM observation_event_contents WHERE tool_id IS NOT NULL;
            DROP INDEX observation_events_activity_counts_idx;
            DROP INDEX observation_events_visible_idx;
            DROP INDEX observation_event_contents_tool_idx;
            ALTER TABLE observation_event_contents DROP COLUMN is_error;
            ALTER TABLE observation_event_contents DROP COLUMN tool_id;
            ALTER TABLE observation_events DROP COLUMN envelope;
            ALTER TABLE observation_events DROP COLUMN complete;
            ALTER TABLE observation_events DROP COLUMN item_ordinal;
            ALTER TABLE observation_events DROP COLUMN attempt_id;
            ALTER TABLE observation_events DROP COLUMN model_turn_id;
        """

    # 两种数据库均在删除统计视图和触发器后回退，保留已有 Key、模型绑定和历史记录。
    pre_project = """
        DROP VIEW personal_key_owners;
        DROP TABLE deleted_personal_key_owners;
        DROP TABLE user_spend;
        DROP TABLE user_rpm_limits;
        DROP TABLE cli_grants;
        ALTER TABLE interaction_observations DROP COLUMN cli_user_id;
        ALTER TABLE api_keys DROP COLUMN owner_user_id;
        ALTER TABLE api_key_spend DROP COLUMN next_reset_at;
        ALTER TABLE api_key_spend DROP COLUMN reset_policy;
        ALTER TABLE api_keys DROP COLUMN history_recall_enabled;
        DROP TABLE provider_model_allowance_suspensions;
        DROP INDEX vendor_atomic_cells_provider_idx;
        DELETE FROM stats_usage_checkpoints WHERE scope = 'project' OR scope LIKE 'project_api_key:%';
        DELETE FROM stats_usage_buckets WHERE scope = 'project' OR scope LIKE 'project_api_key:%';
        DROP INDEX inference_runs_waiting_active_idx;
        CREATE INDEX inference_runs_status_idx ON inference_run_observations(status, last_active_at);
        DROP INDEX idx_interaction_observations_project_id;
        DROP INDEX idx_model_turn_observations_project_id;
        DROP INDEX idx_rejected_request_observations_project_id;
        ALTER TABLE interaction_observations DROP COLUMN project_id;
        ALTER TABLE interaction_observations DROP COLUMN project_name;
        ALTER TABLE model_turn_observations DROP COLUMN project_id;
        ALTER TABLE model_turn_observations DROP COLUMN project_name;
        ALTER TABLE rejected_request_observations DROP COLUMN project_id;
        ALTER TABLE rejected_request_observations DROP COLUMN project_name;
        ALTER TABLE target_attempt_observations DROP COLUMN project_id;
        DROP INDEX idx_credential_custom_rules_project_id;
        ALTER TABLE credential_custom_rules DROP COLUMN project_id;
        CREATE TABLE api_key_models (
            api_key_id TEXT NOT NULL REFERENCES api_keys(id) ON DELETE CASCADE,
            model_id TEXT NOT NULL REFERENCES models(id) ON DELETE CASCADE,
            PRIMARY KEY (api_key_id, model_id)
        );
        CREATE INDEX idx_api_key_models_model_id ON api_key_models(model_id);
        INSERT INTO api_key_models SELECT k.id, m.model_id FROM api_keys k
            JOIN project_models m ON m.project_id = k.project_id;
        DROP INDEX idx_api_keys_project_id;
        ALTER TABLE api_keys DROP COLUMN project_id;
        DROP TABLE project_spend;
        DROP TABLE project_models;
        DROP TABLE projects;
    """
    if server.dsn is not None:
        import psycopg

        pg_0036 = (migrations_dir / "postgres/0036_request_recovery.sql").read_text()
        pg_stats_v50 = (
            pg_0036[pg_0036.index("CREATE VIEW stats_usage_turn_source AS"):pg_0036.index("-- 缺口标记不能随统计写故障回滚；")]
            + pg_0036[pg_0036.index("-- checkpoint 行被改写时，"):]
        ).replace(
            "DROP VIEW stats_usage_",
            "DROP VIEW IF EXISTS stats_usage_",
        ).replace(
            "CREATE FUNCTION stats_usage_",
            "CREATE OR REPLACE FUNCTION stats_usage_",
        )
        pg_0025 = (migrations_dir / "postgres/0025_stats_usage_update_guards.sql").read_text()
        pg_turn_update_trigger = pg_0025[
            pg_0025.index("CREATE TRIGGER stats_usage_turn_update"):pg_0025.index("DROP TRIGGER stats_usage_attempt_change")
        ]
        pg_attempt_update_trigger = pg_0025[
            pg_0025.index("CREATE TRIGGER stats_usage_attempt_update"):pg_0025.index("DROP TRIGGER stats_usage_run_change")
        ]
        with psycopg.connect(server.dsn) as connection:
            assert_migrations_applied(connection)
            assert connection.execute("SELECT COUNT(*) FROM reversible_redaction_mappings").fetchone() == (0,)
            assert connection.execute("SELECT COUNT(*) FROM web_providers").fetchone() == (0,)
            assert connection.execute("SELECT COUNT(*) FROM media_derivatives").fetchone() == (0,)
            connection.execute(
                "DROP TABLE tool_child_deliveries, worker_text_route_spaces,"
                " instance_window_counts, instance_window_publications,"
                " instance_window_requests, instance_window_clock"
            )
            connection.execute("DROP TABLE stats_usage_batch_sources, stats_usage_batch")
            connection.execute("DROP FUNCTION stats_usage_queue_source() CASCADE")
            connection.execute("DROP FUNCTION stats_usage_close_batch(), stats_usage_flush_batch()")
            connection.execute(pre_observation_facts("postgres"))
            connection.execute("DROP TABLE worker_telemetry_gpu_buckets")
            connection.execute("DROP TABLE worker_telemetry_buckets")
            connection.execute("DROP TRIGGER stats_model_breakdown_turn_insert ON model_turn_observations")
            connection.execute("DROP TRIGGER stats_model_breakdown_turn_update ON model_turn_observations")
            connection.execute("DROP TRIGGER stats_model_breakdown_turn_reclaim ON model_turn_observations")
            connection.execute("DROP TRIGGER stats_model_breakdown_attempt_insert ON target_attempt_observations")
            connection.execute("DROP TRIGGER stats_model_breakdown_attempt_update ON target_attempt_observations")
            connection.execute("DROP TRIGGER stats_model_breakdown_attempt_reclaim ON target_attempt_observations")
            connection.execute("DROP VIEW stats_model_breakdown_turn_source, stats_model_breakdown_attempt_source")
            connection.execute("DROP VIEW stats_model_breakdown_buckets, stats_model_live")
            connection.execute("DROP TABLE stats_model_facts, stats_model_breakdown_archive")
            connection.execute(
                "DROP FUNCTION stats_usage_refresh_run(text,boolean), stats_model_breakdown_turn_refresh(),"
                " stats_model_breakdown_turn_reclaim(), stats_model_breakdown_attempt_refresh(),"
                " stats_model_breakdown_attempt_reclaim()"
            )
            connection.execute("DROP TRIGGER stats_usage_turn_update ON model_turn_observations")
            connection.execute("DROP TRIGGER stats_usage_attempt_update ON target_attempt_observations")
            connection.execute("DROP TRIGGER stats_usage_credit_projection ON stats_usage_checkpoints")
            connection.execute("DROP FUNCTION stats_usage_credit_projection()")
            connection.execute("DROP TRIGGER stats_usage_credit ON stats_usage_checkpoints")
            connection.execute(
                "CREATE TRIGGER stats_usage_credit AFTER INSERT ON stats_usage_checkpoints "
                "FOR EACH ROW EXECUTE FUNCTION stats_usage_credit()"
            )
            connection.execute("DROP TRIGGER stats_usage_delta ON stats_usage_checkpoints")
            connection.execute("DROP TRIGGER stats_usage_debit ON stats_usage_checkpoints")
            connection.execute(
                "DROP VIEW stats_usage_turn_source, stats_usage_attempt_source,"
                " stats_usage_run_source, stats_usage_rejection_source, stats_usage_run_recovery_source"
            )
            connection.execute("""
                DROP TRIGGER user_spend_credit ON target_attempt_observations;
                DROP FUNCTION user_spend_credit();
                DROP TRIGGER retain_personal_key_owner ON api_keys;
                DROP FUNCTION retain_personal_key_owner();
                DROP TRIGGER project_spend_credit ON target_attempt_observations;
                DROP FUNCTION project_spend_credit();
                ALTER TABLE api_keys ADD COLUMN mcp_access_enabled BOOLEAN NOT NULL DEFAULT FALSE;
                ALTER TABLE api_keys ADD COLUMN transparent_injections JSONB NOT NULL DEFAULT '[]'
                    CHECK (jsonb_typeof(transparent_injections) = 'array');
                UPDATE api_keys SET transparent_injections = '["history_recall"]' WHERE history_recall_enabled;
            """ + pre_project)
            connection.execute("DROP INDEX idx_target_attempts_worker_started")
            connection.execute("ALTER TABLE model_turn_observations DROP COLUMN route_purpose")
            connection.execute(
                "ALTER TABLE target_attempt_observations"
                " DROP CONSTRAINT target_attempt_observations_backend_identity_contract,"
                " DROP CONSTRAINT target_attempt_observations_audio_duration_ms_check,"
                " DROP CONSTRAINT target_attempt_observations_input_characters_check,"
                " DROP CONSTRAINT target_attempt_observations_image_count_check,"
                " DROP CONSTRAINT target_attempt_observations_backend_kind_check,"
                " DROP COLUMN route_purpose,"
                " DROP COLUMN audio_duration_ms,"
                " DROP COLUMN input_characters,"
                " DROP COLUMN image_count,"
                " DROP COLUMN engine_id,"
                " DROP COLUMN worker_name,"
                " DROP COLUMN worker_id,"
                " DROP COLUMN backend_kind,"
                " ALTER COLUMN provider_id SET NOT NULL,"
                " ALTER COLUMN provider_name SET NOT NULL"
            )
            connection.execute(
                "ALTER TABLE stats_usage_buckets"
                " DROP COLUMN tps_excluded_attempt_count,"
                " DROP COLUMN audio_duration_known_count,"
                " DROP COLUMN audio_duration_ms_sum,"
                " DROP COLUMN input_characters_sum,"
                " DROP COLUMN image_count_sum"
            )
            connection.execute(
                "ALTER TABLE stats_usage_checkpoints"
                " DROP COLUMN tps_excluded_attempt_count,"
                " DROP COLUMN audio_duration_known_count,"
                " DROP COLUMN audio_duration_ms_sum,"
                " DROP COLUMN input_characters_sum,"
                " DROP COLUMN image_count_sum"
            )
            connection.execute(pg_stats_v50)
            connection.execute(pg_turn_update_trigger)
            connection.execute(pg_attempt_update_trigger)
            connection.execute("DROP INDEX idx_model_backends_worker")
            connection.execute(
                "ALTER TABLE model_backends"
                " DROP CONSTRAINT model_backends_destination_contract,"
                " DROP CONSTRAINT model_backends_max_queue_wait_ms_check,"
                " DROP CONSTRAINT model_backends_backend_kind_check,"
                " DROP COLUMN max_queue_wait_ms,"
                " DROP COLUMN worker_engine_id,"
                " DROP COLUMN worker_id,"
                " DROP COLUMN backend_kind,"
                " ALTER COLUMN provider_id SET NOT NULL"
            )
            connection.execute("ALTER TABLE model_backends DROP CONSTRAINT model_backends_provider_id_fkey")
            connection.execute(
                "ALTER TABLE model_backends ADD CONSTRAINT model_backends_provider_id_fkey"
                " FOREIGN KEY (provider_id) REFERENCES providers(id) ON DELETE CASCADE"
            )
            connection.execute(
                "DROP TABLE audio_transcript_derivatives, worker_model_download_jobs,"
                " worker_model_license_acceptances, worker_engine_spec_caches,"
                " worker_transfer_grants, worker_models, worker_enrollment_tokens,"
                " worker_credentials, workers"
            )
            connection.execute("DROP INDEX turn_nodes_prefix_projection_idx")
            connection.execute("DROP TABLE provider_account_holds")
            connection.execute("ALTER TABLE media_derivatives DROP CONSTRAINT media_derivatives_pkey")
            connection.execute("ALTER TABLE media_derivatives DROP COLUMN profile_key")
            connection.execute(
                "ALTER TABLE media_derivatives ADD CONSTRAINT media_derivatives_pkey PRIMARY KEY (source_artifact_id)"
            )
            connection.execute("DROP TABLE observation_delivered_markers")
            connection.execute("ALTER TABLE vendor_atomic_checkpoints DROP COLUMN fork_count")
            connection.execute("ALTER TABLE vendor_atomic_lineages DROP COLUMN branched")
            connection.execute("ALTER TABLE model_backends DROP COLUMN config_mode")
            connection.execute("ALTER TABLE providers ADD COLUMN use_proxy BOOLEAN NOT NULL DEFAULT false")
            connection.execute("UPDATE providers SET use_proxy = (proxy_mode <> 'none')")
            connection.execute("ALTER TABLE providers DROP COLUMN proxy_mode")
            connection.execute("ALTER TABLE web_providers ADD COLUMN use_proxy BOOLEAN NOT NULL DEFAULT false")
            connection.execute("ALTER TABLE web_providers DROP COLUMN proxy_mode")
            connection.execute("DELETE FROM settings WHERE name = 'update_proxy_mode'")
            connection.execute("ALTER TABLE web_providers DROP CONSTRAINT web_providers_kind_check")
            connection.execute("ALTER TABLE web_providers DROP CONSTRAINT web_providers_api_key_check")
            connection.execute("ALTER TABLE web_providers DROP CONSTRAINT web_providers_config_json_check")
            connection.execute("ALTER TABLE web_providers RENAME COLUMN config_json TO local_engines")
            connection.execute(
                "ALTER TABLE web_providers ADD CONSTRAINT web_providers_credentials_check CHECK ("
                "((kind = 'local'::text) AND (api_key IS NULL) AND (local_engines IS NOT NULL))"
                " OR ((kind = ANY (ARRAY['exa'::text, 'zhipu'::text])) AND (api_key IS NOT NULL)"
                " AND (length(TRIM(BOTH FROM api_key)) > 0) AND (local_engines IS NULL)))"
            )
            connection.execute(
                "ALTER TABLE web_providers ADD CONSTRAINT web_providers_kind_check"
                " CHECK (kind = ANY (ARRAY['local'::text, 'exa'::text, 'zhipu'::text]))"
            )
            connection.execute(
                "ALTER TABLE web_providers ADD CONSTRAINT web_providers_local_engines_contract CHECK ("
                "kind <> 'local' OR COALESCE(jsonb_typeof(local_engines) = 'object', false))"
            )
            connection.execute(
                "CREATE UNIQUE INDEX idx_web_providers_local_singleton"
                " ON web_providers USING btree (kind) WHERE (kind = 'local'::text)"
            )
            connection.execute(
                "ALTER TABLE models ADD COLUMN output_modality TEXT"
                " CHECK (output_modality IS NULL OR output_modality IN ('text', 'image'))"
            )
            connection.execute(
                "UPDATE models SET output_modality ="
                " CASE purpose WHEN 'inference' THEN 'text' WHEN 'image_generation' THEN 'image' END"
            )
            connection.execute("ALTER TABLE models DROP COLUMN purpose")
            connection.execute("ALTER TABLE vendor_atomic_lineages DROP COLUMN model_turn_cursor")
            connection.execute("ALTER TABLE vendor_atomic_checkpoints DROP COLUMN model_turn_cursor")
            connection.execute("ALTER TABLE model_backends ALTER COLUMN first_token_timeout_ms SET DEFAULT 60000")
            connection.execute("DROP INDEX reversible_redaction_mappings_last_detected_at_idx")
            connection.execute("ALTER TABLE reversible_redaction_mappings RENAME COLUMN last_detected_at TO last_used_at")
            connection.execute("CREATE INDEX reversible_redaction_mappings_last_used_at_idx ON reversible_redaction_mappings(last_used_at)")
            connection.execute("UPDATE history_retention_watermarks SET name = 'reversible_redaction_mappings.last_used_at', position = -9223372036854775807 WHERE name = 'reversible_redaction_mappings.last_detected_at'")
            connection.execute("DROP TABLE history_search_segments, history_search_progress")
            connection.execute(
                "DROP TABLE vendor_plugin_seen_digests, vendor_plugin_catalogs,"
                " vendor_plugin_sources, vendor_plugin_check_sequence"
            )
            connection.execute("ALTER TABLE vendor_plugins DROP CONSTRAINT vendor_plugins_source_check")
            connection.execute("ALTER TABLE vendor_plugins DROP COLUMN origin")
            connection.execute(
                "ALTER TABLE vendor_plugins ADD CONSTRAINT vendor_plugins_source_check"
                " CHECK (source IN ('builtin', 'local'))"
            )
            connection.execute("DROP INDEX idx_artifacts_content_digest")
            connection.execute("ALTER TABLE artifacts DROP COLUMN content_digest")
            connection.execute("DELETE FROM _sqlx_migrations WHERE version >= 51")
            [(latest,)] = connection.execute("SELECT MAX(version) FROM _sqlx_migrations").fetchall()
    else:
        # 0012 定义的 Target 表正是 0054 之前的形态；复用其建表、复制和约束。
        migration = (migrations_dir / "sqlite/0012_remove_provider_only_targets.sql").read_text()
        target_schema = migration[migration.index("CREATE TABLE model_backends_new"):migration.index("-- RPM")]
        sqlite_0036 = (migrations_dir / "sqlite/0036_request_recovery.sql").read_text()
        sqlite_stats_v50 = (
            sqlite_0036[sqlite_0036.index("CREATE VIEW stats_usage_turn_source AS"):sqlite_0036.index("-- 缺口标记不能随统计写故障回滚；")]
            + sqlite_0036[sqlite_0036.index("-- checkpoint 行被改写时，"):]
        )
        with closing(sqlite3.connect(server.data_dir / "db" / "gateway.db")) as connection, connection:
            assert_migrations_applied(connection)
            assert connection.execute("SELECT COUNT(*) FROM reversible_redaction_mappings").fetchone() == (0,)
            assert connection.execute("SELECT COUNT(*) FROM web_providers").fetchone() == (0,)
            assert connection.execute("SELECT COUNT(*) FROM media_derivatives").fetchone() == (0,)
            connection.executescript(
                "DROP TABLE tool_child_deliveries;"
                " DROP TABLE worker_text_route_spaces;"
                " DROP TABLE instance_window_counts;"
                " DROP TABLE instance_window_publications;"
                " DROP TABLE instance_window_requests;"
                " DROP TABLE instance_window_clock;"
            )
            connection.executescript(pre_observation_facts("sqlite"))
            connection.executescript(target_schema)
            connection.executescript(
                "DROP TABLE worker_telemetry_gpu_buckets;"
                " DROP TABLE worker_telemetry_buckets;"
                " DROP TABLE audio_transcript_derivatives;"
                " DROP TABLE worker_model_download_jobs;"
                " DROP TABLE worker_model_license_acceptances;"
                " DROP TABLE worker_engine_spec_caches;"
                " DROP TABLE worker_transfer_grants;"
                " DROP TABLE worker_models;"
                " DROP TABLE worker_enrollment_tokens;"
                " DROP TABLE worker_credentials;"
                " DROP TABLE workers;"
                " DROP TRIGGER IF EXISTS stats_usage_credit;"
                " DROP TRIGGER IF EXISTS stats_usage_debit;"
                " DROP TRIGGER IF EXISTS stats_usage_delta;"
                " DROP TRIGGER IF EXISTS stats_usage_turn_insert;"
                " DROP TRIGGER IF EXISTS stats_usage_turn_update;"
                " DROP TRIGGER IF EXISTS stats_usage_turn_reclaim;"
                " DROP TRIGGER IF EXISTS stats_usage_attempt_insert;"
                " DROP TRIGGER IF EXISTS stats_usage_attempt_update;"
                " DROP TRIGGER IF EXISTS stats_usage_attempt_reclaim;"
                " DROP TRIGGER IF EXISTS stats_usage_run_insert;"
                " DROP TRIGGER IF EXISTS stats_usage_run_update;"
                " DROP TRIGGER IF EXISTS stats_usage_run_reclaim;"
                " DROP TRIGGER IF EXISTS stats_usage_rejection_insert;"
                " DROP TRIGGER IF EXISTS stats_usage_rejection_update;"
                " DROP TRIGGER IF EXISTS stats_usage_rejection_reclaim;"
                " DROP TRIGGER stats_usage_batch_gap;"
                " DROP TRIGGER stats_usage_batch_run_revision;"
                " DROP TRIGGER stats_usage_batch_turn_revision;"
                " DROP TRIGGER stats_usage_batch_retry;"
                " DROP TRIGGER stats_usage_batch_attempt_revision;"
                " DROP TRIGGER stats_usage_batch_run_insert;"
                " DROP TRIGGER stats_usage_batch_run_update;"
                " DROP TRIGGER stats_usage_batch_turn_insert;"
                " DROP TRIGGER stats_usage_batch_turn_update;"
                " DROP TRIGGER stats_usage_batch_attempt_insert;"
                " DROP TRIGGER stats_usage_batch_attempt_update;"
                " DROP VIEW stats_usage_batch_apply;"
                " DROP TABLE stats_usage_batch_sources;"
                " DROP TABLE stats_usage_batch;"
                " DROP VIEW IF EXISTS stats_usage_turn_source;"
                " DROP VIEW IF EXISTS stats_usage_attempt_source;"
                " DROP VIEW IF EXISTS stats_usage_run_source;"
                " DROP VIEW IF EXISTS stats_usage_rejection_source;"
                " DROP VIEW IF EXISTS stats_usage_run_recovery_source;"
                " DROP INDEX turn_nodes_prefix_projection_idx;"
                " DROP TABLE provider_account_holds;"
                " DROP TRIGGER stats_model_breakdown_turn_insert;"
                " DROP TRIGGER stats_model_breakdown_turn_update;"
                " DROP TRIGGER stats_model_breakdown_turn_reclaim;"
                " DROP TRIGGER stats_model_breakdown_attempt_insert;"
                " DROP TRIGGER stats_model_breakdown_attempt_update;"
                " DROP TRIGGER stats_model_breakdown_attempt_reclaim;"
                " DROP VIEW stats_model_breakdown_turn_source;"
                " DROP VIEW stats_model_breakdown_attempt_source;"
                " DROP VIEW stats_model_breakdown_buckets;"
                " DROP VIEW stats_model_live;"
                " DROP TABLE stats_model_facts;"
                " DROP TABLE stats_model_breakdown_archive;"
                " DROP TRIGGER user_spend_credit_update;"
                " DROP TRIGGER user_spend_credit_insert;"
                " DROP TRIGGER retain_personal_key_owner;"
                " DROP TRIGGER project_spend_credit_insert;"
                " DROP TRIGGER project_spend_credit_update;"
                " DROP TRIGGER api_keys_project_id_default_insert;"
                " DROP TRIGGER api_keys_project_id_not_null_update;"
                " ALTER TABLE api_keys ADD COLUMN mcp_access_enabled INTEGER NOT NULL DEFAULT 0;"
                " ALTER TABLE api_keys ADD COLUMN transparent_injections TEXT NOT NULL DEFAULT '[]'"
                " CHECK (json_valid(transparent_injections) AND json_type(transparent_injections) = 'array');"
                " UPDATE api_keys SET transparent_injections = json_array('history_recall') WHERE history_recall_enabled = 1;"
                " DROP TRIGGER api_keys_boolean_insert;"
                " DROP TRIGGER api_keys_boolean_update;"
                + pre_project
                + " ALTER TABLE model_turn_observations DROP COLUMN route_purpose;"
                " CREATE TABLE target_attempt_observations_old ("
                " id TEXT PRIMARY KEY,"
                " model_turn_id TEXT NOT NULL REFERENCES model_turn_observations(id) ON DELETE CASCADE,"
                " run_id TEXT NOT NULL REFERENCES inference_run_observations(id) ON DELETE CASCADE,"
                " interaction_id TEXT NOT NULL REFERENCES interaction_observations(id) ON DELETE CASCADE,"
                " target_id TEXT NOT NULL, provider_id TEXT NOT NULL, provider_name TEXT NOT NULL,"
                " upstream_model TEXT NOT NULL, protocol TEXT NOT NULL,"
                " status TEXT NOT NULL, status_code INTEGER, error_code TEXT,"
                " started_at INTEGER NOT NULL, finished_at INTEGER, duration_ms INTEGER, first_token_ms INTEGER,"
                " input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,"
                " cache_write_tokens INTEGER, reasoning_tokens INTEGER,"
                " usage_recorded INTEGER NOT NULL DEFAULT 0,"
                " last_event_sequence INTEGER NOT NULL,"
                " error_source TEXT, error_message TEXT, upstream_error_code TEXT,"
                " cost_basis TEXT, cost_usd_nanos INTEGER, cost_custom_nanos INTEGER,"
                " billing_state TEXT, billing_usd_nanos INTEGER, billing_custom_nanos INTEGER"
                ");"
                " INSERT INTO target_attempt_observations_old ("
                " id, model_turn_id, run_id, interaction_id, target_id, provider_id, provider_name,"
                " upstream_model, protocol, status, status_code, error_code, started_at, finished_at,"
                " duration_ms, first_token_ms, input_tokens, output_tokens, cache_read_tokens,"
                " cache_write_tokens, reasoning_tokens, usage_recorded, last_event_sequence,"
                " error_source, error_message, upstream_error_code, cost_basis, cost_usd_nanos,"
                " cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos"
                ") SELECT"
                " id, model_turn_id, run_id, interaction_id, target_id, provider_id, provider_name,"
                " upstream_model, protocol, status, status_code, error_code, started_at, finished_at,"
                " duration_ms, first_token_ms, input_tokens, output_tokens, cache_read_tokens,"
                " cache_write_tokens, reasoning_tokens, usage_recorded, last_event_sequence,"
                " error_source, error_message, upstream_error_code, cost_basis, cost_usd_nanos,"
                " cost_custom_nanos, billing_state, billing_usd_nanos, billing_custom_nanos"
                " FROM target_attempt_observations;"
                " DROP TABLE target_attempt_observations;"
                " ALTER TABLE target_attempt_observations_old RENAME TO target_attempt_observations;"
                " CREATE INDEX target_attempts_analytics_idx"
                " ON target_attempt_observations(started_at, provider_id, upstream_model, target_id, status);"
                " CREATE INDEX target_attempts_interaction_idx ON target_attempt_observations(interaction_id);"
                " CREATE INDEX target_attempts_run_status_idx ON target_attempt_observations(run_id, status);"
                " CREATE INDEX target_attempts_turn_idx ON target_attempt_observations(model_turn_id, started_at, id);"
                " CREATE INDEX target_attempts_upstream_error_window_idx"
                " ON target_attempt_observations (started_at DESC, id)"
                " WHERE status='failed' AND error_source='upstream';"
                " ALTER TABLE stats_usage_buckets DROP COLUMN tps_excluded_attempt_count;"
                " ALTER TABLE stats_usage_buckets DROP COLUMN audio_duration_known_count;"
                " ALTER TABLE stats_usage_buckets DROP COLUMN audio_duration_ms_sum;"
                " ALTER TABLE stats_usage_buckets DROP COLUMN input_characters_sum;"
                " ALTER TABLE stats_usage_buckets DROP COLUMN image_count_sum;"
                " ALTER TABLE stats_usage_checkpoints DROP COLUMN tps_excluded_attempt_count;"
                " ALTER TABLE stats_usage_checkpoints DROP COLUMN audio_duration_known_count;"
                " ALTER TABLE stats_usage_checkpoints DROP COLUMN audio_duration_ms_sum;"
                " ALTER TABLE stats_usage_checkpoints DROP COLUMN input_characters_sum;"
                " ALTER TABLE stats_usage_checkpoints DROP COLUMN image_count_sum;"
                + sqlite_stats_v50
            )
            connection.executescript(
                " DROP TABLE media_derivatives;"
                " CREATE TABLE media_derivatives ("
                " principal TEXT NOT NULL,"
                " source_artifact_id TEXT PRIMARY KEY REFERENCES artifacts(id) ON DELETE CASCADE,"
                " derivative_artifact_id TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,"
                " created_at INTEGER NOT NULL"
                ");"
                " CREATE INDEX idx_media_derivatives_derivative ON media_derivatives(derivative_artifact_id);"
                " CREATE TRIGGER api_keys_boolean_insert BEFORE INSERT ON api_keys"
                " WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))"
                " OR (typeof(NEW.mcp_access_enabled) <> 'integer' OR NEW.mcp_access_enabled NOT IN (0, 1))"
                " OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))"
                " BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;"
                " CREATE TRIGGER api_keys_boolean_update BEFORE UPDATE ON api_keys"
                " WHEN (typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1))"
                " OR (typeof(NEW.mcp_access_enabled) <> 'integer' OR NEW.mcp_access_enabled NOT IN (0, 1))"
                " OR (typeof(NEW.transparent_injection_enabled) <> 'integer' OR NEW.transparent_injection_enabled NOT IN (0, 1))"
                " BEGIN SELECT RAISE(ABORT, 'invalid boolean value'); END;"
                " DROP TABLE observation_delivered_markers;"
                " ALTER TABLE vendor_atomic_checkpoints DROP COLUMN fork_count;"
                " ALTER TABLE vendor_atomic_lineages DROP COLUMN branched;"
                " DROP TRIGGER IF EXISTS providers_contract_insert;"
                " DROP TRIGGER IF EXISTS providers_contract_update;"
                " ALTER TABLE providers ADD COLUMN use_proxy INTEGER NOT NULL DEFAULT 0 CHECK (use_proxy IN (0, 1));"
                " UPDATE providers SET use_proxy = CASE WHEN proxy_mode <> 'none' THEN 1 ELSE 0 END;"
                " ALTER TABLE providers DROP COLUMN proxy_mode;"
                " CREATE TRIGGER providers_contract_insert BEFORE INSERT ON providers"
                " WHEN CASE WHEN json_valid(NEW.adapter_credentials) THEN json_type(NEW.adapter_credentials) <> 'object' ELSE 1 END"
                " OR CASE WHEN json_valid(NEW.vendor_options) THEN json_type(NEW.vendor_options) <> 'object' ELSE 1 END"
                " OR typeof(NEW.use_proxy) <> 'integer' OR NEW.use_proxy NOT IN (0, 1)"
                " OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)"
                " BEGIN SELECT RAISE(ABORT, 'invalid Provider configuration'); END;"
                " CREATE TRIGGER providers_contract_update BEFORE UPDATE ON providers"
                " WHEN CASE WHEN json_valid(NEW.adapter_credentials) THEN json_type(NEW.adapter_credentials) <> 'object' ELSE 1 END"
                " OR CASE WHEN json_valid(NEW.vendor_options) THEN json_type(NEW.vendor_options) <> 'object' ELSE 1 END"
                " OR typeof(NEW.use_proxy) <> 'integer' OR NEW.use_proxy NOT IN (0, 1)"
                " OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)"
                " BEGIN SELECT RAISE(ABORT, 'invalid Provider configuration'); END;"
                " DELETE FROM settings WHERE name = 'update_proxy_mode';"
                " DROP TABLE web_providers;"
                " CREATE TABLE web_providers ("
                " id TEXT PRIMARY KEY,"
                " name TEXT NOT NULL UNIQUE,"
                " kind TEXT NOT NULL CHECK (kind IN ('local', 'exa', 'zhipu')),"
                " api_key TEXT,"
                " use_proxy INTEGER NOT NULL DEFAULT 0 CHECK (use_proxy IN (0, 1)),"
                " local_engines TEXT,"
                " last_test_success INTEGER,"
                " last_test_at TEXT,"
                " created_at TEXT NOT NULL DEFAULT (datetime('now')),"
                " updated_at TEXT NOT NULL DEFAULT (datetime('now')),"
                " CHECK ("
                " (kind = 'local' AND api_key IS NULL AND local_engines IS NOT NULL AND json_valid(local_engines))"
                " OR (kind IN ('exa', 'zhipu') AND api_key IS NOT NULL AND length(trim(api_key)) > 0 AND local_engines IS NULL)"
                " )"
                ");"
                " CREATE UNIQUE INDEX idx_web_providers_local_singleton ON web_providers(kind) WHERE kind = 'local';"
                " CREATE TRIGGER web_providers_boolean_insert BEFORE INSERT ON web_providers"
                " WHEN (typeof(NEW.use_proxy) <> 'integer' OR NEW.use_proxy NOT IN (0, 1))"
                " OR (NEW.last_test_success IS NOT NULL AND (typeof(NEW.last_test_success) <> 'integer' OR NEW.last_test_success NOT IN (0, 1)))"
                " OR (NEW.kind = 'local' AND CASE WHEN json_valid(NEW.local_engines) THEN json_type(NEW.local_engines) <> 'object' ELSE 1 END)"
                " BEGIN SELECT RAISE(ABORT, 'invalid boolean or local engine configuration'); END;"
                " CREATE TRIGGER web_providers_boolean_update BEFORE UPDATE ON web_providers"
                " WHEN (typeof(NEW.use_proxy) <> 'integer' OR NEW.use_proxy NOT IN (0, 1))"
                " OR (NEW.last_test_success IS NOT NULL AND (typeof(NEW.last_test_success) <> 'integer' OR NEW.last_test_success NOT IN (0, 1)))"
                " OR (NEW.kind = 'local' AND CASE WHEN json_valid(NEW.local_engines) THEN json_type(NEW.local_engines) <> 'object' ELSE 1 END)"
                " BEGIN SELECT RAISE(ABORT, 'invalid boolean or local engine configuration'); END;"
                " DROP TRIGGER IF EXISTS models_contract_insert;"
                " DROP TRIGGER IF EXISTS models_contract_update;"
                " ALTER TABLE models ADD COLUMN output_modality TEXT"
                " CHECK (output_modality IS NULL OR output_modality IN ('text', 'image'));"
                " UPDATE models SET output_modality ="
                " CASE purpose WHEN 'inference' THEN 'text' WHEN 'image_generation' THEN 'image' END;"
                " ALTER TABLE models DROP COLUMN purpose;"
                " CREATE TRIGGER models_contract_insert BEFORE INSERT ON models"
                " WHEN NEW.balance NOT IN ('traffic_equalization', 'latency_preference')"
                " OR (NEW.default_thinking_level IS NOT NULL AND NEW.default_thinking_level NOT IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'))"
                " OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)"
                " BEGIN SELECT RAISE(ABORT, 'invalid Route configuration'); END;"
                " CREATE TRIGGER models_contract_update BEFORE UPDATE ON models"
                " WHEN NEW.balance NOT IN ('traffic_equalization', 'latency_preference')"
                " OR (NEW.default_thinking_level IS NOT NULL AND NEW.default_thinking_level NOT IN ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'))"
                " OR typeof(NEW.is_enabled) <> 'integer' OR NEW.is_enabled NOT IN (0, 1)"
                " BEGIN SELECT RAISE(ABORT, 'invalid Route configuration'); END;"
                " ALTER TABLE vendor_atomic_lineages DROP COLUMN model_turn_cursor;"
                " ALTER TABLE vendor_atomic_checkpoints DROP COLUMN model_turn_cursor;"
                " DROP INDEX reversible_redaction_mappings_last_detected_at_idx;"
                " ALTER TABLE reversible_redaction_mappings RENAME COLUMN last_detected_at TO last_used_at;"
                " CREATE INDEX reversible_redaction_mappings_last_used_at_idx ON reversible_redaction_mappings(last_used_at);"
                " UPDATE history_retention_watermarks SET name = 'reversible_redaction_mappings.last_used_at',"
                " position = -9223372036854775807 WHERE name = 'reversible_redaction_mappings.last_detected_at';"
                "DROP TABLE history_search_segments_fts; DROP TABLE history_search_segments;"
                " DROP TABLE history_search_progress;"
                " DROP TABLE vendor_plugin_seen_digests; DROP TABLE vendor_plugin_catalogs;"
                " DROP TABLE vendor_plugin_sources; DROP TABLE vendor_plugin_check_sequence;"
                " CREATE TABLE vendor_plugins_old (vendor_id TEXT PRIMARY KEY, version TEXT NOT NULL,"
                " source TEXT NOT NULL CHECK (source IN ('builtin', 'local')), descriptor TEXT NOT NULL,"
                " digest TEXT NOT NULL, revision BIGINT NOT NULL CHECK (revision > 0),"
                " data_epoch BIGINT NOT NULL CHECK (data_epoch >= 0), installed_at BIGINT NOT NULL);"
                " INSERT INTO vendor_plugins_old SELECT vendor_id, version, source, descriptor, digest,"
                " revision, data_epoch, installed_at FROM vendor_plugins;"
                " DROP TABLE vendor_plugins; ALTER TABLE vendor_plugins_old RENAME TO vendor_plugins;"
                " DROP INDEX idx_artifacts_content_digest;"
                " ALTER TABLE artifacts DROP COLUMN content_digest;"
                " DELETE FROM _sqlx_migrations WHERE version >= 51;"
            )
            [(latest,)] = connection.execute("SELECT MAX(version) FROM _sqlx_migrations").fetchall()
    assert latest == 50, latest


@BACKENDS
def test_history_search_preserves_but_hides_pre_project_history(
    stravia_binary: Path, storage_runtime: dict[str, Any], tmp_path: Path, backend: str,
) -> None:
    tag = uuid.uuid4().hex[:12]
    model = f"history-backfill-{tag}"
    phrase = f"backfill{tag}"
    with search_upstream() as upstream, history_server(stravia_binary, storage_runtime, tmp_path, backend, upstream) as (server, env):
        route, _ = _create_route(env, model)
        project = create_scoped_project(env["admin"], env["auth"], [route])
        key = history_key(env, project, f"backfill-{tag}")
        turn(upstream, env, key, model, [{"role": "user", "content": f"remember {phrase}"}])
        [legacy] = completed(env, route, 1)
        server.stop()
        downgrade_to_pre_search_schema(server)

        server.start()
        session = WebSession(server.base)
        status, body = session.request("POST", "/api/v1/auth/login", {
            "username": "admin", "password": "correct horse battery staple",
        })
        assert status == 200, body
        env["auth"] = session.auth_headers()
        detail = _finished_detail(env, legacy["id"])
        assert detail and f"remember {phrase}" in json.dumps(detail)
        status, body = http_request("GET", f"{server.base}/api/v1/api-keys", headers=env["auth"])
        assert status == 200, body
        [migrated] = [item for item in body["data"]["items"] if item["name"] == f"backfill-{tag}"]
        assert migrated["history_recall_enabled"] is False
        status, body = http_request(
            "PATCH", f"{server.base}/api/v1/api-keys/{migrated['id']}",
            payload={"history_recall_enabled": True}, headers=env["auth"],
        )
        assert status == 200 and body["data"]["history_recall_enabled"] is True, body

        # 同一 Key 用相同检索词写入新记录，只有带项目快照的新记录可见。
        turn(upstream, env, key, model, [{"role": "user", "content": f"after upgrade {phrase}"}])
        wait_for_hits(upstream, env, key, model, phrase, 1)
        page, selected = search(upstream, env, key, model, phrase, read_hit=True)
        assert len(interaction_paths(page)) == 1 and legacy["id"] not in page["content"], page
        assert selected is not None and f"after upgrade {phrase}" in selected["content"], selected
