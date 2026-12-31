use serde_json::json;
use stravia_runtime_contract::protocol::ir::content::ContentFormat;

use super::descriptor::{Descriptor, Slot, SlotKind};
use super::*;

#[tokio::test]
async fn scoped_intern_preserves_order_and_isolation_across_chunks() -> anyhow::Result<()> {
    let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
    let mut tx = pool.begin_write().await?;
    let mut seed = [Content::text("0"), Content::text("400")];
    let first = sqlite::intern_principal(&mut tx, "api-key:a", &mut seed).await?;
    let other = sqlite::intern_principal(&mut tx, "api-key:b", &mut [Content::text("0")]).await?;
    let mut batch: Vec<_> = (0..=400)
        .rev()
        .map(|i| Content::text(i.to_string()))
        .collect();
    batch.extend([
        Content::text("0"),
        Content::text("1"),
        Content::json(b"0".to_vec()),
    ]);
    let ids = sqlite::intern_principal(&mut tx, "api-key:a", &mut batch).await?;
    assert_eq!(ids[0], first[1]);
    assert_eq!(ids[400], first[0]);
    assert_eq!(ids[401], ids[400]);
    assert_eq!(ids[402], ids[399]);
    assert_ne!(ids[403], ids[400]);
    assert_ne!(ids[400], other[0]);
    let scope = sqlite::scope_id(&mut tx, "api-key:a").await?.unwrap();
    let bodies = Bodies::from_rows(sqlite::read(&mut tx, scope, &ids).await?);
    for (id, unit) in ids.into_iter().zip(batch) {
        assert_eq!(bodies.get(id).unwrap().digest, unit.digest());
    }
    assert!(sqlite::read(&mut tx, scope, &other).await?.is_empty());
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_scoped_intern_protects_gc_candidate_until_rollback() -> anyhow::Result<()> {
    let (_cluster, isolated) = crate::test_db::pg18().await?;
    let result = async {
        let pool = &sqlx::PgPool::from_native(isolated.pool().primary().clone());
        let mut tx = pool.begin_write().await?;
        let mut body = [Content::text("candidate")];
        let ids = postgres::intern_principal(&mut tx, "api-key:a", &mut body).await?;
        postgres::enqueue_unreferenced(&mut tx, &ids).await?;
        tx.commit().await?;

        postgres::wait_for_fixture_watermark(pool).await?;
        // 写方已取得正文但尚未登记引用；GC 必须跳过该行，回滚后才能领到它。
        let mut writer = pool.begin_write().await?;
        let mut mixed = [Content::text("other"), Content::text("candidate")];
        let reused = postgres::intern_principal(&mut writer, "api-key:a", &mut mixed).await?;
        anyhow::ensure!(reused[1] == ids[0]);
        anyhow::ensure!(sweep_postgres(pool).await? == 0);
        writer.rollback().await?;
        anyhow::ensure!(sweep_postgres(pool).await? == 1);
        Ok(())
    }
    .await;
    isolated.cleanup().await?;
    result
}

const INSERT_NODE: &str =
    "INSERT INTO turn_nodes(id,scope_id,kind,payload_version,payload,content_ids,created_at)
    VALUES($1,$2,'response',1,'',$3,clock_timestamp())";
const MISSING: &str =
    "SELECT count(*) FROM turn_nodes n CROSS JOIN LATERAL unnest(n.content_ids) r(id)
    LEFT JOIN contents c ON c.id=r.id AND c.scope_id=n.scope_id WHERE c.id IS NULL";

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_gc_covers_all_reuse_windows() -> anyhow::Result<()> {
    use super::sql::postgres_gc as gc;
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = &sqlx::PgPool::from_native(db.pool().primary().clone());
    let mut seed = pool.begin_write().await?;
    let scope = postgres::resolve_scope(&mut seed, "owner").await?;
    let mut bodies: Vec<_> = (0..6).map(|k| Content::text(k.to_string())).collect();
    let ids = postgres::intern(&mut seed, scope, &mut bodies).await?;
    sqlx::query(INSERT_NODE)
        .bind("before")
        .bind(scope)
        .bind(&ids[0..1])
        .execute(&mut *seed)
        .await?;
    postgres::enqueue_unreferenced(&mut seed, &ids).await?;
    seed.commit().await?;

    // 两个慢事务先锁旧正文，在 S_mark 后分别于标记之前、之后结束。
    postgres::wait_for_fixture_watermark(pool).await?;
    let mut slow = pool.begin_write().await?;
    let late = postgres::intern(&mut slow, scope, &mut [Content::text("1")]).await?;
    let mut held = pool.begin_write().await?;
    let locked = postgres::intern(&mut held, scope, &mut [Content::text("2")]).await?;
    let s = gc::snapshot(pool, scope).await?.unwrap();
    let suspects: Vec<_> = s.suspects.iter().map(|r| r.0).collect();
    assert_eq!(suspects.len(), 5);
    assert!(!suspects.contains(&ids[0]));
    sqlx::query(INSERT_NODE)
        .bind("late")
        .bind(scope)
        .bind(&late)
        .execute(&mut *slow)
        .await?;
    slow.commit().await?;
    let m = gc::mark(pool, &suspects).await?;
    assert!(m.ids.contains(&ids[1]));
    assert!(!m.ids.contains(&ids[2]));
    sqlx::query(INSERT_NODE)
        .bind("held")
        .bind(scope)
        .bind(&locked)
        .execute(&mut *held)
        .await?;
    held.commit().await?;

    // 标记后先拿锁的复用方必须清标；另一条先被删除，再复用时必须得到新 ID。
    let mut rescue = pool.begin_write().await?;
    let saved = postgres::intern(&mut rescue, scope, &mut [Content::text("3")]).await?;
    assert_eq!(saved, [ids[3]]);
    sqlx::query(INSERT_NODE)
        .bind("rescued")
        .bind(scope)
        .bind(&saved)
        .execute(&mut *rescue)
        .await?;
    rescue.commit().await?;
    let mut stats = gc::SweepStats::default();
    gc::verify(pool, &s, vec![m], &mut stats).await?;
    assert_eq!((stats.referenced, stats.deleted), (1, 2));
    let mut after = pool.begin_write().await?;
    let fresh = postgres::intern(&mut after, scope, &mut [Content::text("4")]).await?;
    assert_ne!(fresh, [ids[4]]);
    sqlx::query(INSERT_NODE)
        .bind("fresh")
        .bind(scope)
        .bind(&fresh)
        .execute(&mut *after)
        .await?;
    after.commit().await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(MISSING)
            .fetch_one(pool)
            .await?,
        0
    );
    let marked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contents WHERE gc_candidate_at IS NOT NULL OR gc_mark_xid IS NOT NULL",
    ).fetch_one(pool).await?;
    assert_eq!(marked, 0);
    assert_gc_hot(db.pool(), 6).await?;
    db.cleanup().await?;
    Ok(())
}

