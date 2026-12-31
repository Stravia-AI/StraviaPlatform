use super::sql::Backend;
use super::*;
use std::sync::Arc;
use stravia_runtime_contract::protocol::ir::content::ContentFormat;

fn principal(id: &str) -> Principal {
    Principal::new(id)
}

async fn content_counts(pool: &sqlx::SqlitePool, principal: &str) -> (i64, i64) {
    let contents: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM contents c JOIN content_scopes s ON s.id = c.scope_id \
         WHERE s.principal = ?",
    )
    .bind(principal)
    .fetch_one(pool)
    .await
    .expect("content count");
    let references: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM turn_node_contents r JOIN content_scopes s ON s.id = r.scope_id \
         WHERE s.principal = ?",
    )
    .bind(principal)
    .fetch_one(pool)
    .await
    .expect("reference count");
    (contents, references)
}

async fn scoped_content_id(
    pool: &sqlx::SqlitePool,
    principal: &str,
    raw: &serde_json::Value,
) -> i64 {
    let digest = crate::content_store::content_digest(
        ContentFormat::Json,
        &serde_json::to_vec(raw).expect("serialize content"),
    );
    sqlx::query_scalar(
        "SELECT c.id FROM contents c JOIN content_scopes s ON s.id = c.scope_id \
         WHERE s.principal = ? AND c.digest = ?",
    )
    .bind(principal)
    .bind(digest.to_vec())
    .fetch_one(pool)
    .await
    .expect("scoped content id")
}

async fn scoped_node_pk(pool: &sqlx::SqlitePool, id: &TurnNodeId) -> i64 {
    sqlx::query_scalar("SELECT node_pk FROM turn_nodes WHERE id = ?")
        .bind(id.as_str())
        .fetch_one(pool)
        .await
        .expect("node primary key")
}

/// 等墙钟推进到下一毫秒并返回边界：此前提交的节点 `created_at <= 边界`，此后提交的 `> 边界`。
/// 回收的 `now` 只通过它推进，不改写任何时间戳。
async fn tick() -> i64 {
    let boundary = now_millis();
    while now_millis() <= boundary {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    boundary
}

/// 回收时钟放在 `边界 + N`：只有边界之前提交的节点越过统一保留期。
/// 同一个存储上较早的阶段可能把水位推到了未来；先让时钟回到边界（水位随之回退，
/// 此时没有节点越过保留期），再前进到 `边界 + N`。返回第二轮的 `now`。
async fn retreat_then_advance(store: &SqlTurnChainStore, boundary: i64) -> i64 {
    store.sweep_history(boundary).await.unwrap();
    boundary + store.retention.window_millis()
}

/// 比默认保留期（7 天）长得多的偏移；回收的 `now` 只通过它推进。
const BEYOND_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn beyond_retention() -> i64 {
    now_millis() + BEYOND_RETENTION_MS
}

/// 先以当前时刻回收一轮（时钟回拨会把水位拉回当前窗口），再跳到保留期之后回收，
/// 使同一个存储上的多个阶段都能把新写入的节点推到保留期之外。
async fn sweep_beyond_retention(store: &SqlTurnChainStore) {
    store.sweep_history(now_millis()).await.unwrap();
    store.sweep_history(beyond_retention()).await.unwrap();
}

#[tokio::test]
async fn checkpoint_reference_is_principal_scoped_and_follows_node_retention() {
    let store = crate::turn_chain::test_store().await;
    let pool = match &store.backend {
        Backend::Sqlite(pool) => pool,
        Backend::Postgres(_) => unreachable!("SQLite test store"),
    };
    let owner = principal("checkpoint-owner");
    let checkpoint = "checkpoint-1";
    {
        let mut writer = pool.begin_write().await.unwrap();
        sqlx::query("INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at_ms) VALUES($1,$2,$3,$4)")
            .bind(owner.continuation_key()).bind("admission-1").bind("lease-1").bind(now_millis() + BEYOND_RETENTION_MS)
            .execute(&mut *writer).await.unwrap();
        sqlx::query("INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at_ms) VALUES($1,$2,$3,$4,$5)")
            .bind(owner.continuation_key()).bind(checkpoint).bind("admission-1").bind("lease-1").bind(now_millis())
            .execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
    }
    let make_commit = |id: TurnNodeId, principal: Principal, checkpoint: &str| TurnCommit {
        id,
        kind: TurnNodeKind::Response,
        parent_id: None,
        principal,
        payload_version: 1,
        payload: serde_json::json!({"message": "checkpoint"}),
        marker_references: Vec::new(),
        redaction_references: Vec::new(),
        compaction_record_ids: Vec::new(),
        atomic_checkpoint_id: Some(checkpoint.to_owned()),
        reusable_prefix: None,
    };
    let missing = TurnNodeId::response();
    assert_eq!(
        store
            .commit(make_commit(missing.clone(), owner.clone(), "missing"))
            .await,
        Err(TurnCommitError::AtomicStateUnavailable)
    );
    assert_eq!(scoped_node_count(&store, &missing).await, 0);
    let wrong_owner = TurnNodeId::response();
    assert_eq!(
        store
            .commit(make_commit(
                wrong_owner.clone(),
                principal("other"),
                checkpoint
            ))
            .await,
        Err(TurnCommitError::AtomicStateUnavailable)
    );
    assert_eq!(scoped_node_count(&store, &wrong_owner).await, 0);
    {
        let mut writer = pool.begin_write().await.unwrap();
        sqlx::query("INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at_ms) VALUES($1,$2,$3,$4)")
            .bind(owner.continuation_key()).bind("admission-1").bind("stale-lease").bind(now_millis() - 1)
            .execute(&mut *writer).await.unwrap();
        sqlx::query("INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at_ms) VALUES($1,$2,$3,$4,$5)")
            .bind(owner.continuation_key()).bind("stale-checkpoint").bind("admission-1").bind("stale-lease").bind(now_millis())
            .execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
    }
    let stale = TurnNodeId::response();
    assert_eq!(
        store
            .commit(make_commit(
                stale.clone(),
                owner.clone(),
                "stale-checkpoint"
            ))
            .await,
        Err(TurnCommitError::AtomicStateUnavailable)
    );
    assert_eq!(scoped_node_count(&store, &stale).await, 0);
    let id = TurnNodeId::response();
    store
        .commit(make_commit(id.clone(), owner, checkpoint))
        .await
        .unwrap();
    let references: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM turn_node_atomic_checkpoints WHERE checkpoint_id=$1",
    )
    .bind(checkpoint)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(references, 1);
    // Once the operation ends, the committed node—not its admission or lease—
    // must retain the checkpoint until the node itself is collected.
    {
        let mut writer = pool.begin_write().await.unwrap();
        sqlx::query("UPDATE vendor_atomic_leases SET expires_at_ms=$1 WHERE lease_id=$2")
            .bind(now_millis() - 1)
            .bind("lease-1")
            .execute(&mut *writer)
            .await
            .unwrap();
        writer.commit().await.unwrap();
    }
    let plugins = crate::plugin::PluginStore::sqlite(pool.clone());
    let storage = crate::storage::SqliteStorage::from_pool(pool.clone());
    let admissions = crate::storage::Storage::prompt_admissions(&storage);
    plugins
        .sweep_conversation_atomic_state(now_millis() + 1, admissions.as_ref())
        .await
        .unwrap();
    let checkpoints: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM vendor_atomic_checkpoints WHERE checkpoint_id=$1")
            .bind(checkpoint)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(checkpoints, 1);
    sweep_beyond_retention(&store).await;
    assert_eq!(scoped_node_count(&store, &id).await, 0);
    let references: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM turn_node_atomic_checkpoints WHERE checkpoint_id=$1",
    )
    .bind(checkpoint)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(references, 0);
    plugins
        .sweep_conversation_atomic_state(now_millis() + 1, admissions.as_ref())
        .await
        .unwrap();
    let checkpoints: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM vendor_atomic_checkpoints WHERE checkpoint_id=$1")
            .bind(checkpoint)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(checkpoints, 0);
}

async fn scoped_node_count(store: &SqlTurnChainStore, id: &TurnNodeId) -> i64 {
    let query = "SELECT COUNT(*) FROM turn_nodes WHERE id = $1";
    match &store.backend {
        Backend::Sqlite(pool) => sqlx::query_scalar(query)
            .bind(id.as_str())
            .fetch_one(pool)
            .await
            .unwrap(),
        Backend::Postgres(pool) => sqlx::query_scalar(query)
            .bind(id.as_str())
            .fetch_one(pool)
            .await
            .unwrap(),
    }
}

/// 模拟 GC 已进入不可恢复删除阶段：保留期仍未到期，引用只清理了一部分。
async fn mark_deleting(store: &SqlTurnChainStore, id: &TurnNodeId) {
    let queue = "INSERT INTO turn_node_gc(node_pk) SELECT node_pk FROM turn_nodes WHERE id=$1 ON CONFLICT(node_pk) DO NOTHING";
    match &store.backend {
        Backend::Sqlite(pool) => {
            let mut writer = pool.begin_write().await.unwrap();
            sqlx::query(queue)
                .bind(id.as_str())
                .execute(&mut *writer)
                .await
                .unwrap();
            sqlx::query(
                "UPDATE turn_node_retention SET deleting = 1 \
                 WHERE node_pk = (SELECT node_pk FROM turn_nodes WHERE id = $1)",
            )
            .bind(id.as_str())
            .execute(&mut *writer)
            .await
            .unwrap();
            writer.commit().await.unwrap();
        }
        Backend::Postgres(pool) => {
            sqlx::query(
                "UPDATE turn_nodes SET deleting = TRUE, gc_candidate_at=clock_timestamp() WHERE id = $1",
            )
            .bind(id.as_str())
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

async fn set_node_created_at(store: &SqlTurnChainStore, id: &TurnNodeId, created_at: i64) {
    match &store.backend {
        Backend::Sqlite(pool) => {
            let mut writer = pool.begin_write().await.unwrap();
            sqlx::query("UPDATE turn_nodes SET created_at = $2 WHERE id = $1")
                .bind(id.as_str())
                .bind(created_at)
                .execute(&mut *writer)
                .await
                .unwrap();
            writer.commit().await.unwrap();
        }
        Backend::Postgres(pool) => {
            // 回拨创建时间时同步回拨候选时钟，避免晚于场景固定的回收边界。
            sqlx::query("UPDATE turn_nodes SET created_at=to_timestamp($2::bigint/1000.0),gc_candidate_at=to_timestamp($2::bigint/1000.0) WHERE id=$1")
                .bind(id.as_str())
                .bind(created_at)
                .execute(pool)
                .await
                .unwrap();
        }
    }
}

async fn assert_redaction_references_contract(store: &SqlTurnChainStore) {
    let owner = principal("references-owner");
    let foreign = principal("references-foreign");
    let root = TurnNodeId::response();
    let child = TurnNodeId::response();
    let empty = TurnNodeId::response();
    let first = format!("reference-first-{}", uuid::Uuid::new_v4());
    let second = format!("reference-second-{}", uuid::Uuid::new_v4());
    let insert = "INSERT INTO reversible_redaction_mappings \
                  (reference,principal,secret,created_at,last_detected_at,pending_until) \
                  VALUES ($1,$2,$3,$4,$4,$5)";
    for reference in [&first, &second] {
        let now = now_millis();
        match &store.backend {
            Backend::Sqlite(pool) => {
                let mut writer = pool.begin_write().await.unwrap();
                sqlx::query(insert)
                    .bind(reference)
                    .bind(owner.continuation_key())
                    .bind("fixture")
                    .bind(now)
                    .bind(now + 60_000)
                    .execute(&mut *writer)
                    .await
                    .unwrap();
                writer.commit().await.unwrap();
            }
            Backend::Postgres(pool) => {
                sqlx::query("INSERT INTO reversible_redaction_mappings (reference,principal,secret,created_at,last_detected_at,pending_until) VALUES($1,$2,$3,to_timestamp($4::bigint/1000.0),to_timestamp($4::bigint/1000.0),to_timestamp($5::bigint/1000.0))")
                    .bind(reference)
                    .bind(owner.continuation_key())
                    .bind("fixture")
                    .bind(now)
                    .bind(now + 60_000)
                    .execute(pool)
                    .await
                    .unwrap();
            }
        };
    }
    // A partially resolved batch must roll back the node and all references. Retrying
    // the same ID with repeated valid references must link each mapping exactly once.
    let mut batch = TurnCommit {
        atomic_checkpoint_id: None,
        id: TurnNodeId::response(),
        kind: TurnNodeKind::Response,
        parent_id: None,
        principal: owner.clone(),
        payload_version: 1,
        payload: serde_json::json!({"items": (0..211).collect::<Vec<_>>()}),
        marker_references: vec!["absent-marker".to_owned()],
        redaction_references: vec![first.clone(), second.clone(), "absent-mapping".to_owned()],
        compaction_record_ids: Vec::new(),
        reusable_prefix: None,
    };
    assert_eq!(
        store.commit(batch.clone()).await,
        Err(TurnCommitError::DependencyUnavailable)
    );
    assert_eq!(scoped_node_count(store, &batch.id).await, 0);
    batch.redaction_references[2] = first.clone();
    store.commit(batch.clone()).await.unwrap();
    let mut linked = store.redaction_references(&owner, &batch.id).await.unwrap();
    linked.sort_unstable();
    assert_eq!(linked, vec![first.clone(), second.clone()]);
    let original = batch.payload.take();
    assert_eq!(
        store.commit(batch.clone()).await,
        Err(TurnCommitError::AlreadyExists)
    );
    batch.parent_id = Some(TurnNodeId::response());
    assert_eq!(
        store.commit(batch.clone()).await,
        Err(TurnCommitError::AlreadyExists)
    );
    let restored = store
        .materialize(&owner, batch.kind, &batch.id)
        .await
        .unwrap();
    assert_eq!(restored[0].payload, original);
    for (id, parent_id, references) in [
        (&root, None, vec![first.clone()]),
        (&child, Some(root.clone()), vec![second.clone()]),
        (&empty, Some(root.clone()), Vec::new()),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: id.clone(),
                kind: TurnNodeKind::Response,
                parent_id,
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"test": "references"}),
                marker_references: Vec::new(),
                redaction_references: references,
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("commit reference fixture");
    }
    assert_eq!(
        store.redaction_references(&owner, &root).await.unwrap(),
        vec![first]
    );
    assert_eq!(
        store.redaction_references(&owner, &child).await.unwrap(),
        vec![second]
    );
    assert_eq!(
        store.redaction_references(&owner, &empty).await.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(
        store.redaction_references(&foreign, &root).await,
        Err(TurnUnavailable::Unavailable)
    );
    assert_eq!(
        store
            .redaction_references(&owner, &TurnNodeId::response())
            .await,
        Err(TurnUnavailable::Unavailable)
    );
    mark_deleting(store, &child).await;
    assert_eq!(
        store.redaction_references(&owner, &child).await,
        Err(TurnUnavailable::Unavailable)
    );
}

#[tokio::test]
async fn redaction_references_are_scoped_to_visible_nodes() {
    let store = crate::turn_chain::test_store().await;
    assert_redaction_references_contract(&store).await;
}

async fn assert_node_kind_contract(store: &SqlTurnChainStore) {
    let owner = principal("node-kind-owner");
    let foreign = principal("node-kind-foreign");
    let cases = [
        (TurnNodeId::web_search(), TurnNodeKind::WebSearch),
        (TurnNodeId::agent(), TurnNodeKind::Agent),
        (TurnNodeId::response(), TurnNodeKind::Response),
    ];
    for (id, kind) in &cases {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: id.clone(),
                kind: *kind,
                parent_id: None,
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"system": "node kind", "definition_id": "media-reader"}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("node kind fixture");
        assert_eq!(store.node_kind(&owner, id).await.unwrap(), *kind);
        assert_eq!(
            store.node_kind(&foreign, id).await,
            Err(TurnUnavailable::Unavailable),
            "node kinds must stay inside their Principal"
        );
    }

    // 到期节点不可见，即使 GC 尚未把它移出队列。
    let expired = TurnNodeId::agent();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: expired.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"system": "expired node kind"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("expired node kind fixture");
    set_node_created_at(
        store,
        &expired,
        now_millis() - store.retention.window_millis() - 1,
    )
    .await;
    assert_eq!(
        store.node_kind(&owner, &expired).await,
        Err(TurnUnavailable::Unavailable)
    );

    let ids = [
        cases[0].0.clone(),
        cases[1].0.clone(),
        cases[2].0.clone(),
        expired,
    ];
    assert_eq!(
        store.agent_definitions(&owner, &ids).await.unwrap(),
        vec![(
            cases[1].0.clone(),
            stravia_runtime_contract::agent::AgentDefinitionId::new("media-reader")
        )]
    );
    assert!(
        store
            .agent_definitions(&foreign, &ids)
            .await
            .unwrap()
            .is_empty()
    );
    mark_deleting(store, &cases[1].0).await;
    assert!(
        store
            .agent_definitions(&owner, &ids)
            .await
            .unwrap()
            .is_empty()
    );

    mark_deleting(store, &cases[0].0).await;
    assert_eq!(
        store.node_kind(&owner, &cases[0].0).await,
        Err(TurnUnavailable::Unavailable),
        "deleting nodes are unavailable before their deadline"
    );
}

async fn begin_collecting_first_reference(store: &SqlTurnChainStore, id: &TurnNodeId) {
    match &store.backend {
        Backend::Sqlite(pool) => {
            let mut transaction = pool.begin_write().await.unwrap();
            let removed: Vec<i64> = sqlx::query_scalar(
                "DELETE FROM turn_node_contents \
                 WHERE node_pk = (SELECT node_pk FROM turn_nodes WHERE id = $1) AND ordinal = 0 \
                 RETURNING content_id",
            )
            .bind(id.as_str())
            .fetch_all(&mut *transaction)
            .await
            .unwrap();
            crate::content_store::sqlite::enqueue_unreferenced(&mut transaction, &removed)
                .await
                .unwrap();
            transaction.commit().await.unwrap();
        }
        Backend::Postgres(pool) => {
            sqlx::query("WITH removed AS (UPDATE turn_nodes SET content_ids=content_ids[2:] WHERE id=$1 AND cardinality(content_ids)>0 RETURNING OLD.content_ids[1] AS content_id) UPDATE contents SET gc_candidate_at=clock_timestamp() WHERE id IN (SELECT content_id FROM removed)")
                .bind(id.as_str()).execute(pool).await.unwrap();
        }
    }
}

#[tokio::test]
async fn large_retention_sweep_preserves_live_history_and_native_login() {
    let pool = crate::test_support::migrated_sqlite_pool()
        .await
        .expect("SQLite database");
    let store = SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("retention-owner");
    let live = TurnNodeId::response();
    let payload = serde_json::json!({"effective_system": "shared instructions ".repeat(100)});
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: live.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 6,
            payload: payload.clone(),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("live history");
    // 复制真实 descriptor、保留期和引用，构造同一 Principal 下大量独立的到期节点。
    let scope: i64 = sqlx::query_scalar("SELECT id FROM content_scopes WHERE principal = ?")
        .bind(owner.continuation_key())
        .fetch_one(&pool)
        .await
        .expect("owner scope");
    let live_pk = scoped_node_pk(&pool, &live).await;
    let live_payload: Vec<u8> =
        sqlx::query_scalar("SELECT payload FROM turn_node_payloads WHERE node_pk = ?")
            .bind(live_pk)
            .fetch_one(&pool)
            .await
            .expect("live descriptor");
    let mut writer = pool.begin_write().await.expect("SQLite writer");
    sqlx::query(
        "WITH RECURSIVE expired(n) AS (
             SELECT 1 UNION ALL SELECT n+1 FROM expired WHERE n<8000
         )
         INSERT INTO turn_nodes (id, scope_id, kind, payload_version, created_at)
         SELECT 'expired-' || n, ?, 'response', 6, 0 FROM expired",
    )
    .bind(scope)
    .execute(&mut *writer)
    .await
    .expect("expired history metadata");
    sqlx::query(
        "INSERT INTO turn_node_payloads (node_pk, payload)
         SELECT node_pk, ? FROM turn_nodes WHERE id LIKE 'expired-%'",
    )
    .bind(&live_payload)
    .execute(&mut *writer)
    .await
    .expect("expired history payloads");
    sqlx::query(
        "INSERT INTO turn_node_retention (node_pk, deleting)
         SELECT node_pk, 0 FROM turn_nodes WHERE id LIKE 'expired-%'",
    )
    .execute(&mut *writer)
    .await
    .expect("expired history retention");
    sqlx::query(
        "INSERT INTO turn_node_contents (node_pk, scope_id, ordinal, content_id)
         SELECT n.node_pk, n.scope_id, r.ordinal, r.content_id
         FROM turn_nodes n CROSS JOIN turn_node_contents r
         WHERE n.id LIKE 'expired-%' AND r.node_pk = ?",
    )
    .bind(live_pk)
    .execute(&mut *writer)
    .await
    .expect("shared history references");
    writer.commit().await.expect("release SQLite writer");

    use stravia_worker::WorkerStorage as _;
    let storage = Arc::new(crate::storage::SqliteStorage::from_pool(pool.clone()));
    let (deleting, deletion_started) = tokio::sync::oneshot::channel();
    let (resume, resume_collection) = std::sync::mpsc::channel();
    {
        let mut connection = pool.acquire().await.expect("maintenance connection");
        let mut deleting = Some(deleting);
        // 在真实物理删除事务内排入独立写事务；不用耗时或总 VM 指令数推断写锁公平性。
        connection
            .lock_handle()
            .await
            .expect("SQLite handle")
            .set_update_hook(move |change| {
                if change.table == "turn_nodes"
                    && let Some(deleting) = deleting.take()
                    && deleting.send(()).is_ok()
                {
                    resume_collection
                        .recv()
                        .expect("release collection barrier");
                }
            });
    }
    let collecting = store.clone();
    let mut sweep = tokio::spawn(async move { collecting.sweep_history(now_millis()).await });
    tokio::select! {
        started = deletion_started => started.expect("physical deletion started"),
        result = &mut sweep => panic!("collection ended before its first deletion: {result:?}"),
    }
    let writer_storage = Arc::clone(&storage);
    let (starting_write, write_started) = tokio::sync::oneshot::channel();
    let concurrent_write = tokio::spawn(async move {
        starting_write.send(()).expect("writer waiter");
        writer_storage
            .settings()
            .set("concurrent_write_during_sweep", "ok")
            .await
    });
    write_started.await.expect("write queued during collection");
    resume.send(()).expect("resume physical collection");
    concurrent_write
        .await
        .expect("write task")
        .expect("concurrent write during sweep");
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM turn_nodes WHERE id LIKE 'expired-%'")
            .fetch_one(&pool)
            .await
            .expect("remaining collection work");
    assert!(
        remaining > 0 && remaining < 8000,
        "concurrent write must complete between deletion batches, remaining={remaining}"
    );
    let swept = sweep.await.expect("collection task");
    {
        let mut connection = pool.acquire().await.expect("maintenance connection");
        connection
            .lock_handle()
            .await
            .expect("SQLite handle")
            .remove_update_hook();
    }
    assert_eq!(
        swept.expect("retention must not monopolize the writer"),
        8000
    );
    assert_eq!(
        storage
            .settings()
            .get("concurrent_write_during_sweep")
            .await
            .expect("read concurrent write")
            .as_deref(),
        Some("ok")
    );
    let history = store
        .materialize(&owner, TurnNodeKind::Response, &live)
        .await
        .expect("live history remains available");
    assert_eq!(history[0].payload, payload);
}

