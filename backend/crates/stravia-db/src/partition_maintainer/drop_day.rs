//! 分区与外键触发器必须一起消失。CONCURRENTLY 有两个独立提交点，即使
//! FINALIZE 成功，之后 DROP 失败也会留下 pg_inherits 不再可见的孤表。
use super::*;
use std::fmt::Write;

// 先 NOWAIT 获取父表和到期叶子，FK 隐式锁用短 lock_timeout 兜底。
const BEGIN_DDL: &str = "SET LOCAL lock_timeout='50ms'; SET LOCAL synchronous_commit=on;";

// 单表入口不能仅从叶名推断日期。按已锁定叶的真实键清理；0013 恢复
// 遗留的半卸载叶时，0014 投影表尚未创建。
pub(super) fn tail_cleanup_sql(child: &str) -> String {
    format!(
        "DO $cleanup$ BEGIN IF to_regclass('observation_tail_source_index') IS NOT NULL THEN
        DELETE FROM observation_tail_source_index t USING {child} s
        WHERE t.partition_day=s.partition_day AND t.run_id=s.run_id;
        END IF; END $cleanup$;"
    )
}

pub(super) fn append_cleanup(sql: &mut String, parent: &str, child: &str, day: Option<NaiveDate>) {
    match parent {
        "observation_events" => {
            if day.is_none() {
                let _ = write!(sql,"DO $dirty$ BEGIN IF to_regclass('content_gc_dirty_scopes') IS NOT NULL THEN
                    INSERT INTO content_gc_dirty_scopes(scope_id)
                    SELECT DISTINCT s.id FROM {child} e JOIN observation_member_index m ON m.id=e.interaction_id AND m.partition_day=e.partition_day
                    JOIN content_scopes s ON s.principal='api-key:'||m.principal ORDER BY s.id
                    ON CONFLICT (scope_id) DO UPDATE SET marked_at = clock_timestamp(); END IF; END $dirty$;");
            }
            let _ = write!(sql,"INSERT INTO history_retention_watermarks AS w (name, position)
                SELECT 'observation_events.sequence', max(sequence) FROM {child} HAVING max(sequence) IS NOT NULL
                ON CONFLICT (name) DO UPDATE SET position=greatest(w.position,excluded.position), updated_at=now()
                WHERE w.position < excluded.position;");
        }
        "observation_tail_sources" if day.is_none() => sql.push_str(&tail_cleanup_sql(child)),
        _ => {}
    }
    let (projection, key) = match parent {
        "observation_events" => ("observation_event_keys", "sequence"),
        "interaction_observations" => ("observation_member_index", "id"),
        _ => return,
    };
    // 整日入口已核验真实边界；单叶入口只能按实际键删除。旧库恢复 pending 时尚无投影。
    let predicate = match day {
        Some(day) => format!("WHERE partition_day=DATE '{day}'"),
        None => {
            format!("t USING {child} s WHERE t.partition_day=s.partition_day AND t.{key}=s.{key}")
        }
    };
    let _ = write!(
        sql,
        "DO $projection$ BEGIN IF to_regclass('{projection}') IS NOT NULL THEN
        DELETE FROM {projection} {predicate}; END IF; END $projection$;"
    );
}

fn append_drop(sql: &mut String, parent: &str, child: &str, pending: bool, day: Option<NaiveDate>) {
    append_cleanup(sql, parent, child, day);
    // 0013：外键两端已在同一日族内，按逆拓扑直接删叶子；不使用 CASCADE。
    // 单表入口没有核验归属，仍需 DETACH 确认父子关系。
    if day.is_some() {
        let _ = write!(sql, "DROP TABLE {child};");
        return;
    }
    let finalize = if pending { " FINALIZE" } else { "" };
    let _ = write!(
        sql,
        "ALTER TABLE {parent} DETACH PARTITION {child}{finalize}; DROP TABLE {child};"
    );
}

impl PartitionMaintainer {
    pub(super) async fn drop_partition(
        &self,
        parent: &str,
        child: &str,
        pending: bool,
    ) -> Result<(), DbError> {
        self.guard_detach(parent, child).await?;
        let mut conn = self.pool.acquire().await.map_err(map_sqlx_error)?;
        Self::drop_on_connection(&mut conn, parent, child, pending).await
    }

    async fn drop_on_connection(
        conn: &mut sqlx::PgConnection,
        parent: &str,
        child: &str,
        pending: bool,
    ) -> Result<(), DbError> {
        validate_detach_parent(parent)?;
        validate_sql_identifier("parent_table", parent)?;
        validate_sql_identifier("child_table", child)?;
        let mut sql = format!(
            "{BEGIN_DDL} LOCK TABLE ONLY {parent}, {child} IN ACCESS EXCLUSIVE MODE NOWAIT;"
        );
        append_drop(&mut sql, parent, child, pending, None);
        // 锁超时的 ErrorResponse 可能先于服务端清理到达；返回前等到回滚完成，
        // 避免随后的维护连接与本轮刚失败的 DROP 争抢同一父表。
        let mut tx = conn.begin().await.map_err(map_sqlx_error)?;
        if let Err(error) = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await
        {
            if let Err(rollback) = tx.rollback().await {
                tracing::warn!(%rollback, %child, "partition drop rollback failed");
            }
            return Err(map_sqlx_error(error));
        }
        tx.commit().await.map_err(map_sqlx_error)
    }

    /// 迁移独占连接和维护器会话锁，不能另借池连接（单连接模式会互等）。
    pub(crate) async fn recover_pending_days(conn: &mut sqlx::PgConnection) -> Result<(), DbError> {
        let legacy = sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('observation_event_contents') IS NOT NULL",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
        for parent in legacy
            .then_some("observation_event_contents")
            .into_iter()
            .chain(CE_DAILY_DETACH_ORDER.iter().copied())
        {
            for child in Self::pending_on_connection(conn, parent).await? {
                Self::drop_on_connection(conn, parent, &child, true).await?;
            }
        }
        Ok(())
    }

    /// 只枚举目录中实际挂载的整日候选；执行时重新核对归属。
    pub async fn expired_history_days(&self, cutoff: NaiveDate) -> Result<Vec<NaiveDate>, DbError> {
        let parent = "interaction_observations";
        Ok(self
            .list_child_partitions(parent)
            .await?
            .into_iter()
            .filter_map(|child| parse_daily_partition_date(parent, &child))
            .filter(|day| *day < cutoff)
            .collect())
    }

    /// Writer 已通过用量屏障。只提交完整、完全到期的日族；不满足时交回行删。
    pub async fn drop_history_day(
        &self,
        day: NaiveDate,
        cutoff: DateTime<Utc>,
        ddl_budget: Duration,
    ) -> Result<Option<(Vec<String>, u64)>, DbError> {
        if day >= cutoff.date_naive() || !(1..=9999).contains(&day.year()) {
            return Ok(None);
        }
        let mut backoff = [5, 15].into_iter();
        loop {
            self.guard_rollup_day(day).await?;
            let mut tx = self.pool.begin().await.map_err(map_sqlx_error)?;
            match Self::try_drop_day(&mut tx, day, cutoff, ddl_budget).await {
                Ok(Some(removed)) => {
                    tx.commit().await.map_err(map_sqlx_error)?;
                    return Ok(Some(removed));
                }
                Ok(None) => {
                    tx.rollback().await.map_err(map_sqlx_error)?;
                    return Ok(None);
                }
                Err(error) => {
                    if let Err(rollback) = tx.rollback().await {
                        tracing::warn!(%rollback, %day, "history day rollback failed");
                        return Err(map_sqlx_error(error));
                    }
                    if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03")
                        && let Some(ms) = backoff.next()
                    {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        continue;
                    }
                    return Err(map_sqlx_error(error));
                }
            }
        }
    }

    async fn try_drop_day(
        tx: &mut sqlx::PgConnection,
        day: NaiveDate,
        cutoff: DateTime<Utc>,
        ddl_budget: Duration,
    ) -> Result<Option<(Vec<String>, u64)>, sqlx::Error> {
        // 预建周期释放了会话锁，每个 Writer 批次独立争取同一把事务锁。
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
            .bind(PARTITION_MAINTAINER_ADVISORY_LOCK_KEY)
            .fetch_one(&mut *tx)
            .await?;
        if !acquired {
            return Ok(None);
        }
        let timeout_ms = ddl_budget.as_millis().clamp(1, i32::MAX as u128);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "{BEGIN_DDL} SET LOCAL statement_timeout={timeout_ms};"
        )))
        .execute(&mut *tx)
        .await?;
        let suffix = day.format("%Y%m%d").to_string();
        let children = CE_DAILY_DETACH_ORDER
            .iter()
            .map(|parent| format!("{parent}_p{suffix}"))
            .collect::<Vec<_>>()
            .join(", ");
        // 先无排他锁预判，再固定当日叶子，重检归属和过期条件。SHARE 允许读，阻止
        // 写入、换挂和并发卸载；读取失效清单时不阻塞其他日期或全局正文访问。
        for locked in [false, true] {
            if locked {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "LOCK TABLE {children} IN SHARE MODE NOWAIT"
                )))
                .execute(&mut *tx)
                .await?;
            }
            let attached: i64 = sqlx::query_scalar("SELECT count(*) FROM unnest($1::text[]) AS parents(name)
            JOIN pg_inherits i ON i.inhparent=to_regclass(name) AND i.inhrelid=to_regclass(name||'_p'||$2)
            JOIN pg_class c ON c.oid=i.inhrelid
            WHERE c.relnamespace=quote_ident(current_schema())::regnamespace AND NOT i.inhdetachpending
            AND pg_get_expr(c.relpartbound,c.oid)=format('FOR VALUES FROM (%L) TO (%L)', $3::date, $3::date+1)")
            .bind(CE_DAILY_DETACH_ORDER).bind(&suffix).bind(day).fetch_one(&mut *tx).await?;
            if attached != CE_DAILY_DETACH_ORDER.len() as i64 {
                return Ok(None);
            }
            let eligible: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT NOT EXISTS(SELECT FROM interaction_observations_p{suffix} WHERE last_active_at>$1 OR status IN ('running','waiting_client'))
            AND NOT EXISTS(SELECT FROM rejected_request_observations_p{suffix} WHERE occurred_at>$1)")))
            .persistent(false).bind(cutoff).fetch_one(&mut *tx).await?;
            if !eligible {
                return Ok(None);
            }
        }
        let ids = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM interaction_observations_p{suffix}"
        )))
        .persistent(false)
        .fetch_all(&mut *tx)
        .await?;
        let rejected: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM rejected_request_observations_p{suffix}"
        )))
        .persistent(false)
        .fetch_one(&mut *tx)
        .await?;
        // 已锁定且确认日界的叶子不会再接受写入。先按主键前缀清理，
        // 避免持父表排他锁扫描当天的投影；后续 DDL 失败则一并回滚。
        sqlx::query("DELETE FROM observation_tail_source_index WHERE partition_day=$1")
            .bind(day)
            .execute(&mut *tx)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO content_gc_dirty_scopes(scope_id)
            SELECT DISTINCT s.id FROM interaction_observations_p{suffix} i
            JOIN content_scopes s ON s.principal='api-key:'||i.principal ORDER BY s.id
            ON CONFLICT (scope_id) DO UPDATE SET marked_at = clock_timestamp()"
        )))
        .persistent(false)
        .execute(&mut *tx)
        .await?;
        // PG 对多语句分别计时。将所有 DDL 放入一个匿名块，超出预算时服务端
        // 取消整个块，避免持锁跨过多个超时窗口。标识符仅来自 CE 常量和日期。
        let mut sql = format!(
            "DO $retention$ BEGIN LOCK TABLE ONLY {}, {children} IN ACCESS EXCLUSIVE MODE NOWAIT; ",
            CE_DAILY_DETACH_ORDER.join(", ONLY ")
        );
        for parent in CE_DAILY_DETACH_ORDER {
            append_drop(
                &mut sql,
                parent,
                &format!("{parent}_p{suffix}"),
                false,
                Some(day),
            );
        }
        sql.push_str(" END $retention$;");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await?;
        Ok(Some((ids, rejected as u64)))
    }
}