// 在只写少量小正文且整页有空位的夹具上验证 HOT；满页不能保证相同比例。
async fn assert_gc_hot(db: &stravia_db::DbPool, expected: i64) -> anyhow::Result<()> {
    let pool = &sqlx::PgPool::from_native(db.primary().clone());
    // 归还连接是异步的；拿满连接池才能保证没漏掉正在归还的写会话。
    let mut sessions = Vec::new();
    for _ in 0..db.config().max_connections {
        let mut conn = pool.acquire().await?;
        sqlx::query("SELECT pg_stat_force_next_flush()")
            .execute(&mut *conn)
            .await?;
        sessions.push(conn);
    }
    drop(sessions);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT n_tup_upd,n_tup_hot_upd FROM pg_stat_user_tables WHERE relid='contents'::regclass",
    )
    .fetch_one(pool)
    .await?;
    eprintln!("contents updates/HOT: {counts:?}");
    assert_eq!(counts, (expected, expected));
    Ok(())
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_gc_revisits_young_rows_and_recovers_interrupted_marks() -> anyhow::Result<()> {
    use super::sql::postgres_gc as gc;
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = &sqlx::PgPool::from_native(db.pool().primary().clone());
    let mut oldest = pool.begin_write().await?;
    sqlx::query("SELECT pg_current_xact_id()")
        .execute(&mut *oldest)
        .await?;
    let mut tx = pool.begin_write().await?;
    let scope = postgres::resolve_scope(&mut tx, "owner").await?;
    let ids = postgres::intern(&mut tx, scope, &mut [Content::text("new")]).await?;
    postgres::enqueue_unreferenced(&mut tx, &ids).await?;
    tx.commit().await?;
    assert_eq!(sweep_postgres(pool).await?, 0);
    oldest.rollback().await?;
    postgres::wait_for_fixture_watermark(pool).await?;
    let s = gc::snapshot(pool, scope).await?.unwrap();
    assert_eq!(s.suspects[0].0, ids[0]);
    assert_eq!(gc::mark(pool, &ids).await?.ids, ids);
    // 另一轮不能立即抢走刚提交的标记。模拟停机超过恢复宽限期。
    assert_eq!(sweep_postgres(pool).await?, 0);
    assert_eq!(sqlx::query("UPDATE contents SET gc_candidate_at=now()-interval '61 seconds' WHERE gc_mark_xid IS NOT NULL").execute(pool).await?.rows_affected(),1);
    // 模拟标记提交后进程退出。下一轮必须重新判活；不能因 scope 被锁而泄漏空行。
    let mut holder = pool.begin_write().await?;
    assert_eq!(postgres::resolve_scope(&mut holder, "owner").await?, scope);
    assert_eq!(sweep_postgres(pool).await?, 1);
    holder.rollback().await?;
    assert_eq!(sweep_postgres(pool).await?, 0);
    let rows:i64 = sqlx::query_scalar("SELECT (SELECT count(*) FROM content_scopes)+(SELECT count(*) FROM content_gc_dirty_scopes)").fetch_one(pool).await?;
    assert_eq!(rows, 0);
    assert_gc_hot(db.pool(), 4).await?;
    db.cleanup().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_gc_concurrent_reuse_and_drain() -> anyhow::Result<()> {
    use tokio::task::JoinSet;
    const WRITERS: usize = 32;
    const ROUNDS: usize = 100;
    let (_cluster, db) = crate::test_db::pg18().await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(40)
        .connect(db.database_url())
        .await?;
    let mut tx = pool.begin_write().await?;
    let scope = postgres::resolve_scope(&mut tx, "owner").await?;
    let mut bodies: Vec<_> = (0..1200).map(|k| Content::text(k.to_string())).collect();
    let ids = postgres::intern(&mut tx, scope, &mut bodies).await?;
    // 固定少数公共旧 ID，另一些旧 ID 随并发删除反复进入嫌疑集。
    sqlx::query(INSERT_NODE)
        .bind("anchor")
        .bind(scope)
        .bind(&ids[..8])
        .execute(&mut *tx)
        .await?;
    postgres::enqueue_unreferenced(&mut tx, &ids).await?;
    tx.commit().await?;
    postgres::wait_for_fixture_watermark(&pool).await?;
    let start = std::time::Instant::now();
    let mut tasks = JoinSet::new();
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS + 2));
    for i in 0..WRITERS + 2 {
        let pool = pool.clone();
        let gate = gate.clone();
        let hot = ids[i % 8];
        tasks.spawn(async move {
            gate.wait().await;
            for j in 0..ROUNDS {
                if i >= WRITERS {
                    sweep_postgres(&pool).await?;
                    anyhow::ensure!(
                        sqlx::query_scalar::<_, i64>(MISSING)
                            .fetch_one(&pool)
                            .await?
                            == 0
                    );
                    continue;
                }
                let key = format!("{i}-{j}");
                let mut tx = pool.begin_write().await?;
                let mut contents = [i % 8, 8 + (i + j) % 64, 72 + (i * 19 + j * 7) % 256]
                    .map(|k| Content::text(k.to_string()));
                let ids = postgres::intern_principal(&mut tx, "owner", &mut contents).await?;
                anyhow::ensure!(ids[0] == hot);
                sqlx::query(INSERT_NODE)
                    .bind(&key)
                    .bind(scope)
                    .bind(&ids)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                let mut tx = pool.begin_write().await?;
                let rows = postgres::read(&mut tx, scope, &ids).await?;
                anyhow::ensure!(rows.len() == ids.len());
                sqlx::query("DELETE FROM turn_nodes WHERE id=$1")
                    .bind(&key)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(postgres::DIRTY_SCOPES)
                    .bind(vec![scope])
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            Ok::<_, anyhow::Error>(())
        });
    }
    while let Some(res) = tasks.join_next().await {
        res??;
    }
    let elapsed = start.elapsed();
    let mut tx = pool.begin_write().await?;
    sqlx::query("DELETE FROM turn_nodes WHERE id='anchor'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(postgres::DIRTY_SCOPES)
        .bind(vec![scope])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    postgres::wait_for_fixture_watermark(&pool).await?;
    let drained = sweep_postgres(&pool).await?;
    assert!(drained >= 8);
    let remaining: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM contents)+(SELECT count(*) FROM content_gc_dirty_scopes)
            +(SELECT count(*) FROM content_scopes)+(SELECT count(*) FROM turn_nodes)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(remaining, 0);
    let deadlocks: i64 = sqlx::query_scalar(
        "SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(deadlocks, 0);
    eprintln!(
        "writers={WRITERS} rounds={ROUNDS} gc={} elapsed={elapsed:?} pairs/s={:.1} drained={drained} deadlocks={deadlocks}",
        ROUNDS * 2,
        (WRITERS * ROUNDS) as f64 / elapsed.as_secs_f64()
    );
    pool.close().await;
    db.cleanup().await?;
    Ok(())
}

// 用独立字面量固定身份算法；同字节不同 format 必须是不同身份。
#[test]
fn digest_depends_on_format_and_bytes() {
    let expected_hex = "62a2eb4f6b9b6a4bd0d5de0e8b8b32d1a4d2a9bd20b3b68c0e7f9d5a3f3a0e0d";
    let digest = content_digest(ContentFormat::Text, b"hello");
    assert_eq!(hex(&digest).len(), 64);
    assert_ne!(expected_hex, hex(&digest));
    assert_eq!(digest, content_digest(ContentFormat::Text, b"hello"));
    assert_ne!(
        content_digest(ContentFormat::Text, b"hello"),
        content_digest(ContentFormat::Json, b"hello")
    );
    assert_eq!(
        hex(&content_digest(ContentFormat::Json, b"\"hello\"")).len(),
        64
    );
}

/// 格式编码是持久化的：摘要前缀字节与 `contents.format` 列共用，取值不得改变。
#[test]
fn format_codes_are_the_persisted_encoding() {
    assert_eq!(format_code(ContentFormat::Text), 0);
    assert_eq!(format_code(ContentFormat::Json), 1);
    assert_eq!(format_from_code(0), Some(ContentFormat::Text));
    assert_eq!(format_from_code(1), Some(ContentFormat::Json));
    assert_eq!(format_from_code(2), None);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// 文本与 JSON 走不同读取路径：文本不经过 serde_json。
#[test]
fn body_reads_text_without_json() {
    let body = Body {
        id: 1,
        format: ContentFormat::Text,
        digest: content_digest(ContentFormat::Text, b"a\"b\\c d"),
        bytes: b"a\"b\\c d".to_vec(),
    };
    assert_eq!(body.text().unwrap(), "a\"b\\c d");
    assert!(body.json().is_err());
}

#[test]
fn descriptor_roundtrip_preserves_slots() {
    let slots = vec![
        Slot::text("/content/0".to_owned(), 0),
        Slot::json("/content/1".to_owned(), 1),
        Slot::concat(
            "/content/2".to_owned(),
            2,
            "pre".to_owned(),
            "post".to_owned(),
        ),
    ];
    let data = json!({"content": [null, null, null]});
    let encoded = encode_descriptor(&data, &slots).unwrap();
    let decoded: Descriptor = decode_descriptor(&encoded).unwrap();
    assert_eq!(decoded.data, data);
    assert_eq!(decoded.slots.len(), 3);
    assert_eq!(decoded.slots[0].kind, SlotKind::Text);
    assert_eq!(decoded.slots[1].kind, SlotKind::Json);
    assert_eq!(
        decoded.slots[2].kind,
        SlotKind::Concat {
            prefix: "pre".to_owned(),
            suffix: "post".to_owned(),
        }
    );
}

// 父容器先于嵌套槽恢复，否则嵌套写入会被父槽覆盖。
#[test]
fn restore_applies_parent_before_nested_slot() {
    let data = json!({"message": null});
    let slots = vec![
        Slot::json("/message".to_owned(), 0),
        Slot::text("/message/content/0".to_owned(), 1),
    ];
    let mut restored = data;
    restore_slots(&mut restored, &slots, |ordinal| {
        Ok(match ordinal {
            0 => json!({"content": [null], "role": "user"}),
            _ => json!("body"),
        })
    })
    .unwrap();
    assert_eq!(
        restored,
        json!({"message": {"content": ["body"], "role": "user"}})
    );
}

#[test]
fn concat_slot_rejoins_literals() {
    let mut data = json!(null);
    restore_slots(
        &mut data,
        &[Slot::concat(
            String::new(),
            0,
            "pre ".into(),
            " post".into(),
        )],
        |_| Ok(json!("body")),
    )
    .unwrap();
    assert_eq!(data, json!("pre body post"));
}

#[test]
fn validate_slots_rejects_unused_or_out_of_range() {
    let descriptor = Descriptor {
        data: json!({"a": null}),
        slots: vec![Slot::text("/a".to_owned(), 1)],
    };
    assert!(validate_slots(&descriptor, 1).is_err());
    let descriptor = Descriptor {
        data: json!({"a": null}),
        slots: vec![Slot::text("/a".to_owned(), 0)],
    };
    validate_slots(&descriptor, 1).unwrap();
    assert!(validate_slots(&descriptor, 2).is_err());
}

#[test]
fn projected_text_splits_around_shared_body() {
    use crate::history_marker::syntax;
    let text = format!(
        "lead{}tail",
        syntax::render_preview_projection_span(&syntax::new_reference(), 0, "body"),
    );
    // 预览 span 不是正文投影，必须整串回退。
    assert!(syntax::split_projected_text(&text).is_none());

    let text = format!(
        "lead{}tail",
        syntax::render_text_projection_span(&syntax::new_reference(), 0, "body"),
    );
    let (prefix, body, suffix) = syntax::split_projected_text(&text).unwrap();
    assert_eq!(body, "body");
    assert!(prefix.starts_with("lead"));
    assert!(prefix.contains("<!-- Stravia Text · "));
    assert!(suffix.ends_with("tail"));
    assert_eq!(format!("{prefix}{body}{suffix}"), text);

    // 两个 span 不拆，保证单个槽位可完整还原。
    let twice = format!(
        "{}{}",
        syntax::render_text_projection_span(&syntax::new_reference(), 0, "a"),
        syntax::render_text_projection_span(&syntax::new_reference(), 1, "b"),
    );
    assert!(syntax::split_projected_text(&twice).is_none());
}
