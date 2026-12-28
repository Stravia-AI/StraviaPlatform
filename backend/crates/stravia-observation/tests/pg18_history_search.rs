use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use sqlx::{PgExecutor, Row};
use stravia_db::{DbPool, test_harness::TemplateDb};
use stravia_observation::{
    interaction_observation::content_refs,
    pg18::{
        history_search::*,
        observations::{ObservationTx, Run},
    },
    storage_codec,
};
use stravia_runtime_contract::principal::PrincipalScope;
use tokio::sync::Notify;

fn query<'a>(principal: &'a str, text: &'a str) -> Search<'a> {
    Search {
        principal,
        query: text,
        active_since: DateTime::UNIX_EPOCH,
        root_id: None,
        exclude_interaction: None,
        limit: 10,
    }
}

fn attrs(text: &str) -> Result<Vec<u8>> {
    storage_codec::encode(serde_json::to_vec(&serde_json::json!({"text": text}))?.into())
}

async fn insert(conn: impl PgExecutor<'_>, key: InteractionKey<'_>, text: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO observation_events (partition_day,interaction_id,occurred_at,kind,attrs)
        VALUES ($1,$2,now(),'user_input_recorded',$3) RETURNING sequence",
    )
    .bind(key.day)
    .bind(key.interaction_id)
    .bind(attrs(text)?)
    .fetch_one(conn)
    .await?)
}

async fn seed(pool: &DbPool, key: InteractionKey<'_>) -> Result<Run> {
    let start = key
        .day
        .and_hms_opt(23, 59, 59)
        .context("midnight")?
        .and_utc();
    let mut tx = ObservationTx::begin(pool).await?;
    let id = key.interaction_id;
    let interaction = tx
        .interaction(id, key.principal, "shared-root", id, "route", start)
        .await?;
    assert_eq!(interaction.partition_day(), key.day);
    let run = tx
        .run(&interaction, id, "responses", "route", start, false)
        .await?;
    tx.commit().await?;
    Ok(run)
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_history_search() -> Result<()> {
    let template = TemplateDb::shared(&[]).await?;
    let db = template.clone_isolated().await?;
    let pool = db.pool();
    let single = DbPool::connect(pool.config().clone().with_max_connections(1)).await?;
    sqlx::raw_sql("SET TIME ZONE 'Asia/Shanghai'; SET synchronous_commit=on;
        ALTER TABLE history_search_interactions ADD CONSTRAINT tier_b CHECK(current_setting('synchronous_commit')='off');
        ALTER TABLE history_search_segments ADD CONSTRAINT tier_b CHECK(current_setting('synchronous_commit')='off')").execute(single.primary()).await?;
    let backend = PgTsvectorSearchBackend::new(single.clone());
    let day = Utc::now().date_naive() - TimeDelta::days(1);
    let a = PrincipalScope::new("tenant:1", "p", Some("a".into()))
        .context("scope")?
        .canonical_storage_key();
    let b = PrincipalScope::new("tenant", "1:p", Some("a".into()))
        .context("scope")?
        .canonical_storage_key();
    let key = InteractionKey {
        principal: &a,
        day,
        interaction_id: "first",
    };
    let other = InteractionKey {
        principal: &b,
        day,
        interaction_id: "second",
    };
    seed(&single, key).await?;
    seed(&single, other).await?;
    out_of_order(pool, &backend, key).await?;
    insert(
        &mut *pool.primary().acquire().await?,
        other,
        "alpha onlyprivate",
    )
    .await?;
    assert_eq!(
        backend
            .index_interaction(InteractionKey {
                principal: &a,
                ..other
            })
            .await?,
        0
    );
    assert_eq!(backend.index_interaction(other).await?, 1);
    for (p, secret, id) in [(&a, "onlyprivate", "first"), (&b, "beta", "second")] {
        assert!(
            backend
                .search_interactions(query(p, secret))
                .await?
                .is_empty()
        );
        let hits = backend.search_interactions(query(p, "alpha")).await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].interaction_id, id);
        assert_eq!(hits[0].partition_day, day);
        assert!(
            backend
                .search_interactions(Search {
                    exclude_interaction: Some(id),
                    ..query(p, "alpha")
                })
                .await?
                .is_empty()
        );
    }
    assert!(
        backend
            .search_interactions(query(&a, "\"alpha beta\""))
            .await?
            .is_empty()
    );
    assert!(
        backend
            .search_interactions(query(" ", "alpha"))
            .await
            .expect_err("empty principal")
            .to_string()
            .contains("principal")
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW synchronous_commit")
            .fetch_one(single.primary())
            .await?,
        "on"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW TIME ZONE")
            .fetch_one(single.primary())
            .await?,
        "Asia/Shanghai"
    );
    let real = InteractionKey {
        principal: "ak_123",
        interaction_id: "real",
        day,
    };
    seed(pool, real).await?;
    normalized_content(pool, db.database_url(), real).await?;
    terminal(pool, &backend, day).await?;
    eligibility(pool, &backend, day).await?;
    bulk_and_truncation(
        pool,
        &backend,
        InteractionKey {
            interaction_id: "large",
            ..key
        },
    )
    .await?;
    gin_plans(pool, &single, &backend, day).await?;
    missing_and_prune(pool, &backend, key).await?;
    single.close().await;
    db.cleanup().await?;
    Ok(())
}

