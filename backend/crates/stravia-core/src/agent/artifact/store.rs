use super::*;
use crate::plugin::store::sqlite_batch;

#[path = "s3.rs"]
mod s3;
#[path = "s3_client.rs"]
mod s3_client;
#[path = "stream.rs"]
mod stream;
#[path = "transfer.rs"]
mod transfer;

#[derive(Clone)]
enum ArtifactDatabase {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

#[derive(Clone)]
pub struct LocalArtifactStore {
    database: ArtifactDatabase,
    root: Arc<PathBuf>,
    upload_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    renewals: Arc<sqlite_batch::Groups<RetentionUpdate>>,
    s3: Arc<arc_swap::ArcSwapOption<s3_client::S3Client>>,
    settings: Arc<arc_swap::ArcSwap<ArtifactSettings>>,
    lock_pool: Option<PgPool>,
    // PG 单请求上传的授权只属于本次 ingest，不落库、不跨请求共享。
    pg_upload: Option<ArtifactUpload>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

struct RetentionUpdate {
    principal: String,
    ids: Vec<ArtifactId>,
    now: i64,
    extension: i64,
}

impl sqlite_batch::Job for RetentionUpdate {
    type Receipt = ();
    type Error = ArtifactError;

    async fn write_sqlite(
        &mut self,
        conn: &mut sqlx::SqliteConnection<'_>,
        _grouped: bool,
    ) -> Result<(), ArtifactError> {
        for id in &self.ids {
            let result = sqlx::query(
                "UPDATE artifacts SET expires_at = MAX(expires_at, ?) WHERE id = ? AND principal = ? AND state = 'ready' AND expires_at > ?",
            )
            .bind(self.extension)
            .bind(id.as_str())
            .bind(&self.principal)
            .bind(self.now)
            .execute(&mut *conn)
            .await
            .map_err(storage_error)?;
            if result.rows_affected() == 0 {
                return Err(ArtifactError::NotFound);
            }
        }
        Ok(())
    }

    fn receipt(self) {}

    fn storage(error: impl std::error::Error + Send + Sync + 'static) -> ArtifactError {
        storage_error(error)
    }
}

#[derive(Debug, sqlx::FromRow)]
struct UploadRow {
    artifact_id: String,
    principal: String,
    #[sqlx(default)]
    token_hash: String,
    declared_size: i64,
    expires_at: i64,
    created_at: i64,
    mime_type: String,
    artifact_expires_at: i64,
}

enum UploadLock {
    Local(std::fs::File),
    Postgres(sqlx::Transaction<'static, sqlx::Postgres>),
}

struct PublicationGuard {
    _upload: Option<(OwnedMutexGuard<()>, UploadLock)>,
    _read: Option<Arc<dyn ArtifactReadGuard>>,
}

impl LocalArtifactStore {
    // SQLx worker 与对象 I/O 可能在调用方取消后继续执行。操作持有自己的 guard，
    // 直到提交或失败真正收口，不能仅把 guard 的寿命绑定到等待结果的调用方。
    pub(super) async fn complete_guarded<T: Send + 'static>(
        operation: impl std::future::Future<Output = Result<T, ArtifactError>> + Send + 'static,
    ) -> Result<T, ArtifactError> {
        tokio::spawn(async move {
            let result = operation.await;
            if let Err(error @ ArtifactError::Storage(_)) = &result {
                let reason = crate::interaction_observation::redact_text(&error.to_string());
                tracing::warn!(%reason, "Artifact storage operation failed");
            }
            result
        })
        .await
        .map_err(storage_error)?
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    #[cfg(test)]
    pub(super) fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn sqlite(pool: SqlitePool, root: impl Into<PathBuf>) -> Self {
        Self {
            database: ArtifactDatabase::Sqlite(pool),
            lock_pool: None,
            pg_upload: None,
            s3: Default::default(),
            root: Arc::new(root.into()),
            upload_locks: Arc::new(Mutex::new(HashMap::new())),
            renewals: Default::default(),
            settings: Arc::new(arc_swap::ArcSwap::from_pointee(ArtifactSettings::default())),
            clock: Arc::new(now_millis),
        }
    }

    pub const LOCK_MAX_CONNECTIONS: u32 = 8;

    pub fn postgres(pool: PgPool, root: impl Into<PathBuf>) -> Self {
        let lock_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(Self::LOCK_MAX_CONNECTIONS)
            .idle_timeout(Duration::from_secs(30))
            .acquire_timeout(Duration::from_secs(10))
            .connect_lazy_with(
                (*pool.connect_options())
                    .clone()
                    .application_name("stravia-artifact-lock"),
            )
            .named("artifact_lock");
        Self {
            database: ArtifactDatabase::Postgres(pool),
            lock_pool: Some(lock_pool),
            pg_upload: None,
            s3: Default::default(),
            root: Arc::new(root.into()),
            upload_locks: Arc::new(Mutex::new(HashMap::new())),
            renewals: Default::default(),
            settings: Arc::new(arc_swap::ArcSwap::from_pointee(ArtifactSettings::default())),
            clock: Arc::new(now_millis),
        }
    }

    /// 无锁读取当前生效的本地 Artifact 设置快照。
    pub fn settings_snapshot(&self) -> Arc<ArtifactSettings> {
        self.settings.load_full()
    }

    pub(super) fn staging_dir(&self, upload_id: &str) -> PathBuf {
        self.root.join("staging").join(upload_id)
    }

    pub(super) fn object_path(&self, artifact_id: &str) -> PathBuf {
        self.root.join("objects").join(artifact_id)
    }

    // 流式读、上传和 S3 删除可能超过 30 秒。只有保护对象 I/O 的事务需要
    // 持续保有 advisory lock；服务端静默断开会使清理与读写并发。
    pub(super) async fn begin_object_io(
        pool: &PgPool,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, ArtifactError> {
        let mut transaction = pool.begin().await.map_err(storage_error)?;
        sqlx::query("SET LOCAL idle_in_transaction_session_timeout = 0")
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?;
        Ok(transaction)
    }

    async fn lock_upload(
        &self,
        upload_id: &str,
    ) -> Result<(OwnedMutexGuard<()>, UploadLock), ArtifactError> {
        if !is_safe_storage_id(upload_id) {
            return Err(ArtifactError::NotFound);
        }
        let lock = {
            let mut locks = self.upload_locks.lock().await;
            Arc::clone(
                locks
                    .entry(upload_id.to_owned())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let local = lock.lock_owned().await;
        let persistent = match &self.database {
            ArtifactDatabase::Sqlite(_) => {
                // 发布互斥与对象读锁必须分开，完成上传会同时持有两者。
                let directory = self.root.join("locks").join("uploads");
                tokio::fs::create_dir_all(&directory)
                    .await
                    .map_err(storage_error)?;
                let path = directory.join(upload_id);
                let file = tokio::task::spawn_blocking(move || {
                    let file = std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(path)?;
                    file.lock()?;
                    Ok::<_, std::io::Error>(file)
                })
                .await
                .map_err(storage_error)?
                .map_err(storage_error)?;
                UploadLock::Local(file)
            }
            ArtifactDatabase::Postgres(_) => {
                let mut transaction =
                    Self::begin_object_io(self.lock_pool.as_ref().expect("PostgreSQL lock pool"))
                        .await?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 2))")
                    .bind(upload_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
                UploadLock::Postgres(transaction)
            }
        };
        Ok((local, persistent))
    }

    async fn lock_content_digest(
        &self,
        upload: &mut UploadLock,
        digest_hex: &str,
    ) -> Result<Option<(OwnedMutexGuard<()>, UploadLock)>, ArtifactError> {
        debug_assert!(
            digest_hex.len() == 64 && digest_hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid content digest hex: {digest_hex:?}"
        );
        match upload {
            UploadLock::Postgres(transaction) => {
                // 复用上传已持有的连接；按完整 256-bit 摘要串行化同内容并发发布。
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 3))")
                    .bind(digest_hex)
                    .execute(&mut **transaction)
                    .await
                    .map_err(storage_error)?;
                Ok(None)
            }
            UploadLock::Local(_file) => {
                let key = format!("digest:{digest_hex}");
                let lock = {
                    let mut locks = self.upload_locks.lock().await;
                    Arc::clone(locks.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
                };
                let local = lock.lock_owned().await;
                let directory = self.root.join("locks").join("digests");
                tokio::fs::create_dir_all(&directory)
                    .await
                    .map_err(storage_error)?;
                let path = directory.join(digest_hex);
                let file = tokio::task::spawn_blocking(move || {
                    let file = std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(path)?;
                    file.lock()?;
                    Ok::<_, std::io::Error>(file)
                })
                .await
                .map_err(storage_error)?
                .map_err(storage_error)?;
                Ok(Some((local, UploadLock::Local(file))))
            }
        }
    }

    async fn lock_publication(
        &self,
        upload: &mut UploadLock,
        artifact_id: &ArtifactId,
    ) -> Result<PublicationGuard, ArtifactError> {
        match upload {
            UploadLock::Postgres(transaction) => {
                // 复用上传已持有的连接；并发完成不能各占一条连接再等第二条而耗尽锁池。
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 2))")
                    .bind(artifact_id.as_str())
                    .execute(&mut **transaction)
                    .await
                    .map_err(storage_error)?;
                sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 1))")
                    .bind(artifact_id.as_str())
                    .execute(&mut **transaction)
                    .await
                    .map_err(storage_error)?;
                Ok(PublicationGuard {
                    _upload: None,
                    _read: None,
                })
            }
            UploadLock::Local(_file) => {
                let upload = self.lock_upload(artifact_id.as_str()).await?;
                let read = self.read_guard(artifact_id).await?;
                Ok(PublicationGuard {
                    _upload: Some(upload),
                    _read: Some(read),
                })
            }
        }
    }