#[tokio::test]
async fn sqlite_gc_collects_persisted_content_candidates_without_scanning_live_contents() {
    let pool = crate::test_support::migrated_sqlite_pool()
        .await
        .expect("SQLite database");
    let store = SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("gc-queue-owner");
    let live = TurnNodeId::response();
    let payload = serde_json::json!({"system": "live content"});
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: live.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 6,
            payload: payload.clone(),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("live history");
    assert_eq!(
        content_counts(&pool, &owner.continuation_key()).await,
        (1, 1)
    );
    let scope: i64 = sqlx::query_scalar("SELECT id FROM content_scopes WHERE principal = ?")
        .bind(owner.continuation_key())
        .fetch_one(&pool)
        .await
        .expect("owner scope");
    let shared_id = scoped_content_id(
        &pool,
        &owner.continuation_key(),
        &serde_json::json!("live content"),
    )
    .await;

    // 模拟中断或重建后仍在表里的持久候选：600 个孤儿内容以及一个仍被节点引用的内容，
    // 全部经由共享正文存储的公开入口写入与登记；仍被引用的内容不会进入队列。
    {
        let mut connection = pool.begin_write().await.expect("SQLite writer");
        let mut orphans: Vec<crate::content_store::Content> = (0..600)
            .map(|index| crate::content_store::Content::text(format!("orphan content {index}")))
            .collect();
        let mut ids = crate::content_store::sqlite::intern(&mut connection, scope, &mut orphans)
            .await
            .expect("orphan contents");
        ids.push(shared_id);
        let enqueued = crate::content_store::sqlite::enqueue_unreferenced(&mut connection, &ids)
            .await
            .expect("persisted content candidates");
        assert_eq!(enqueued, 600, "referenced content must not be queued");
        connection.commit().await.expect("commit SQLite writer");
    }

    assert_eq!(store.sweep_history(now_millis()).await.expect("sweep"), 0);
    assert_eq!(
        content_counts(&pool, &owner.continuation_key()).await,
        (1, 1),
        "queued orphans are collected while live references protect their content"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM content_gc")
            .fetch_one(&pool)
            .await
            .expect("remaining content candidates"),
        0,
        "processed candidates must not accumulate"
    );
    let restored = store
        .materialize(&owner, TurnNodeKind::Response, &live)
        .await
        .expect("live history survives");
    assert_eq!(restored[0].payload, payload);
}

#[tokio::test]
async fn sqlite_gc_drains_references_beyond_one_batch_and_keeps_shared_content() {
    let pool = crate::test_support::migrated_sqlite_pool()
        .await
        .expect("SQLite database");
    let store = SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("gc-reference-batch-owner");
    let key = owner.continuation_key();
    let live = TurnNodeId::response();
    let expired = TurnNodeId::response();
    let shared = serde_json::json!({"text": "shared history ".repeat(100)});
    let live_payload = serde_json::json!({"items": [shared.clone()]});
    let expired_items: Vec<_> = std::iter::once(shared.clone())
        .chain((0..2500).map(|index| serde_json::json!({"text": format!("expired item {index}")})))
        .collect();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: expired.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 6,
            payload: serde_json::json!({"items": expired_items}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("expired history");
    // 只有先提交的 expired 越过回收时钟；live 在边界之后提交。
    let boundary = tick().await;
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: live.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 6,
            payload: live_payload.clone(),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("live history");
    let expired_pk = scoped_node_pk(&pool, &expired).await;
    let before_refs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM turn_node_contents WHERE node_pk = ?")
            .bind(expired_pk)
            .fetch_one(&pool)
            .await
            .expect("expired reference count");
    assert!(
        before_refs > 2_048,
        "fixture must exceed one reference cleanup batch"
    );

    // 一次 sweep 必须把超过单批上限的引用全部清空并删除节点。
    assert_eq!(
        store
            .sweep_history(retreat_then_advance(&store, boundary).await)
            .await
            .expect("sweep"),
        1
    );
    assert_eq!(scoped_node_count(&store, &expired).await, 0);
    assert_eq!(content_counts(&pool, &key).await, (1, 1));
    let restored = store
        .materialize(&owner, TurnNodeKind::Response, &live)
        .await
        .expect("live history survives");
    assert_eq!(restored[0].payload, live_payload);
    let shared_id = scoped_content_id(&pool, &key, &shared).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM turn_node_contents WHERE content_id = ?",
        )
        .bind(shared_id)
        .fetch_one(&pool)
        .await
        .expect("shared content references"),
        1,
        "the live node still references the shared content row"
    );
    assert!(matches!(
        store
            .materialize(&owner, TurnNodeKind::Response, &expired)
            .await,
        Err(TurnUnavailable::Unavailable)
    ));
}

#[tokio::test]
async fn sqlite_node_kind_distinguishes_kinds_and_respects_visibility() {
    assert_node_kind_contract(&test_store().await).await;
}

#[tokio::test]
async fn sqlite_deleting_retention_is_unavailable_and_sweep_finishes_it() {
    assert_deleting_retention_contract(&test_store().await).await;
}

#[tokio::test]
async fn committed_root_materializes_through_the_public_store_interface() {
    let store: Arc<dyn TurnChainStore> = Arc::new(crate::turn_chain::test_store().await);
    let id = TurnNodeId::agent();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: id.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: None,
            principal: principal("owner"),
            payload_version: 1,
            payload: serde_json::json!({"message": "root"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("commit root");

    let chain = store
        .materialize(&principal("owner"), TurnNodeKind::Agent, &id)
        .await
        .expect("materialize root");

    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].id, id);
    assert_eq!(chain[0].payload, serde_json::json!({"message": "root"}));
}

#[tokio::test]
async fn mixed_history_bodies_survive_batch_boundaries_and_opaque_items() {
    let store = test_store().await;
    let owner = principal("mixed-bodies");
    let id = TurnNodeId::agent();
    let mut items: Vec<_> = (0..265)
        .map(|i| serde_json::json!({"role":"user", "content":format!("{i} 引号\"\n\\")}))
        .collect();
    items.push(serde_json::json!({"role":"unknown", "content":[{"opaque":true}]}));
    items.push(serde_json::json!({"role":"tool", "content":[
        {"type":"tool_result", "tool_use_id":"a", "content":{"mixed":[1,null,{}]}},
        {"type":"tool_result", "tool_use_id":"b", "content":"正文".repeat(4096)}
    ]}));
    items.push(items[0].clone());
    let payload = serde_json::json!({"messages":items});
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: id.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: payload.clone(),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .unwrap();
    let chain = store
        .materialize(&owner, TurnNodeKind::Agent, &id)
        .await
        .unwrap();
    assert_eq!(chain[0].payload, payload);
}

#[tokio::test]
async fn sqlite_turn_chain_survives_store_reconstruction() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let pool = crate::test_support::migrated_sqlite_file_pool(data_dir.path())
        .await
        .expect("SQLite pool");
    let id = TurnNodeId::response();
    // 同一池上的多个 store 自动共享写协调。
    SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    )
    .commit(TurnCommit {
        atomic_checkpoint_id: None,
        id: id.clone(),
        kind: TurnNodeKind::Response,
        parent_id: None,
        principal: principal("owner"),
        payload_version: 1,
        payload: serde_json::json!({"response": "persisted"}),
        marker_references: Vec::new(),
        redaction_references: Vec::new(),
        compaction_record_ids: Vec::new(),
        reusable_prefix: None,
    })
    .await
    .expect("persist response Turn");

    let reconstructed = SqlTurnChainStore::sqlite(
        pool,
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let chain = reconstructed
        .materialize(&principal("owner"), TurnNodeKind::Response, &id)
        .await
        .expect("materialize persisted Turn");

    assert_eq!(
        chain[0].payload,
        serde_json::json!({"response": "persisted"})
    );
}

#[tokio::test]
async fn sibling_branches_are_isolated_and_principal_scoped() {
    let store = crate::turn_chain::test_store().await;
    let root = TurnNodeId::agent();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: root.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: None,
            principal: principal("owner"),
            payload_version: 1,
            payload: serde_json::json!({"message": "root"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("commit root");
    let branch_a = TurnNodeId::agent();
    let branch_b = TurnNodeId::agent();
    for (id, message) in [(&branch_a, "a"), (&branch_b, "b")] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: id.clone(),
                kind: TurnNodeKind::Agent,
                parent_id: Some(root.clone()),
                principal: principal("owner"),
                payload_version: 1,
                payload: serde_json::json!({"message": message}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("commit branch");
    }

    let chain_a = store
        .materialize(&principal("owner"), TurnNodeKind::Agent, &branch_a)
        .await
        .expect("materialize branch a");
    let chain_b = store
        .materialize(&principal("owner"), TurnNodeKind::Agent, &branch_b)
        .await
        .expect("materialize branch b");
    assert_eq!(chain_a.len(), 2);
    assert_eq!(chain_b.len(), 2);
    assert_eq!(chain_a[1].payload["message"], "a");
    assert_eq!(chain_b[1].payload["message"], "b");
    assert_eq!(
        store
            .materialize(&principal("other"), TurnNodeKind::Agent, &branch_a)
            .await,
        Err(TurnUnavailable::Unavailable)
    );
    assert_eq!(
        store
            .materialize(&principal("owner"), TurnNodeKind::Response, &branch_a)
            .await,
        Err(TurnUnavailable::Unavailable)
    );
    // 父边同时绑定 Principal 与 kind，不能把其他 kind 的节点挂成祖先。
    assert_eq!(
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::response(),
                kind: TurnNodeKind::Response,
                parent_id: Some(branch_a),
                principal: principal("owner"),
                payload_version: 1,
                payload: serde_json::json!({"message": "wrong kind"}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await,
        Err(TurnCommitError::ParentUnavailable)
    );
}

#[tokio::test]
async fn expired_sibling_is_collected_without_breaking_live_prefix_or_shared_content() {
    let store = crate::turn_chain::test_store().await;
    let pool = match &store.backend {
        Backend::Sqlite(pool) => pool.clone(),
        Backend::Postgres(_) => unreachable!("SQLite test store"),
    };
    let owner = principal("owner");
    let shared = serde_json::json!({"text": "shared branch content ".repeat(100)});
    let root = TurnNodeId::agent();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: root.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"items": [shared.clone()]}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("commit root");
    let stale = TurnNodeId::agent();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: stale.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: Some(root.clone()),
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"items": [shared.clone()]}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("commit stale branch");
    // stale 在边界之前提交，live 在边界之后；根节点有 live 子节点，不会被回收。
    let boundary = tick().await;
    let live = TurnNodeId::agent();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: live.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: Some(root),
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"items": [shared.clone()]}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("commit live branch");

    assert_eq!(
        store
            .sweep_history(retreat_then_advance(&store, boundary).await)
            .await
            .expect("sweep"),
        1
    );
    assert_eq!(
        store.materialize(&owner, TurnNodeKind::Agent, &stale).await,
        Err(TurnUnavailable::Unavailable)
    );
    let live_chain = store
        .materialize(&owner, TurnNodeKind::Agent, &live)
        .await
        .expect("live branch");
    assert_eq!(live_chain.len(), 2);
    assert_eq!(
        live_chain[0].payload,
        serde_json::json!({"items": [shared.clone()]})
    );
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM contents WHERE id = ?")
            .bind(scoped_content_id(&pool, &owner.continuation_key(), &shared).await)
            .fetch_one(&pool)
            .await
            .expect("shared content count")
            == 1,
        "a live branch keeps its content after an expired sibling is collected"
    );
}

