use super::*;

// 上游错误按 Target 尝试计：尝试终态失败且错误来源为上游，含 capability 尝试。
// 本地准备失败、未发送、取消、中断与观察丢失的尝试 error_source 不是上游或状态
// 不是 failed，因此不会出现。明细随所属运行由保留期扫描删除。
pub(super) fn upstream_error_select(pg: bool) -> String {
    let started = if pg {
        "(extract(epoch from a.started_at)*1000)::bigint AS started_at"
    } else {
        "a.started_at"
    };
    format!(
        "
SELECT a.id,a.run_id,a.interaction_id,i.root_id,r.route_id,
r.request_model AS model,r.model_display_name,
{started},a.duration_ms,a.backend_kind,a.provider_id,a.provider_name,
a.worker_id,a.worker_name,a.engine_id,a.upstream_model,
a.image_count,a.input_characters,a.audio_duration_ms,
i.api_key_id,i.api_key_name,COALESCE(NULLIF(a.project_id,''),i.project_id) AS project_id,i.project_name,
CAST(a.status_code AS BIGINT) AS status_code,
a.error_code,a.error_source,a.error_message,a.upstream_error_code,
-- 已交付客户端工具调用的 waiting_client 与随后被续接的 superseded 都是成功响应；
-- in_progress 只保留尚未结束的运行，取消/断线类才归为 interrupted。
CASE
 WHEN r.status IN ('completed','superseded') THEN 'recovered'
 WHEN r.status='waiting_client' AND r.finished_at IS NOT NULL THEN 'recovered'
 WHEN r.status='failed' AND r.finished_at IS NOT NULL
  AND (r.failure_json IS NOT NULL OR COALESCE(r.terminal_reason,'') NOT IN ({CANCELLED_TERMINAL_REASONS}))
  THEN 'caused_failure'
 WHEN r.status IN ('cancelled','user_interrupted','interrupted','disconnected')
  OR (r.finished_at IS NOT NULL AND COALESCE(r.terminal_reason,'') IN ({CANCELLED_TERMINAL_REASONS}))
  THEN 'interrupted'
 ELSE 'in_progress'
END AS outcome,
CASE WHEN NOT r.debug_enabled THEN 'none' ELSE 'partial' END AS debug_status,
i.observation_gap AS observation_gap
FROM target_attempt_observations a
JOIN inference_run_observations r ON r.id=a.run_id
JOIN interaction_observations i ON i.id=a.interaction_id
WHERE a.status='failed' AND a.error_source='upstream'"
    )
}

#[derive(FromRow)]
struct UpstreamErrorRow {
    id: String,
    run_id: String,
    interaction_id: Option<String>,
    root_id: Option<String>,
    model: Option<String>,
    model_display_name: Option<String>,
    started_at: i64,
    duration_ms: Option<i64>,
    backend_kind: crate::types::BackendKind,
    provider_id: Option<String>,
    provider_name: Option<String>,
    worker_id: Option<String>,
    worker_name: Option<String>,
    engine_id: Option<String>,
    upstream_model: Option<String>,
    image_count: Option<i64>,
    input_characters: Option<i64>,
    audio_duration_ms: Option<i64>,
    api_key_id: Option<String>,
    api_key_name: Option<String>,
    project_id: Option<String>,
    project_name: Option<String>,
    status_code: Option<i64>,
    error_code: Option<String>,
    error_source: Option<String>,
    error_message: Option<String>,
    upstream_error_code: Option<String>,
    outcome: String,
    debug_status: String,
    observation_gap: bool,
}

impl UpstreamErrorRow {
    fn summary(mut self, store: &ObservationStore) -> anyhow::Result<UpstreamErrorSummary> {
        if self.debug_status != "none" {
            self.debug_status = store
                .flight_recorder()
                .for_run(&self.run_id)
                .map_or_else(|| "partial".into(), |trace| trace.status);
        }
        Ok(UpstreamErrorSummary {
            request_id: self.run_id.clone(),
            id: self.id,
            run_id: self.run_id,
            interaction_id: self.interaction_id,
            root_id: self.root_id,
            started_at: self.started_at,
            duration_ms: self.duration_ms,
            backend_kind: self.backend_kind,
            provider_id: self.provider_id,
            provider_name: self.provider_name,
            worker_id: self.worker_id,
            worker_name: self.worker_name,
            engine_id: self.engine_id,
            upstream_model: self.upstream_model,
            image_count: self.image_count,
            input_characters: self.input_characters,
            audio_duration_ms: self.audio_duration_ms,
            model: self.model,
            model_display_name: self.model_display_name,
            api_key_id: self.api_key_id,
            api_key_name: self.api_key_name,
            project_id: self.project_id,
            project_name: self.project_name,
            client: None,
            error: FailureDiagnostic {
                source: self.error_source,
                code: self.error_code,
                message: self.error_message,
                status_code: self.status_code.and_then(|code| u16::try_from(code).ok()),
                upstream_code: self.upstream_error_code,
            },
            outcome: self.outcome,
            debug_status: self.debug_status,
            observation_gap: self.observation_gap,
        })
    }
}