    async fn find_ready_by_digest(
        &self,
        upload: &UploadRow,
        digest_hex: &str,
    ) -> Result<Option<ArtifactId>, ArtifactError> {
        let existing: Option<String> = match &self.database {
            ArtifactDatabase::Sqlite(pool) => sqlx::query_scalar(
                "SELECT id FROM artifacts \
                 WHERE content_digest = ? AND principal = ? AND mime_type = ? AND size = ? AND state = 'ready'",
            )
            .bind(digest_hex)
            .bind(&upload.principal)
            .bind(&upload.mime_type)
            .bind(upload.declared_size)
            .fetch_optional(pool)
            .await
            .map_err(storage_error)?,
            ArtifactDatabase::Postgres(pool) => sqlx::query_scalar(
                "SELECT id FROM artifacts \
                 WHERE content_digest = $1 AND principal = $2 AND mime_type = $3 AND size = $4 AND state = 'ready'",
            )
            .bind(digest_hex)
            .bind(&upload.principal)
            .bind(&upload.mime_type)
            .bind(upload.declared_size)
            .fetch_optional(pool)
            .await
            .map_err(storage_error)?,
        };
        Ok(existing.map(ArtifactId::new))
    }

    async fn id_exists(&self, artifact_id: &ArtifactId) -> Result<bool, ArtifactError> {
        let exists: bool = match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM artifacts WHERE id = ?)")
                    .bind(artifact_id.as_str())
                    .fetch_one(pool)
                    .await
                    .map_err(storage_error)?
            }
            ArtifactDatabase::Postgres(pool) => {
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM artifacts WHERE id = $1)")
                    .bind(artifact_id.as_str())
                    .fetch_one(pool)
                    .await
                    .map_err(storage_error)?
            }
        };
        Ok(exists)
    }

    async fn load_upload(&self, upload_id: &str) -> Result<Option<UploadRow>, ArtifactError> {
        match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                sqlx::query_as(
                    "SELECT u.artifact_id, u.principal, u.token_hash, u.declared_size, \
     u.expires_at, a.mime_type, u.created_at, a.expires_at AS artifact_expires_at \
     FROM artifact_uploads u JOIN artifacts a ON a.id = u.artifact_id WHERE u.id = ?",
                )
                .bind(upload_id)
                .fetch_optional(pool)
                .await
            }
            ArtifactDatabase::Postgres(pool) => {
                sqlx::query_as(
                    "SELECT id AS artifact_id, principal, size AS declared_size, mime_type,
                     (extract(epoch FROM staging_expires_at)*1000)::bigint AS expires_at,
                     (extract(epoch FROM created_at)*1000)::bigint AS created_at,
                     (extract(epoch FROM expires_at)*1000)::bigint AS artifact_expires_at
                     FROM artifacts WHERE id=$1 AND is_staged",
                )
                .bind(upload_id)
                .fetch_optional(pool)
                .await
            }
        }
        .map_err(storage_error)
    }

    fn authorize_upload(
        &self,
        row: &UploadRow,
        principal: &DataPrincipal,
        token: &str,
    ) -> Result<(), ArtifactError> {
        if row.principal != principal.continuation_key() {
            return Err(ArtifactError::Forbidden);
        }
        let authorized = match &self.database {
            ArtifactDatabase::Sqlite(_) => row.token_hash == sha256_hex(token.as_bytes()),
            ArtifactDatabase::Postgres(_) => self.pg_upload.as_ref().is_some_and(|upload| {
                upload.upload_id == row.artifact_id && upload.upload_token == token
            }),
        };
        if !authorized {
            return Err(ArtifactError::Unauthorized);
        }
        if row.expires_at <= self.now() {
            return Err(ArtifactError::NotFound);
        }
        Ok(())
    }
}