#[tokio::test]
async fn old_ancestor_is_retained_while_a_descendant_exists_and_collected_with_it() {
    let store = crate::turn_chain::test_store().await;
    let pool = match &store.backend {
        Backend::Sqlite(pool) => pool.clone(),
        Backend::Postgres(_) => unreachable!("SQLite test store"),
    };
    let owner = principal("gc-ancestor-owner");
    let root = TurnNodeId::agent();
    let child = TurnNodeId::agent();
    let grandchild = TurnNodeId::agent();
    for (id, parent, message) in [
        (root.clone(), None, "root"),
        (child.clone(), Some(root.clone()), "child"),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id,
                kind: TurnNodeKind::Agent,
                parent_id: parent,
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"system": message}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("commit ancestor");
    }
    assert_eq!(store.sweep_history(now_millis()).await.expect("sweep"), 0);
    assert_eq!(
        scoped_node_count(&store, &root).await,
        1,
        "a descendant inside the retention window protects its ancestor"
    );
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: grandchild.clone(),
            kind: TurnNodeKind::Agent,
            parent_id: Some(child.clone()),
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"system": "grandchild"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("append below the old ancestor");
    let chain = store
        .materialize(&owner, TurnNodeKind::Agent, &grandchild)
        .await
        .expect("chain through the old ancestor");
    assert_eq!(
        chain.iter().map(|node| &node.id).collect::<Vec<_>>(),
        [&root, &child, &grandchild]
    );
    // 叶子超出保留期后整条链在同一次 sweep 内子节点优先地被回收。
    assert_eq!(
        store
            .sweep_history(beyond_retention())
            .await
            .expect("final sweep"),
        3
    );
    assert_eq!(
        content_counts(&pool, &owner.continuation_key()).await,
        (0, 0)
    );
}

#[tokio::test]
async fn sqlite_sweep_collects_an_expired_chain_longer_than_one_node_batch() {
    const DEPTH: usize = 150;
    let store = crate::turn_chain::test_store().await;
    let pool = match &store.backend {
        Backend::Sqlite(pool) => pool.clone(),
        Backend::Postgres(_) => unreachable!("SQLite test store"),
    };
    let owner = principal("gc-chain-owner");
    let mut head = None;
    for depth in 0..DEPTH {
        let id = TurnNodeId::agent();
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: id.clone(),
                kind: TurnNodeKind::Agent,
                parent_id: head.take(),
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"system": format!("chain content {depth}")}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("commit chain node");
        head = Some(id.clone());
    }
    let leaf = head.expect("chain leaf");
    assert_eq!(
        store
            .sweep_history(beyond_retention())
            .await
            .expect("chain sweep"),
        DEPTH as u64
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM turn_nodes n JOIN content_scopes s ON s.id = n.scope_id \
             WHERE s.principal = ?",
        )
        .bind(owner.continuation_key())
        .fetch_one(&pool)
        .await
        .expect("remaining chain nodes"),
        0
    );
    assert_eq!(
        content_counts(&pool, &owner.continuation_key()).await,
        (0, 0)
    );
    assert!(matches!(
        store.materialize(&owner, TurnNodeKind::Agent, &leaf).await,
        Err(TurnUnavailable::Unavailable)
    ));
}

#[tokio::test]
async fn sqlite_materialize_rejects_missing_or_corrupt_storage_facts() {
    let store = crate::turn_chain::test_store().await;
    let pool = match &store.backend {
        Backend::Sqlite(pool) => pool.clone(),
        Backend::Postgres(_) => unreachable!("SQLite test store"),
    };
    let owner = principal("corruption-owner");
    let id = TurnNodeId::response();
    let payload = serde_json::json!({"system": "authoritative content"});
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: id.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: payload.clone(),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("commit node");
    let node_pk = scoped_node_pk(&pool, &id).await;
    let descriptor: Vec<u8> =
        sqlx::query_scalar("SELECT payload FROM turn_node_payloads WHERE node_pk = ?")
            .bind(node_pk)
            .fetch_one(&pool)
            .await
            .expect("descriptor");
    let content_id = scoped_content_id(
        &pool,
        &owner.continuation_key(),
        &serde_json::json!("authoritative content"),
    )
    .await;
    let content: Vec<u8> = sqlx::query_scalar("SELECT body FROM contents WHERE id = ?")
        .bind(content_id)
        .fetch_one(&pool)
        .await
        .expect("content body");

    overwrite_context_content(&store, &owner, content_id, vec![0]).await;
    assert!(matches!(
        store.materialize(&owner, TurnNodeKind::Response, &id).await,
        Err(TurnUnavailable::Storage(_))
    ));
    overwrite_context_content(&store, &owner, content_id, content).await;
    assert_eq!(
        store
            .materialize(&owner, TurnNodeKind::Response, &id)
            .await
            .expect("restored content"),
        vec![TurnNode {
            id: id.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            payload_version: 1,
            payload: payload.clone(),
        }]
    );

    {
        let mut writer = pool.begin_write().await.expect("SQLite writer");
        sqlx::query("DELETE FROM turn_node_payloads WHERE node_pk = ?")
            .bind(node_pk)
            .execute(&mut *writer)
            .await
            .expect("remove payload");
        writer.commit().await.expect("release SQLite writer");
    }
    assert!(
        matches!(
            store.materialize(&owner, TurnNodeKind::Response, &id).await,
            Err(TurnUnavailable::Storage(_))
        ),
        "missing payload is corruption, not a shorter chain"
    );
    {
        let mut writer = pool.begin_write().await.expect("SQLite writer");
        sqlx::query("INSERT INTO turn_node_payloads(node_pk, payload) VALUES(?, ?)")
            .bind(node_pk)
            .bind(&descriptor)
            .execute(&mut *writer)
            .await
            .expect("restore payload");
        writer.commit().await.expect("release SQLite writer");
    }
    {
        let mut writer = pool.begin_write().await.expect("SQLite writer");
        sqlx::query("UPDATE turn_node_payloads SET payload = X'00' WHERE node_pk = ?")
            .bind(node_pk)
            .execute(&mut *writer)
            .await
            .expect("corrupt descriptor");
        writer.commit().await.expect("release SQLite writer");
    }
    assert!(matches!(
        store.materialize(&owner, TurnNodeKind::Response, &id).await,
        Err(TurnUnavailable::Storage(_))
    ));
}

async fn assert_reusable_prefix_store_contract(store: Arc<dyn TurnChainStore>) {
    for (id, owner, namespace, fingerprint, item_count, completed_at, reusable) in [
        ("contract-short", "owner", "target-a", "short", 2, 20, true),
        (
            "contract-long-new-z",
            "owner",
            "target-a",
            "long",
            4,
            30,
            true,
        ),
        (
            "contract-cross-short",
            "owner",
            "target-a",
            "short",
            4,
            90,
            true,
        ),
        (
            "contract-cross-long",
            "owner",
            "target-a",
            "long",
            2,
            90,
            true,
        ),
        (
            "contract-long-old",
            "owner",
            "target-a",
            "long",
            4,
            10,
            true,
        ),
        (
            "contract-long-new",
            "owner",
            "target-a",
            "long",
            4,
            30,
            true,
        ),
        (
            "contract-other-target",
            "owner",
            "target-b",
            "long",
            4,
            40,
            true,
        ),
        (
            "contract-other-owner",
            "other",
            "target-a",
            "long",
            4,
            50,
            true,
        ),
        (
            "contract-not-indexed",
            "owner",
            "target-a",
            "long",
            4,
            60,
            false,
        ),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::new(id),
                kind: TurnNodeKind::Response,
                parent_id: None,
                principal: principal(owner),
                payload_version: 1,
                payload: serde_json::json!({"response": id}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: reusable.then(|| ReusablePrefixMetadata {
                    projection: None,
                    namespace: namespace.into(),
                    fingerprint: fingerprint.into(),
                    item_count,
                    completed_at,
                }),
            })
            .await
            .expect("commit contract node");
    }
    let query = ReusablePrefixQuery {
        projection: None,
        namespace: "target-a".into(),
        fingerprints: vec![("short".into(), 2), ("long".into(), 4), ("long".into(), 4)],
    };
    let candidates = store
        .find_reusable_prefixes(&principal("owner"), TurnNodeKind::Response, &query)
        .await
        .expect("query contract prefixes");
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.node_id.as_str())
            .collect::<Vec<_>>(),
        [
            "contract-long-new-z",
            "contract-long-new",
            "contract-long-old",
            "contract-short",
        ]
    );
    let mut long = query.clone();
    long.fingerprints
        .extend((1..=64).map(|n| (format!("absent-{n}"), n)));
    let expanded = store
        .find_reusable_prefixes(&principal("owner"), TurnNodeKind::Response, &long)
        .await
        .unwrap();
    assert_eq!(expanded, candidates);
    assert_eq!(
        store
            .find_reusable_prefixes(&principal("other"), TurnNodeKind::Response, &query)
            .await
            .expect("query isolated principal")
            .iter()
            .map(|candidate| candidate.node_id.as_str())
            .collect::<Vec<_>>(),
        ["contract-other-owner"]
    );
    assert!(
        store
            .find_reusable_prefixes(
                &principal("owner"),
                TurnNodeKind::Response,
                &ReusablePrefixQuery {
                    projection: None,
                    namespace: "target-a".into(),
                    fingerprints: Vec::new(),
                },
            )
            .await
            .expect("query empty prefix set")
            .is_empty()
    );
    assert!(
        store
            .find_reusable_prefixes(&principal("owner"), TurnNodeKind::Agent, &query)
            .await
            .expect("query isolated node kind")
            .is_empty()
    );
    assert!(
        store
            .find_reusable_prefixes(
                &principal("owner"),
                TurnNodeKind::Response,
                &ReusablePrefixQuery {
                    projection: None,
                    namespace: "missing-target".into(),
                    fingerprints: query.fingerprints.clone(),
                },
            )
            .await
            .expect("query isolated Target")
            .is_empty()
    );
}

#[tokio::test]
async fn temporary_sqlite_reusable_prefix_store_contract() {
    assert_reusable_prefix_store_contract(Arc::new(crate::turn_chain::test_store().await)).await;
}

#[tokio::test]
async fn sqlite_reusable_prefix_store_contract() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let pool = crate::test_support::migrated_sqlite_file_pool(data_dir.path())
        .await
        .expect("SQLite pool");
    assert_reusable_prefix_store_contract(Arc::new(SqlTurnChainStore::sqlite(
        pool,
        crate::history_retention::HistoryRetention::for_tests(),
    )))
    .await;
}

async fn assert_postgres_concurrent_commits_and_gc(store: &SqlTurnChainStore) {
    let owner = principal("pg-concurrent-owner");
    let root = TurnNodeId::response();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: root.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"system": "concurrent root"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("concurrent root");
    let expired = TurnNodeId::response();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: expired.clone(),
            kind: TurnNodeKind::Response,
            parent_id: Some(root.clone()),
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"system": "expired branch"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("expired branch");
    let boundary = tick().await;
    // 边界之后提交的锚点子节点始终保护根节点，回收时钟只让 expired 越过保留期。
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: TurnNodeId::response(),
            kind: TurnNodeKind::Response,
            parent_id: Some(root.clone()),
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"system": "anchor"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("anchor branch");
    // PG 18 用数据库时钟领取回收候选，直接设置过期时间而不改产品保留期。
    set_node_created_at(store, &expired, boundary - BEYOND_RETENTION_MS).await;
    let sweep_now = boundary;

    let writers: Vec<_> = (0..12)
        .map(|index| {
            let store = SqlTurnChainStore::clone(store);
            let owner = owner.clone();
            let root = root.clone();
            tokio::spawn(async move {
                let id = TurnNodeId::response();
                store
                    .commit(TurnCommit {
                        atomic_checkpoint_id: None,
                        id: id.clone(),
                        kind: TurnNodeKind::Response,
                        parent_id: Some(root),
                        principal: owner,
                        payload_version: 1,
                        payload: serde_json::json!({"system": format!("writer {index}")}),
                        marker_references: Vec::new(),
                        redaction_references: Vec::new(),
                        compaction_record_ids: Vec::new(),
                        reusable_prefix: None,
                    })
                    .await
                    .map(|_| id)
            })
        })
        .collect();
    let sweeper = tokio::spawn({
        let store = SqlTurnChainStore::clone(store);
        async move {
            for _ in 0..3 {
                store.sweep_history(sweep_now).await?;
                tokio::task::yield_now().await;
            }
            Ok::<(), TurnUnavailable>(())
        }
    });
    let mut writer_ids = Vec::with_capacity(writers.len());
    for writer in writers {
        writer_ids.push(
            writer
                .await
                .expect("concurrent writer task")
                .expect("concurrent commit"),
        );
    }
    sweeper
        .await
        .expect("sweeper task")
        .expect("concurrent sweep");
    store.sweep_history(sweep_now).await.expect("final sweep");
    let root_chain = store
        .materialize(&owner, TurnNodeKind::Response, &root)
        .await
        .expect("live root");
    assert_eq!(root_chain.len(), 1);
    for id in writer_ids {
        let chain = store
            .materialize(&owner, TurnNodeKind::Response, &id)
            .await
            .expect("concurrent child");
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].id, root);
    }
    assert!(matches!(
        store
            .materialize(&owner, TurnNodeKind::Response, &expired)
            .await,
        Err(TurnUnavailable::Unavailable)
    ));
}

