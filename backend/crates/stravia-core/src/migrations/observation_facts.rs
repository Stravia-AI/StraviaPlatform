//! 0091 → 0092：持迁移锁将 Run 当时可见的载荷、规范项及工具引用归入事实。
//! 只把需要重新编码的 Run 小属性读入进程；外壳和正文引用在数据库内搬迁。
use crate::startup_progress::report;

const ROW_LIMIT: i64 = 400;
const BYTE_LIMIT: i64 = 1 << 20;
const RUNS: i32 = 0;

// 旧布局只在读取时从 Run 拼装这三类事件。旧库没有保存每次更新之前的投影，
// 因此只能冻结升级时可见的值；不推断先前状态，也不覆盖事件已有的原始字段。
const RUN_PAGE: &str = "SELECT e.sequence, CAST(0 AS BIGINT), CAST(256 AS BIGINT)
    + COALESCE(octet_length(e.attrs),0) + COALESCE(octet_length(r.status),0)
    + COALESCE(octet_length(r.grouping_reason),0) + COALESCE(octet_length(r.diagnostic_source_run_id),0)
    + COALESCE(octet_length(r.superseded_by),0)
    + CASE WHEN e.kind='request_failed' THEN COALESCE(octet_length(r.failure_json),0) ELSE 0 END
    FROM observation_events e LEFT JOIN inference_run_observations r ON r.id=e.run_id
    WHERE e.sequence >= $1 AND (e.sequence <> $1 OR $2 < 0)
    AND e.kind IN ('run_admitted','run_state_changed','request_failed')
    ORDER BY e.sequence LIMIT $3";

const RUN_FACTS: &str = "SELECT e.sequence,e.kind,e.attrs,r.status,r.superseded_by,
    r.inferred_retry,r.grouping_reason,r.diagnostic_source_run_id,r.has_new_user,
    CASE WHEN e.kind='request_failed' THEN r.failure_json END AS failure_json
    FROM observation_events e LEFT JOIN inference_run_observations r ON r.id=e.run_id
    WHERE e.sequence BETWEEN $1 AND $2
    AND e.kind IN ('run_admitted','run_state_changed','request_failed')";

#[derive(sqlx::FromRow)]
struct RunFact {
    sequence: i64,
    kind: String,
    attrs: Option<Vec<u8>>,
    status: Option<String>,
    failure_json: Option<String>,
    superseded_by: Option<String>,
    inferred_retry: Option<bool>,
    grouping_reason: Option<String>,
    diagnostic_source_run_id: Option<String>,
    has_new_user: Option<bool>,
}

impl RunFact {
    fn freeze(self) -> anyhow::Result<(i64, Option<Vec<u8>>)> {
        use serde_json::{Map, Value};
        let Some(status) = self.status else {
            // 旧事件可能没有 Run 链接；不能拿别的 Run 补齐。
            return Ok((self.sequence, self.attrs));
        };
        let mut attrs: Map<String, Value> = match self.attrs {
            Some(raw) => serde_json::from_slice(&crate::storage_codec::decode(&raw)?)?,
            None => Map::new(),
        };
        match self.kind.as_str() {
            "run_admitted" => {
                attrs
                    .entry("inferred_retry")
                    .or_insert_with(|| self.inferred_retry.into());
                attrs
                    .entry("grouping_reason")
                    .or_insert_with(|| self.grouping_reason.into());
                attrs
                    .entry("diagnostic_source_run_id")
                    .or_insert_with(|| self.diagnostic_source_run_id.into());
                attrs
                    .entry("has_new_user")
                    .or_insert_with(|| self.has_new_user.into());
            }
            "run_state_changed" => {
                attrs.entry("status").or_insert_with(|| status.into());
                attrs
                    .entry("superseded_by")
                    .or_insert_with(|| self.superseded_by.into());
            }
            "request_failed" => {
                if let serde_json::map::Entry::Vacant(field) = attrs.entry("error") {
                    field.insert(match self.failure_json {
                        Some(raw) => serde_json::from_str(&raw)?,
                        None => Value::Null,
                    });
                }
            }
            other => anyhow::bail!("unexpected observation fact kind: {other}"),
        }
        let encoded = crate::storage_codec::encode(serde_json::to_vec(&attrs)?.into())?;
        Ok((self.sequence, Some(encoded)))
    }
}