impl LocalArtifactStore {
    pub(super) async fn create_upload(
        &self,
        principal: &DataPrincipal,
        request: ArtifactUploadRequest,
    ) -> Result<ArtifactUpload, ArtifactError> {
        validate_upload_request(&request)?;
        let artifact_id = ArtifactId::new(new_type_id(prefix::UPL));
        let upload_id = match self.database {
            ArtifactDatabase::Sqlite(_) => new_type_id(prefix::UPL),
            ArtifactDatabase::Postgres(_) => artifact_id.as_str().to_owned(),
        };
        let upload_token = hex_bytes(&rand::random::<[u8; 32]>());
        let token_hash = sha256_hex(upload_token.as_bytes());
        let created_at = self.now();
        let upload_ttl_millis = i64::try_from(request.idle_ttl.as_millis()).unwrap_or(i64::MAX);
        let upload_expires_at = created_at.saturating_add(upload_ttl_millis);
        let retention_ttl_millis =
            i64::try_from(request.retention_ttl.as_millis()).unwrap_or(i64::MAX);
        let artifact_expires_at = created_at.saturating_add(retention_ttl_millis);
        let principal_key = principal.continuation_key();
        let backend_key = format!("objects/{}", artifact_id.as_str());
        match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                let mut transaction = pool.begin_write().await.map_err(storage_error)?;
                let (active_uploads, staged_bytes): (i64, i64) = sqlx::query_as(
                    "SELECT COUNT(*), COALESCE(SUM(declared_size), 0) FROM artifact_uploads \
             WHERE principal = ? AND expires_at > ?",
                )
                .bind(&principal_key)
                .bind(created_at)
                .fetch_one(&mut *transaction)
                .await
                .map_err(storage_error)?;
                validate_staging_quota(active_uploads, staged_bytes, request.size)?;
                sqlx::query(
                    "INSERT INTO artifacts \
             (id, principal, mime_type, size, backend_key, state, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?, 'staging', ?, ?)",
                )
                .bind(artifact_id.as_str())
                .bind(&principal_key)
                .bind(&request.mime_type)
                .bind(request.size as i64)
                .bind(&backend_key)
                .bind(artifact_expires_at)
                .bind(created_at)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                sqlx::query(
                    "INSERT INTO artifact_uploads \
             (id, artifact_id, principal, token_hash, declared_size, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&upload_id)
                .bind(artifact_id.as_str())
                .bind(&principal_key)
                .bind(&token_hash)
                .bind(request.size as i64)
                .bind(upload_expires_at)
                .bind(created_at)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                transaction.commit().await.map_err(storage_error)?;
            }
            ArtifactDatabase::Postgres(pool) => {
                let mut transaction = pool.begin().await.map_err(storage_error)?;
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                    .bind(&principal_key)
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
                let (active_uploads, staged_bytes): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), LEAST(COALESCE(SUM(size), 0), $3::bigint)::bigint FROM artifacts
             WHERE principal = $1 AND is_staged AND staging_expires_at > to_timestamp($2::bigint/1000.0)",
        )
        .bind(&principal_key)
        .bind(created_at)
        .bind(MAX_PRINCIPAL_STAGING_BYTES as i64 + 1)
        .fetch_one(&mut *transaction)
        .await
        .map_err(storage_error)?;
                validate_staging_quota(active_uploads, staged_bytes, request.size)?;
                sqlx::query(
                    "INSERT INTO artifacts \
             (id, principal, mime_type, size, backend_key, state, expires_at, created_at, staging_expires_at)
             VALUES ($1, $2, $3, $4, $5, 'staging', to_timestamp($6::bigint/1000.0), to_timestamp($7::bigint/1000.0), to_timestamp($8::bigint/1000.0))",
                )
                .bind(artifact_id.as_str())
                .bind(&principal_key)
                .bind(&request.mime_type)
                .bind(request.size as i64)
                .bind(&backend_key)
                .bind(artifact_expires_at)
                .bind(created_at)
                .bind(upload_expires_at)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                transaction.commit().await.map_err(storage_error)?;
            }
        }
        tokio::fs::create_dir_all(self.staging_dir(&upload_id))
            .await
            .map_err(storage_error)?;
        Ok(ArtifactUpload {
            upload_id,
            upload_token,
        })
    }

    pub(super) async fn upload_part(
        &self,
        principal: &DataPrincipal,
        upload_id: &str,
        upload_token: &str,
        part_number: u32,
        mut bytes: ArtifactByteStream,
    ) -> Result<UploadedArtifactPart, ArtifactError> {
        if !is_accepted_upload_id(upload_id) {
            return Err(ArtifactError::NotFound);
        }
        if part_number == 0 {
            return Err(ArtifactError::Invalid(
                "part number must be greater than zero".into(),
            ));
        }
        let _upload_guard = self.lock_upload(upload_id).await?;
        let row = self
            .load_upload(upload_id)
            .await?
            .ok_or(ArtifactError::NotFound)?;
        self.authorize_upload(&row, principal, upload_token)?;
        let existing_parts = self.load_parts(upload_id).await?;
        let existing_size = existing_parts
            .iter()
            .filter(|part| part.part_number != part_number)
            .try_fold(0_u64, |total, part| {
                total
                    .checked_add(part.size)
                    .ok_or_else(|| ArtifactError::Invalid("Artifact upload size overflow".into()))
            })?;
        let declared_size = u64::try_from(row.declared_size)
            .map_err(|_| ArtifactError::Storage("invalid declared upload size".into()))?;
        let remaining_size = declared_size.saturating_sub(existing_size);
        let staging = self.staging_dir(upload_id);
        tokio::fs::create_dir_all(&staging)
            .await
            .map_err(storage_error)?;
        let path = staging.join(format!("{part_number:08}.part"));
        let temporary = staging.join(format!("{part_number:08}.tmp"));
        let mut file = tokio::fs::File::create(&temporary)
            .await
            .map_err(storage_error)?;
        let mut digest = Sha256::new();
        let mut size = 0_u64;
        while let Some(chunk) = bytes.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    drop(file);
                    if let Err(cleanup_error) = tokio::fs::remove_file(&temporary).await {
                        tracing::debug!(%cleanup_error, "failed to remove partial Artifact upload");
                    }
                    return Err(error);
                }
            };
            let chunk_size = u64::try_from(chunk.len())
                .map_err(|_| ArtifactError::Invalid("Artifact part is too large".into()))?;
            size = size
                .checked_add(chunk_size)
                .ok_or_else(|| ArtifactError::Invalid("Artifact upload size overflow".into()))?;
            if chunk_size > MAX_ARTIFACT_BYTES || size > remaining_size {
                drop(file);
                if let Err(cleanup_error) = tokio::fs::remove_file(&temporary).await {
                    tracing::debug!(%cleanup_error, "failed to remove partial Artifact upload");
                }
                return Err(ArtifactError::Invalid(
                    "Artifact part exceeds the declared upload size".into(),
                ));
            }
            digest.update(&chunk);
            #[cfg(feature = "test-support")]
            crate::storage_test_faults::inject_io("artifact").map_err(storage_error)?;
            file.write_all(&chunk).await.map_err(storage_error)?;
        }
        file.flush().await.map_err(storage_error)?;
        drop(file);
        if tokio::fs::try_exists(&path).await.map_err(storage_error)? {
            tokio::fs::remove_file(&path).await.map_err(storage_error)?;
        }
        if let Err(error) = tokio::fs::rename(&temporary, &path).await {
            if let Err(cleanup_error) = tokio::fs::remove_file(&temporary).await {
                tracing::debug!(%cleanup_error, "failed to remove partial Artifact upload");
            }
            return Err(storage_error(error));
        }
        let etag = hex_bytes(&digest.finalize());
        if let ArtifactDatabase::Sqlite(pool) = &self.database {
            let mut connection = pool.begin_write().await.map_err(storage_error)?;
            sqlx::query(
                "INSERT INTO artifact_upload_parts (upload_id, part_number, etag, size) \
             VALUES (?, ?, ?, ?) ON CONFLICT(upload_id, part_number) \
             DO UPDATE SET etag = excluded.etag, size = excluded.size",
            )
            .bind(upload_id)
            .bind(i64::from(part_number))
            .bind(&etag)
            .bind(size as i64)
            .execute(&mut *connection)
            .await
            .map_err(storage_error)?;
            connection.commit().await.map_err(storage_error)?;
        }
        let idle_ttl = row.expires_at.saturating_sub(row.created_at);
        let refreshed_expiry = self.now().saturating_add(idle_ttl);
        match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage_error)?;
                sqlx::query("UPDATE artifact_uploads SET expires_at = ? WHERE id = ?")
                    .bind(refreshed_expiry)
                    .bind(upload_id)
                    .execute(&mut *connection)
                    .await
                    .map_err(storage_error)?;
                connection.commit().await.map_err(storage_error)?;
            }
            ArtifactDatabase::Postgres(pool) => {
                sqlx::query("UPDATE artifacts SET staging_expires_at = to_timestamp($1::bigint/1000.0) WHERE id = $2 AND is_staged")
                    .bind(refreshed_expiry)
                    .bind(upload_id)
                    .execute(pool)
                    .await
                    .map_err(storage_error)?;
            }
        }
        Ok(UploadedArtifactPart {
            part_number,
            etag,
            size,
        })
    }

    pub(super) async fn complete_upload(
        &self,
        principal: &DataPrincipal,
        upload_id: &str,
        upload_token: &str,
        parts: &[UploadedArtifactPart],
    ) -> Result<ArtifactRef, ArtifactError> {
        if !is_accepted_upload_id(upload_id) {
            return Err(ArtifactError::NotFound);
        }
        let mut upload_guard = self.lock_upload(upload_id).await?;
        let row = self
            .load_upload(upload_id)
            .await?
            .ok_or(ArtifactError::NotFound)?;
        self.authorize_upload(&row, principal, upload_token)?;
        if parts.is_empty() {
            return Err(ArtifactError::Invalid("upload has no parts".into()));
        }
        let mut expected = parts.to_vec();
        expected.sort_by_key(|part| part.part_number);
        for (index, part) in expected.iter().enumerate() {
            if part.part_number as usize != index + 1 {
                return Err(ArtifactError::Invalid(
                    "Artifact parts must be contiguous from one".into(),
                ));
            }
        }
        let stored = match self.database {
            ArtifactDatabase::Sqlite(_) => self.load_parts(upload_id).await?,
            // ingest 只写一个分片；下方组装时重新计算摘要、核对长度。
            ArtifactDatabase::Postgres(_) => parts.to_vec(),
        };
        if stored != expected {
            return Err(ArtifactError::Invalid(
                "Artifact part manifest does not match uploaded parts".into(),
            ));
        }
        let total_size = stored.iter().try_fold(0_u64, |total, part| {
            total
                .checked_add(part.size)
                .ok_or_else(|| ArtifactError::Invalid("Artifact upload size overflow".into()))
        })?;
        let declared_size = u64::try_from(row.declared_size)
            .map_err(|_| ArtifactError::Storage("invalid declared upload size".into()))?;
        if total_size != declared_size {
            return Err(ArtifactError::Invalid(format!(
                "Artifact upload size mismatch: expected {declared_size}, received {total_size}"
            )));
        }
        tokio::fs::create_dir_all(self.root.join("objects"))
            .await
            .map_err(storage_error)?;
        let final_path = self.object_path(&row.artifact_id);
        let temporary = self.staging_dir(upload_id).join("assembled.tmp");
        let mut output = tokio::fs::File::create(&temporary)
            .await
            .map_err(storage_error)?;
        // 长度分帧避免 DataPrincipal/MIME 的拼接歧义；分片信息不属于内容身份。
        let mut content_digest = Sha256::new();
        content_digest.update(b"stravia-artifact-v1\0");
        for value in [&row.principal, &row.mime_type] {
            content_digest.update((value.len() as u64).to_be_bytes());
            content_digest.update(value.as_bytes());
        }
        let mut buffer = vec![0_u8; 64 * 1024];
        for part in &stored {
            let part_path = self
                .staging_dir(upload_id)
                .join(format!("{:08}.part", part.part_number));
            let mut input = tokio::fs::File::open(part_path)
                .await
                .map_err(storage_error)?;
            let mut digest = Sha256::new();
            let mut copied = 0_u64;
            loop {
                let read = input.read(&mut buffer).await.map_err(storage_error)?;
                if read == 0 {
                    break;
                }
                let chunk = &buffer[..read];
                digest.update(chunk);
                content_digest.update(chunk);
                copied = copied.checked_add(read as u64).ok_or_else(|| {
                    ArtifactError::Invalid("Artifact upload size overflow".into())
                })?;
                output.write_all(chunk).await.map_err(storage_error)?;
            }
            if copied != part.size || hex_bytes(&digest.finalize()) != part.etag {
                drop(output);
                if let Err(cleanup_error) = tokio::fs::remove_file(&temporary).await {
                    tracing::debug!(%cleanup_error, "failed to remove invalid Artifact part copy");
                }
                return Err(ArtifactError::Invalid(
                    "Artifact part content does not match its manifest".into(),
                ));
            }
        }
        output.flush().await.map_err(storage_error)?;
        drop(output);
        let content_digest: [u8; 32] = content_digest.finalize().into();
        let digest_hex = hex_bytes(&content_digest);
        // 先按完整 256-bit 摘要串行化同内容并发发布，再对命中的外显 ID 取发布锁与共享读锁，
        // 阻止 sweeper 删除将复用的对象且不阻塞并发读取相同内容的客户端。
        let digest_guard = self
            .lock_content_digest(&mut upload_guard.1, &digest_hex)
            .await?;
        let existing_id = self.find_ready_by_digest(&row, &digest_hex).await?;
        let (artifact_id, publication_guard) = if let Some(existing_id) = existing_id {
            let guard = self
                .lock_publication(&mut upload_guard.1, &existing_id)
                .await?;
            (existing_id, guard)
        } else {
            let mut attempt = 0u32;
            loop {
                let candidate = ArtifactId::new(derive_artifact_id(&content_digest, attempt));
                let guard = self
                    .lock_publication(&mut upload_guard.1, &candidate)
                    .await?;
                if !self.id_exists(&candidate).await? {
                    break (candidate, guard);
                }
                drop(guard);
                self.upload_locks.lock().await.remove(candidate.as_str());
                attempt = attempt.checked_add(1).ok_or_else(|| {
                    ArtifactError::Storage("Artifact ID derivation exhausted".into())
                })?;
            }
        };
        let store = self.clone();
        let principal = principal.clone();
        let upload_id = upload_id.to_owned();
        let digest_lock_key = format!("digest:{digest_hex}");
        Self::complete_guarded(async move {
        if store.reuse_ready(&row, &artifact_id, &temporary).await? {
    tokio::fs::remove_file(&temporary).await
        .map_err(storage_error)?;
    store.delete_ready(&principal, &ArtifactId::new(&row.artifact_id))
        .await?;
        } else {
    tokio::fs::rename(&temporary, &final_path)
        .await
        .map_err(storage_error)?;
    {
        let settings = store.transfer_settings(None).await?;
        if let Some(s3) = &settings.s3 {
            store.persist_s3_location(&row.artifact_id, s3).await?;
            store.upload_s3(
                s3,
                &ArtifactId::new(&row.artifact_id),
                &final_path,
                total_size,
                &row.mime_type,
            )
            .await?;
        }
    }
    store.mark_ready(&row.artifact_id, &artifact_id, &digest_hex).await?;
        }
        drop(publication_guard);
        store.upload_locks.lock().await.remove(artifact_id.as_str());
        drop(digest_guard);
        store.upload_locks.lock().await.remove(&digest_lock_key);
        if let Err(error) = tokio::fs::remove_dir_all(store.staging_dir(&upload_id)).await
    && error.kind() != std::io::ErrorKind::NotFound
        {
    tracing::warn!(upload_id, error = %error, "completed Artifact staging cleanup failed");
        }
        drop(upload_guard);
        store.upload_locks.lock().await.remove(&upload_id);
        Ok(ArtifactRef {
    id: artifact_id,
    mime_type: row.mime_type,
    size: total_size,
        })
        }).await
    }
}