async fn assert_deleting_retention_contract(store: &SqlTurnChainStore) {
    let owner = principal("deleting-owner");
    let id = TurnNodeId::new("deleting-target");
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: id.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"items": ["deleting-a", "deleting-b"]}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: Some(ReusablePrefixMetadata {
                projection: None,
                namespace: "deleting-target".into(),
                fingerprint: "deleting-fingerprint".into(),
                item_count: 2,
                completed_at: 1,
            }),
        })
        .await
        .expect("commit deleting target");
    let query = ReusablePrefixQuery {
        projection: None,
        namespace: "deleting-target".into(),
        fingerprints: vec![("deleting-fingerprint".into(), 2)],
    };
    assert_eq!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
            .await
            .unwrap()
            .len(),
        1,
        "the fixture must be prefix-visible before deletion starts"
    );

    // 删除已跨事务开始，但保留期仍未到；此时任何读取都必须把它当成不可用。
    mark_deleting(store, &id).await;
    assert!(
        matches!(
            store.materialize(&owner, TurnNodeKind::Response, &id).await,
            Err(TurnUnavailable::Unavailable)
        ),
        "deleting nodes are unavailable even before their deadline"
    );
    begin_collecting_first_reference(store, &id).await;
    assert!(
        matches!(
            store.materialize(&owner, TurnNodeKind::Response, &id).await,
            Err(TurnUnavailable::Unavailable)
        ),
        "partially collected deleting nodes remain unavailable"
    );
    assert!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
            .await
            .unwrap()
            .is_empty(),
        "deleting nodes must not be offered as reusable prefixes"
    );
    assert_eq!(
        store
            .commit(TurnCommit {
                id: TurnNodeId::new("deleting-child"),
                atomic_checkpoint_id: None,
                kind: TurnNodeKind::Response,
                parent_id: Some(id.clone()),
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"system": "child"}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await,
        Err(TurnCommitError::ParentUnavailable),
        "a deleting node cannot be revived as a live parent"
    );

    store
        .sweep_history(now_millis())
        .await
        .expect("sweep deleting retention");
    assert_eq!(
        scoped_node_count(store, &id).await,
        0,
        "sweep must finish a node whose deletion has already started"
    );
    assert!(matches!(
        store.materialize(&owner, TurnNodeKind::Response, &id).await,
        Err(TurnUnavailable::Unavailable)
    ));
    assert!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn assert_projection_lookup_and_recent_ids_contract(store: &SqlTurnChainStore) {
    let owner = principal("proj-owner");
    let other = principal("proj-other");
    let now = 1_700_000_000_000_i64;
    for (id, p, ns, controls, context, count, completed_at) in [
        (
            "proj-short",
            &owner,
            "generation:session-a",
            "ctrl-1",
            "ctx-2",
            2_u32,
            now - 2_000,
        ),
        (
            "proj-long",
            &owner,
            "generation:session-a",
            "ctrl-1",
            "ctx-4",
            4_u32,
            now - 1_000,
        ),
        (
            "proj-other-owner",
            &other,
            "generation:session-a",
            "ctrl-1",
            "ctx-4",
            4_u32,
            now,
        ),
        (
            "proj-other-ctrl",
            &owner,
            "generation:session-a",
            "ctrl-2",
            "ctx-4",
            4_u32,
            now,
        ),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::new(id),
                kind: TurnNodeKind::Response,
                parent_id: None,
                principal: p.clone(),
                payload_version: 1,
                payload: serde_json::json!({"response": id}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: Some(ReusablePrefixMetadata {
                    namespace: ns.into(),
                    fingerprint: format!("fp-{id}"),
                    item_count: count,
                    completed_at,
                    projection: Some(ReusablePrefixProjection {
                        version: REUSABLE_PREFIX_PROJECTION_VERSION,
                        controls_fingerprint: controls.into(),
                        context_fingerprint: context.into(),
                    }),
                }),
            })
            .await
            .expect("commit projection fixture");
    }

    let query = ReusablePrefixProjectionQuery {
        version: REUSABLE_PREFIX_PROJECTION_VERSION,
        controls_fingerprint: "ctrl-1".into(),
        context_fingerprints: vec![("ctx-2".into(), 2), ("ctx-4".into(), 4)],
    };
    let hits = store
        .find_reusable_prefixes_by_projection(
            &owner,
            TurnNodeKind::Response,
            "generation:session-a",
            &query,
        )
        .await
        .expect("projection lookup");
    let hit_ids: Vec<&str> = hits.iter().map(|h| h.node_id.as_str()).collect();
    assert_eq!(hit_ids, vec!["proj-long", "proj-short"]);
    let mut long = query.clone();
    long.context_fingerprints
        .extend((1..=64).map(|n| ("ctx-2".into(), n)));
    let expanded = store
        .find_reusable_prefixes_by_projection(
            &owner,
            TurnNodeKind::Response,
            "generation:session-a",
            &long,
        )
        .await
        .unwrap();
    assert_eq!(expanded, hits);

    if matches!(&store.backend, Backend::Postgres(_)) {
        // 一次读取的两路必须分别与独立读相同，包括重复输入、同一节点
        // 同时命中两路、投影不兼容和其他 Principal 的节点。
        long.context_fingerprints.extend([
            ("fp-proj-short".into(), 2),
            ("fp-proj-other-ctrl".into(), 4),
            ("fp-proj-other-owner".into(), 4),
        ]);
        let exact = ReusablePrefixQuery {
            namespace: "generation:session-a".into(),
            fingerprints: long.context_fingerprints.clone(),
            projection: Some(long),
        };
        let direct = store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &exact)
            .await
            .unwrap();
        assert_eq!(direct, hits[1..]);
        let batch = store
            .generation_prefix_batch(&owner, &exact, "generation:session-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch, (direct, hits));
    }

    let unknown_version_hits = store
        .find_reusable_prefixes_by_projection(
            &owner,
            TurnNodeKind::Response,
            "generation:session-a",
            &ReusablePrefixProjectionQuery {
                version: REUSABLE_PREFIX_PROJECTION_VERSION + 1,
                controls_fingerprint: "ctrl-1".into(),
                context_fingerprints: vec![("ctx-4".into(), 4)],
            },
        )
        .await
        .expect("unknown projection version lookup");
    assert!(unknown_version_hits.is_empty());

    let recent = store
        .list_recent_turn_ids(&owner, TurnNodeKind::Response, 0, 10)
        .await
        .expect("list_recent_turn_ids");
    let recent_ids: Vec<&str> = recent.iter().map(|id| id.as_str()).collect();
    assert_eq!(recent_ids.len(), 3);
    assert!(recent_ids.contains(&"proj-short"));
    assert!(recent_ids.contains(&"proj-long"));
    assert!(recent_ids.contains(&"proj-other-ctrl"));
    assert!(!recent_ids.contains(&"proj-other-owner"));
}

#[tokio::test]
async fn sqlite_projection_lookup_and_recent_ids_contract() {
    let store = crate::turn_chain::test_store().await;
    assert_projection_lookup_and_recent_ids_contract(&store).await;
}

/// 只列直接子节点：同一 Principal、同一请求控制，按完整历史从长到短，一样长时后写入的在前。
async fn assert_child_prefixes_contract(store: &SqlTurnChainStore) {
    let owner = principal("child-owner");
    for (id, parent, controls, item_count) in [
        ("child-parent", None, "ctrl-1", 1),
        ("child-longest", Some("child-parent"), "ctrl-1", 9),
        ("child-other-controls", Some("child-parent"), "ctrl-2", 9),
        ("child-grandchild", Some("child-longest"), "ctrl-1", 12),
        ("child-short", Some("child-parent"), "ctrl-1", 3),
        ("child-same-length", Some("child-parent"), "ctrl-1", 3),
        ("child-deleting", Some("child-parent"), "ctrl-1", 9),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::new(id),
                kind: TurnNodeKind::Response,
                parent_id: parent.map(TurnNodeId::new),
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"response": id}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: Some(ReusablePrefixMetadata {
                    namespace: "generation:children".into(),
                    fingerprint: format!("fp-{id}"),
                    item_count,
                    completed_at: 1_000,
                    projection: Some(ReusablePrefixProjection {
                        version: REUSABLE_PREFIX_PROJECTION_VERSION,
                        controls_fingerprint: controls.into(),
                        context_fingerprint: format!("ctx-{id}"),
                    }),
                }),
            })
            .await
            .expect("commit child fixture");
    }
    mark_deleting(store, &TurnNodeId::new("child-deleting")).await;
    let children = async |principal: &Principal, limit: usize| -> Vec<String> {
        store
            .list_child_prefixes(
                principal,
                TurnNodeKind::Response,
                &TurnNodeId::new("child-parent"),
                "ctrl-1",
                limit,
            )
            .await
            .expect("list child prefixes")
            .into_iter()
            .map(|child| child.node_id.to_string())
            .collect()
    };
    assert_eq!(
        children(&owner, 10).await,
        ["child-longest", "child-same-length", "child-short"]
    );
    assert_eq!(
        children(&owner, 2).await,
        ["child-longest", "child-same-length"]
    );
    assert!(children(&principal("child-stranger"), 10).await.is_empty());
}

