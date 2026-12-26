use super::*;

pub(super) async fn issue_enrollment_token(
    store: &Pg18DomainStore,
    worker_id: &str,
    ttl_ms: i64,
    now: i64,
) -> anyhow::Result<IssuedEnrollmentToken> {
    anyhow::ensure!(ttl_ms > 0, "enrollment token ttl_ms must be positive");
    let expires_at = now
        .checked_add(ttl_ms)
        .context("enrollment token expires_at overflow")?;
    let raw_token = generate_enrollment_token();
    let token_hash = sha256_hex(raw_token.as_bytes());
    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM workers WHERE id = $1 FOR KEY SHARE")
            .bind(worker_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
    anyhow::ensure!(exists.is_some(), "worker not found: {worker_id}");
    sqlx::query(
        "INSERT INTO worker_enrollment_tokens \
             (token_hash, worker_id, expires_at, consumed_at, revoked_at, created_at) \
             VALUES ($1, $2, $3, NULL, NULL, $4)",
    )
    .bind(&token_hash)
    .bind(worker_id)
    .bind(utc(expires_at)?)
    .bind(utc(now)?)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;
    tx.commit().await.map_err(map_sqlx_error)?;
    Ok(IssuedEnrollmentToken {
        token: RedactedSecret::new(raw_token),
        record: WorkerEnrollmentTokenRecord {
            token_hash,
            worker_id: worker_id.to_owned(),
            expires_at,
            consumed_at: None,
            revoked_at: None,
            created_at: now,
        },
    })
}

pub(super) async fn consume_enrollment_token(
    store: &Pg18DomainStore,
    raw_token: &str,
    now: i64,
) -> anyhow::Result<Option<ConsumeEnrollmentResult>> {
    let token_hash = sha256_hex(raw_token.as_bytes());
    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    // 子查询只定位节点，不先锁令牌；争用者在节点锁内重新判断消费条件。
    let Some(worker_row) = sqlx::query_as::<_, WorkerRow>(
        "SELECT * FROM workers WHERE id = \
         (SELECT worker_id FROM worker_enrollment_tokens WHERE token_hash=$1) FOR UPDATE",
    )
    .bind(&token_hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_sqlx_error)?
    else {
        return Ok(None);
    };
    let worker = worker_row.try_into_record()?;
    let updated_token = sqlx::query(
            "UPDATE worker_enrollment_tokens \
             SET consumed_at = $1 \
             WHERE token_hash = $2 AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at > $1 AND worker_id=$3",
        )
        .bind(utc(now)?)
        .bind(&token_hash)
        .bind(&worker.id)
        .execute(&mut *tx)
        .await.map_err(map_sqlx_error)?;
    if updated_token.rows_affected() != 1 {
        return Ok(None);
    }

    anyhow::ensure!(
        worker.admin_state != WorkerAdminState::Disabled,
        "worker is disabled"
    );

    sqlx::query(
        "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = $1 AND status <> 'revoked'",
    )
    .bind(&worker.id)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;

    let (key_id, raw_cred, secret_hash) = generate_worker_credential();
    sqlx::query(
        "INSERT INTO worker_credentials \
             (key_id, worker_id, secret_hash, status, expires_at, created_at, last_used_at) \
             VALUES ($1, $2, $3, 'active', NULL, $4, NULL)",
    )
    .bind(&key_id)
    .bind(&worker.id)
    .bind(&secret_hash)
    .bind(utc(now)?)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;

    let next_state = match worker.admin_state {
        WorkerAdminState::Pending | WorkerAdminState::Revoked => WorkerAdminState::Active,
        other => other,
    };
    let updated_worker = sqlx::query_as::<_, WorkerRow>(
        "UPDATE workers SET admin_state = $1, updated_at = $2 WHERE id = $3 RETURNING *",
    )
    .bind(admin_state_as_str(next_state))
    .bind(utc(now)?)
    .bind(&worker.id)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_sqlx_error)?
    .try_into_record()?;
    tx.commit().await.map_err(map_sqlx_error)?;

    Ok(Some(ConsumeEnrollmentResult {
        worker: updated_worker,
        credential: IssuedWorkerCredential {
            credential: RedactedSecret::new(raw_cred),
            record: WorkerCredentialRecord {
                key_id,
                worker_id: worker.id,
                secret_hash,
                status: WorkerCredentialStatus::Active,
                expires_at: None,
                created_at: now,
                last_used_at: None,
            },
        },
    }))
}