async fn out_of_order(
    pool: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    key: InteractionKey<'_>,
) -> Result<()> {
    // 0005 只影响后续分配；显式复现升级前 CACHE 64 的历史数据，保留乱序回填覆盖。
    sqlx::query("ALTER SEQUENCE observation_events_sequence_seq CACHE 64")
        .execute(pool.primary())
        .await?;
    // B 的连接先取得一块缓存序号，B 虽然后写，序号却小于 A。
    let mut conn_b = pool.primary().acquire().await?;
    insert(&mut *conn_b, key, "旧记录").await?;
    let ready = Notify::new();
    let release = Notify::new();
    let early = async {
        let mut tx_a = pool.primary().begin().await?;
        let seq = insert(&mut *tx_a, key, "alpha").await?;
        ready.notify_one();
        release.notified().await;
        tx_a.commit().await?;
        Ok::<_, anyhow::Error>(seq)
    };
    let late = async {
        use sqlx::Acquire;
        ready.notified().await;
        let mut tx_b = conn_b.begin().await?;
        let seq = insert(&mut *tx_b, key, "beta").await?;
        tx_b.commit().await?;
        assert_eq!(backend.index_interaction(key).await?, 1);
        assert_eq!(
            backend
                .search_interactions(query(key.principal, "旧"))
                .await?
                .len(),
            1
        );
        assert!(
            backend
                .search_interactions(query(key.principal, "beta"))
                .await?
                .is_empty()
        );
        release.notify_one();
        Ok::<_, anyhow::Error>(seq)
    };
    let (a, b) = tokio::try_join!(early, late)?;
    assert!(a > b);
    sqlx::query("ALTER SEQUENCE observation_events_sequence_seq CACHE 1")
        .execute(pool.primary())
        .await?;
    assert_eq!(backend.index_interaction(key).await?, 2);
    assert_eq!(backend.index_interaction(key).await?, 0);
    let hits = backend
        .search_interactions(query(key.principal, "ＡLPHA beta"))
        .await?;
    assert_eq!(hits.len(), 2);
    for (seq, term, len) in [(a, 0, 5), (b, 1, 4)] {
        let hit = hits
            .iter()
            .find(|h| h.event_sequence == seq)
            .context("lost event")?;
        assert_eq!(
            (hit.byte_start, hit.byte_end, hit.segment_ordinal),
            (0, len, 0)
        );
        assert_eq!(hit.terms, [term]);
    }
    Ok(())
}