type UpstreamErrorCursor = (i64, String);

// 两个后端使用同一查询形状，仅绑定参数的编码由 SQLx 后端决定。
// 内层 WHERE 与部分索引 (started_at,id) WHERE status='failed' AND
// error_source='upstream' 的谓词一致，窗口与排序可走该索引。
macro_rules! upstream_error_rows {
    ($pool:expr, $db:ty, $query:expr, $cursor:expr, $window:expr, $limit:expr, $identity:expr) => {{
        let q: &UpstreamErrorQuery = $query;
        let window: &QueryWindow = $window;
        let identity: Option<&str> = $identity;
        let select = upstream_error_select(<$db as sqlx::Database>::NAME == "PostgreSQL");
        let filtered = |columns: &str| {
            let mut sql = QueryBuilder::<$db>::new("SELECT ");
            sql.push(columns)
                .push(" FROM (")
                .push(&select)
                .push(") f WHERE 1=1");
            if let Some(project_id) = &q.project_id {
                sql.push(" AND f.project_id=").push_bind(project_id);
            }
            if let Some(id) = identity {
                sql.push(" AND f.id=").push_bind(id);
            } else {
                sql.push(" AND f.started_at>=").push_bind(window.start);
                if window.bounded_end {
                    sql.push(" AND f.started_at<").push_bind(window.end);
                }
                if let Some(provider) = &q.provider {
                    sql.push(" AND f.provider_id=").push_bind(provider);
                }
                if let Some(worker) = &q.worker {
                    sql.push(" AND f.backend_kind='worker' AND f.worker_id=")
                        .push_bind(worker);
                }
                if let Some(model) = &q.model {
                    sql.push(" AND f.route_id=").push_bind(model);
                }
                if let Some(key) = &q.api_key {
                    sql.push(" AND (f.api_key_id=")
                        .push_bind(key)
                        .push(" OR f.api_key_name=")
                        .push_bind(key)
                        .push(")");
                }

                if let Some(outcome) = &q.outcome {
                    sql.push(" AND f.outcome=").push_bind(outcome);
                }
            }
            sql
        };
        let total = if identity.is_none() {
            let mut count = filtered("COUNT(*)");
            count.build_query_scalar::<i64>().fetch_one($pool).await?
        } else {
            0
        };
        let mut sql = filtered("f.*");
        if let Some((started_at, id)) = $cursor {
            sql.push(" AND (f.started_at<")
                .push_bind(*started_at)
                .push(" OR (f.started_at=")
                .push_bind(*started_at)
                .push(" AND f.id>")
                .push_bind(id)
                .push("))");
        }
        sql.push(" ORDER BY f.started_at DESC,f.id LIMIT ")
            .push_bind($limit);
        (
            total,
            sql.build_query_as::<UpstreamErrorRow>()
                .fetch_all($pool)
                .await?,
        )
    }};
}

impl super::super::InteractionObservation {
    pub async fn upstream_errors(
        &self,
        q: UpstreamErrorQuery,
    ) -> anyhow::Result<UpstreamErrorPage> {
        self.inner.store.upstream_errors(q).await
    }

    pub async fn upstream_error_detail(
        &self,
        id: &str,
        project_id: Option<String>,
    ) -> anyhow::Result<Option<UpstreamErrorDetail>> {
        self.inner.store.upstream_error_detail(id, project_id).await
    }
}