const BLOCKS: i32 = 1;
const TOOLS: i32 = 2;

const BLOCK_PAGE: &str = "SELECT sequence, CAST(0 AS BIGINT),
    CAST(128 AS BIGINT) + octet_length(interaction_id) + octet_length(run_id)
    + COALESCE(octet_length(model_turn_id),0) + COALESCE(octet_length(attempt_id),0)
    + COALESCE(octet_length(envelope),0)
    FROM observation_blocks WHERE sequence >= $1 AND (sequence <> $1 OR $2 < 0)
    ORDER BY sequence LIMIT $3";

// 折叠前核对所属 Run 和 Interaction，不能静默变更规范项的归属。
const FOLD_BLOCKS: &str = "UPDATE observation_events AS e SET
    model_turn_id=b.model_turn_id, attempt_id=b.attempt_id, item_ordinal=b.item_ordinal,
    complete=b.complete, envelope=b.envelope
    FROM observation_blocks AS b WHERE b.sequence BETWEEN $1 AND $2
    AND e.sequence=b.sequence AND e.interaction_id=b.interaction_id AND e.run_id=b.run_id
    AND b.item_ordinal=CAST(b.item_ordinal AS BIGINT) AND b.item_ordinal >= 0
    AND ((e.kind='model_thinking' AND b.channel='thinking')
      OR (e.kind='client_visible_content' AND b.channel='visible'))";

const TOOL_PAGE: &str = "SELECT sequence, ordinal, CAST(64 AS BIGINT) + octet_length(tool_id)
    FROM observation_tool_results WHERE (sequence,ordinal) > ($1,$2)
    ORDER BY sequence,ordinal LIMIT $3";

// 同一事件的工具引用可能跨批；首次进入该事件时排除普通引用与工具结果混排。
const FOLD_TOOLS: &str = "INSERT INTO observation_event_contents
    (sequence,ordinal,content_id,tool_id,is_error)
    SELECT t.sequence,t.ordinal,t.content_id,t.tool_id,t.is_error
    FROM observation_tool_results t JOIN observation_events e ON e.sequence=t.sequence
    WHERE (t.sequence,t.ordinal) > ($1,$2) AND (t.sequence,t.ordinal) <= ($3,$4)
    AND e.kind='client_tool_result'
    AND ((t.sequence=$1 AND $2 >= 0) OR NOT EXISTS (
        SELECT 1 FROM observation_event_contents r
        WHERE r.sequence=t.sequence AND r.tool_id IS NULL))";

fn progress(completed: i64, total: i64) {
    report(
        "observation_data",
        "Migrating observation records",
        completed as u64,
        Some(total as u64),
    );
}