async fn terminal(
    pool: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    day: NaiveDate,
) -> Result<()> {
    let key = InteractionKey {
        day,
        principal: "owner",
        interaction_id: "closing",
    };
    seed(pool, key).await?;
    insert(pool.primary(), key, "first").await?;
    let mut pending = pool.primary().begin().await?;
    insert(&mut *pending, key, "last").await?;
    sqlx::query("UPDATE interaction_observations SET status='completed' WHERE id='closing'")
        .execute(pool.primary())
        .await?;
    assert_eq!(backend.index_interaction(key).await?, 1);
    let flag =
        "SELECT indexed_terminal FROM history_search_interactions WHERE interaction_id='closing'";
    let premature: bool = sqlx::query_scalar(flag).fetch_one(pool.primary()).await?;
    pending.commit().await?;
    assert_eq!(backend.index_interaction(key).await?, 1);
    assert!(
        sqlx::query_scalar::<_, bool>(flag)
            .fetch_one(pool.primary())
            .await?
    );
    let key = InteractionKey {
        interaction_id: "finished",
        ..key
    };
    let run = seed(pool, key).await?;
    let sequence = insert(pool.primary(), key, "finished").await?;
    assert_eq!(backend.index_interaction(key).await?, 1);
    let mut finish = ObservationTx::begin(pool).await?;
    finish
        .turn(&run, "turn", "route", Utc::now(), sequence)
        .await?;
    finish
        .finish(&run, "turn", "completed", Utc::now(), sequence)
        .await?;
    finish.commit().await?;
    assert_eq!(backend.index_interaction(key).await?, 0);
    let sealed: bool = sqlx::query_scalar(
        "SELECT indexed_terminal FROM history_search_interactions WHERE interaction_id='finished'",
    )
    .fetch_one(pool.primary())
    .await?;
    anyhow::ensure!(
        !premature && sealed,
        "premature={premature} sealed={sealed}"
    );
    let key = InteractionKey {
        interaction_id: "empty",
        ..key
    };
    seed(pool, key).await?;
    sqlx::query("UPDATE interaction_observations SET status='completed' WHERE id='empty'")
        .execute(pool.primary())
        .await?;
    assert_eq!(backend.index_interaction(key).await?, 0);
    assert!(sqlx::query_scalar::<_,bool>("SELECT indexed_terminal AND segment_count=0 FROM history_search_interactions WHERE interaction_id='empty'").fetch_one(pool.primary()).await?);
    Ok(())
}