impl ObservationStore {
    pub async fn upstream_errors(
        &self,
        q: UpstreamErrorQuery,
    ) -> anyhow::Result<UpstreamErrorPage> {
        if let Some(outcome) = &q.outcome {
            anyhow::ensure!(
                matches!(
                    outcome.as_str(),
                    "recovered" | "caused_failure" | "in_progress" | "interrupted"
                ),
                ObservationQueryError::InvalidFilter
            );
        }
        let mut window = query_window(q.start_at, q.end_at, q.anchor_at, q.window_index)?;
        if q.live_window {
            window.bounded_end = false;
        }
        let cursor: Option<UpstreamErrorCursor> = q
            .cursor
            .as_deref()
            .map(|value| {
                anyhow::ensure!(value.len() <= 1024, ObservationQueryError::InvalidEventPage);
                serde_json::from_str(value)
                    .map_err(|_| ObservationQueryError::InvalidEventPage.into())
            })
            .transpose()?;
        let snapshot_sequence = self.snapshot_sequence().await?;
        let limit = i64::from(q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT));
        let (total, mut rows) = match self {
            Self::Sqlite(pool, _) => upstream_error_rows!(
                pool,
                sqlx::Sqlite,
                &q,
                cursor.as_ref(),
                &window,
                limit + 1,
                None
            ),
            Self::Postgres(pool, _) => upstream_error_rows!(
                pool,
                sqlx::Postgres,
                &q,
                cursor.as_ref(),
                &window,
                limit + 1,
                None
            ),
        };
        let next_cursor = if rows.len() > limit as usize {
            let last = &rows[limit as usize - 1];
            Some(serde_json::to_string(&(last.started_at, &last.id))?)
        } else {
            None
        };
        rows.truncate(limit as usize);
        let items = rows
            .into_iter()
            .map(|row| row.summary(self))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(UpstreamErrorPage {
            items,
            total,
            next_cursor,
            snapshot_sequence,
        })
    }

    pub async fn upstream_error_detail(
        &self,
        id: &str,
        project_id: Option<String>,
    ) -> anyhow::Result<Option<UpstreamErrorDetail>> {
        let q = UpstreamErrorQuery {
            project_id,
            ..Default::default()
        };
        let window = query_window(None, None, None, None)?;
        let snapshot_sequence = self.snapshot_sequence().await?;
        let cursor: Option<&UpstreamErrorCursor> = None;
        let (_, rows) = match self {
            Self::Sqlite(pool, _) => {
                upstream_error_rows!(pool, sqlx::Sqlite, &q, cursor, &window, 1i64, Some(id))
            }
            Self::Postgres(pool, _) => {
                upstream_error_rows!(pool, sqlx::Postgres, &q, cursor, &window, 1i64, Some(id))
            }
        };
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        let error = row.summary(self)?;
        let attempts = self.run_attempts(&error.run_id).await?;
        let mut events = match self {
            Self::Sqlite(pool, _) => map_sqlite_events(sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE run_id=? AND sequence<=? ORDER BY sequence")
                .bind(&error.run_id).bind(snapshot_sequence).fetch_all(pool).await?)?,
            Self::Postgres(pool, _) => map_postgres_events(sqlx::query("SELECT sequence,occurred_at,interaction_id,run_id,rejection_id,kind,attrs FROM observation_events WHERE run_id=$1 AND sequence<=$2 ORDER BY sequence")
                .bind(&error.run_id).bind(snapshot_sequence).fetch_all(pool).await?)?,
        };
        super::super::hydrate::hydrate(self, &mut events).await?;
        let trace = self.manifest_for_run(&error.run_id).await?;
        Ok(Some(UpstreamErrorDetail {
            error,
            attempts,
            events,
            trace,
            snapshot_sequence,
        }))
    }

    /// 同一运行内的全部尝试（含本地失败、取消与 capability 尝试），按开始时间升序。
    async fn run_attempts(&self, run_id: &str) -> anyhow::Result<Vec<UpstreamAttemptTiming>> {
        let rows: Vec<UpstreamAttemptTiming> = match self {
            Self::Sqlite(pool, _) => sqlx::query_as("SELECT id,started_at,duration_ms,status,backend_kind,provider_id,provider_name,worker_id,worker_name,engine_id,upstream_model,image_count,input_characters,audio_duration_ms,CAST(status_code AS BIGINT) AS status_code,error_code,error_source FROM target_attempt_observations WHERE run_id=? ORDER BY started_at,id")
                .bind(run_id).fetch_all(pool).await?,
            Self::Postgres(pool, _) => sqlx::query_as("SELECT id,(extract(epoch from started_at)*1000)::bigint AS started_at,duration_ms,status,backend_kind,provider_id,provider_name,worker_id,worker_name,engine_id,upstream_model,image_count,input_characters,audio_duration_ms,CAST(status_code AS BIGINT) AS status_code,error_code,error_source FROM target_attempt_observations WHERE run_id=$1 ORDER BY started_at,id")
                .bind(run_id).fetch_all(pool).await?,
        };
        Ok(rows)
    }

    pub async fn list_worker_target_attempts(
        &self,
        worker_id: &str,
        after: Option<(bool, i64, &str)>,
        limit: i64,
    ) -> anyhow::Result<(usize, Vec<WorkerTargetAttemptRecord>)> {
        // 与管理层合并下载、推理任务时采用相同的降序键。游标只限制数据页，不能截断总数。
        let (active, timestamp, id) = after.unwrap_or((false, 0, ""));
        let limit = limit.clamp(1, 500);
        // 同一语句共享快照。空页仍保留一行总数，避免越过末尾时把总数误报为零。
        let (started, cursor) = if matches!(self, Self::Postgres(..)) {
            (
                "(extract(epoch from started_at)*1000)::bigint AS started_at",
                "to_timestamp($4::bigint/1000.0)",
            )
        } else {
            ("started_at", "$4")
        };
        let sql=format!("WITH page AS (
            SELECT id,interaction_id,run_id,worker_id,engine_id,upstream_model,route_purpose,status,{started},duration_ms,image_count,input_characters,audio_duration_ms,error_code,error_message
            FROM target_attempt_observations
            WHERE backend_kind='worker' AND worker_id=$1
              AND ($2 OR (status='running',started_at,id) < ($3,{cursor},$5))
            ORDER BY (status='running') DESC,started_at DESC,id DESC LIMIT $6
        ) SELECT totals.total, page.* FROM (
            SELECT COUNT(*) AS total FROM target_attempt_observations WHERE backend_kind='worker' AND worker_id=$1
        ) totals LEFT JOIN page ON TRUE ORDER BY (page.status='running') DESC,page.started_at DESC,page.id DESC");
        macro_rules! page {
            ($pool:expr) => {{
                let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(worker_id)
                    .bind(after.is_none())
                    .bind(active)
                    .bind(timestamp)
                    .bind(id)
                    .bind(limit)
                    .fetch_all($pool)
                    .await?;
                let first = rows.first().context("missing worker attempt count")?;
                let count = usize::try_from(first.try_get::<i64, _>("total")?)?;
                let items = if first.try_get::<Option<&str>, _>("id")?.is_none() {
                    Vec::new()
                } else {
                    rows.iter()
                        .map(WorkerTargetAttemptRecord::from_row)
                        .collect::<Result<Vec<_>, _>>()?
                };
                Ok((count, items))
            }};
        }
        match self {
            Self::Sqlite(pool, _) => page!(pool),
            Self::Postgres(pool, _) => page!(pool),
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn worker_attempts_count_and_cursor_are_independent_of_sample_size() -> anyhow::Result<()> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    let store = ObservationStore::Sqlite(
        pool.clone(),
        crate::flight_recorder::FlightRecorderEngine::degraded(),
    );
    assert!(
        store
            .list_worker_target_attempts("w", None, 2)
            .await
            .is_err()
    );
    sqlx::query("CREATE TABLE target_attempt_observations AS WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<601)
       SELECT CAST(n AS TEXT) AS id,NULL AS interaction_id,'r' AS run_id,'worker' AS backend_kind,'w' AS worker_id,NULL AS engine_id,NULL AS upstream_model,NULL AS route_purpose,
       CASE WHEN n=1 THEN 'running' ELSE 'done' END AS status,n AS started_at,NULL AS duration_ms,NULL AS image_count,NULL AS input_characters,NULL AS audio_duration_ms,NULL AS error_code,NULL AS error_message FROM seq").execute(&pool).await?;
    let (total, rows) = store.list_worker_target_attempts("w", None, 2).await?;
    assert_eq!(total, 601);
    assert_eq!((&*rows[0].id, &*rows[1].id), ("1", "601"));
    let (total, next) = store
        .list_worker_target_attempts("w", Some((false, 100, "100")), 2)
        .await?;
    assert_eq!(total, 601);
    assert_eq!(next[0].id, "99");
    let (count, empty) = store
        .list_worker_target_attempts("w", Some((false, 2, "2")), 2)
        .await?;
    assert_eq!(count, 601);
    assert!(empty.is_empty());
    let (count, empty) = store
        .list_worker_target_attempts("unknown", None, 2)
        .await?;
    assert_eq!(count, 0);
    assert!(empty.is_empty());
    Ok(())
}