macro_rules! backend {
    ($name:ident, $connection:ty, $db:ty) => {
        /// 在迁移锁内从已提交游标恢复；原始行不匹配时回滚整批并阻止结构切换。
        pub(super) async fn $name(connection: &mut $connection) -> anyhow::Result<()> {
            let (mut completed, total): (i64, i64) = sqlx::query_as(
                "SELECT CAST(SUM(completed) AS BIGINT), CAST(SUM(total) AS BIGINT)
                 FROM observation_fact_cursor",
            )
            .fetch_one(&mut *connection)
            .await?;
            progress(completed, total);
            for (source, page) in [(RUNS, RUN_PAGE), (BLOCKS, BLOCK_PAGE), (TOOLS, TOOL_PAGE)] {
                let (mut sequence, mut ordinal, mut remaining): (i64, i64, i64) = sqlx::query_as(
                    "SELECT last_sequence,last_ordinal,total-completed
                     FROM observation_fact_cursor WHERE source=$1",
                )
                .bind(source)
                .fetch_one(&mut *connection)
                .await?;
                while remaining > 0 {
                    let sizes: Vec<(i64, i64, i64)> = sqlx::query_as(page)
                        .bind(sequence)
                        .bind(ordinal)
                        .bind(ROW_LIMIT.min(remaining))
                        .fetch_all(&mut *connection)
                        .await?;
                    let mut bytes = 0;
                    let mut rows = 0;
                    for &(_, _, size) in &sizes {
                        // 首个不可拆的大项单独占一批。
                        if rows > 0 && bytes + size > BYTE_LIMIT {
                            break;
                        }
                        rows += 1;
                        bytes += size;
                    }
                    anyhow::ensure!(rows > 0, "missing observation source {source} records");
                    let (last, last_ordinal, _) = sizes[rows - 1];
                    let mut tx = connection.begin().await?;
                    let written = if source == RUNS {
                        let events: Vec<RunFact> = sqlx::query_as(RUN_FACTS)
                            .bind(sizes[0].0).bind(last).fetch_all(&mut *tx).await?;
                        anyhow::ensure!(events.len() == rows, "observation Run facts changed during migration");
                        let mut update = sqlx::QueryBuilder::<$db>::new("WITH frozen(seq,attrs) AS (");
                        let frozen = events.into_iter().map(RunFact::freeze).collect::<anyhow::Result<Vec<_>>>()?;
                        update.push_values(frozen, |mut row, (seq, attrs)| {
                            row.push_bind(seq).push_bind(attrs);
                        });
                        update.push(") UPDATE observation_events SET attrs=frozen.attrs FROM frozen WHERE sequence=frozen.seq");
                        update.build().execute(&mut *tx).await?
                    } else if source == BLOCKS {
                        sqlx::query(FOLD_BLOCKS)
                            .bind(sizes[0].0)
                            .bind(last)
                            .execute(&mut *tx)
                            .await?
                    } else {
                        sqlx::query(FOLD_TOOLS)
                            .bind(sequence)
                            .bind(ordinal)
                            .bind(last)
                            .bind(last_ordinal)
                            .execute(&mut *tx)
                            .await?
                    };
                    anyhow::ensure!(
                        written.rows_affected() == rows as u64,
                        "inconsistent observation facts or references in source \
                         {source}, sequences {}..={last}",
                        sizes[0].0
                    );
                    sqlx::query(
                        "UPDATE observation_fact_cursor SET last_sequence=$1,last_ordinal=$2,
                         completed=completed+$3 WHERE source=$4",
                    )
                    .bind(last)
                    .bind(last_ordinal)
                    .bind(rows as i64)
                    .bind(source)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    sequence = last;
                    ordinal = last_ordinal;
                    remaining -= rows as i64;
                    completed += rows as i64;
                    progress(completed, total);
                }
            }
            report("observation_schema", "Finalizing observation storage", 0, None);
            // 工具来源的分页只覆盖有旧工具结果行的事件。切换前还需校验原有正文引用，
            // 否则普通引用可能被工具结果读取路径忽略。只读引用和事件类型，不解码正文。
            let invalid: Option<i64> = sqlx::query_scalar(
                "SELECT r.sequence FROM observation_event_contents r
                 LEFT JOIN observation_events e ON e.sequence=r.sequence
                 WHERE e.sequence IS NULL OR (e.kind='client_tool_result') <> (r.tool_id IS NOT NULL)
                    OR (r.tool_id IS NULL) <> (r.is_error IS NULL) LIMIT 1",
            )
            .fetch_optional(&mut *connection)
            .await?;
            if let Some(sequence) = invalid {
                anyhow::bail!("observation reference does not match event at sequence {sequence}");
            }
            Ok(())
        }
    };
}

backend!(sqlite, sqlx::SqliteConnection<'_>, sqlx::Sqlite);
backend!(postgres, sqlx::PgConnection<'_>, sqlx::Postgres);