async fn eligibility(
    pool: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    day: NaiveDate,
) -> Result<()> {
    let key = InteractionKey {
        day,
        principal: "owner",
        interaction_id: "tools",
    };
    seed(pool, key).await?;
    let tool = |text: &str| {
        storage_codec::encode(
            serde_json::to_vec(&serde_json::json!({"name":"lookup","input":text}))?.into(),
        )
    };
    sqlx::query("INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind,attrs) VALUES
        ($1,'tools',now(),'platform_tool_started',$2),($1,'tools',now(),'client_tool_handoff',$3),($1,'tools',now(),'client_tool_handoff',$4)")
        .bind(day).bind(tool("allowed")?).bind(tool("second")?).bind(tool("stravia://history/forbidden")?).execute(pool.primary()).await?;
    assert_eq!(backend.index_interaction(key).await?, 3);
    let search = || query(key.principal, "lookup");
    let hits = backend.search_interactions(search()).await?;
    assert_eq!(hits.len(), 2);
    assert!(hits[0].event_sequence > hits[1].event_sequence);
    assert!(
        backend
            .search_interactions(query(key.principal, "forbidden"))
            .await?
            .is_empty()
    );
    let at = day.and_hms_opt(23, 59, 59).context("date")?.and_utc();
    for scope in [
        Search {
            active_since: at,
            ..search()
        },
        Search {
            root_id: Some("unrelated"),
            ..search()
        },
    ] {
        assert!(backend.search_interactions(scope).await?.is_empty());
    }
    insert(pool.primary(), key, "later").await?;
    for protocol in ["mcp", "cli"] {
        sqlx::query("UPDATE inference_run_observations SET ingress_protocol=$1 WHERE id='tools'")
            .bind(protocol)
            .execute(pool.primary())
            .await?;
        assert_eq!(backend.index_interaction(key).await?, 0);
        assert!(backend.search_interactions(search()).await?.is_empty());
    }
    sqlx::raw_sql("UPDATE inference_run_observations SET ingress_protocol='responses',status='failed',finished_at=now(),terminal_reason='error' WHERE id='tools';
        UPDATE interaction_observations SET status='failed' WHERE id='tools'").execute(pool.primary()).await?;
    assert!(backend.search_interactions(search()).await?.is_empty());
    sqlx::query(
        "UPDATE inference_run_observations SET client_output_committed=true WHERE id='tools'",
    )
    .execute(pool.primary())
    .await?;
    assert_eq!(backend.search_interactions(search()).await?.len(), 2);
    Ok(())
}

async fn normalized_content(pool: &DbPool, url: &str, key: InteractionKey<'_>) -> Result<()> {
    let text = "正文定位";
    let writer = sqlx::PgPool::connect(url).await?;
    let mut conn = writer.acquire().await?;
    let mut tx = conn.begin().await?;
    let ids = content_refs::intern_postgres(
        &mut tx,
        key.principal,
        &mut [
            content_refs::text_content(text),
            content_refs::text_content("onlyprivate"),
        ],
    )
    .await?;
    tx.commit().await?;
    drop(conn);
    writer.close().await;
    let scope: String = sqlx::query_scalar(
        "SELECT principal FROM content_scopes WHERE id=(SELECT scope_id FROM contents WHERE id=$1)",
    )
    .bind(ids[0])
    .fetch_one(pool.primary())
    .await?;
    assert_eq!(scope, "api-key:ak_123");
    // 两个消费者各推进一批，即使从同一旧水位竞争，失利者也必须重读并消费正文批次。
    sqlx::query(
        "INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind)
                 SELECT $1,$2,now(),'meta' FROM generate_series(1,513)",
    )
    .bind(key.day)
    .bind(key.interaction_id)
    .execute(pool.primary())
    .await?;
    let envelope = storage_codec::encode(
        serde_json::to_vec(&stravia_runtime_contract::protocol::ir::AiItem::output_text(""))?
            .into(),
    )?;
    sqlx::query("WITH event AS (INSERT INTO observation_events(partition_day,interaction_id,run_id,occurred_at,kind,complete,item_ordinal,envelope)
            VALUES ($1,$2,$2,now(),'client_visible_content',true,0,$3),($1,$2,$2,now(),'user_input_recorded',NULL,NULL,NULL) RETURNING sequence,kind)
        INSERT INTO observation_event_contents(partition_day,sequence,ordinal,content_id) SELECT $1,sequence,0,CASE WHEN kind='client_visible_content' THEN $4 ELSE $5 END FROM event")
        .bind(key.day).bind(key.interaction_id).bind(envelope).bind(ids[0]).bind(ids[1]).execute(pool.primary()).await?;
    let shared = PgTsvectorSearchBackend::new(pool.clone());
    let (a, b) = tokio::try_join!(shared.index_interaction(key), shared.index_interaction(key))?;
    assert_eq!((a.min(b), a.max(b)), (2, 513));
    assert_eq!(shared.index_interaction(key).await?, 0);
    let hits = shared
        .search_interactions(query(key.principal, "正文定位 onlyprivate"))
        .await?;
    assert_eq!(hits.len(), 2);
    assert!(
        hits.iter()
            .any(|hit| hit.terms == [0] && hit.byte_end == text.len() as i64)
    );
    for (id, owner) in [("foreign", "ak_other"), ("external", key.principal)] {
        let bad = InteractionKey {
            interaction_id: id,
            principal: owner,
            ..key
        };
        seed(pool, bad).await?;
        if id == "external" {
            sqlx::query(
                "UPDATE contents SET storage_kind=1,body=NULL,external_key='offline' WHERE id=$1",
            )
            .bind(ids[0])
            .execute(pool.primary())
            .await?;
        }
        let seq = insert(pool.primary(), bad, "no fallback").await?;
        sqlx::query("INSERT INTO observation_event_contents(partition_day,sequence,ordinal,content_id) VALUES ($1,$2,0,$3)").bind(key.day).bind(seq).bind(ids[0]).execute(pool.primary()).await?;
        let err = shared
            .index_interaction(bad)
            .await
            .expect_err("inaccessible content must not advance progress");
        assert_eq!(err.to_string(), "missing or inaccessible history content");
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM history_search_interactions WHERE interaction_id=$1)"
            )
            .bind(id)
            .fetch_one(pool.primary())
            .await?
        );
    }
    Ok(())
}