#[tokio::test]
async fn sqlite_child_prefixes_contract() {
    assert_child_prefixes_contract(&crate::turn_chain::test_store().await).await;
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_atomic_checkpoint_publication_is_insert_only_and_rolls_back() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(db.database_url())
        .await?;
    let store = SqlTurnChainStore::postgres(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("atomic-publish");
    let key = owner.continuation_key();
    sqlx::query("INSERT INTO vendor_atomic_leases(principal,admission_id,lease_id,expires_at) VALUES($1,'admission','lease',now()+interval '1 hour')").bind(&key).execute(&pool).await?;
    let commit = || TurnCommit {
        atomic_checkpoint_id: None,
        id: TurnNodeId::response(),
        kind: TurnNodeKind::Response,
        parent_id: None,
        principal: owner.clone(),
        payload_version: 1,
        payload: serde_json::json!({"items":["hello"]}),
        marker_references: vec![],
        redaction_references: vec![],
        compaction_record_ids: vec![],
        reusable_prefix: None,
    };
    let inline = |id: &str| {
        Some(InlineAtomicCheckpoint {
            admission_id: "admission".into(),
            lease_id: "lease".into(),
            checkpoint_id: id.into(),
            pending_model_turns: vec![],
        })
    };
    let first = store
        .commit_with_atomic_checkpoint(commit(), inline("published"), None)
        .await?;
    let mut linked = commit();
    linked.atomic_checkpoint_id = Some("published".into());
    store.commit(linked).await?;
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(&pool)
        .await?;
    let writes: (i64, i64) = sqlx::query_as(
        "SELECT n_tup_ins,n_tup_upd FROM pg_stat_user_tables WHERE relid='turn_nodes'::regclass",
    )
    .fetch_one(&pool)
    .await?;
    eprintln!("turn_nodes (n_tup_ins,n_tup_upd) = {writes:?}");
    assert_eq!(writes, (2, 0));
    let mut duplicate = commit();
    duplicate.id = first;
    assert!(matches!(
        store
            .commit_with_atomic_checkpoint(duplicate, inline("rollback"), None)
            .await,
        Err(TurnCommitError::AlreadyExists)
    ));
    sqlx::query("UPDATE vendor_atomic_leases SET expires_at=now()-interval '1 hour'")
        .execute(&pool)
        .await?;
    assert!(matches!(
        store
            .commit_with_atomic_checkpoint(commit(), inline("expired"), None)
            .await,
        Err(TurnCommitError::AtomicStateUnavailable)
    ));
    let mut expired = commit();
    expired.atomic_checkpoint_id = Some("published".into());
    assert!(matches!(
        store.commit(expired).await,
        Err(TurnCommitError::AtomicStateUnavailable)
    ));
    let counts:(i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM vendor_atomic_checkpoints),count(*),count(*) FILTER (WHERE atomic_checkpoint_principal=$1 AND atomic_checkpoint_id='published') FROM turn_nodes").bind(&key).fetch_one(&pool).await?;
    assert_eq!(counts, (1, 2, 2));
    pool.close().await;
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_legacy_full_checkpoint_is_a_segment_anchor() -> anyhow::Result<()> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let store = SqlTurnChainStore::postgres(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("legacy-agent");
    let commit = |parent_id, definition: &str| TurnCommit {
        atomic_checkpoint_id: None,
        id: TurnNodeId::agent(),
        kind: TurnNodeKind::Agent,
        parent_id,
        principal: owner.clone(),
        payload_version: 1,
        payload: serde_json::json!({"definition_id":definition,"items":[definition]}),
        marker_references: vec![],
        redaction_references: vec![],
        compaction_record_ids: vec![],
        reusable_prefix: None,
    };
    let root = store.commit(commit(None, "root")).await?;
    let old = store.commit(commit(Some(root.clone()), "legacy")).await?;
    let (pk,at,body,refs):(i64,i64,Vec<u8>,Vec<i64>) = sqlx::query_as("SELECT node_pk,(extract(epoch FROM created_at)*1000)::bigint,payload,content_ids FROM turn_nodes WHERE id=$1").bind(root.as_str()).fetch_one(&pool).await?;
    let head: Vec<u8> = sqlx::query_scalar("SELECT payload FROM turn_nodes WHERE id=$1")
        .bind(old.as_str())
        .fetch_one(&pool)
        .await?;
    let frame = serde_json::json!({"ancestors":[{"node_pk":pk,"id":root.as_str(),"created_at":at,"payload_version":1,"descriptor":STANDARD.encode(body),"count":refs.len()}],"head":STANDARD.encode(head)});
    sqlx::query("UPDATE turn_nodes SET is_checkpoint=true,payload=$1,content_ids=$2::bigint[] || content_ids WHERE id=$3")
        .bind(crate::storage_codec::encode(serde_json::to_vec(&frame)?.into())?).bind(refs).bind(old.as_str()).execute(&pool).await?;
    store.commit(commit(Some(old.clone()), "sibling")).await?;
    let fork = store.commit(commit(Some(old.clone()), "fork")).await?;
    let nodes = store
        .materialize(&owner, TurnNodeKind::Agent, &fork)
        .await?;
    assert_eq!(
        nodes
            .iter()
            .map(|n| n.payload["items"][0].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["root", "legacy", "fork"]
    );
    assert_eq!(
        store.agent_definitions(&owner, &[old, fork]).await?.len(),
        2
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_agent_definitions_read_both_sides_of_a_fork() -> anyhow::Result<()> {
    use stravia_runtime_contract::agent::AgentDefinitionId;
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let store = SqlTurnChainStore::postgres(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("agent-fork");
    let commit = |parent_id, definition: &str| TurnCommit {
        atomic_checkpoint_id: None,
        id: TurnNodeId::agent(),
        kind: TurnNodeKind::Agent,
        parent_id,
        principal: owner.clone(),
        payload_version: 1,
        payload: serde_json::json!({"definition_id":definition}),
        marker_references: vec![],
        redaction_references: vec![],
        compaction_record_ids: vec![],
        reusable_prefix: None,
    };
    let root = store.commit(commit(None, "root")).await?;
    let left = store.commit(commit(Some(root.clone()), "left")).await?;
    let right = store.commit(commit(Some(root), "right")).await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT is_checkpoint AND parent_pk IS NOT NULL FROM turn_nodes WHERE id=$1"
        )
        .bind(right.as_str())
        .fetch_one(&pool)
        .await?
    );
    let defs = store
        .agent_definitions(&owner, &[left.clone(), right.clone()])
        .await?;
    assert_eq!(defs.len(), 2);
    assert!(defs.contains(&(left, AgentDefinitionId::new("left"))));
    assert!(defs.contains(&(right.clone(), AgentDefinitionId::new("right"))));
    let mut tail = right;
    for i in 1..=64 {
        tail = store
            .commit(commit(Some(tail), &format!("step-{i}")))
            .await?;
    }
    assert_eq!(
        store
            .agent_definitions(&owner, std::slice::from_ref(&tail))
            .await?,
        vec![(tail.clone(), AgentDefinitionId::new("step-64"))]
    );
    assert_eq!(
        store
            .materialize(&owner, TurnNodeKind::Agent, &tail)
            .await?
            .len(),
        66
    );
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_checkpoints_preserve_logical_nodes_and_independent_mutations() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let store = SqlTurnChainStore::postgres(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("checkpoint");
    let item = |i: usize| serde_json::json!({"role":"user","content":format!("message {i}")});
    let commit = |parent_id, payload| TurnCommit {
        atomic_checkpoint_id: None,
        id: TurnNodeId::response(),
        kind: TurnNodeKind::Response,
        parent_id,
        principal: owner.clone(),
        payload_version: 1,
        payload,
        marker_references: vec![],
        redaction_references: vec![],
        compaction_record_ids: vec![],
        reusable_prefix: None,
    };
    let mut items = (0..1000).map(item).collect::<Vec<_>>();
    let root_payload = serde_json::json!({"items":items});
    let counts = async || -> anyhow::Result<(i64, i64, i64)> {
        Ok(sqlx::query_as("SELECT (SELECT count(*) FROM contents),(SELECT count(*) FROM turn_nodes),(SELECT count(*) FROM content_scopes)").fetch_one(&pool).await?)
    };
    let root = store.commit(commit(None, root_payload.clone())).await?;
    let baseline = counts().await?;
    eprintln!("root (contents,nodes,scopes): {baseline:?}");
    let mut parent = root.clone();
    let mut expected = vec![root_payload];
    let append = |i: usize| {
        serde_json::json!({
            "effective_history_mutation":{"type":"append","items":[item(1000+i*2),item(1001+i*2)]},
            "request_id":uuid::Uuid::new_v4().to_string(), "response_id":uuid::Uuid::new_v4().to_string(),
            "run_id":uuid::Uuid::new_v4().to_string(), "trace_id":uuid::Uuid::new_v4().to_string(),
            "span_id":uuid::Uuid::new_v4().to_string(),
        })
    };
    for i in 1..=1000 {
        let payload = append(i);
        parent = store.commit(commit(Some(parent), payload.clone())).await?;
        if i == 1 {
            let after = counts().await?;
            eprintln!("append: {after:?}");
            assert_eq!(after.0 - baseline.0, 2);
        }
        expected.push(payload);
    }
    let checkpoints: Vec<i64> =
        sqlx::query_scalar("SELECT node_pk FROM turn_nodes WHERE is_checkpoint ORDER BY node_pk")
            .fetch_all(&pool)
            .await?;
    assert_eq!(checkpoints.len(), 16);
    let (tail, segments, deepest_bytes): (i64, i64, i32) = sqlx::query_as(
        "WITH RECURSIVE chain AS (
            SELECT node_pk, parent_pk, prev_checkpoint_pk FROM turn_nodes WHERE id=$1
            UNION ALL SELECT n.node_pk,n.parent_pk,n.prev_checkpoint_pk FROM chain a
            JOIN turn_nodes n ON n.node_pk=coalesce(a.prev_checkpoint_pk,a.parent_pk))
         SELECT count(*) FILTER (WHERE c.prev_checkpoint_pk IS NULL),count(c.prev_checkpoint_pk),
                max(octet_length(n.payload)) FILTER (WHERE c.prev_checkpoint_pk IS NOT NULL)
         FROM chain c JOIN turn_nodes n USING(node_pk) WHERE c.parent_pk IS NOT NULL",
    )
    .bind(parent.as_str())
    .fetch_one(&pool)
    .await?;
    assert_eq!((tail, segments), (40, 15));
    let started = std::time::Instant::now();
    let chain = store
        .materialize(&owner, TurnNodeKind::Response, &parent)
        .await?;
    eprintln!(
        "1000 hops: {:?}, recursive edges: {tail} + {segments}, max segment {deepest_bytes}",
        started.elapsed()
    );
    assert_eq!(chain.len(), expected.len());
    for (node, payload) in chain.iter().zip(&expected) {
        assert_eq!(&node.payload, payload);
    }
    let (payload,bytes,ids,stored):(Vec<u8>,i64,i64,i64) = sqlx::query_as("SELECT payload,octet_length(payload)::bigint,cardinality(content_ids)::bigint,pg_column_size(content_ids)::bigint FROM turn_nodes WHERE node_pk=$1").bind(checkpoints[1]).fetch_one(&pool).await?;
    eprintln!(
        "checkpoint 64: payload {} -> {bytes}, ids {} -> {stored}",
        crate::storage_codec::decode(&payload)?.len(),
        ids * 8 + 24
    );
    // 每跳两条不同正文与一份共享信封，跨节点不能合并 ordinal。
    let refs_per_turn = 3;
    assert_eq!(ids, 64 * refs_per_turn);
    let fork_parent = parent.clone();
    for i in 1001..=1024 {
        let payload = append(i);
        parent = store.commit(commit(Some(parent), payload.clone())).await?;
        expected.push(payload);
    }
    let started = std::time::Instant::now();
    let (edges, min_bytes, max_bytes, total, refs):(i64,i32,i32,i64,i64) = sqlx::query_as(
        "WITH RECURSIVE chain AS (SELECT node_pk,prev_checkpoint_pk FROM turn_nodes WHERE id=$1
         UNION ALL SELECT n.node_pk,n.prev_checkpoint_pk FROM chain a JOIN turn_nodes n ON n.node_pk=a.prev_checkpoint_pk)
         SELECT count(*),min(octet_length(payload)),max(octet_length(payload)),sum(octet_length(payload)),sum(cardinality(content_ids))
         FROM chain JOIN turn_nodes USING(node_pk) WHERE parent_pk IS NOT NULL")
        .bind(parent.as_str()).fetch_one(&pool).await?;
    eprintln!(
        "1024 hops: {edges} segment edges in {:?}, payload {min_bytes}..{max_bytes}, total {total}, references {refs}",
        started.elapsed()
    );
    assert_eq!((edges, refs), (16, 1024 * refs_per_turn));
    assert!(max_bytes < 16 * 1024);
    let started = std::time::Instant::now();
    let full = store
        .materialize(&owner, TurnNodeKind::Response, &parent)
        .await?;
    eprintln!("1024 materialize: {:?}", started.elapsed());
    assert!(full.iter().map(|n| &n.payload).eq(&expected));
    let branches = futures::future::try_join_all(
        (0..128).map(|i| store.commit(commit(Some(fork_parent.clone()), append(2000 + i)))),
    )
    .await?;
    let ids = branches
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect::<Vec<_>>();
    let (count, bytes, refs):(i64,i64,i64) = sqlx::query_as("SELECT count(*),sum(octet_length(payload)),sum(cardinality(content_ids)) FROM turn_nodes WHERE id=ANY($1) AND is_checkpoint")
        .bind(&ids).fetch_one(&pool).await?;
    eprintln!("1000 hops c128: {count} forks, {bytes} bytes, {refs} references");
    assert_eq!((count, refs), (128, 128 * 41 * refs_per_turn));
    assert!(bytes < 2 * 1024 * 1024);
    // 同一 scope 混入无主正文，证明真实 GC 已执行，而非空跑。
    sqlx::query("INSERT INTO contents(scope_id,digest,format,raw_len,body) SELECT id,sha256(''::bytea),0,0,'' FROM content_scopes").execute(&pool).await?;
    sqlx::query("INSERT INTO content_gc_dirty_scopes(scope_id) SELECT id FROM content_scopes ON CONFLICT DO NOTHING").execute(&pool).await?;
    crate::test_support::age_fixture_contents(&pool).await?;
    assert_eq!(crate::content_store::sweep_postgres(&pool).await?, 1);
    let restored = store
        .materialize(&owner, TurnNodeKind::Response, &branches[0])
        .await?;
    assert_eq!(restored.len(), 1002);
    assert!(
        restored[..1001]
            .iter()
            .map(|n| &n.payload)
            .eq(&expected[..1001])
    );
    items[499] = item(5000);
    let old: Vec<(i64, String)> =
        sqlx::query_as("SELECT node_pk,xmin::text FROM turn_nodes ORDER BY node_pk")
            .fetch_all(&pool)
            .await?;
    let mut branch = root.clone();
    let mut fork = items[..499].to_vec();
    fork.push(item(4000));
    for payload in [
        serde_json::json!({"items":fork}),
        serde_json::json!({"client_history_mutation":{"type":"replace","items":items},"effective_history_mutation":{"type":"append","items":[item(5000)]}}),
        serde_json::json!({"effective_history_mutation":{"type":"replace","items":&items[..500]}}),
    ] {
        let before = counts().await?;
        branch = store.commit(commit(Some(branch), payload.clone())).await?;
        let after = counts().await?;
        eprintln!("fork/edit: {before:?} -> {after:?}");
        assert_eq!(after.1 - before.1, 1);
        assert!(after.0 - before.0 <= 1);
        let checkpoint: bool =
            sqlx::query_scalar("SELECT is_checkpoint FROM turn_nodes WHERE id=$1")
                .bind(branch.as_str())
                .fetch_one(&pool)
                .await?;
        assert!(checkpoint);
        let nodes = store
            .materialize(&owner, TurnNodeKind::Response, &branch)
            .await?;
        assert_eq!(nodes[0].payload, expected[0]);
        assert_eq!(nodes.last().unwrap().payload, payload);
    }
    let unchanged: Vec<(i64, String)> =
        sqlx::query_as("SELECT node_pk,xmin::text FROM turn_nodes ORDER BY node_pk LIMIT $1")
            .bind(i64::try_from(old.len())?)
            .fetch_all(&pool)
            .await?;
    assert_eq!(old, unchanged);
    drop((store, pool));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_large_history_keeps_ordinals_and_shared_bodies_across_batches() -> anyhow::Result<()>
{
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let store = SqlTurnChainStore::postgres(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let owner = principal("large-history");
    let mut items: Vec<_> = (0..8200)
        .map(|i| serde_json::json!({"opaque": i}))
        .collect();
    items.push(items[0].clone());
    // 同一 Principal 下第二个根以相反槽序复用所有正文，不得串位或缺引用。
    for _ in 0..2 {
        let payload = serde_json::json!({"items": items});
        let id = store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::response(),
                kind: TurnNodeKind::Response,
                parent_id: None,
                principal: owner.clone(),
                payload_version: 1,
                payload: payload.clone(),
                marker_references: vec![],
                redaction_references: vec![],
                compaction_record_ids: vec![],
                reusable_prefix: None,
            })
            .await?;
        let chain = store
            .materialize(&owner, TurnNodeKind::Response, &id)
            .await?;
        assert_eq!(chain[0].payload, payload);
        items.reverse();
    }
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT count(*),count(DISTINCT r.content_id) FROM turn_nodes n \
         JOIN content_scopes s ON s.id=n.scope_id CROSS JOIN LATERAL unnest(n.content_ids) r(content_id) WHERE s.principal=$1",
    )
    .bind(owner.continuation_key())
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (16400, 8200));
    drop((store, pool));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_inline_contents_reread_conflicts_and_replace_deleted_rows() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
    let store = SqlTurnChainStore::postgres(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    for deleting in [false, true] {
        let owner = principal(if deleting { "gc-race" } else { "insert-race" });
        let mut setup = pool.begin_write().await?;
        let scope =
            crate::content_store::postgres::resolve_scope(&mut setup, &owner.continuation_key())
                .await?;
        setup.commit().await?;

        // 一个正文正在并发提交/回收，另一个由本次写入新建。冲突时不得先写部分引用。
        let payload = serde_json::json!({"system":"shared", "tools":[{"name":"new"}]});
        let mut shared = content::encode(serde_json::json!({"system":"shared"}))?.contents;
        let mut blocker = pool.begin_write().await?;
        let old = content::intern_postgres(&mut blocker, scope, &mut shared).await?[0];
        if deleting {
            blocker.commit().await?;
            blocker = pool.begin_write().await?;
            // 模拟 GC 已删除尚无引用的正文、但尚未提交的窗口。
            assert_eq!(
                sqlx::query("DELETE FROM contents WHERE id=$1")
                    .bind(old)
                    .execute(&mut *blocker)
                    .await?
                    .rows_affected(),
                1
            );
        }
        let id = TurnNodeId::response();
        let write = store.commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: id.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: payload.clone(),
            marker_references: vec![],
            redaction_references: vec![],
            compaction_record_ids: vec![],
            reusable_prefix: None,
        });
        // 看到数据库真实锁等待再释放：INSERT 冲突方此时已持有看不到新行的语句快照。
        tokio::pin!(write);
        tokio::select! {
            result = &mut write => panic!("writer finished before content lock: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM pg_locks WHERE NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))")
                    .fetch_one(&mut *blocker).await? {}
                Ok::<_, sqlx::Error>(())
            }) => result??,
        }
        blocker.commit().await?;
        assert_eq!(write.await?, id);
        let current: i64 =
            sqlx::query_scalar("SELECT id FROM contents WHERE scope_id=$1 AND digest=$2")
                .bind(scope)
                .bind(shared[0].digest().as_slice())
                .fetch_one(&pool)
                .await?;
        assert_eq!(current != old, deleting);
        let chain = store
            .materialize(&owner, TurnNodeKind::Response, &id)
            .await?;
        assert_eq!(chain[0].payload, payload);
    }
    drop((store, pool));
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_shortened_retention_collects_existing_turn() -> anyhow::Result<()> {
    use crate::history_retention::{HistoryRetention, MIN_RETENTION_DAYS};
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = SqlTurnChainStore::postgres(
        sqlx::PgPool::from_native(db.pool().primary().clone()),
        HistoryRetention::new(30),
    );
    let id = TurnNodeId::response();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: id.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: principal("shortened-retention"),
            payload_version: 1,
            payload: serde_json::json!({"system": "short lived"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .unwrap();
    let now = now_millis() + crate::history_retention::DAY_MILLIS * i64::from(MIN_RETENTION_DAYS);
    assert_eq!(store.sweep_history(now).await.unwrap(), 0);
    store.retention.set_days(MIN_RETENTION_DAYS);
    assert_eq!(store.sweep_history(now).await.unwrap(), 1);
    assert_eq!(scoped_node_count(&store, &id).await, 0);
    db.cleanup().await
}

#[tokio::test]
#[ignore = "pg18"]
async fn pg18_reusable_prefix_store_contract() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let store = SqlTurnChainStore::postgres(
        sqlx::PgPool::from_native(db.pool().primary().clone()),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    assert_prefix_rebuild_decodes_shared_ancestors_once(&store).await;
    assert_reusable_prefix_store_contract(Arc::new(store.clone())).await;
    assert_projection_lookup_and_recent_ids_contract(&store).await;
    assert_child_prefixes_contract(&store).await;
    assert_request_context_contract(&store).await;
    assert_cached_prefix_keeps_the_head_expiry(&store).await;
    assert_expired_query_cutoff_proof_falls_back_to_current_facts(&store).await;
    assert_projection_proofs_exclude_only_known_mismatches_and_rebuild_old_indexes(&store).await;
    assert_postgres_concurrent_commits_and_gc(&store).await;
    assert_deleting_retention_contract(&store).await;
    assert_node_kind_contract(&store).await;
    assert_redaction_references_contract(&store).await;
    db.cleanup().await
}

#[tokio::test]
async fn reusable_prefix_lookup_is_principal_scoped_and_longest_first() {
    let store = crate::turn_chain::test_store().await;
    for (id, fingerprint, item_count, completed_at) in [
        ("resp_short", "hash-short", 2, 20),
        ("resp_long_old", "hash-long", 4, 10),
        ("resp_long_new", "hash-long", 4, 30),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::new(id),
                kind: TurnNodeKind::Response,
                parent_id: None,
                principal: principal("owner"),
                payload_version: 1,
                payload: serde_json::json!({"response": id}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: Some(ReusablePrefixMetadata {
                    projection: None,
                    namespace: "target-a".into(),
                    fingerprint: fingerprint.into(),
                    item_count,
                    completed_at,
                }),
            })
            .await
            .expect("commit reusable prefix");
    }

    let query = ReusablePrefixQuery {
        projection: None,
        namespace: "target-a".into(),
        fingerprints: vec![("hash-short".into(), 2), ("hash-long".into(), 4)],
    };
    let candidates = store
        .find_reusable_prefixes(&principal("owner"), TurnNodeKind::Response, &query)
        .await
        .expect("query reusable prefixes");

    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.node_id.as_str())
            .collect::<Vec<_>>(),
        ["resp_long_new", "resp_long_old", "resp_short"]
    );
    assert!(
        store
            .find_reusable_prefixes(&principal("other"), TurnNodeKind::Response, &query)
            .await
            .expect("query other principal")
            .is_empty()
    );
}

#[tokio::test]
async fn sqlite_reusable_prefix_metadata_survives_store_reconstruction() {
    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let pool = crate::test_support::migrated_sqlite_file_pool(data_dir.path())
        .await
        .expect("SQLite pool");
    // 同一池上的多个 store 自动共享写协调。
    SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    )
    .commit(TurnCommit {
        atomic_checkpoint_id: None,
        id: TurnNodeId::new("resp_indexed"),
        kind: TurnNodeKind::Response,
        parent_id: None,
        principal: principal("owner"),
        payload_version: 1,
        payload: serde_json::json!({"response": "persisted"}),
        marker_references: Vec::new(),
        redaction_references: Vec::new(),
        compaction_record_ids: Vec::new(),
        reusable_prefix: Some(ReusablePrefixMetadata {
            projection: None,
            namespace: "target-a".into(),
            fingerprint: "hash-indexed".into(),
            item_count: 6,
            completed_at: 40,
        }),
    })
    .await
    .expect("commit indexed response");

    let candidates = SqlTurnChainStore::sqlite(
        pool,
        crate::history_retention::HistoryRetention::for_tests(),
    )
    .find_reusable_prefixes(
        &principal("owner"),
        TurnNodeKind::Response,
        &ReusablePrefixQuery {
            projection: None,
            namespace: "target-a".into(),
            fingerprints: vec![("hash-indexed".into(), 6)],
        },
    )
    .await
    .expect("query indexed response");

    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].node_id.as_str(), "resp_indexed");
}