#[async_trait]
impl ArtifactStore for LocalArtifactStore {
    async fn configure(&self, settings: &ArtifactSettings) -> Result<(), ArtifactError> {
        settings.validate()?;
        if let Some(s3) = &settings.s3 {
            self.s3_client(s3)?;
        } else {
            self.s3.store(None);
        }
        self.settings.store(Arc::new(settings.clone()));
        Ok(())
    }

    async fn ingest(
        &self,
        principal: &DataPrincipal,
        mime_type: &str,
        size: Option<u64>,
        bytes: ArtifactByteStream,
        retention: Duration,
    ) -> Result<ArtifactRef, ArtifactError> {
        self.ingest_stream(principal, mime_type, size, bytes, retention)
            .await
    }

    async fn download(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
        settings: &ArtifactSettings,
    ) -> Result<ArtifactDownload, ArtifactError> {
        self.issue_download(principal, id, retention, settings, false)
            .await
    }

    async fn download_relay(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
        settings: &ArtifactSettings,
    ) -> Result<ArtifactDownload, ArtifactError> {
        self.issue_download(principal, id, retention, settings, true)
            .await
    }

    async fn read_download(&self, token: &str) -> Result<ArtifactReader, ArtifactError> {
        self.open_grant(token).await
    }

    async fn read_bytes(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
    ) -> Result<(ArtifactRef, Bytes), ArtifactError> {
        ArtifactStore::extend_retention(self, principal, id, retention).await?;
        let reader = self.open(principal, id).await?;
        let ArtifactSource::LocalPath(path) = &reader.source else {
            return Err(ArtifactError::Storage(
                "invalid internal Artifact source".into(),
            ));
        };
        let bytes = tokio::fs::read(path).await.map_err(storage_error)?;
        if bytes.len() as u64 != reader.artifact.size {
            return Err(ArtifactError::Storage(
                "Artifact content size mismatch".into(),
            ));
        }
        Ok((reader.artifact, Bytes::from(bytes)))
    }