async fn read_verified_credential(
    store: &Pg18DomainStore,
    key_id: &str,
    secret: &str,
    now: i64,
) -> anyhow::Result<Option<VerifiedWorkerCredential>> {
    #[derive(sqlx::FromRow)]
    struct VerificationRow {
        #[sqlx(flatten)]
        worker: WorkerRow,
        #[sqlx(flatten)]
        credential: WorkerCredentialRow,
    }
    // 单条 JOIN 使用同一 MVCC 快照，不与心跳或其他只读鉴权争用行锁。
    let Some(row) = sqlx::query_as::<_, VerificationRow>(
        "SELECT w.*, c.key_id, c.worker_id, c.secret_hash, c.status, c.expires_at, \
                c.created_at AS credential_created_at, c.last_used_at \
         FROM worker_credentials c JOIN workers w ON w.id = c.worker_id WHERE c.key_id = $1",
    )
    .bind(key_id)
    .fetch_optional(store.pool.primary())
    .await
    .map_err(map_sqlx_error)?
    else {
        return Ok(None);
    };
    let cred = row.credential.try_into_record()?;
    let valid_state = match cred.status {
        WorkerCredentialStatus::Active => true,
        WorkerCredentialStatus::Retiring => cred.expires_at.is_some_and(|exp| exp > now),
        WorkerCredentialStatus::Revoked => false,
    };
    if !valid_state || !verify_secret_hash(secret, &cred.secret_hash) {
        return Ok(None);
    }
    Ok(Some(VerifiedWorkerCredential {
        worker: row.worker.try_into_record()?,
        credential: cred,
    }))
}

pub(super) async fn verify_worker_credential(
    store: &Pg18DomainStore,
    raw_credential: &str,
    now: i64,
    touch_last_used: bool,
) -> anyhow::Result<Option<VerifiedWorkerCredential>> {
    let Some((key_id, secret)) = parse_worker_credential(raw_credential) else {
        return Ok(None);
    };
    let Some(mut verified) = read_verified_credential(store, key_id, secret, now).await? else {
        return Ok(None);
    };
    // 最近使用时间每秒至多刷新一次。快照内先过滤，写入时再检查并发刷新、吊销和轮换。
    let cutoff = now.saturating_sub(1000);
    if !touch_last_used
        || verified
            .credential
            .last_used_at
            .is_some_and(|last| last > cutoff)
    {
        return Ok(Some(verified));
    }
    let updated = sqlx::query_as::<_, WorkerCredentialRow>(
        "UPDATE worker_credentials SET last_used_at = $1 \
         WHERE key_id = $2 AND (last_used_at IS NULL OR last_used_at <= $3) \
           AND (status = 'active' OR (status = 'retiring' AND expires_at > $1)) \
         RETURNING key_id, worker_id, secret_hash, status, expires_at, created_at AS credential_created_at, last_used_at",
    )
    .bind(utc(now)?)
    .bind(key_id)
    .bind(upper_bound(cutoff))
    .fetch_optional(store.pool.primary())
    .await
    .map_err(map_sqlx_error)?;
    let Some(updated) = updated else {
        // 区分其他请求已刷新与凭据已失效，不再尝试写入。
        return read_verified_credential(store, key_id, secret, now).await;
    };
    verified.credential = updated.try_into_record()?;
    Ok(Some(verified))
}