async fn bulk_and_truncation(
    pool: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    key: InteractionKey<'_>,
) -> Result<()> {
    seed(pool, key).await?;
    let mut payloads = (0..650)
        .map(|n| {
            attrs(
                &(0..100)
                    .map(|i| format!("unique{n}word{i} "))
                    .collect::<String>(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    payloads.insert(0, attrs(&format!("{}tailword", "大文本 ".repeat(140000)))?);
    for batch in [&payloads[..513], &payloads[513..]] {
        sqlx::query(
            "INSERT INTO observation_events (partition_day,interaction_id,occurred_at,kind,attrs)
        SELECT $1,$2,now(),'user_input_recorded',a FROM unnest($3::bytea[]) a",
        )
        .bind(key.day)
        .bind(key.interaction_id)
        .bind(batch)
        .execute(pool.primary())
        .await?;
    }
    assert_eq!(backend.index_interaction(key).await?, 513);
    let tail = backend
        .search_interactions(query(key.principal, "tailword"))
        .await?;
    assert_eq!(tail.len(), 1);
    assert!(tail[0].byte_start > 65536 && !tail[0].truncated);
    assert_eq!(backend.index_interaction(key).await?, 138);
    assert_eq!(backend.index_interaction(key).await?, 0);
    let (count,size,truncated)=sqlx::query_as::<_,(i32,i32,bool)>("SELECT segment_count,pg_column_size(strip(merged_tokens)),truncated FROM history_search_interactions WHERE interaction_id='large'").fetch_one(pool.primary()).await?;
    assert!(count > 520 && truncated && (900000..1048576).contains(&size));
    Ok(())
}

async fn gin_plans(
    pool: &DbPool,
    single: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    day: NaiveDate,
) -> Result<()> {
    let light = InteractionKey {
        day,
        principal: "light",
        interaction_id: "light1",
    };
    seed(pool, light).await?;
    insert(pool.primary(), light, "common").await?;
    assert_eq!(backend.index_interaction(light).await?, 1);
    let mut tx = pool.primary().begin().await?;
    sqlx::query("SET LOCAL synchronous_commit=off")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO interaction_observations(partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
        SELECT $1,'heavy'||n,'heavy','root','run'||n,'route','running',now(),now() FROM generate_series(1,2500) n").bind(day).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO inference_run_observations(partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
        SELECT partition_day,root_run_id,id,'responses','route','running',false,now(),now() FROM interaction_observations WHERE principal='heavy'").execute(&mut *tx).await?;
    sqlx::query("INSERT INTO history_search_interactions(partition_day,interaction_id,principal,root_id,occurred_at,merged_tokens)
        SELECT partition_day,id,principal,root_id,now(),to_tsvector('simple',id||' other'||id||' common') FROM interaction_observations WHERE principal='heavy'").execute(&mut *tx).await?;
    let inserted=sqlx::query("WITH events AS (INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind,operation_id)
        SELECT partition_day,id,now(),'meta',CASE n WHEN 1 THEN id WHEN 2 THEN 'other'||id ELSE 'common' END FROM interaction_observations CROSS JOIN generate_series(1,40) n WHERE principal='heavy'
        RETURNING partition_day,interaction_id,sequence,operation_id)
        INSERT INTO history_search_segments(partition_day,interaction_id,principal,root_id,occurred_at,event_sequence,segment_ordinal,role_weight,byte_start,byte_end,tokens)
        SELECT partition_day,interaction_id,'heavy','root',now(),sequence,0,1,0,length(operation_id),to_tsvector('simple',operation_id) FROM events").execute(&mut *tx).await?;
    assert_eq!(inserted.rows_affected(), 100000);
    tx.commit().await?;
    let m = pool.partition_maintainer();
    sqlx::raw_sql("CREATE SCHEMA stravia_memory; CREATE TABLE stravia_memory.history_search_segments(day date,tokens tsvector) PARTITION BY RANGE(day);
        CREATE TABLE stravia_memory.shadow PARTITION OF stravia_memory.history_search_segments FOR VALUES FROM ('2020-01-01') TO ('2020-01-02');
        CREATE INDEX ON stravia_memory.shadow USING gin(tokens)").execute(pool.primary()).await?;
    let cleaned = backend.clean_active_pending_lists().await?;
    let mut total = 0;
    for (table, column) in [
        ("history_search_interactions", "merged_tokens"),
        ("history_search_segments", "tokens"),
    ] {
        let leaves = m.list_leaf_gin_indexes(table).await?;
        total += leaves.len();
        assert!(leaves.iter().all(|name| name.starts_with("public.")));
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("VACUUM ANALYZE {table}")))
            .execute(pool.primary())
            .await?;
        let plan=sqlx::query_scalar::<_,String>(sqlx::AssertSqlSafe(format!("EXPLAIN (ANALYZE,BUFFERS) SELECT interaction_id FROM {table} WHERE partition_day=$1 AND principal='heavy' AND {column} @@ 'heavy42'::tsquery")))
            .bind(day).fetch_all(pool.primary()).await?.join("\n");
        assert!(
            plan.contains("Index Scan")
                && leaves
                    .iter()
                    .any(|idx| plan.contains(idx.trim_start_matches("public."))),
            "{plan}"
        );
    }
    assert!(total >= 2);
    assert_eq!(cleaned, total);
    for _ in 0..150 {
        sqlx::query("INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind) SELECT $1,'heavy2500',now(),'meta' FROM generate_series(1,35)").bind(day).execute(pool.primary()).await?;
    }
    sqlx::raw_sql("VACUUM ANALYZE observation_events")
        .execute(pool.primary())
        .await?;
    sqlx::raw_sql("ANALYZE interaction_observations; ANALYZE inference_run_observations")
        .execute(pool.primary())
        .await?;
    let mut samples = Vec::new();
    for n in 1..=100 {
        let text = format!("heavy{n} otherheavy{n}");
        let start = std::time::Instant::now();
        let hits = backend.search_interactions(query("heavy", &text)).await?;
        samples.push(start.elapsed());
        assert_eq!(hits.len(), 2);
        assert_ne!(hits[0].event_sequence, hits[1].event_sequence);
    }
    samples.sort_unstable();
    eprintln!(
        "100k events, 100 cross-event AND searches: p99={:?}",
        samples[98]
    );
    for _ in 0..8 {
        backend
            .index_interaction(InteractionKey {
                principal: "heavy",
                interaction_id: "heavy42",
                day,
            })
            .await?;
    }
    // 同一个池的单连接上直接解释产品的预处理语句，不复制 SQL 或改变默认规划策略。
    let types = "date,text,text,bigint";
    let consume = explain(single, types, &format!("'{day}','heavy42','0',512")).await?;
    let statement:String=sqlx::query_scalar("SELECT statement FROM pg_prepared_statements WHERE array_to_string(parameter_types,',')=$1 ORDER BY generic_plans+custom_plans DESC LIMIT 1").bind(types).fetch_one(single.primary()).await?;
    let generic = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (GENERIC_PLAN) {statement}"
    )))
    .fetch_all(single.primary())
    .await?
    .into_iter()
    .map(|row| row.try_get::<String, _>(0))
    .collect::<Result<Vec<_>, _>>()?
    .join("\n");
    for plan in [&consume, &generic] {
        assert!(
            plan.contains("interaction_id_sequence_idx")
                && !plan.contains("BitmapAnd")
                && !plan.contains("commit_xid_sequence_idx"),
            "{plan}"
        );
    }
    eprintln!(
        "F3 {}",
        consume
            .lines()
            .filter(|l| l.contains("Index")
                || l.contains("BitmapAnd")
                || l.contains("Execution Time"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let search_types = "text,text,text,text[],timestamp with time zone,text,text,bigint,text[]";
    let common=explain(single,search_types,"'heavy','common & common','common | common',ARRAY['common','common'],'epoch',NULL,NULL,10,ARRAY[]::text[]").await?;
    let rare=explain(single,search_types,"'heavy','heavy42 & otherheavy42','heavy42 | otherheavy42',ARRAY['heavy42','otherheavy42'],'epoch',NULL,NULL,10,ARRAY[]::text[]").await?;
    let light=explain(single,search_types,"'light','common & common','common | common',ARRAY['common','common'],'epoch',NULL,NULL,10,ARRAY[]::text[]").await?;
    for plan in [&common, &rare, &light] {
        assert!(
            !plan.contains("temp ") && !plan.contains("Storage: Disk"),
            "{plan}"
        );
    }
    for plan in [&rare, &light] {
        assert!(
            plan.contains("principal_merged_tokens_idx")
                && plan.lines().any(|l| l.contains("Index Cond:")
                    && l.contains("principal")
                    && l.contains("merged_tokens")),
            "{plan}"
        );
    }
    for (principal, expected) in [("heavy", 380), ("light", 1)] {
        let mut samples = Vec::new();
        for _ in 0..100 {
            let start = std::time::Instant::now();
            let hits = backend
                .search_interactions(query(principal, "common common"))
                .await?;
            samples.push(start.elapsed());
            assert_eq!(hits.len(), expected);
            for hit in hits {
                assert!(hit.interaction_id.starts_with(principal));
            }
        }
        samples.sort_unstable();
        eprintln!(
            "100k events, {principal} common p50={:?} p99={:?}",
            samples[49], samples[98]
        );
    }
    eprintln!(
        "F4 {}",
        common
            .lines()
            .filter(|l| l.contains("temp ")
                || l.contains("Storage:")
                || l.contains("Execution Time"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    Ok(())
}

async fn explain(pool: &DbPool, types: &str, args: &str) -> Result<String> {
    let (name,plans):(String,i64)=sqlx::query_as("SELECT quote_ident(name),generic_plans FROM pg_prepared_statements WHERE array_to_string(parameter_types,',')=$1 ORDER BY generic_plans+custom_plans DESC LIMIT 1").bind(types).fetch_one(pool.primary()).await?;
    eprintln!("generic executions: {plans}");
    Ok(sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE,BUFFERS) EXECUTE {name}({args})"
    )))
    .fetch_all(pool.primary())
    .await?
    .join("\n"))
}

async fn interrupt_detach(pool: &DbPool, parent: &str, day: NaiveDate) -> Result<()> {
    let child = format!("{parent}_p{}", day.format("%Y%m%d"));
    let mut reader = pool.primary().begin().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SELECT 1 FROM {parent} LIMIT 1"
    )))
    .execute(&mut *reader)
    .await?;
    let mut ddl = pool.primary().acquire().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *ddl)
        .await?;
    let detach = async {
        let err = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {parent} DETACH PARTITION {child} CONCURRENTLY"
        )))
        .execute(&mut *ddl)
        .await
        .expect_err("cancel pending detach");
        assert_eq!(
            err.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("57014")
        );
        Ok::<_, anyhow::Error>(())
    };
    let cancel = async {
        let m = pool.partition_maintainer();
        while !m
            .list_pending_detach_partitions(parent)
            .await?
            .contains(&child)
        {
            tokio::task::yield_now().await;
        }
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
                .bind(pid)
                .fetch_one(pool.primary())
                .await?
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::try_join!(detach, cancel)
    })
    .await??;
    reader.commit().await?;
    Ok(())
}