    async fn open(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
    ) -> Result<ArtifactReader, ArtifactError> {
        self.open_authorized(Some(principal), id, None).await
    }

    async fn inspect_metadata(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
    ) -> Result<Option<ArtifactRef>, ArtifactError> {
        self.inspect_worker_metadata(principal, id).await.map(Some)
    }

    async fn presign_worker_download(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        lifetime: Duration,
        settings: &ArtifactSettings,
    ) -> Result<Option<ArtifactDownload>, ArtifactError> {
        self.presign_worker_s3_download(principal, id, lifetime, settings)
            .await
    }

    async fn extend_retention(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
        retention: Duration,
    ) -> Result<(), ArtifactError> {
        LocalArtifactStore::extend_retention(self, principal, std::slice::from_ref(id), retention)
            .await
    }

    async fn sweep_expired(&self) -> Result<u64, ArtifactError> {
        let now = self.now();
        match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage_error)?;
                sqlx::query("DELETE FROM artifact_download_grants WHERE expires_at<=?")
                    .bind(now)
                    .execute(&mut *connection)
                    .await
                    .map_err(storage_error)?;
                connection.commit().await.map_err(storage_error)?;
            }
            ArtifactDatabase::Postgres(pool) => {
                sqlx::query("DELETE FROM artifact_download_grants WHERE expires_at<=to_timestamp($1::bigint/1000.0)")
                    .bind(now)
                    .execute(pool)
                    .await
                    .map_err(storage_error)?;
            }
        }
        let mut affected = 0_u64;
        let expired_uploads: Vec<(String, String)> = match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                sqlx::query_as("SELECT id, artifact_id FROM artifact_uploads WHERE expires_at <= ?")
                    .bind(now)
                    .fetch_all(pool)
                    .await
            }
            ArtifactDatabase::Postgres(pool) => {
                sqlx::query_as(
                    "SELECT id, id FROM artifacts WHERE is_staged AND staging_expires_at <= to_timestamp($1::bigint/1000.0)",
                )
                .bind(now)
                .fetch_all(pool)
                .await
            }
        }
        .map_err(storage_error)?;
        for (upload_id, _) in &expired_uploads {
            let _guard = self.lock_upload(upload_id).await?;
            let Some(row) = self.load_upload(upload_id).await? else {
                continue;
            };
            if row.expires_at > self.now() {
                continue;
            }
            match tokio::fs::remove_dir_all(self.staging_dir(upload_id)).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage_error(error)),
            }
            match &self.database {
                ArtifactDatabase::Sqlite(pool) => {
                    let mut connection = pool.begin_write().await.map_err(storage_error)?;
                    sqlx::query("DELETE FROM artifact_uploads WHERE id = ?")
                        .bind(upload_id)
                        .execute(&mut *connection)
                        .await
                        .map_err(storage_error)?;
                    connection.commit().await.map_err(storage_error)?;
                }
                ArtifactDatabase::Postgres(pool) => {
                    self.remove_object(upload_id).await?;
                    let deleted = sqlx::query("DELETE FROM artifacts WHERE id=$1 AND is_staged")
                        .bind(upload_id)
                        .execute(pool)
                        .await
                        .map_err(storage_error)?
                        .rows_affected();
                    affected += deleted;
                }
            }
        }

        let expired_artifacts: Vec<(String, String, Option<String>)> = match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                sqlx::query_as(
                    "SELECT a.id, a.state, u.id FROM artifacts a \
     LEFT JOIN artifact_uploads u ON u.artifact_id = a.id \
     WHERE a.expires_at <= ? AND (a.state='ready' OR u.id IS NULL)",
                )
                .bind(now)
                .fetch_all(pool)
                .await
            }
            ArtifactDatabase::Postgres(pool) => {
                sqlx::query_as(
                    "SELECT id, state, NULL::text FROM artifacts WHERE
                     state='ready' AND expires_at<=to_timestamp($1::bigint/1000.0)",
                )
                .bind(now)
                .fetch_all(pool)
                .await
            }
        }
        .map_err(storage_error)?;
        for (artifact_id, state, upload_id) in expired_artifacts {
            if state != "ready" && state != "staging" {
                return Err(ArtifactError::Storage(format!(
                    "invalid Artifact state: {state}"
                )));
            }
            if state == "ready" {
                let deleted = match &self.database {
                    ArtifactDatabase::Sqlite(pool) => {
                        self.sweep_ready_sqlite(pool, &artifact_id, now).await?
                    }
                    ArtifactDatabase::Postgres(_) => {
                        self.sweep_ready_postgres(&artifact_id, now).await?
                    }
                };
                affected = affected.saturating_add(deleted);
                continue;
            }
            self.remove_object(&artifact_id).await?;
            if state == "staging" {
                let staging_upload_id = upload_id.or_else(|| {
                    expired_uploads
                        .iter()
                        .find(|(_, expired_artifact_id)| expired_artifact_id == &artifact_id)
                        .map(|(expired_upload_id, _)| expired_upload_id.clone())
                });
                if let Some(staging_upload_id) = staging_upload_id {
                    match tokio::fs::remove_dir_all(self.staging_dir(&staging_upload_id)).await {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(storage_error(error)),
                    }
                }
            }
            let ArtifactDatabase::Sqlite(pool) = &self.database else {
                return Err(ArtifactError::Storage(
                    "unexpected staging row in ready sweep".into(),
                ));
            };
            let mut connection = pool.begin_write().await.map_err(storage_error)?;
            let deleted = sqlx::query("DELETE FROM artifacts WHERE id = ?")
                .bind(&artifact_id)
                .execute(&mut *connection)
                .await
                .map_err(storage_error)?
                .rows_affected();
            connection.commit().await.map_err(storage_error)?;
            affected = affected.saturating_add(deleted);
        }
        Ok(affected)
    }
}

