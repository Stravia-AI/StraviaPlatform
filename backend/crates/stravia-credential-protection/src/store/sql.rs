use super::*;

#[derive(Clone)]
pub enum SqlMappingStore {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

const PENDING_RETENTION: Duration = Duration::from_secs(60 * 60);

#[derive(sqlx::FromRow)]
struct MappingRow {
    reference: String,
    secret: String,
    #[sqlx(try_from = "String")]
    rule_ids: RuleIds,
    last_detected_at: i64,
}

impl From<MappingRow> for Mapping {
    fn from(row: MappingRow) -> Self {
        Self {
            reference: row.reference,
            secret: row.secret,
            rule_ids: row.rule_ids,
            last_detected_at: row.last_detected_at,
        }
    }
}

fn after(now: i64, retention: Duration) -> i64 {
    now.saturating_add(millis(retention))
}

impl SqlMappingStore {
    pub fn sqlite(pool: sqlx::SqlitePool) -> Self {
        Self::Sqlite(pool)
    }

    pub fn postgres(pool: sqlx::PgPool) -> Self {
        Self::Postgres(pool)
    }

    fn storage(&self, _error: sqlx::Error) -> RedactionError {
        RedactionError::Storage
    }

    /// 登记映射在一个成功回合里被使用：首次使用时发布，已发布的映射不再写库。
    ///
    /// 使用（出站替换、客户端重放历史、模型响应还原）不延长映射寿命，只有规则再次检出才续期
    /// （见 `intern`）。先用只读查询挑出尚未发布的引用，全部已发布时不开写事务：
    /// SQLite 的写事务独占唯一写锁并同步 WAL，热路径上每个回合都付这个代价没有必要。
    async fn publish(
        &self,
        principal: &Principal,
        references: &[String],
    ) -> Result<(), RedactionError> {
        if references.is_empty() {
            return Ok(());
        }
        let mut references: Vec<_> = references.iter().map(String::as_str).collect();
        references.sort_unstable();
        references.dedup();
        let principal = principal.continuation_key();
        let timestamp = now();
        match self {
            Self::Sqlite(pool) => {
                let mut due = Vec::new();
                for references in references.chunks(400) {
                    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT reference FROM reversible_redaction_mappings WHERE principal = ",
                    );
                    query
                        .push_bind(&principal)
                        .push(" AND published_at IS NULL AND reference IN (");
                    let mut list = query.separated(", ");
                    for reference in references {
                        list.push_bind(*reference);
                    }
                    list.push_unseparated(")");
                    due.extend(
                        query
                            .build_query_scalar::<String>()
                            .fetch_all(pool)
                            .await
                            .map_err(|error| self.storage(error))?,
                    );
                }
                if due.is_empty() {
                    return Ok(());
                }
                let mut transaction = pool
                    .begin_write()
                    .await
                    .map_err(|error| self.storage(error))?;
                for references in due.chunks(400) {
                    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "UPDATE reversible_redaction_mappings SET pending_until = NULL, published_at = ",
                    );
                    query
                        .push_bind(timestamp)
                        .push(" WHERE principal = ")
                        .push_bind(&principal)
                        .push(" AND published_at IS NULL AND reference IN (");
                    let mut list = query.separated(", ");
                    for reference in references {
                        list.push_bind(reference.as_str());
                    }
                    list.push_unseparated(")");
                    query
                        .build()
                        .execute(&mut *transaction)
                        .await
                        .map_err(|error| self.storage(error))?;
                }
                transaction
                    .commit()
                    .await
                    .map_err(|error| self.storage(error))?;
            }
            Self::Postgres(pool) => {
                let mut due = Vec::new();
                for references in references.chunks(400) {
                    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                        "SELECT reference FROM reversible_redaction_mappings WHERE principal = ",
                    );
                    query
                        .push_bind(&principal)
                        .push(" AND published_at IS NULL AND reference IN (");
                    let mut list = query.separated(", ");
                    for reference in references {
                        list.push_bind(*reference);
                    }
                    list.push_unseparated(")");
                    due.extend(
                        query
                            .build_query_scalar::<String>()
                            .fetch_all(pool)
                            .await
                            .map_err(|error| self.storage(error))?,
                    );
                }
                if due.is_empty() {
                    return Ok(());
                }
                // 按引用排序，使并发批量发布以同一顺序锁行。
                due.sort_unstable();
                let mut transaction = pool.begin().await.map_err(|error| self.storage(error))?;
                // PG 18 回收只领取未锁定的候选行；发布与登记按主体互斥。
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                    .bind(&principal)
                    .execute(&mut *transaction)
                    .await
                    .map_err(|error| self.storage(error))?;
                for references in due.chunks(400) {
                    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                        "UPDATE reversible_redaction_mappings SET pending_until = NULL, gc_candidate_at = last_detected_at, published_at = to_timestamp(",
                    );
                    query
                        .push_bind(timestamp)
                        .push("::bigint / 1000.0) WHERE principal = ")
                        .push_bind(&principal)
                        .push(" AND published_at IS NULL AND reference IN (");
                    let mut list = query.separated(", ");
                    for reference in references {
                        list.push_bind(reference.as_str());
                    }
                    list.push_unseparated(")");
                    query
                        .build()
                        .execute(&mut *transaction)
                        .await
                        .map_err(|error| self.storage(error))?;
                }
                transaction
                    .commit()
                    .await
                    .map_err(|error| self.storage(error))?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl MappingStore for SqlMappingStore {
    async fn active(&self, principal: &Principal) -> Result<MappingSnapshot, RedactionError> {
        let principal = principal.continuation_key();
        match self {
            Self::Sqlite(pool) => sqlx::query_as::<_, MappingRow>(
                "SELECT reference, secret, rule_ids, last_detected_at FROM reversible_redaction_mappings \
                 WHERE principal = ? ORDER BY reference",
            )
            .bind(principal)
            .fetch_all(pool)
            .await
            .map(|rows| Arc::new(rows.into_iter().map(Mapping::from).collect()))
            .map_err(|error| self.storage(error)),
            Self::Postgres(pool) => sqlx::query_as::<_, MappingRow>(
                "SELECT reference, secret, rule_ids::text, (extract(epoch FROM last_detected_at)*1000)::bigint AS last_detected_at FROM reversible_redaction_mappings \
                 WHERE principal = $1 ORDER BY reference",
            )
            .bind(principal)
            .fetch_all(pool)
            .await
            .map(|rows| Arc::new(rows.into_iter().map(Mapping::from).collect()))
            .map_err(|error| self.storage(error)),
        }
    }

    async fn any_active(&self) -> Result<bool, RedactionError> {
        match self {
            Self::Sqlite(pool) => {
                sqlx::query_scalar::<_, i64>("SELECT 1 FROM reversible_redaction_mappings LIMIT 1")
                    .fetch_optional(pool)
                    .await
                    .map(|row| row.is_some())
                    .map_err(|error| self.storage(error))
            }
            Self::Postgres(pool) => {
                sqlx::query_scalar::<_, i32>("SELECT 1 FROM reversible_redaction_mappings LIMIT 1")
                    .fetch_optional(pool)
                    .await
                    .map(|row| row.is_some())
                    .map_err(|error| self.storage(error))
            }
        }
    }

    async fn intern(
        &self,
        principal: &Principal,
        secrets: &[DetectedSecret],
    ) -> Result<InternedMappings, RedactionError> {
        if secrets.is_empty() {
            return Ok(InternedMappings {
                mappings: Vec::new(),
                created: Vec::new(),
                renewed: false,
            });
        }
        let principal = principal.continuation_key();
        let mut mappings = Vec::with_capacity(secrets.len());
        let mut created = Vec::new();
        let mut renewed = false;
        // Serialize lookup-and-insert across processes, not just this store instance.
        // Secrets can be arbitrarily long (e.g. private keys), so do not B-tree index them.
        match self {
            Self::Sqlite(pool) => {
                let mut transaction = pool
                    .begin_write()
                    .await
                    .map_err(|error| self.storage(error))?;
                let now = now();
                let renew_before = now.saturating_sub(millis(RENEWAL_GRANULARITY));
                for secret in secrets {
                    let existing = sqlx::query_as::<_, MappingRow>(
                        "SELECT reference, secret, rule_ids, last_detected_at FROM reversible_redaction_mappings \
                         WHERE principal = ? AND secret = ?",
                    )
                    .bind(&principal)
                    .bind(&secret.secret)
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(|error| self.storage(error))?;
                    // 已过期但尚未回收的映射也在这里续期并复用原占位符；检出时间在节流间隔内不重复写。
                    let existing = match existing.map(Mapping::from) {
                        Some(mut mapping) if mapping.last_detected_at < renew_before => {
                            let updated = sqlx::query(
                                "UPDATE reversible_redaction_mappings \
                                 SET last_detected_at = MAX(last_detected_at, ?) WHERE reference = ?",
                            )
                            .bind(now)
                            .bind(&mapping.reference)
                            .execute(&mut *transaction)
                            .await
                            .map_err(|error| self.storage(error))?
                            .rows_affected();
                            if updated == 0 {
                                None
                            } else {
                                mapping.last_detected_at = mapping.last_detected_at.max(now);
                                renewed = true;
                                Some(mapping)
                            }
                        }
                        other => other,
                    };
                    let mapping = match existing {
                        Some(mapping) => mapping,
                        None => {
                            created.push(mappings.len());
                            let reference = crate::marker::new_reference();
                            let rule_ids = serde_json::to_string(&secret.rule_ids)
                                .map_err(|_| RedactionError::Storage)?;
                            sqlx::query(
                                "INSERT INTO reversible_redaction_mappings \
                                 (reference, principal, secret, rule_ids, created_at, last_detected_at, pending_until) \
                                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                            ).bind(&reference).bind(&principal).bind(&secret.secret).bind(&rule_ids).bind(now).bind(now)
                                .bind(after(now, PENDING_RETENTION))
                                .execute(&mut *transaction).await.map_err(|error| self.storage(error))?;
                            Mapping {
                                reference,
                                secret: secret.secret.clone(),
                                rule_ids: secret.rule_ids.clone().into(),
                                last_detected_at: now,
                            }
                        }
                    };
                    mappings.push(mapping);
                }
                transaction
                    .commit()
                    .await
                    .map_err(|error| self.storage(error))?;
            }
            Self::Postgres(pool) => {
                let mut transaction = pool.begin().await.map_err(|error| self.storage(error))?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                    .bind(&principal)
                    .execute(&mut *transaction)
                    .await
                    .map_err(|error| self.storage(error))?;
                let now = now();
                let renew_before = now.saturating_sub(millis(RENEWAL_GRANULARITY));
                for secret in secrets {
                    let existing = sqlx::query_as::<_, MappingRow>(
                        "SELECT reference, secret, rule_ids::text, (extract(epoch FROM last_detected_at)*1000)::bigint AS last_detected_at FROM reversible_redaction_mappings \
                         WHERE principal = $1 AND secret = $2",
                    )
                    .bind(&principal)
                    .bind(&secret.secret)
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(|error| self.storage(error))?;
                    // 已过期但尚未回收的映射也在这里续期并复用原占位符；检出时间在节流间隔内不重复写。
                    // 回收事务可能在上面的读取之后删除该行（它只靠行锁与本事务排队）；
                    // UPDATE 等到行锁释放后发现行已不在，就按新秘密重建，不能返回一个已被删除的占位符。
                    let existing = match existing.map(Mapping::from) {
                        Some(mut mapping) if mapping.last_detected_at < renew_before => {
                            let updated = sqlx::query(
                                "UPDATE reversible_redaction_mappings \
                                 SET gc_candidate_at = COALESCE(pending_until, to_timestamp($1::bigint / 1000.0)),
                                     last_detected_at = GREATEST(last_detected_at, to_timestamp($1::bigint / 1000.0)) WHERE reference = $2",
                            )
                            .bind(now)
                            .bind(&mapping.reference)
                            .execute(&mut *transaction)
                            .await
                            .map_err(|error| self.storage(error))?
                            .rows_affected();
                            if updated == 0 {
                                None
                            } else {
                                mapping.last_detected_at = mapping.last_detected_at.max(now);
                                renewed = true;
                                Some(mapping)
                            }
                        }
                        other => other,
                    };
                    let mapping = match existing {
                        Some(mapping) => mapping,
                        None => {
                            created.push(mappings.len());
                            let reference = crate::marker::new_reference();
                            let rule_ids = serde_json::to_string(&secret.rule_ids)
                                .map_err(|_| RedactionError::Storage)?;
                            sqlx::query(
                                "INSERT INTO reversible_redaction_mappings \
                                 (reference, principal, secret, rule_ids, created_at, last_detected_at, pending_until, gc_candidate_at) \
                                 VALUES ($1, $2, $3, $4::jsonb, to_timestamp($5::bigint / 1000.0), to_timestamp($5::bigint / 1000.0), to_timestamp($6::bigint / 1000.0), to_timestamp($6::bigint / 1000.0))",
                            ).bind(&reference).bind(&principal).bind(&secret.secret).bind(&rule_ids).bind(now)
                                .bind(after(now, PENDING_RETENTION))
                                .execute(&mut *transaction).await.map_err(|error| self.storage(error))?;
                            Mapping {
                                reference,
                                secret: secret.secret.clone(),
                                rule_ids: secret.rule_ids.clone().into(),
                                last_detected_at: now,
                            }
                        }
                    };
                    mappings.push(mapping);
                }
                transaction
                    .commit()
                    .await
                    .map_err(|error| self.storage(error))?;
            }
        }
        Ok(InternedMappings {
            mappings,
            created,
            renewed,
        })
    }

    async fn publish(
        &self,
        principal: &Principal,
        references: &[String],
    ) -> Result<(), RedactionError> {
        SqlMappingStore::publish(self, principal, references).await
    }

    async fn plaintext(&self, reference: &str) -> Result<Option<String>, RedactionError> {
        match self {
            Self::Sqlite(pool) => sqlx::query_scalar(
                "SELECT secret FROM reversible_redaction_mappings \
                 WHERE reference = ?",
            )
            .bind(reference)
            .fetch_optional(pool)
            .await
            .map_err(|error| self.storage(error)),
            Self::Postgres(pool) => sqlx::query_scalar(
                "SELECT secret FROM reversible_redaction_mappings \
                 WHERE reference = $1",
            )
            .bind(reference)
            .fetch_optional(pool)
            .await
            .map_err(|error| self.storage(error)),
        }
    }

    /// 期限扫描负责入队，队列回收是唯一删除方；返回本轮删除的映射数。
    ///
    /// 已发布的映射在 `last_detected_at` 不晚于 [`expiry_cutoff`] 且没有历史引用时回收；
    /// 仍被引用的过期映射保留给还原，最后一个引用释放时由触发器入队，领取时再复查。
    /// 未发布的映射按 `pending_until`。
    ///
    /// `last_detected_at` 会被再次检出推后，但扫描水位仍然安全：续期写入的总是当前时间，
    /// 大于任何已扫描过的视界，所以被续期的行只会在之后的扫描里重新进入范围；
    /// 已入队的行被续期后，领取时按最新的 `last_detected_at` 复查并移出队列。
    async fn sweep(&self, now: i64, retention: Duration) -> Result<u64, RedactionError> {
        let threshold = expiry_cutoff(now, retention);
        macro_rules! sweep {
            ($store:expr, $pool:expr, $skip_locked:literal) => {{
                let store = $store;
                let pool = $pool;
                {
                    let mut tx = pool
                        .begin_write()
                        .await
                        .map_err(|error| store.storage(error))?;
                    for (name, column, horizon, filter) in [
                        (WATERMARK_PENDING, "pending_until", now, ""),
                        // 未发布的行 `last_detected_at` 只是创建时刻，由 `pending_until` 负责。
                        (WATERMARK_LAST_DETECTED, "last_detected_at", threshold, " AND m.published_at IS NOT NULL"),
                    ] {
                        let watermark: i64 = sqlx::query_scalar(
                            "SELECT position FROM history_retention_watermarks WHERE name = $1",
                        ).bind(name).fetch_one(&mut *tx).await.map_err(|error| store.storage(error))?;
                        if horizon < watermark {
                            sqlx::query("UPDATE history_retention_watermarks SET position = $2 WHERE name = $1")
                                .bind(name).bind(horizon).execute(&mut *tx).await.map_err(|error| store.storage(error))?;
                            continue;
                        }
                        let query = format!(
                            "INSERT INTO redaction_mapping_gc(reference) \
                             SELECT m.reference FROM reversible_redaction_mappings m \
                             WHERE m.{column} > $1 AND m.{column} <= $2{filter} \
                             AND NOT EXISTS(SELECT 1 FROM turn_node_redaction_mappings r WHERE r.reference=m.reference) \
                             ON CONFLICT(reference) DO NOTHING",
                        );
                        sqlx::query(sqlx::AssertSqlSafe(query.as_str()))
                            .bind(watermark).bind(horizon)
                            .execute(&mut *tx).await.map_err(|error| store.storage(error))?;
                        sqlx::query("UPDATE history_retention_watermarks SET position = $2 WHERE name = $1")
                            .bind(name).bind(horizon).execute(&mut *tx).await.map_err(|error| store.storage(error))?;
                    }
                    tx.commit().await.map_err(|error| store.storage(error))?;
                }
                let mut removed = 0u64;
                loop {
                    let mut tx = pool
                        .begin_write()
                        .await
                        .map_err(|error| store.storage(error))?;
                    let claim = format!(
                        "SELECT g.reference FROM redaction_mapping_gc g \
                         JOIN reversible_redaction_mappings m ON m.reference = g.reference \
                         ORDER BY g.reference LIMIT {SWEEP_BATCH}{}",
                        $skip_locked,
                    );
                    let claimed: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(claim.as_str()))
                        .fetch_all(&mut *tx).await.map_err(|error| store.storage(error))?;
                    if claimed.is_empty() {
                        tx.commit().await.map_err(|error| store.storage(error))?;
                        break;
                    }
                    for reference in &claimed {
                        let deleted = sqlx::query(
                            "DELETE FROM reversible_redaction_mappings WHERE reference = $1 \
                             AND ((published_at IS NULL AND pending_until <= $2) \
                                  OR (published_at IS NOT NULL AND last_detected_at <= $3)) \
                             AND NOT EXISTS(SELECT 1 FROM turn_node_redaction_mappings r WHERE r.reference=reversible_redaction_mappings.reference)",
                        )
                        .bind(reference).bind(now).bind(threshold)
                        .execute(&mut *tx).await.map_err(|error| store.storage(error))?.rows_affected();
                        if deleted == 0 {
                            sqlx::query("DELETE FROM redaction_mapping_gc WHERE reference = $1")
                                .bind(reference).execute(&mut *tx).await.map_err(|error| store.storage(error))?;
                        } else {
                            removed = removed.saturating_add(deleted);
                        }
                    }
                    tx.commit().await.map_err(|error| store.storage(error))?;
                }
                Ok(removed)
            }};
        }
        match self {
            Self::Sqlite(pool) => sweep!(self, pool, ""),
            Self::Postgres(pool) => {
                // collect_domain3 尚未接入 HistoryMaintenance；沿用其候选列和行锁协议，
                // 每轮只领一个批次，是否继续由外层历史回收统一决定。
                let mut tx = pool.begin().await.map_err(|error| self.storage(error))?;
                // v1 只迁移了旧队列中的标记。未标记的行到期且无引用时，在同一批次补标。
                let due = sqlx::query_scalar::<_, String>(
                    "WITH due AS MATERIALIZED (
                     SELECT m.reference FROM reversible_redaction_mappings m
                     WHERE (m.gc_candidate_at IS NULL OR m.gc_candidate_at <= to_timestamp($1::bigint/1000.0))
                       AND ((published_at IS NULL AND pending_until <= to_timestamp($1::bigint/1000.0))
                         OR (published_at IS NOT NULL AND last_detected_at <= to_timestamp($2::bigint/1000.0)))
                       AND NOT EXISTS(SELECT FROM turn_node_redaction_mappings r WHERE r.reference=m.reference)
                     ORDER BY m.gc_candidate_at, m.reference LIMIT $3 FOR UPDATE SKIP LOCKED
                     ), marked AS (
                         UPDATE reversible_redaction_mappings SET gc_candidate_at=to_timestamp($1::bigint/1000.0)
                         WHERE gc_candidate_at IS NULL AND reference IN (SELECT reference FROM due)
                     ) SELECT reference FROM due",
                )
                .bind(now)
                .bind(threshold)
                .bind(SWEEP_BATCH)
                .fetch_all(&mut *tx)
                .await
                .map_err(|error| self.storage(error))?;
                // 取锁之后用新快照复查引用，覆盖领取过程中刚提交的外键。
                let removed = sqlx::query(
                    "DELETE FROM reversible_redaction_mappings m WHERE reference = ANY($1)
                     AND NOT EXISTS(SELECT FROM turn_node_redaction_mappings r WHERE r.reference=m.reference)",
                )
                .bind(&due)
                .execute(&mut *tx)
                .await
                .map_err(|error| self.storage(error))?
                .rows_affected();
                tx.commit().await.map_err(|error| self.storage(error))?;
                Ok(removed)
            }
        }
    }
}

const SWEEP_BATCH: i64 = 512;
const WATERMARK_PENDING: &str = "reversible_redaction_mappings.pending_until";
const WATERMARK_LAST_DETECTED: &str = "reversible_redaction_mappings.last_detected_at";