async fn missing_and_prune(
    pool: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    key: InteractionKey<'_>,
) -> Result<()> {
    assert!(
        backend
            .prune_partition(Utc::now().date_naive())
            .await
            .expect_err("active date")
            .to_string()
            .contains("date")
    );
    assert!(
        backend
            .prune_partition(key.day)
            .await
            .expect_err("active source")
            .to_string()
            .contains("source")
    );
    let m = pool.partition_maintainer();
    let suffix = key.day.format("%Y%m%d");
    m.detach_and_drop_partition_concurrently(
        "history_search_segments",
        &format!("history_search_segments_p{suffix}"),
    )
    .await?;
    insert(&mut *pool.primary().acquire().await?, key, "next").await?;
    let err = backend
        .index_interaction(key)
        .await
        .expect_err("missing leaf");
    assert_eq!(
        err.downcast_ref::<MissingPartition>()
            .context("structured 23514")?
            .day,
        key.day
    );
    assert_eq!(
        sqlx::query_scalar::<_, i32>(
            "SELECT segment_count FROM history_search_interactions WHERE interaction_id='first'"
        )
        .fetch_one(pool.primary())
        .await?,
        3
    );
    m.detach_and_drop_partition_concurrently(
        "observation_event_contents",
        &format!("observation_event_contents_p{suffix}"),
    )
    .await?;
    interrupt_detach(pool, "observation_events", key.day).await?;
    let blocked = backend.prune_partition(key.day).await;
    eprintln!("F5 pending source: {blocked:?}");
    assert!(
        blocked
            .expect_err("pruned pending source")
            .to_string()
            .contains("source")
    );
    m.finalize_pending_detach(
        "observation_events",
        &format!("observation_events_p{suffix}"),
    )
    .await?;
    interrupt_detach(pool, "history_search_interactions", key.day).await?;
    backend.prune_partition(key.day).await?;
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NULL")
            .bind(format!("history_search_interactions_p{suffix}"))
            .fetch_one(pool.primary())
            .await?
    );
    assert!(
        !m.list_child_partitions("history_search_interactions")
            .await?
            .contains(&format!("history_search_interactions_p{suffix}"))
    );
    Ok(())
}