pub(super) async fn rotate_worker_credential(
    store: &Pg18DomainStore,
    worker_id: &str,
    grace_ms: i64,
    now: i64,
) -> anyhow::Result<IssuedWorkerCredential> {
    anyhow::ensure!(
        grace_ms > 0,
        "credential rotation grace_ms must be positive"
    );
    let retire_expires_at = now
        .checked_add(grace_ms)
        .context("credential rotation expires_at overflow")?;
    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    let admin_state: Option<String> =
        sqlx::query_scalar("SELECT admin_state FROM workers WHERE id = $1 FOR UPDATE")
            .bind(worker_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_sqlx_error)?;
    let state = admin_state
        .as_deref()
        .map(parse_admin_state)
        .transpose()?
        .context("worker not found for credential rotation")?;
    anyhow::ensure!(
        state != WorkerAdminState::Revoked,
        "cannot rotate credentials for revoked worker"
    );

    sqlx::query(
        "UPDATE worker_credentials SET status = 'revoked' \
             WHERE worker_id = $1 AND status = 'retiring'",
    )
    .bind(worker_id)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;

    sqlx::query(
        "UPDATE worker_credentials SET status = 'retiring', expires_at = $1 \
             WHERE worker_id = $2 AND status = 'active'",
    )
    .bind(utc(retire_expires_at)?)
    .bind(worker_id)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;

    let (key_id, raw_cred, secret_hash) = generate_worker_credential();
    sqlx::query(
        "INSERT INTO worker_credentials \
             (key_id, worker_id, secret_hash, status, expires_at, created_at, last_used_at) \
             VALUES ($1, $2, $3, 'active', NULL, $4, NULL)",
    )
    .bind(&key_id)
    .bind(worker_id)
    .bind(&secret_hash)
    .bind(utc(now)?)
    .execute(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;
    tx.commit().await.map_err(map_sqlx_error)?;

    Ok(IssuedWorkerCredential {
        credential: RedactedSecret::new(raw_cred),
        record: WorkerCredentialRecord {
            key_id,
            worker_id: worker_id.to_owned(),
            secret_hash,
            status: WorkerCredentialStatus::Active,
            expires_at: None,
            created_at: now,
            last_used_at: None,
        },
    })
}

pub(super) async fn issue_transfer_grant(
    store: &Pg18DomainStore,
    input: IssueTransferGrant,
    now: i64,
) -> anyhow::Result<IssuedTransferGrant> {
    let expires_at = validate_issue_transfer_grant(&input, now)?;
    let raw_token = generate_transfer_token();
    let token_hash = sha256_hex(raw_token.as_bytes());
    let (
        direction,
        worker_id,
        task_id,
        principal,
        source_kind,
        artifact_id,
        ephemeral_key,
        max_bytes,
        allowed_mime_prefixes,
        source,
    ) = match input {
        IssueTransferGrant::Download {
            worker_id,
            task_id,
            principal,
            source,
            ..
        } => {
            let worker_id = normalize_non_empty(&worker_id, "worker_id")?;
            let task_id = normalize_non_empty(&task_id, "task_id")?;
            let principal = principal
                .map(|p| normalize_non_empty(&p, "principal"))
                .transpose()?;
            let (source_kind, artifact_id, ephemeral_key) = match &source {
                DownloadTransferSource::Artifact { artifact_id } => (
                    Some("artifact"),
                    Some(normalize_non_empty(artifact_id, "artifact_id")?),
                    None,
                ),
                DownloadTransferSource::EphemeralFile { ephemeral_key } => (
                    Some("ephemeral_file"),
                    None,
                    Some(normalize_non_empty(ephemeral_key, "ephemeral_key")?),
                ),
            };
            (
                TransferDirection::Download,
                worker_id,
                task_id,
                principal,
                source_kind,
                artifact_id,
                ephemeral_key,
                None,
                None,
                Some(source),
            )
        }
        IssueTransferGrant::Upload {
            worker_id,
            task_id,
            principal,
            max_bytes,
            allowed_mime_prefixes,
            ..
        } => {
            let worker_id = normalize_non_empty(&worker_id, "worker_id")?;
            let task_id = normalize_non_empty(&task_id, "task_id")?;
            let principal = normalize_non_empty(&principal, "principal")?;
            let max_bytes_i64 = i64::try_from(max_bytes).context("max_bytes overflow")?;
            (
                TransferDirection::Upload,
                worker_id,
                task_id,
                Some(principal),
                None,
                None,
                None,
                Some(max_bytes_i64),
                Some(allowed_mime_prefixes),
                None,
            )
        }
    };

    sqlx::query(
            "INSERT INTO worker_transfer_grants \
             (token_hash, direction, worker_id, task_id, principal, source_kind, artifact_id, \
              ephemeral_key, max_bytes, allowed_mime_prefixes_json, status, upload_receipt, \
              result_artifact_id, expires_at, created_at, consumed_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'active', NULL, NULL, $11, $12, NULL)",
        )
        .bind(&token_hash)
        .bind(direction.as_str())
        .bind(&worker_id)
        .bind(&task_id)
        .bind(&principal)
        .bind(source_kind)
        .bind(&artifact_id)
        .bind(&ephemeral_key)
        .bind(max_bytes)
        .bind(allowed_mime_prefixes.as_ref().map(Json))
        .bind(utc(expires_at)?)
        .bind(utc(now)?)
        .execute(store.pool.primary())
        .await.map_err(map_sqlx_error)?;

    Ok(IssuedTransferGrant {
        token: RedactedSecret::new(raw_token),
        record: WorkerTransferGrantRecord {
            token_hash,
            direction,
            worker_id,
            task_id,
            principal,
            source,
            max_bytes: max_bytes.map(|v| v as u64),
            allowed_mime_prefixes,
            status: TransferGrantStatus::Active,
            upload_receipt: None,
            result_artifact_id: None,
            expires_at,
            created_at: now,
            consumed_at: None,
        },
    })
}

pub(super) async fn sweep_expired_transfer_grants(
    store: &Pg18DomainStore,
    now: i64,
    inactive_cutoff_ms: i64,
    limit: u64,
) -> anyhow::Result<TransferGrantSweepResult> {
    if limit == 0 {
        return Ok(TransferGrantSweepResult::default());
    }
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut tx = store.pool.primary().begin().await.map_err(map_sqlx_error)?;
    let deleted: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "WITH victims AS ( \
                 SELECT token_hash FROM worker_transfer_grants \
                 WHERE expires_at <= $1 \
                    OR (status IN ('consumed', 'revoked') \
                        AND COALESCE(consumed_at, created_at) <= $2) \
                 ORDER BY expires_at ASC, created_at ASC, token_hash \
                 LIMIT $3 \
                 FOR UPDATE SKIP LOCKED \
             ) \
             DELETE FROM worker_transfer_grants g \
             USING victims v \
             WHERE g.token_hash = v.token_hash \
             RETURNING g.source_kind, g.ephemeral_key",
    )
    .bind(upper_bound(now))
    .bind(upper_bound(inactive_cutoff_ms))
    .bind(limit_i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_sqlx_error)?;

    let deleted_count = deleted.len() as u64;
    let mut candidate_keys = Vec::new();
    let mut seen = HashSet::new();
    for (kind, eph) in deleted {
        if kind.as_deref() == Some("ephemeral_file")
            && let Some(key) = eph
            && seen.insert(key.clone())
        {
            candidate_keys.push(key);
        }
    }
    let ephemeral_keys = if candidate_keys.is_empty() {
        Vec::new()
    } else {
        let surviving: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT ephemeral_key FROM worker_transfer_grants \
                 WHERE ephemeral_key = ANY($1)",
        )
        .bind(&candidate_keys)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx_error)?;
        let surviving_set: HashSet<String> = surviving.into_iter().collect();
        candidate_keys
            .into_iter()
            .filter(|k| !surviving_set.contains(k))
            .collect()
    };
    tx.commit().await.map_err(map_sqlx_error)?;
    Ok(TransferGrantSweepResult {
        deleted_count,
        ephemeral_keys,
    })
}