/// Ancestor walks run inside the commit's write lock, so their cost must follow
/// chain depth rather than how many nodes the principal owns. The VM-step budget
/// makes that deterministic: a walk that rescans every node per ancestor exceeds
/// it by an order of magnitude, while an indexed parent lookup stays far below.
#[tokio::test]
async fn sqlite_ancestor_walks_do_not_scan_unrelated_principal_nodes() {
    const DEPTH: usize = 64;
    const UNRELATED_NODES: i64 = 4_000;
    const OPS_PER_TICK: i32 = 1_000;
    const TICK_BUDGET: u32 = 200;

    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let pool = crate::test_support::migrated_sqlite_file_pool(data_dir.path())
        .await
        .expect("SQLite pool");
    let owner = principal("owner");
    let setup = SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let mut head: Option<TurnNodeId> = None;
    for depth in 0..DEPTH {
        let id = TurnNodeId::agent();
        setup
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: id.clone(),
                kind: TurnNodeKind::Agent,
                parent_id: head.take(),
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"depth": depth}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .expect("commit chain node");
        head = Some(id);
    }
    let head = head.expect("chain head");
    let now = chrono::Utc::now().timestamp_millis();
    let scope: i64 = sqlx::query_scalar("SELECT id FROM content_scopes WHERE principal = ?")
        .bind(owner.continuation_key())
        .fetch_one(&pool)
        .await
        .expect("owner scope");
    let descriptor = content::encode(serde_json::json!({}))
        .expect("empty descriptor")
        .payload;
    let mut writer = pool.begin_write().await.expect("SQLite writer");
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
         INSERT INTO turn_nodes (id, scope_id, kind, payload_version, created_at) \
         SELECT 'unrelated-' || i, ?, ?, 1, ? FROM n",
    )
    .bind(UNRELATED_NODES)
    .bind(scope)
    .bind(TurnNodeKind::Agent.as_str())
    .bind(now)
    .execute(&mut *writer)
    .await
    .expect("insert unrelated nodes");
    sqlx::query(
        "INSERT INTO turn_node_payloads (node_pk, payload) \
         SELECT node_pk, ? FROM turn_nodes WHERE id LIKE 'unrelated-%'",
    )
    .bind(&descriptor)
    .execute(&mut *writer)
    .await
    .expect("insert unrelated payloads");
    sqlx::query(
        "INSERT INTO turn_node_retention (node_pk, deleting) \
         SELECT node_pk, 0 FROM turn_nodes WHERE id LIKE 'unrelated-%'",
    )
    .execute(&mut *writer)
    .await
    .expect("insert unrelated retention");
    writer.commit().await.expect("release SQLite writer");

    let ticks = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let handler_ticks = ticks.clone();
    let budgeted = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let ticks = handler_ticks.clone();
            Box::pin(async move {
                connection
                    .lock_handle()
                    .await?
                    .set_progress_handler(OPS_PER_TICK, move || {
                        ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < TICK_BUDGET
                    });
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .expect("budgeted SQLite pool");
    let store = SqlTurnChainStore::sqlite(
        budgeted,
        crate::history_retention::HistoryRetention::for_tests(),
    );

    let chain = store
        .materialize(&owner, TurnNodeKind::Agent, &head)
        .await
        .expect("materialize within VM budget");
    assert_eq!(chain.len(), DEPTH);
    eprintln!(
        "TICKS materialize={}",
        ticks.load(std::sync::atomic::Ordering::Relaxed)
    );
    ticks.store(0, std::sync::atomic::Ordering::Relaxed);
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: TurnNodeId::agent(),
            kind: TurnNodeKind::Agent,
            parent_id: Some(head),
            principal: owner,
            payload_version: 1,
            payload: serde_json::json!({"depth": DEPTH}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .expect("append within VM budget");
    eprintln!(
        "TICKS commit={}",
        ticks.load(std::sync::atomic::Ordering::Relaxed)
    );
}

/// Long pair lists must probe the prefix index rather than evaluate every pair
/// against every unrelated node in the same principal and namespace.
#[tokio::test]
async fn sqlite_prefix_lookup_does_not_scan_unrelated_namespace_nodes() {
    const PAIRS: u32 = 104;
    const OPS_PER_TICK: i32 = 1_000;
    const TICK_BUDGET: u32 = 100;

    let data_dir = tempfile::tempdir().expect("temporary data directory");
    let pool = crate::test_support::migrated_sqlite_file_pool(data_dir.path())
        .await
        .expect("SQLite pool");
    let owner = principal("owner");
    let now = chrono::Utc::now().timestamp_millis();
    let mut writer = pool.begin_write().await.expect("SQLite writer");
    let scope: i64 =
        sqlx::query_scalar("INSERT INTO content_scopes(principal) VALUES(?) RETURNING id")
            .bind(owner.continuation_key())
            .fetch_one(&mut *writer)
            .await
            .expect("owner scope");
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000) \
         INSERT INTO turn_nodes \
         (id, scope_id, kind, payload_version, created_at, \
          prefix_namespace, prefix_fingerprint, prefix_item_count, prefix_completed_at, \
          prefix_projection_version, prefix_controls_fingerprint, prefix_context_fingerprint) \
         SELECT 'prefix-budget-' || i, ?, ?, 1, ?, \
          'budget', 'fingerprint-' || i, i, i, ?, 'controls', 'context-' || i FROM n",
    )
    .bind(scope)
    .bind(TurnNodeKind::Response.as_str())
    .bind(now)
    .bind(i64::from(REUSABLE_PREFIX_PROJECTION_VERSION))
    .execute(&mut *writer)
    .await
    .expect("insert matching and unrelated prefix nodes");
    let descriptor = content::encode(serde_json::json!({}))
        .expect("empty descriptor")
        .payload;
    sqlx::query(
        "INSERT INTO turn_node_payloads (node_pk, payload) \
         SELECT node_pk, ? FROM turn_nodes WHERE id LIKE 'prefix-budget-%'",
    )
    .bind(&descriptor)
    .execute(&mut *writer)
    .await
    .expect("insert prefix payloads");
    sqlx::query(
        "INSERT INTO turn_node_retention (node_pk, deleting) \
         SELECT node_pk, 0 FROM turn_nodes WHERE id LIKE 'prefix-budget-%'",
    )
    .execute(&mut *writer)
    .await
    .expect("insert prefix retention");
    writer.commit().await.expect("release SQLite writer");

    let ticks = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let handler_ticks = ticks.clone();
    let budgeted = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let ticks = handler_ticks.clone();
            Box::pin(async move {
                connection
                    .lock_handle()
                    .await?
                    .set_progress_handler(OPS_PER_TICK, move || {
                        ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < TICK_BUDGET
                    });
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .expect("budgeted SQLite pool");
    let store = SqlTurnChainStore::sqlite(
        budgeted,
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let candidates = store
        .find_reusable_prefixes(
            &owner,
            TurnNodeKind::Response,
            &ReusablePrefixQuery {
                projection: None,
                namespace: "budget".into(),
                fingerprints: (1..=PAIRS)
                    .map(|i| (format!("fingerprint-{i}"), i))
                    .collect(),
            },
        )
        .await
        .expect("prefix lookup within VM-step budget");
    assert_eq!(
        candidates
            .into_iter()
            .map(|candidate| {
                (
                    candidate.node_id.as_str().to_owned(),
                    candidate.item_count,
                    candidate.completed_at,
                )
            })
            .collect::<Vec<_>>(),
        (1..=PAIRS)
            .rev()
            .map(|i| { (format!("prefix-budget-{i}"), i, i64::from(i)) })
            .collect::<Vec<_>>()
    );
    assert!(ticks.load(std::sync::atomic::Ordering::Relaxed) <= TICK_BUDGET);

    ticks.store(0, std::sync::atomic::Ordering::Relaxed);
    let projected = store
        .find_reusable_prefixes_by_projection(
            &owner,
            TurnNodeKind::Response,
            "budget",
            &ReusablePrefixProjectionQuery {
                version: REUSABLE_PREFIX_PROJECTION_VERSION,
                controls_fingerprint: "controls".into(),
                context_fingerprints: (1..=PAIRS).map(|i| (format!("missing-{i}"), i)).collect(),
            },
        )
        .await
        .expect("projection lookup within VM-step budget");
    assert!(projected.is_empty());
    assert!(ticks.load(std::sync::atomic::Ordering::Relaxed) < 20);
}

#[tokio::test]
async fn request_context_reuses_validated_ancestors_before_payload_fetch() {
    let store = test_store().await;
    let owner = principal("request-context");
    let root = TurnNodeId::response();
    let child = TurnNodeId::response();
    for (id, parent) in [(root.clone(), None), (child.clone(), Some(root.clone()))] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id,
                parent_id: parent,
                principal: owner.clone(),
                kind: TurnNodeKind::Response,
                payload_version: 1,
                payload: serde_json::json!({"items": ["large history ".repeat(100)]}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .unwrap();
    }
    let mut context = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &root, &mut context)
        .await
        .unwrap();
    assert!(
        context.is_empty(),
        "materialization alone must not admit data"
    );
    let decoded: Arc<dyn std::any::Any + Send + Sync> = Arc::new("decoded root".to_owned());
    context.admit(&chain, vec![(decoded.clone(), 256)]);
    // A validated ancestor must be reused without fetching or decoding its now
    // damaged persisted payload. Newly read descendants still restore normally.
    let super::sql::Backend::Sqlite(pool) = &store.backend else {
        unreachable!()
    };
    {
        let mut writer = pool.begin_write().await.unwrap();
        sqlx::query(
            "UPDATE turn_node_payloads SET payload = X'00' \
             WHERE node_pk = (SELECT node_pk FROM turn_nodes WHERE id = ?)",
        )
        .bind(root.as_str())
        .execute(&mut *writer)
        .await
        .unwrap();
        writer.commit().await.unwrap();
    }
    let chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &child, &mut context)
        .await
        .unwrap();
    assert_eq!(chain.nodes.len(), 2);
    assert!(chain.nodes[0].raw.is_none());
    assert!(Arc::ptr_eq(
        chain.nodes[0].decoded.as_ref().unwrap(),
        &decoded
    ));
    assert!(
        chain.nodes[1].raw.as_ref().unwrap().payload["items"][0]
            .as_str()
            .unwrap()
            .len()
            > 256
    );
    assert!(
        store
            .materialize_in_context(
                &principal("other"),
                TurnNodeKind::Response,
                &root,
                &mut context
            )
            .await
            .is_err()
    );
}

#[test]
fn request_context_budget_and_independent_node_ttl_are_conservative() {
    use std::time::Instant;
    let owner = principal("ttl-context");
    let root = TurnNodeId::response();
    let child = TurnNodeId::response();
    let long = Instant::now() + Duration::from_secs(60);
    let expired = Instant::now();
    let node = |id, parent_id, expires_at| SharedTurnNode {
        id,
        parent_id,
        expires_at,
        kind: TurnNodeKind::Response,
        payload_version: 1,
        raw: None,
        decoded: None,
    };
    let chain = SharedMaterializedTurnChain {
        expires_at: long,
        nodes: vec![
            node(root.clone(), None, long),
            node(child.clone(), Some(root.clone()), long),
        ],
    };
    let value: Arc<dyn std::any::Any + Send + Sync> = Arc::new(1usize);
    let mut small = TurnReadContext::with_budget(&owner, TurnNodeKind::Response, 1);
    small.admit(&chain, vec![(value.clone(), 1), (value.clone(), 1)]);
    assert!(
        small.is_empty(),
        "oversized chains must not be partially admitted"
    );
    let mut context = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let short = Instant::now() + Duration::from_secs(10);
    let shorter_child = SharedMaterializedTurnChain {
        expires_at: short,
        nodes: vec![
            node(root.clone(), None, long),
            node(child.clone(), Some(root.clone()), short),
        ],
    };
    context.admit(&shorter_child, vec![(value.clone(), 1), (value.clone(), 1)]);
    assert_eq!(context.get(&root).unwrap().expires_at, long);
    assert_eq!(context.get(&child).unwrap().expires_at, short);
    let mut fallback = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let fallback_chain = SharedMaterializedTurnChain {
        expires_at: short,
        nodes: vec![
            node(root.clone(), None, short),
            node(child.clone(), Some(root.clone()), short),
        ],
    };
    fallback.admit(
        &fallback_chain,
        vec![(value.clone(), 1), (value.clone(), 1)],
    );
    let independently_read_root = SharedMaterializedTurnChain {
        expires_at: long,
        nodes: vec![node(root.clone(), None, long)],
    };
    fallback.admit(&independently_read_root, vec![(value.clone(), 1)]);
    assert_eq!(fallback.get(&root).unwrap().expires_at, long);
    assert_eq!(fallback.get(&child).unwrap().expires_at, short);
    let mut context = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let root_chain = SharedMaterializedTurnChain {
        expires_at: long,
        nodes: vec![node(root.clone(), None, long)],
    };
    context.admit(&root_chain, vec![(value.clone(), 1)]);
    let expired_chain = SharedMaterializedTurnChain {
        expires_at: expired,
        nodes: vec![node(child.clone(), Some(root.clone()), expired)],
    };
    context.admit(&expired_chain, vec![(value, 1)]);
    assert!(context.get(&root).is_some());
    assert!(context.get(&child).is_none());
    let expired_head = SharedMaterializedTurnChain {
        expires_at: long,
        nodes: vec![
            node(root.clone(), None, long),
            node(child.clone(), Some(root.clone()), expired),
        ],
    };
    let value: Arc<dyn std::any::Any + Send + Sync> = Arc::new(1usize);
    context.admit(&expired_head, vec![(value.clone(), 0), (value, 1)]);
    assert!(context.get(&root).is_some());
    assert!(
        context.get(&child).is_none(),
        "each head checks its own node deadline"
    );
    assert!(context.validated_ids().contains(&root.as_str().to_owned()));
    assert!(!context.validated_ids().contains(&child.as_str().to_owned()));
}

async fn ancestor_suffix_rows(
    store: &SqlTurnChainStore,
    principal: &Principal,
    id: &TurnNodeId,
) -> Vec<StoredAncestorRow> {
    macro_rules! query {
        ($backend:ident) => {
            concat!(
                "SELECT n.node_pk, n.scope_id, n.parent_pk, n.id, parent.id AS parent_id, \
         n.payload_version, p.payload, n.created_at,",
                super::content::reference_projection!($backend),
                " FROM turn_nodes n \
         JOIN content_scopes s ON s.id = n.scope_id \
         LEFT JOIN turn_nodes parent ON parent.node_pk = n.parent_pk \
         LEFT JOIN turn_node_payloads p ON p.node_pk = n.node_pk \
         WHERE n.id = $1 AND s.principal = $2"
            )
        };
    }
    let principal = principal.continuation_key();
    match &store.backend {
        Backend::Sqlite(pool) => sqlx::query_as(query!(sqlite))
            .bind(id.as_str())
            .bind(&principal)
            .fetch_all(pool)
            .await
            .unwrap(),
        Backend::Postgres(pool) => sqlx::query_as(concat!(
            "SELECT n.node_pk,n.scope_id,n.parent_pk,n.id,parent.id AS parent_id,n.payload_version,n.payload,(extract(epoch FROM n.created_at)*1000)::bigint AS created_at,",
            "COALESCE((SELECT json_agg(json_build_array(n.scope_id,pos-1,id)) FROM unnest(n.content_ids) WITH ORDINALITY r(id,pos)), '[]'::json) AS content_references",
            " FROM turn_nodes n JOIN content_scopes s ON s.id=n.scope_id LEFT JOIN turn_nodes parent ON parent.node_pk=n.parent_pk WHERE n.id=$1 AND s.principal=$2"
        ))
            .bind(id.as_str())
            .bind(&principal)
            .fetch_all(pool)
            .await
            .unwrap(),
    }
}

/// 整条链共用头节点（最新节点）的计时：命中缓存的祖先前缀不能把链的有效期拉回祖先自己的期限。
async fn assert_cached_prefix_keeps_the_head_expiry(store: &SqlTurnChainStore) {
    let owner = principal("head-expiry");
    let root = TurnNodeId::response();
    let child = TurnNodeId::response();
    let commit = |id: &TurnNodeId, parent: Option<&TurnNodeId>| TurnCommit {
        atomic_checkpoint_id: None,
        id: id.clone(),
        parent_id: parent.cloned(),
        principal: owner.clone(),
        kind: TurnNodeKind::Response,
        payload_version: 1,
        payload: serde_json::json!({"node": id.as_str()}),
        marker_references: Vec::new(),
        redaction_references: Vec::new(),
        compaction_record_ids: Vec::new(),
        reusable_prefix: None,
    };
    store.commit(commit(&root, None)).await.unwrap();
    let mut context = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let root_chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &root, &mut context)
        .await
        .unwrap();
    let decoded: Arc<dyn std::any::Any + Send + Sync> = Arc::new("validated root");
    context.admit(&root_chain, vec![(decoded, 128)]);
    // 子节点创建得更晚，因此头节点的期限晚于祖先的期限。
    tokio::time::sleep(Duration::from_millis(30)).await;
    store.commit(commit(&child, Some(&root))).await.unwrap();
    let chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &child, &mut context)
        .await
        .unwrap();
    assert_eq!(chain.nodes.len(), 2);
    assert!(
        chain.expires_at > root_chain.expires_at,
        "the chain expires with its head, not with the cached ancestor"
    );
    let read_suffix = || {
        store.materialize_with_expiry_chain_filtered(
            &owner,
            TurnNodeKind::Response,
            &child,
            |_| Box::new(|_, _| true),
            |parent| (parent == &root).then_some(parent.clone()),
        )
    };
    let (suffix, prefix) = read_suffix().await.unwrap();
    assert_eq!(prefix.as_ref(), Some(&root));
    assert_eq!(suffix.nodes.len(), 1);
    assert_eq!(suffix.nodes[0].id, child);
    assert!(suffix.expires_at > root_chain.expires_at);
    mark_deleting(store, &root).await;
    assert!(matches!(
        read_suffix().await,
        Err(TurnUnavailable::Unavailable)
    ));
}