impl LocalArtifactStore {
    async fn sweep_ready_sqlite(
        &self,
        pool: &sqlx::SqlitePool,
        artifact_id: &str,
        now: i64,
    ) -> Result<u64, ArtifactError> {
        let settings = self.transfer_settings(None).await?;
        let directory = self.root.join("locks");
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(storage_error)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join(artifact_id))
            .map_err(storage_error)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(0),
            Err(error) => return Err(storage_error(error)),
        }
        // SQLite worker 和远端 DELETE 不会随调用 future 的取消而可靠停止。
        // 独立任务持有删除声明直到 I/O 真正收口，避免取消后旧删除追上新的复用。
        // 对象 I/O 不持有 SQLite 写事务；共享对象锁保护读取、grant、续期和发布。
        let store = self.clone();
        let pool = pool.clone();
        let artifact_id = artifact_id.to_owned();
        Self::complete_guarded(async move {
    let _lock = lock;
        let location = store.object_location(&artifact_id).await?;
        let eligible: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM artifacts WHERE id = ? AND state = 'ready' AND expires_at <= ? AND NOT EXISTS (SELECT 1 FROM artifact_download_grants g WHERE g.artifact_id=artifacts.id AND g.expires_at>?))",
        )
        .bind(&artifact_id)
        .bind(now)
        .bind(now)
        .fetch_one(&pool)
        .await
        .map_err(storage_error)?;
        if !eligible {
            return Ok(0);
        }
        store.remove_object_at(&artifact_id, location, &settings).await?;
        let mut connection = pool.begin_write().await.map_err(storage_error)?;
        let affected = sqlx::query(
            "DELETE FROM artifacts WHERE id = ? AND state = 'ready' AND expires_at <= ? AND NOT EXISTS (SELECT 1 FROM artifact_download_grants g WHERE g.artifact_id=artifacts.id AND g.expires_at>?)",
        )
        .bind(&artifact_id)
        .bind(now)
        .bind(now)
        .execute(&mut *connection)
        .await
        .map_err(storage_error)?
        .rows_affected();
        connection.commit().await.map_err(storage_error)?;
        Ok(affected)
        }).await
    }

    async fn sweep_ready_postgres(
        &self,
        artifact_id: &str,
        now: i64,
    ) -> Result<u64, ArtifactError> {
        let store = self.clone();
        let artifact_id = artifact_id.to_owned();
        Self::complete_guarded(async move {
            // 先在主池读取配置。持排他锁后只用同一条锁池连接，不能回主池等续期事务。
            let settings = store.transfer_settings(None).await?;
            let pool = store.lock_pool.as_ref().expect("PostgreSQL lock pool");
            let mut transaction = Self::begin_object_io(pool).await?;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .execute(&mut *transaction).await.map_err(storage_error)?;
            let locked: bool =
                sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 1))")
                    .bind(&artifact_id)
                    .fetch_one(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
            if !locked {
                return Ok(0);
            }
            // 读、发布和续期均持同键共享锁；跨对象 I/O 只保留排他锁，不分配 xid 或固定快照。
            let location = sqlx::query_as(
    "SELECT storage_backend,storage_endpoint,storage_bucket,backend_key FROM artifacts WHERE id = $1 AND state = 'ready' AND expires_at <= to_timestamp($2::bigint/1000.0) AND NOT EXISTS (SELECT 1 FROM artifact_download_grants g WHERE g.artifact_id=artifacts.id AND g.expires_at>to_timestamp($2::bigint/1000.0))",
            )
            .bind(&artifact_id)
            .bind(now)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(storage_error)?;
            if location.is_none() {
                return Ok(0);
            }
            store
                .remove_object_at(&artifact_id, location, &settings)
                .await?;
            let deleted = sqlx::query(
    "DELETE FROM artifacts WHERE id = $1 AND state = 'ready' AND expires_at <= to_timestamp($2::bigint/1000.0) AND NOT EXISTS (SELECT 1 FROM artifact_download_grants g WHERE g.artifact_id=artifacts.id AND g.expires_at>to_timestamp($2::bigint/1000.0))",
            )
            .bind(&artifact_id)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?
            .rows_affected();
            transaction.commit().await.map_err(storage_error)?;
            Ok(deleted)
        })
        .await
    }

    async fn load_parts(
        &self,
        upload_id: &str,
    ) -> Result<Vec<UploadedArtifactPart>, ArtifactError> {
        let rows: Vec<(i64, String, i64)> = match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                sqlx::query_as(
                    "SELECT part_number, etag, size FROM artifact_upload_parts \
                 WHERE upload_id = ? ORDER BY part_number",
                )
                .bind(upload_id)
                .fetch_all(pool)
                .await
            }
            ArtifactDatabase::Postgres(_) => return Ok(Vec::new()),
        }
        .map_err(storage_error)?;
        rows.into_iter()
            .map(|(part_number, etag, size)| {
                Ok(UploadedArtifactPart {
                    part_number: u32::try_from(part_number)
                        .map_err(|_| ArtifactError::Storage("invalid stored part number".into()))?,
                    etag,
                    size: u64::try_from(size)
                        .map_err(|_| ArtifactError::Storage("invalid stored part size".into()))?,
                })
            })
            .collect()
    }

    async fn reuse_ready(
        &self,
        upload: &UploadRow,
        id: &ArtifactId,
        verified_bytes: &std::path::Path,
    ) -> Result<bool, ArtifactError> {
        // 只有已重新上传并校验完整字节的调用可以重新保留过期内容。
        // 先识别可复用元数据，再用不可变的相同字节修复对象，最后才延长保留期。
        // 这样对象删除后 metadata DELETE 失败/取消不会让复用暴露缺失的对象。
        let existing_expires_at: Option<i64> = match &self.database {
    ArtifactDatabase::Sqlite(pool) => sqlx::query_scalar(
        "SELECT expires_at FROM artifacts WHERE id = ? AND principal = ? AND mime_type = ? AND size = ? AND state = 'ready'",
    )
    .bind(id.as_str())
    .bind(&upload.principal)
    .bind(&upload.mime_type)
    .bind(upload.declared_size)
    .fetch_optional(pool)
    .await
    .map_err(storage_error)?,
    ArtifactDatabase::Postgres(pool) => sqlx::query_scalar(
        "SELECT (extract(epoch FROM expires_at)*1000)::bigint FROM artifacts WHERE id = $1 AND principal = $2 AND mime_type = $3 AND size = $4 AND state = 'ready'",
    )
    .bind(id.as_str())
    .bind(&upload.principal)
    .bind(&upload.mime_type)
    .bind(upload.declared_size)
    .fetch_optional(pool)
    .await
    .map_err(storage_error)?,
        };
        let Some(existing_expires_at) = existing_expires_at else {
            return Ok(false);
        };

        // An active immutable object cannot have passed the sweeper's exclusive
        // eligibility check, so normal deduplication keeps its zero-object-I/O path.
        // Only an expired row can be the recovery residue left after object deletion.
        if existing_expires_at <= self.now() {
            let size = u64::try_from(upload.declared_size)
                .map_err(|_| ArtifactError::Storage("invalid reusable Artifact size".into()))?;
            let (backend, endpoint, bucket, key) =
                self.object_location(id.as_str()).await?.ok_or_else(|| {
                    ArtifactError::Storage("reusable Artifact metadata disappeared".into())
                })?;
            let object_id = ArtifactId::new(object_id_for_key(&key)?);
            if backend == "s3" {
                let settings = self.transfer_settings(None).await?;
                let s3 = settings.s3.as_ref().ok_or_else(|| {
                    ArtifactError::Storage("S3 credentials are not configured".into())
                })?;
                if endpoint.as_deref() != Some(s3.endpoint.as_str())
                    || bucket.as_deref() != Some(s3.bucket.as_str())
                {
                    return Err(ArtifactError::Storage(
                        "Artifact belongs to a different S3 endpoint or bucket".into(),
                    ));
                }
                self.upload_s3(s3, &object_id, verified_bytes, size, &upload.mime_type)
                    .await?;
            } else if backend != "internal" {
                return Err(ArtifactError::Storage(
                    "unknown Artifact storage backend".into(),
                ));
            }

            let object_path = self.object_path(object_id.as_str());
            let replace_existing = match tokio::fs::metadata(&object_path).await {
                Ok(metadata) if metadata.is_file() && metadata.len() == size => None,
                Ok(metadata) if metadata.is_file() => Some(true),
                Ok(_) => {
                    return Err(ArtifactError::Storage(
                        "reusable Artifact object is not a regular file".into(),
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
                Err(error) => return Err(storage_error(error)),
            };
            if let Some(replace_existing) = replace_existing {
                // Copy into the object directory first, then publish with rename. The
                // TempPath removes a partial copy on error or cancellation; metadata
                // remains expired until the complete object is atomically visible.
                let repair = tempfile::Builder::new()
                    .prefix(&format!("{}.repair-", object_id.as_str()))
                    .tempfile_in(self.root.join("objects"))
                    .map_err(storage_error)?
                    .into_temp_path();
                tokio::fs::copy(verified_bytes, &repair)
                    .await
                    .map_err(storage_error)?;
                let repaired = tokio::fs::metadata(&repair).await.map_err(storage_error)?;
                if repaired.len() != size {
                    return Err(ArtifactError::Storage(
                        "repaired Artifact object has an invalid size".into(),
                    ));
                }
                if replace_existing {
                    tokio::fs::remove_file(&object_path)
                        .await
                        .map_err(storage_error)?;
                }
                tokio::fs::rename(&repair, &object_path)
                    .await
                    .map_err(storage_error)?;
            }
        }

        let affected = match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage_error)?;
                let affected = sqlx::query(
                    "UPDATE artifacts SET expires_at = MAX(expires_at, ?) \
         WHERE id = ? AND principal = ? AND mime_type = ? AND size = ? AND state = 'ready'",
                )
                .bind(upload.artifact_expires_at)
                .bind(id.as_str())
                .bind(&upload.principal)
                .bind(&upload.mime_type)
                .bind(upload.declared_size)
                .execute(&mut *connection)
                .await
                .map_err(storage_error)?
                .rows_affected();
                connection.commit().await.map_err(storage_error)?;
                affected
            }
            ArtifactDatabase::Postgres(pool) => sqlx::query(
                "UPDATE artifacts SET expires_at = GREATEST(expires_at, to_timestamp($1::bigint/1000.0)) \
         WHERE id = $2 AND principal = $3 AND mime_type = $4 AND size = $5 AND state = 'ready'",
            )
            .bind(upload.artifact_expires_at)
            .bind(id.as_str())
            .bind(&upload.principal)
            .bind(&upload.mime_type)
            .bind(upload.declared_size)
            .execute(pool)
            .await
            .map_err(storage_error)?
            .rows_affected(),
        };
        Ok(affected == 1)
    }

    async fn mark_ready(
        &self,
        staging_id: &str,
        artifact_id: &ArtifactId,
        content_digest: &str,
    ) -> Result<(), ArtifactError> {
        match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                let mut transaction = pool.begin_write().await.map_err(storage_error)?;
                sqlx::query(
                    "INSERT INTO artifacts \
             (id, principal, mime_type, size, backend_key, state, expires_at, created_at, \
              storage_backend, storage_endpoint, storage_bucket, content_digest) \
             SELECT ?, principal, mime_type, size, backend_key, 'ready', expires_at, created_at, \
                    storage_backend, storage_endpoint, storage_bucket, ? \
             FROM artifacts WHERE id = ? AND state = 'staging'",
                )
                .bind(artifact_id.as_str())
                .bind(content_digest)
                .bind(staging_id)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                sqlx::query("DELETE FROM artifacts WHERE id = ? AND state = 'staging'")
                    .bind(staging_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
                transaction.commit().await.map_err(storage_error)?;
            }
            ArtifactDatabase::Postgres(pool) => {
                let mut transaction = pool.begin().await.map_err(storage_error)?;
                sqlx::query(
                    "INSERT INTO artifacts \
             (id, principal, mime_type, size, backend_key, state, expires_at, created_at, \
              storage_backend, storage_endpoint, storage_bucket, content_digest) \
             SELECT $1, principal, mime_type, size, backend_key, 'ready', expires_at, created_at, \
                    storage_backend, storage_endpoint, storage_bucket, $2 \
             FROM artifacts WHERE id = $3 AND state = 'staging'",
                )
                .bind(artifact_id.as_str())
                .bind(content_digest)
                .bind(staging_id)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
                sqlx::query("DELETE FROM artifacts WHERE id = $1 AND state = 'staging'")
                    .bind(staging_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(storage_error)?;
                transaction.commit().await.map_err(storage_error)?;
            }
        }
        Ok(())
    }

    pub(crate) async fn delete_ready(
        &self,
        principal: &DataPrincipal,
        id: &ArtifactId,
    ) -> Result<(), ArtifactError> {
        let principal_key = principal.continuation_key();
        let state: Option<String> = match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                let mut connection = pool.begin_write().await.map_err(storage_error)?;
                let state = sqlx::query_scalar(
                    "UPDATE artifacts SET expires_at=0 WHERE id=? AND principal=? RETURNING state",
                )
                .bind(id.as_str())
                .bind(&principal_key)
                .fetch_optional(&mut *connection)
                .await
                .map_err(storage_error)?;
                connection.commit().await.map_err(storage_error)?;
                Ok(state)
            }
            ArtifactDatabase::Postgres(pool) => sqlx::query_scalar(
                "UPDATE artifacts SET expires_at='epoch' WHERE id=$1 AND principal=$2 RETURNING state",
            )
            .bind(id.as_str())
            .bind(&principal_key)
            .fetch_optional(pool)
            .await,
        }
        .map_err(storage_error)?;
        match state.as_deref() {
            Some("ready") => match &self.database {
                ArtifactDatabase::Sqlite(pool) => {
                    self.sweep_ready_sqlite(pool, id.as_str(), self.now())
                        .await?;
                }
                ArtifactDatabase::Postgres(_) => {
                    self.sweep_ready_postgres(id.as_str(), self.now()).await?;
                }
            },
            Some("staging") => {
                self.remove_object(id.as_str()).await?;
                match &self.database {
                    ArtifactDatabase::Sqlite(pool) => {
                        let mut connection = pool.begin_write().await.map_err(storage_error)?;
                        sqlx::query(
                            "DELETE FROM artifacts WHERE id=? AND principal=? AND state='staging'",
                        )
                        .bind(id.as_str())
                        .bind(&principal_key)
                        .execute(&mut *connection)
                        .await
                        .map_err(storage_error)?;
                        connection.commit().await.map_err(storage_error)?;
                    }
                    ArtifactDatabase::Postgres(pool) => {
                        sqlx::query("DELETE FROM artifacts WHERE id=$1 AND principal=$2 AND state='staging'").bind(id.as_str()).bind(&principal_key).execute(pool).await.map_err(storage_error)?;
                    }
                }
            }
            None => {}
            _ => return Err(ArtifactError::Storage("unknown Artifact state".into())),
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn wait_for_queued_renewals(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.renewals.queued_count() != count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("renewals queued behind the blocked writer");
    }

    pub(crate) async fn extend_retention(
        &self,
        principal: &DataPrincipal,
        ids: &[ArtifactId],
        retention: Duration,
    ) -> Result<(), ArtifactError> {
        let mut ids = ids.iter().collect::<Vec<_>>();
        ids.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
        ids.dedup();
        // Stable ordering prevents SQLite batch renewals from inverting artifact
        // locks. Its sweep uses a non-blocking exclusive acquisition, so it never
        // waits while holding a lock needed by this batch. PostgreSQL continues to
        // serialize the updates through its database transaction.
        let mut guards = Vec::with_capacity(ids.len());
        if matches!(&self.database, ArtifactDatabase::Sqlite(_)) {
            for id in &ids {
                guards.push(self.read_guard(id).await?);
            }
        }
        let now = self.now();
        let extension =
            now.saturating_add(i64::try_from(retention.as_millis()).unwrap_or(i64::MAX));
        let principal_key = principal.continuation_key();
        match &self.database {
            ArtifactDatabase::Sqlite(pool) => {
                let pool = pool.clone();
                let renewals = Arc::clone(&self.renewals);
                let update = RetentionUpdate {
                    principal: principal_key,
                    ids: ids.into_iter().cloned().collect(),
                    now,
                    extension,
                };
                Self::complete_guarded(async move {
                    // 续期只能延长，清理必须先取得独占锁。已覆盖的单项不必排队写入；
                    // 未覆盖或多项请求仍在同一事务内检查归属、存活期并原子更新。
                    let _guards = guards;
                    if let [id] = update.ids.as_slice() {
                        let expires_at: Option<i64> = sqlx::query_scalar(
                            "SELECT expires_at FROM artifacts WHERE id=? AND principal=? AND state='ready'",
                        )
                        .bind(id.as_str())
                        .bind(&update.principal)
                        .fetch_optional(&pool)
                        .await
                        .map_err(storage_error)?;
                        if expires_at.is_some_and(|end| end > now && end >= extension) {
                            return Ok(());
                        }
                    }
                    renewals.submit(&pool, update).await
                })
                .await?;
            }
            ArtifactDatabase::Postgres(pool) => {
                let mut transaction = pool.begin().await.map_err(storage_error)?;
                // 按稳定顺序先取得全部共享锁，不持行锁等待清理；清理端只尝试非阻塞排他锁。
                for id in &ids {
                    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 1))")
                        .bind(id.as_str())
                        .execute(&mut *transaction)
                        .await
                        .map_err(storage_error)?;
                }
                for id in &ids {
                    let rows_affected = sqlx::query(
                "UPDATE artifacts SET expires_at = GREATEST(expires_at, to_timestamp($1::bigint/1000.0)) WHERE id = $2 AND principal = $3 AND state = 'ready' AND expires_at > to_timestamp($4::bigint/1000.0)",
            )
            .bind(extension)
            .bind(id.as_str())
            .bind(&principal_key)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?
            .rows_affected();
                    if rows_affected == 0 {
                        return Err(ArtifactError::NotFound);
                    }
                }
                transaction.commit().await.map_err(storage_error)?;
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn artifact_lock_pool_has_an_explicit_budget() {
    let pool = PgPool::connect_lazy_with(Default::default());
    let local = LocalArtifactStore::postgres(pool, "unused");
    let lock = local.lock_pool.unwrap();
    let options = lock.migration_pool().options();
    assert_eq!(
        options.get_max_connections(),
        LocalArtifactStore::LOCK_MAX_CONNECTIONS
    );
    assert_eq!(options.get_idle_timeout(), Some(Duration::from_secs(30)));
    assert_eq!(options.get_acquire_timeout(), Duration::from_secs(10));
    assert_eq!(
        lock.connect_options().get_application_name(),
        Some("stravia-artifact-lock")
    );
}

#[tokio::test]
#[ignore = "pg18"]
async fn delayed_pg_sweep_releases_primary_and_serializes_renewal() -> anyhow::Result<()> {
    use stravia_runtime_contract::Principal;
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let dir = tempfile::tempdir()?;
    let monitor = PgPool::from_native(db.pool().primary().clone());
    let single = |name: &str| {
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with((*monitor.connect_options()).clone().application_name(name))
    };
    let primary = single("test-primary");
    let mut store = LocalArtifactStore::postgres(primary.clone(), dir.path());
    store.lock_pool = Some(single("test-lock"));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (arrived, resume) = (started.clone(), release.clone());
    let router = axum::Router::new().route(
        "/{bucket}/objects/{id}",
        axum::routing::put(|| async { axum::http::StatusCode::OK }).delete(move || async move {
            arrived.notify_one();
            resume.notified().await;
            axum::http::StatusCode::NO_CONTENT
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        store.configure(&ArtifactSettings { s3: Some(ArtifactS3Settings {
            endpoint, region: "us-east-1".into(), bucket: "test".into(),
            access_key_id: uuid::Uuid::new_v4().to_string(), secret_access_key: uuid::Uuid::new_v4().to_string(),
            session_token: None, credentials_expires_at: None,
        }), ..Default::default() }).await?;
        let owner = Principal::new("sweep-owner");
        let ttl = Duration::from_secs(60);
        let id = store.ingest(&owner, "image/jpeg", Some(1), bytes_stream(Bytes::from_static(b"x")), ttl).await?.id;
        let sweeping = store.sweep_ready_postgres(id.as_str(), store.now()+120_000);
        let concurrent = async {
            started.notified().await;
            let isolated: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE datname=current_database() AND application_name='test-lock' AND state='idle in transaction' AND backend_xid IS NULL AND backend_xmin IS NULL)").fetch_one(&monitor).await?;
            assert!(isolated, "slow object I/O must hold only the lock session, without xid or xmin");
            sqlx::query("SELECT 1").execute(&primary).await?;
            let renew = store.extend_retention(&owner, std::slice::from_ref(&id), ttl);
            tokio::pin!(renew);
            tokio::select! {
                result = &mut renew => panic!("renewal bypassed sweep: {result:?}"),
                result = async {
                    while !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM pg_locks l JOIN pg_stat_activity a USING(pid) WHERE datname=current_database() AND application_name='test-primary' AND locktype='advisory' AND NOT granted)").fetch_one(&monitor).await? {}
                    Ok::<_, sqlx::Error>(())
                } => result?,
            }
            release.notify_one();
            assert_eq!(renew.await, Err(ArtifactError::NotFound));
            Ok::<_, anyhow::Error>(())
        };
        let (deleted, ()) = tokio::try_join!(async { Ok::<_, anyhow::Error>(sweeping.await?) }, concurrent)?;
        assert_eq!(deleted, 1);
        Ok::<_, anyhow::Error>(())
    }).await;
    server.abort();
    drop(store);
    primary.close().await;
    db.cleanup().await?;
    result?
}

#[tokio::test]
#[ignore = "pg18"]
async fn profile_lookup_with_one_lock_connection() -> anyhow::Result<()> {
    use crate::storage::pg18::Pg18DomainStore;
    use stravia_media::store::MediaDerivativeStore;
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let dir = tempfile::tempdir()?;
    let result = async {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with((*db.pool().primary().connect_options()).clone());
        let mut local = LocalArtifactStore::postgres(pool.clone(), dir.path());
        local.lock_pool = Some(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy_with((*pool.connect_options()).clone()),
        );
        let store = MediaDerivativeStore::new(
            Arc::new(Pg18DomainStore::new(db.pool().clone())),
            Arc::new(crate::media::ArtifactHost(Arc::new(local.clone()))),
        );
        let owner = stravia_runtime_contract::Principal::new("profile-owner");
        let ttl = Duration::from_secs(60);
        let source = store
            .create_source(&owner, "image/png", Bytes::from_static(b"source"), ttl)
            .await?;
        let expected = store
            .get_or_create_profile_derivative(
                &owner,
                &source.id,
                "jpeg",
                Bytes::from_static(b"compressed"),
                ttl,
                "image/jpeg",
            )
            .await?;
        let hit = store
            .find_profile_derivative(&owner, &source.id, "jpeg")
            .await?
            .unwrap();
        assert_eq!(hit.artifact().id, expected.artifact().id);
        let winner = store
            .record_keep_original(&owner, &source.id, "jpeg")
            .await?;
        assert_eq!(winner.artifact().id, expected.artifact().id);
        assert_eq!(
            local
                .sweep_ready_postgres(source.id.as_str(), local.now() + 120_000)
                .await?,
            1
        );
        pool.close().await;
        Ok(())
    }
    .await;
    db.cleanup().await?;
    result
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_bytes(&Sha256::digest(bytes))
}

fn object_id_for_key(key: &str) -> Result<&str, ArtifactError> {
    let id = key
        .strip_prefix("objects/")
        .filter(|id| is_safe_storage_id(id))
        .ok_or_else(|| ArtifactError::Storage("invalid Artifact object key".into()))?;
    Ok(id)
}

fn hex_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut output, "{byte:02x}").expect("writing to a String cannot fail");
    }
    output
}

fn storage_error(error: impl std::error::Error + 'static) -> ArtifactError {
    ArtifactError::Storage(error.to_string())
}