async fn assert_expired_query_cutoff_proof_falls_back_to_current_facts(store: &SqlTurnChainStore) {
    let owner = principal("query-cutoff-expiry");
    let root = TurnNodeId::response();
    let child = TurnNodeId::response();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: root.clone(),
            parent_id: None,
            principal: owner.clone(),
            kind: TurnNodeKind::Response,
            payload_version: 1,
            payload: serde_json::json!({"root": true}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .unwrap();
    let mut context = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let mut root_chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &root, &mut context)
        .await
        .unwrap();
    let cutoff_deadline = std::time::Instant::now() + Duration::from_secs(10);
    root_chain.expires_at = cutoff_deadline;
    root_chain.nodes[0].expires_at = cutoff_deadline;
    let decoded: Arc<dyn std::any::Any + Send + Sync> = Arc::new("validated root");
    context.admit(&root_chain, vec![(decoded, 128)]);
    assert!(context.validated_ids().contains(&root.as_str().to_owned()));
    // 追加子节点不改变祖先的创建时间，也不会让旧的请求证明失效。
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: child.clone(),
            parent_id: Some(root.clone()),
            principal: owner.clone(),
            kind: TurnNodeKind::Response,
            payload_version: 1,
            payload: serde_json::json!({"child": true}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .unwrap();
    let rows = ancestor_suffix_rows(store, &owner, &child).await;
    let stale_rows = ancestor_suffix_rows(store, &owner, &child).await;
    assert_eq!(
        rows.len(),
        1,
        "the query stopped at the previously valid root proof"
    );
    let completed_at = cutoff_deadline + Duration::from_secs(1);
    assert!(context.get_at(&root, completed_at).is_none());
    let chain = store
        .finish_context_read(
            &owner,
            TurnNodeKind::Response,
            &mut context,
            rows,
            completed_at,
        )
        .await
        .unwrap();
    assert_eq!(
        chain.nodes.iter().map(|node| &node.id).collect::<Vec<_>>(),
        vec![&root, &child]
    );
    assert!(
        chain.nodes.iter().all(|node| node.raw.is_some()),
        "lost proof requires complete fresh facts"
    );
    assert_eq!(
        chain.nodes[0].raw.as_ref().unwrap().payload,
        serde_json::json!({"root": true})
    );
    assert!(chain.expires_at > cutoff_deadline);
    // 保留期过后整条链被回收；旧证明不能让已被删除的持久祖先复活。
    if matches!(store.backend, Backend::Postgres(_)) {
        for id in [&child, &root] {
            set_node_created_at(store, id, now_millis() - BEYOND_RETENTION_MS).await;
            store.sweep_history(now_millis()).await.unwrap();
        }
    } else {
        sweep_beyond_retention(store).await;
    }
    assert!(
        matches!(
            store
                .finish_context_read(
                    &owner,
                    TurnNodeKind::Response,
                    &mut context,
                    stale_rows,
                    completed_at
                )
                .await,
            Err(TurnUnavailable::Unavailable)
        ),
        "a truly expired durable ancestor cannot be revived by the old proof"
    );
}

#[tokio::test]
async fn cached_prefix_keeps_the_head_expiry() {
    assert_cached_prefix_keeps_the_head_expiry(&test_store().await).await;
}

#[tokio::test]
async fn expired_query_cutoff_proof_falls_back_to_current_facts() {
    assert_expired_query_cutoff_proof_falls_back_to_current_facts(&test_store().await).await;
}

#[test]
fn pending_external_content_obeys_the_shared_budget_before_admission() {
    let owner = principal("pending-budget");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let id = TurnNodeId::response();
    let chain = SharedMaterializedTurnChain {
        expires_at: deadline,
        nodes: vec![SharedTurnNode {
            id: id.clone(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            payload_version: 1,
            expires_at: deadline,
            raw: None,
            decoded: None,
        }],
    };
    let decoded: Arc<dyn std::any::Any + Send + Sync> = Arc::new("decoded node");
    let mut context = TurnReadContext::with_budget(&owner, TurnNodeKind::Response, 64);
    let admitted = Arc::new(serde_json::json!("admitted"));
    context.stage_content(1, admitted.clone(), 32);
    context.admit(&chain, vec![(decoded, 1)]);
    assert!(context.cached_content(1).is_some());
    let boundary = Arc::new(serde_json::json!("pending at boundary"));
    let boundary_lifetime = Arc::downgrade(&boundary);
    context.stage_content(2, boundary, 31);
    assert!(
        boundary_lifetime.upgrade().is_some(),
        "exact remaining budget may be staged"
    );
    let excess = Arc::new(serde_json::json!("one byte beyond boundary"));
    let excess_lifetime = Arc::downgrade(&excess);
    context.stage_content(3, excess, 1);
    assert!(
        boundary_lifetime.upgrade().is_none(),
        "overflow releases optional pending values immediately"
    );
    assert!(excess_lifetime.upgrade().is_none());
    assert!(!context.admission_open());
    assert!(
        context.get(&id).is_some(),
        "already admitted nodes remain reusable"
    );
    assert!(
        context.cached_content(1).is_some(),
        "already admitted external content remains reusable"
    );
    let mut zero = TurnReadContext::with_budget(&owner, TurnNodeKind::Response, 0);
    let value = Arc::new(serde_json::json!("zero budget"));
    let lifetime = Arc::downgrade(&value);
    zero.stage_content(4, value, 1);
    assert!(
        lifetime.upgrade().is_none(),
        "zero budget retains no optional content before fold"
    );
    let mut large = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let value = Arc::new(serde_json::Value::String(
        "x".repeat(TurnReadContext::BYTE_LIMIT + 1),
    ));
    let lifetime = Arc::downgrade(&value);
    large.stage_content(5, value, TurnReadContext::BYTE_LIMIT + 1);
    assert!(
        lifetime.upgrade().is_none(),
        "over-limit restored values are not staged until fold"
    );
    assert!(!large.admission_open());
}

async fn assert_projection_proofs_exclude_only_known_mismatches_and_rebuild_old_indexes(
    store: &SqlTurnChainStore,
) {
    let owner = principal("projection-context");
    let proof = ReusablePrefixProjection {
        version: REUSABLE_PREFIX_PROJECTION_VERSION,
        controls_fingerprint: "controls".into(),
        context_fingerprint: "context".into(),
    };
    for (id, projection) in [
        ("legacy", None),
        ("known", Some(proof.clone())),
        (
            "unknown",
            Some(ReusablePrefixProjection {
                version: 999,
                ..proof.clone()
            }),
        ),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::new(id),
                kind: TurnNodeKind::Response,
                parent_id: None,
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"items": ["root"]}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: Some(ReusablePrefixMetadata {
                    namespace: "old".into(),
                    fingerprint: "hash".into(),
                    item_count: 1,
                    completed_at: 1,
                    projection,
                }),
            })
            .await
            .unwrap();
    }
    let query = ReusablePrefixQuery {
        namespace: "old".into(),
        fingerprints: vec![("hash".into(), 1)],
        projection: Some(ReusablePrefixProjectionQuery {
            version: REUSABLE_PREFIX_PROJECTION_VERSION,
            controls_fingerprint: "different".into(),
            context_fingerprints: vec![("context".into(), 1)],
        }),
    };
    let candidates = store
        .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
        .await
        .unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.node_id.as_str())
            .collect::<Vec<_>>(),
        vec!["unknown", "legacy"]
    );
    let mut long = query.clone();
    long.fingerprints
        .extend((1..=64).map(|n| ("hash".into(), n)));
    let expanded = store
        .find_reusable_prefixes(&owner, TurnNodeKind::Response, &long)
        .await
        .unwrap();
    assert_eq!(expanded, candidates);
    let unknown_query = ReusablePrefixQuery {
        projection: Some(ReusablePrefixProjectionQuery {
            version: 999,
            ..query.projection.clone().unwrap()
        }),
        ..query.clone()
    };
    assert_eq!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &unknown_query)
            .await
            .unwrap()
            .len(),
        3
    );
    let matching_query = ReusablePrefixQuery {
        projection: Some(ReusablePrefixProjectionQuery {
            controls_fingerprint: "controls".into(),
            ..query.projection.clone().unwrap()
        }),
        ..query.clone()
    };
    assert_eq!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &matching_query)
            .await
            .unwrap()
            .len(),
        3
    );
    for contexts in [
        vec![("different-context".into(), 1)],
        vec![("context".into(), 2)],
        Vec::new(),
    ] {
        let context_mismatch = ReusablePrefixQuery {
            projection: Some(ReusablePrefixProjectionQuery {
                context_fingerprints: contexts,
                ..matching_query.projection.clone().unwrap()
            }),
            ..matching_query.clone()
        };
        assert_eq!(
            store
                .find_reusable_prefixes(&owner, TurnNodeKind::Response, &context_mismatch)
                .await
                .unwrap()
                .iter()
                .map(|candidate| candidate.node_id.as_str())
                .collect::<Vec<_>>(),
            vec!["unknown", "legacy"]
        );
    }
    let partial = "UPDATE turn_nodes SET prefix_context_fingerprint = NULL WHERE id = 'known' \
         AND scope_id = (SELECT id FROM content_scopes WHERE principal = $1)";
    match &store.backend {
        Backend::Sqlite(pool) => {
            let mut writer = pool.begin_write().await.unwrap();
            sqlx::query(partial)
                .bind(owner.continuation_key())
                .execute(&mut *writer)
                .await
                .unwrap();
            writer.commit().await.unwrap();
        }
        Backend::Postgres(pool) => {
            sqlx::query(partial)
                .bind(owner.continuation_key())
                .execute(pool)
                .await
                .unwrap();
        }
    }
    assert_eq!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
            .await
            .unwrap()
            .len(),
        3,
        "incomplete known-version projections cannot exclude rows, even when controls differ"
    );
    store
        .rebuild_prefixes("current", &mut |_, completed_at| {
            Ok(Some(ReusablePrefixMetadata {
                namespace: "current".into(),
                fingerprint: "hash".into(),
                item_count: 1,
                completed_at: completed_at.unwrap(),
                projection: Some(proof.clone()),
            }))
        })
        .await
        .unwrap();
    let query = ReusablePrefixQuery {
        namespace: "current".into(),
        ..query
    };
    assert!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .rebuild_prefixes("next", &mut |_, _| Ok(None))
        .await
        .unwrap();
    let query = ReusablePrefixQuery {
        projection: None,
        ..query
    };
    assert!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn projection_proofs_exclude_only_known_mismatches_and_rebuild_old_indexes() {
    assert_projection_proofs_exclude_only_known_mismatches_and_rebuild_old_indexes(
        &test_store().await,
    )
    .await;
}

#[tokio::test]
async fn prefix_rebuild_decodes_shared_ancestors_once() {
    assert_prefix_rebuild_decodes_shared_ancestors_once(&test_store().await).await;
}

async fn assert_prefix_rebuild_decodes_shared_ancestors_once(store: &SqlTurnChainStore) {
    let owner = principal("rebuild-owner");
    for (id, parent) in [
        ("root", None),
        ("middle", Some("root")),
        ("left", Some("middle")),
        ("right", Some("middle")),
    ] {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id: TurnNodeId::new(id),
                kind: TurnNodeKind::Response,
                parent_id: parent.map(TurnNodeId::new),
                principal: owner.clone(),
                payload_version: 1,
                payload: serde_json::json!({"items": ["retained content ".repeat(100)]}),
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: Some(ReusablePrefixMetadata {
                    namespace: "previous".into(),
                    fingerprint: id.into(),
                    item_count: 1,
                    completed_at: 123,
                    projection: None,
                }),
            })
            .await
            .unwrap();
    }
    let mut decoded = std::collections::HashMap::<String, usize>::new();
    let mut visited = std::collections::HashSet::new();
    store
        .rebuild_prefixes("current", &mut |node, completed_at| {
            if let Some(parent) = node.parent_id.as_ref() {
                assert!(
                    visited.contains(parent.as_str()),
                    "parents must decode before children",
                );
            }
            visited.insert(node.id.to_string());
            *decoded.entry(node.id.to_string()).or_default() += 1;
            assert_eq!(
                node.payload,
                serde_json::json!({"items": ["retained content ".repeat(100)]}),
            );
            Ok(Some(ReusablePrefixMetadata {
                namespace: "current".into(),
                fingerprint: node.id.to_string(),
                item_count: 1,
                completed_at: completed_at.unwrap(),
                projection: None,
            }))
        })
        .await
        .unwrap();
    assert_eq!(
        decoded,
        std::collections::HashMap::from([
            ("root".into(), 1),
            ("middle".into(), 1),
            ("left".into(), 1),
            ("right".into(), 1),
        ]),
        "startup must not decode shared history again for each stale head",
    );
    let candidates = store
        .find_reusable_prefixes(
            &owner,
            TurnNodeKind::Response,
            &ReusablePrefixQuery {
                namespace: "current".into(),
                fingerprints: vec![("left".into(), 1), ("right".into(), 1)],
                projection: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.node_id.as_str())
            .collect::<Vec<_>>(),
        vec!["right", "left"],
    );
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.completed_at == 123)
    );
    let retained = store
        .materialize(&owner, TurnNodeKind::Response, &TurnNodeId::new("left"))
        .await
        .unwrap();
    assert!(retained.iter().all(
        |node| node.payload == serde_json::json!({"items": ["retained content ".repeat(100)]})
    ));
}

async fn store_content_id(
    store: &SqlTurnChainStore,
    principal: &Principal,
    raw: &serde_json::Value,
) -> i64 {
    let digest = crate::content_store::content_digest(
        ContentFormat::Json,
        &serde_json::to_vec(raw).unwrap(),
    );
    let query = "SELECT c.id FROM contents c JOIN content_scopes s ON s.id = c.scope_id \
         WHERE s.principal = $1 AND c.digest = $2";
    match &store.backend {
        Backend::Sqlite(pool) => sqlx::query_scalar(query)
            .bind(principal.continuation_key())
            .bind(digest.to_vec())
            .fetch_one(pool)
            .await
            .unwrap(),
        Backend::Postgres(pool) => sqlx::query_scalar(query)
            .bind(principal.continuation_key())
            .bind(digest.to_vec())
            .fetch_one(pool)
            .await
            .unwrap(),
    }
}

async fn overwrite_context_content(
    store: &SqlTurnChainStore,
    owner: &Principal,
    content_id: i64,
    bytes: Vec<u8>,
) {
    let query = "UPDATE contents SET body = $1 WHERE id = $2 \
         AND scope_id = (SELECT id FROM content_scopes WHERE principal = $3)";
    match &store.backend {
        Backend::Sqlite(pool) => {
            let mut writer = pool.begin_write().await.unwrap();
            sqlx::query(query)
                .bind(bytes)
                .bind(content_id)
                .bind(owner.continuation_key())
                .execute(&mut *writer)
                .await
                .unwrap();
            writer.commit().await.unwrap();
        }
        Backend::Postgres(pool) => {
            sqlx::query(query)
                .bind(bytes)
                .bind(content_id)
                .bind(owner.continuation_key())
                .execute(pool)
                .await
                .unwrap();
        }
    }
}

async fn assert_request_context_contract(store: &SqlTurnChainStore) {
    let owner = principal("external-context");
    let root = TurnNodeId::response();
    let first = TurnNodeId::response();
    let second = TurnNodeId::response();
    let expired = TurnNodeId::response();
    let item = serde_json::json!({"text": "shared external history ".repeat(100)});
    // expired 先于 first / second 提交；回收时钟放在两者之间的边界之后加 N，
    // 只有 expired 越过保留期，根节点仍有 first / second 两个子节点。
    let mut boundary = 0;
    for (index, (id, parent_id, payload)) in [
        (root.clone(), None, serde_json::json!({"root": true})),
        (
            expired.clone(),
            Some(root.clone()),
            serde_json::json!({"items": [item.clone()]}),
        ),
        (
            first.clone(),
            Some(root.clone()),
            serde_json::json!({"items": [item.clone()]}),
        ),
        (
            second.clone(),
            Some(root.clone()),
            serde_json::json!({"items": [item.clone()]}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        store
            .commit(TurnCommit {
                atomic_checkpoint_id: None,
                id,
                parent_id,
                payload,
                principal: owner.clone(),
                kind: TurnNodeKind::Response,
                payload_version: 1,
                marker_references: Vec::new(),
                redaction_references: Vec::new(),
                compaction_record_ids: Vec::new(),
                reusable_prefix: None,
            })
            .await
            .unwrap();
        if index == 1 {
            boundary = tick().await;
        } else if index == 2 {
            // 让 second 的创建时间严格晚于 first，下面的期限比较不依赖同一毫秒内的取整。
            tick().await;
        }
    }
    let key = store_content_id(store, &owner, &item).await;
    let mut context = TurnReadContext::new(&owner, TurnNodeKind::Response);
    let chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &first, &mut context)
        .await
        .unwrap();
    assert!(
        context.cached_content(key).is_none(),
        "restoration is not admission"
    );
    let decoded_root: Arc<dyn std::any::Any + Send + Sync> = Arc::new("folded root");
    let decoded_first: Arc<dyn std::any::Any + Send + Sync> = Arc::new("folded first");
    context.admit(
        &chain,
        vec![(decoded_root.clone(), 128), (decoded_first, 128)],
    );
    let content = context
        .cached_content(key)
        .expect("successful fold admits external decode");
    assert_eq!(
        context.get(&root).unwrap().expires_at,
        context.get(&first).unwrap().expires_at,
        "一条链共用头节点的保留期限"
    );
    overwrite_context_content(store, &owner, key, vec![0]).await;
    let sibling = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &second, &mut context)
        .await
        .unwrap();
    assert_eq!(
        sibling.nodes[1].raw.as_ref().unwrap().payload["items"][0],
        item
    );
    assert!(Arc::ptr_eq(
        sibling.nodes[0].decoded.as_ref().unwrap(),
        &decoded_root
    ));
    assert!(
        Arc::ptr_eq(&context.cached_content(key).unwrap(), &content),
        "new suffix reuses external decode"
    );
    assert!(
        sibling.expires_at >= chain.expires_at,
        "每个头节点的期限来自自己的创建时间，较晚的兄弟不会更早到期"
    );
    // 超出保留期的叶子被回收后，上下文读取同样不可用。
    // 共用的 PostgreSQL 存储里可能还有更早的断言留下的节点，它们同样越过了回收时钟，
    // 所以只要求 expired 被回收（随后的读取断言它已不可用）。
    let sweep_at = if matches!(store.backend, Backend::Postgres(_)) {
        set_node_created_at(store, &expired, boundary - BEYOND_RETENTION_MS).await;
        boundary
    } else {
        retreat_then_advance(store, boundary).await
    };
    assert!(store.sweep_history(sweep_at).await.unwrap() >= 1);
    assert!(matches!(
        store
            .materialize_in_context(&owner, TurnNodeKind::Response, &expired, &mut context)
            .await,
        Err(TurnUnavailable::Unavailable)
    ));
    assert!(matches!(
        store
            .materialize_in_context(
                &owner,
                TurnNodeKind::Response,
                &TurnNodeId::response(),
                &mut context
            )
            .await,
        Err(TurnUnavailable::Unavailable)
    ));
    assert!(matches!(
        store
            .materialize_in_context(
                &principal("foreign"),
                TurnNodeKind::Response,
                &second,
                &mut context
            )
            .await,
        Err(TurnUnavailable::Unavailable)
    ));
    assert!(matches!(
        store
            .materialize_in_context(&owner, TurnNodeKind::Agent, &second, &mut context)
            .await,
        Err(TurnUnavailable::Unavailable)
    ));
    let mut fresh = TurnReadContext::new(&owner, TurnNodeKind::Response);
    assert!(matches!(
        store
            .materialize_in_context(&owner, TurnNodeKind::Response, &second, &mut fresh)
            .await,
        Err(TurnUnavailable::Storage(_))
    ));
    assert!(fresh.is_empty());
    assert!(fresh.cached_content(key).is_none());
    let foreign = principal("foreign-reader");
    let mut foreign_context = TurnReadContext::new(&foreign, TurnNodeKind::Response);
    assert!(
        matches!(
            store
                .materialize_in_context(
                    &foreign,
                    TurnNodeKind::Response,
                    &root,
                    &mut foreign_context
                )
                .await,
            Err(TurnUnavailable::Unavailable)
        ),
        "a fresh foreign context cannot fetch owner nodes"
    );
    let corrupt = TurnNodeId::response();
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: corrupt.clone(),
            parent_id: Some(root.clone()),
            principal: owner.clone(),
            kind: TurnNodeKind::Response,
            payload_version: 1,
            payload: serde_json::json!({"inline": true}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .unwrap();
    let query = "UPDATE turn_node_payloads SET payload = $1 \
         WHERE node_pk = (SELECT node_pk FROM turn_nodes WHERE id = $2)";
    match &store.backend {
        Backend::Sqlite(pool) => {
            let mut writer = pool.begin_write().await.unwrap();
            sqlx::query(query)
                .bind(vec![0u8])
                .bind(corrupt.as_str())
                .execute(&mut *writer)
                .await
                .unwrap();
            writer.commit().await.unwrap();
        }
        Backend::Postgres(pool) => {
            sqlx::query("UPDATE turn_nodes SET payload=$1 WHERE id=$2")
                .bind(vec![0u8])
                .bind(corrupt.as_str())
                .execute(pool)
                .await
                .unwrap();
        }
    }
    assert!(
        matches!(
            store
                .materialize_in_context(&owner, TurnNodeKind::Response, &corrupt, &mut context)
                .await,
            Err(TurnUnavailable::Storage(_))
        ),
        "cached ancestry must not conceal a corrupt new suffix"
    );
    assert!(context.get(&corrupt).is_none());

    let encoded = crate::storage_codec::encode(serde_json::to_vec(&item).unwrap().into()).unwrap();
    overwrite_context_content(store, &owner, key, encoded).await;
    // Abandoning a materialization models a failed domain fold: the next read
    // clears its pending content, so admitting only the root cannot leak it.
    let mut abandoned = TurnReadContext::new(&owner, TurnNodeKind::Response);
    store
        .materialize_in_context(&owner, TurnNodeKind::Response, &first, &mut abandoned)
        .await
        .unwrap();
    let root_chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &root, &mut abandoned)
        .await
        .unwrap();
    abandoned.admit(&root_chain, vec![(decoded_root.clone(), 128)]);
    assert!(abandoned.cached_content(key).is_none());

    let mut budget = TurnReadContext::with_budget(&owner, TurnNodeKind::Response, 256);
    let root_chain = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &root, &mut budget)
        .await
        .unwrap();
    budget.admit(&root_chain, vec![(decoded_root.clone(), 128)]);
    let branch = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &first, &mut budget)
        .await
        .unwrap();
    budget.admit(
        &branch,
        vec![(decoded_root, 0), (Arc::new("folded suffix"), 128)],
    );
    assert!(
        !budget.admission_open(),
        "external content shares the node budget"
    );
    assert!(
        budget.get(&root).is_some(),
        "budget refusal preserves existing hits"
    );
    assert!(budget.get(&first).is_none());
    assert!(budget.cached_content(key).is_none());
    let fallback = store
        .materialize_in_context(&owner, TurnNodeKind::Response, &second, &mut budget)
        .await
        .unwrap();
    assert_eq!(
        fallback.nodes[1].raw.as_ref().unwrap().payload["items"][0],
        item
    );
    assert!(budget.cached_content(key).is_none());
    overwrite_context_content(store, &owner, key, vec![0]).await;
    assert!(
        matches!(
            store
                .materialize_in_context(&owner, TurnNodeKind::Response, &first, &mut budget)
                .await,
            Err(TurnUnavailable::Storage(_))
        ),
        "closed admission must not stage fallback content"
    );
    // A missing owner-scoped row must not be replaced by a foreign row.
    let delete_references = "DELETE FROM turn_node_contents \
         WHERE scope_id = (SELECT id FROM content_scopes WHERE principal = $1)";
    let delete_contents = "DELETE FROM contents \
         WHERE scope_id = (SELECT id FROM content_scopes WHERE principal = $1)";
    match &store.backend {
        Backend::Sqlite(pool) => {
            let mut writer = pool.begin_write().await.unwrap();
            sqlx::query(delete_references)
                .bind(owner.continuation_key())
                .execute(&mut *writer)
                .await
                .unwrap();
            sqlx::query(delete_contents)
                .bind(owner.continuation_key())
                .execute(&mut *writer)
                .await
                .unwrap();
            writer.commit().await.unwrap();
        }
        Backend::Postgres(pool) => {
            sqlx::query("UPDATE turn_nodes SET content_ids='{}' WHERE scope_id = (SELECT id FROM content_scopes WHERE principal = $1)")
                .bind(owner.continuation_key())
                .execute(pool)
                .await
                .unwrap();
            sqlx::query(delete_contents)
                .bind(owner.continuation_key())
                .execute(pool)
                .await
                .unwrap();
        }
    }
    store
        .commit(TurnCommit {
            atomic_checkpoint_id: None,
            id: TurnNodeId::response(),
            parent_id: None,
            principal: principal("foreign-content"),
            kind: TurnNodeKind::Response,
            payload_version: 1,
            payload: serde_json::json!({"items": [item]}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            reusable_prefix: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        store
            .materialize_in_context(&owner, TurnNodeKind::Response, &second, &mut fresh)
            .await,
        Err(TurnUnavailable::Storage(_))
    ));
    assert!(fresh.cached_content(key).is_none());
}

#[tokio::test]
async fn request_context_external_suffix_reuse_errors_and_budget_fallback() {
    assert_request_context_contract(&test_store().await).await;
}

#[tokio::test]
async fn sqlite_0007_upgrade_and_generation_v3_rebuild_find_existing_history() {
    use crate::generation_chain::{GenerationChain, GenerationSource};
    use stravia_runtime_contract::protocol::ids::OPEN_RESPONSES_2026_04_24;
    use stravia_runtime_contract::protocol::ir::{
        AiItem, AiRequest, AiResponse, MessageContent, Role,
    };

    let owner = principal("upgraded-generation");
    let question = AiItem {
        role: Role::User,
        content: MessageContent::Text(Arc::new("question".into())),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    };
    let request = |items| {
        let mut request = AiRequest::new("model", items);
        request.meta.source_protocol = Some(OPEN_RESPONSES_2026_04_24);
        request
    };
    // Obtain a real persisted generation payload through the write interface,
    // rather than constructing a payload coupled to private generation fields.
    let seed_store = Arc::new(test_store().await);
    let seed_chain = GenerationChain::from_turn_chain(
        seed_store.clone(),
        None,
        crate::runtime_cache::RuntimeCache::local(1),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    let mut write = seed_chain
        .begin(owner.clone(), request(vec![question.clone()]))
        .await
        .unwrap();
    let mut response = AiResponse::new("upstream", "model");
    response.push_output_text("answer");
    let source = GenerationSource::Target(
        stravia_runtime_contract::thinking_provenance::ThinkingSource {
            namespace: "provider:model".into(),
            protocol: Some(OPEN_RESPONSES_2026_04_24.into()),
            actual_model: "model".into(),
            target_id: "provider:model".into(),
            authority: Some("provider:model".into()),
            issued: Vec::new(),
        },
    );
    assert!(write.stage(&mut response, &source, None));
    write.persist().await.unwrap();
    let id = TurnNodeId::new(write.id());
    let mut nodes = seed_store
        .materialize(&owner, TurnNodeKind::Response, &id)
        .await
        .unwrap();
    // 升级前的不可变节点没有控制摘要版本，重建不能把它追认为当前版本的证明。
    nodes[0].payload["client_history"]
        .as_object_mut()
        .unwrap()
        .remove("projection_version");
    let mut rebuild = crate::generation_chain::PrefixRebuild::default();
    let mut expected = None;
    for node in nodes.clone() {
        expected = rebuild.decode(node, Some(123)).unwrap();
    }
    let expected = expected.unwrap();

    let data_dir = tempfile::tempdir().unwrap();
    let pool = crate::db::init_pool(data_dir.path()).await.unwrap();
    let migrator = sqlx::migrate!("./migrations/sqlite");
    // 升级前的旧库属于离线前置状态；独立、未启用运行期写租约的单连接池。
    let staged = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    migrator.run_to(7, staged.migration_pool()).await.unwrap();
    assert!(
        expected
            .namespace
            .starts_with("stravia-generation-history-v7:")
    );
    // 迁移 7 已提交、历史转换尚未开始：保留真实旧格式行，让历史转换与
    // 规范化各自走生产路径，而不是在测试里伪造新表内容。
    let legacy_payload = serde_json::to_string(&nodes[0].payload).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query(
        "INSERT INTO turn_chain_nodes \
         (id, kind, parent_id, principal, payload_version, payload, legacy_payload, created_at, \
          expires_at, prefix_namespace, prefix_fingerprint, prefix_item_count, prefix_completed_at, \
          storage_format) \
         VALUES (?, 'response', NULL, ?, ?, X'', ?, ?, ?, \
                 'generation:v2:legacy', 'obsolete', 2, 123, 0)",
    )
    .bind(id.as_str())
    .bind(owner.continuation_key())
    .bind(i64::from(nodes[0].payload_version))
    .bind(legacy_payload)
    .bind(now)
    .bind(now + 60_000)
    .execute(&staged)
    .await
    .unwrap();
    staged.close().await;
    crate::migrations::migrate_sqlite(&pool, None)
        .await
        .unwrap();
    let store = Arc::new(SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    ));
    let proof = expected.projection.clone().unwrap();
    let query = ReusablePrefixQuery {
        namespace: expected.namespace.clone(),
        fingerprints: vec![(expected.fingerprint.clone(), expected.item_count)],
        projection: Some(ReusablePrefixProjectionQuery {
            version: proof.version,
            controls_fingerprint: proof.controls_fingerprint,
            context_fingerprints: vec![(proof.context_fingerprint, expected.item_count)],
        }),
    };
    assert!(
        store
            .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
            .await
            .unwrap()
            .is_empty()
    );
    let upgraded_chain = GenerationChain::from_turn_chain(
        store.clone(),
        None,
        crate::runtime_cache::RuntimeCache::local(1),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    upgraded_chain.rebuild_prefixes().await.unwrap();
    let candidates = store
        .find_reusable_prefixes(&owner, TurnNodeKind::Response, &query)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].node_id, id);
    assert_eq!(candidates[0].completed_at, 123);
    assert_eq!(
        store
            .materialize(&owner, TurnNodeKind::Response, &id)
            .await
            .unwrap(),
        nodes
    );
    let mut replay = vec![question];
    replay.extend(response.items);
    replay.push(AiItem {
        role: Role::User,
        content: MessageContent::Text(Arc::new("next".into())),
        tool_calls: None,
        tool_call_id: None,
        meta: None,
    });
    let resumed = upgraded_chain.begin(owner, request(replay)).await.unwrap();
    assert_eq!(
        resumed.parent_id(),
        Some(id.as_str()),
        "upgraded index drives authoritative history discovery"
    );
}

impl SqlTurnChainStore {
    /// 只供旧领域 payload fixture 使用；每次读写一个节点，不依赖内部 descriptor 布局。
    pub(crate) async fn rewrite_payloads(
        &self,
        mut edit: impl FnMut(&mut serde_json::Value),
    ) -> anyhow::Result<()> {
        macro_rules! rewrite {
            ($pool:expr, $put:ident, $restore:ident, $enqueue:path, $backend:ident, $lock:literal) => {{
                let nodes: Vec<(i64,String,i64,String)> = sqlx::query_as(
                    "SELECT node_pk,id,scope_id,kind FROM turn_nodes",
                ).fetch_all($pool).await?;
                for (node_pk,id,scope,kind) in nodes {
                    let kind = match kind.as_str() {
                        "response" => TurnNodeKind::Response,
                        "agent" => TurnNodeKind::Agent,
                        "web_search" => TurnNodeKind::WebSearch,
                        _ => anyhow::bail!("invalid history kind"),
                    };
                    let (version,parent,payload,references): (i64,Option<String>,Vec<u8>,sqlx::types::Json<Vec<[i64; 3]>>) = sqlx::query_as(
                        concat!("SELECT n.payload_version,parent.id,p.payload,",content::reference_projection!($backend),
                        " FROM turn_nodes n \
                         JOIN turn_node_payloads p ON p.node_pk=n.node_pk \
                         LEFT JOIN turn_nodes parent ON parent.node_pk=n.parent_pk WHERE n.node_pk=$1"),
                    ).bind(node_pk).fetch_one($pool).await?;
                    let node = content::StoredNode { node_pk,scope_id:scope,references:references.0,id:TurnNodeId::new(id),kind,
                        parent_id:parent.map(TurnNodeId::new),payload_version:u32::try_from(version)?,payload:content::StoredPayload::Encoded(payload) };
                    let restored = {
                        let mut connection = $pool.acquire().await?;
                        content::$restore(&mut connection, vec![node]).await?
                    };
                    let mut payload = restored.into_iter().next().expect("restored node").payload;
                    edit(&mut payload);
                    let mut encoded = tokio::task::spawn_blocking(move || content::encode(payload)).await??;
                    let mut transaction = $pool.begin_write().await?;
                    if !$lock.is_empty() { sqlx::query($lock).execute(&mut *transaction).await?; }
                    let removed: Vec<i64> = sqlx::query_scalar(
                        "DELETE FROM turn_node_contents WHERE node_pk=$1 RETURNING content_id",
                    )
                    .bind(node_pk)
                    .fetch_all(&mut *transaction)
                    .await?;
                    $enqueue(&mut transaction, &removed).await?;
                    content::$put(&mut transaction, node_pk, scope, &mut encoded.contents).await?;
                    sqlx::query("UPDATE turn_node_payloads SET payload=$1 WHERE node_pk=$2")
                        .bind(encoded.payload).bind(node_pk).execute(&mut *transaction).await?;
                    transaction.commit().await?;
                }
                anyhow::Ok(())
            }};
        }
        match &self.backend {
            Backend::Sqlite(pool) => rewrite!(
                pool,
                put_sqlite,
                restore_sqlite,
                crate::content_store::sqlite::enqueue_unreferenced,
                sqlite,
                ""
            ),
            Backend::Postgres(pool) => rewrite!(
                pool,
                put_legacy_postgres,
                restore_postgres,
                crate::content_store::postgres::enqueue_unreferenced,
                postgres,
                "LOCK TABLE turn_nodes IN ROW EXCLUSIVE MODE"
            ),
        }
    }
}
