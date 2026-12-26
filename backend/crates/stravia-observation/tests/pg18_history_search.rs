use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use sqlx::PgExecutor;
use stravia_db::{
    DbPool, PartitionMaintainer,
    test_harness::{LocalPg18Cluster, TemplateDb},
};
use stravia_observation::{
    pg18::{history_search::*, observations::ObservationTx},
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

async fn seed(pool: &DbPool, key: InteractionKey<'_>) -> Result<()> {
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
    tx.run(&interaction, id, "responses", "route", start, false)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires private PostgreSQL 18 cluster"]
async fn pg18_history_search() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let template = TemplateDb::get_or_create(cluster.admin_url(), &[]).await?;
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
    normalized_content(pool, other).await?;
    bulk_and_truncation(
        pool,
        &backend,
        InteractionKey {
            interaction_id: "large",
            ..key
        },
    )
    .await?;
    gin_plans(pool, &backend, day).await?;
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

async fn normalized_content(pool: &DbPool, key: InteractionKey<'_>) -> Result<()> {
    let text = "正文定位";
    let digest = stravia_observation::content_store::Content::text(text).digest();
    let body = storage_codec::encode(text.as_bytes().into())?;
    sqlx::query("WITH scope AS (INSERT INTO content_scopes(principal) VALUES ($1) RETURNING id),
        body AS (INSERT INTO contents(scope_id,digest,format,raw_len,body) SELECT id,$2,0,$3,$4 FROM scope RETURNING id),
        event AS (INSERT INTO observation_events(partition_day,interaction_id,run_id,occurred_at,kind,complete,item_ordinal)
            VALUES ($5,$6,$6,now(),'client_visible_content',true,0) RETURNING sequence)
        INSERT INTO observation_event_contents(partition_day,sequence,ordinal,content_id) SELECT $5,sequence,0,id FROM body,event")
        .bind(key.principal).bind(digest.as_slice()).bind(text.len() as i64).bind(body).bind(key.day).bind(key.interaction_id).execute(pool.primary()).await?;
    let shared = PgTsvectorSearchBackend::new(pool.clone());
    let (a, b) = tokio::try_join!(shared.index_interaction(key), shared.index_interaction(key))?;
    assert_eq!(a + b, 1);
    let hits = shared
        .search_interactions(query(key.principal, "正文定位 onlyprivate"))
        .await?;
    assert_eq!(hits.len(), 2);
    assert!(
        hits.iter()
            .any(|hit| hit.terms == [0] && hit.byte_end == text.len() as i64)
    );
    Ok(())
}

async fn bulk_and_truncation(
    pool: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    key: InteractionKey<'_>,
) -> Result<()> {
    seed(pool, key).await?;
    let mut payloads = (0..520)
        .map(|n| {
            attrs(
                &(0..200)
                    .map(|i| format!("unique{n}word{i} "))
                    .collect::<String>(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    payloads.push(attrs(&"大文本 ".repeat(140000))?);
    sqlx::query(
        "INSERT INTO observation_events (partition_day,interaction_id,occurred_at,kind,attrs)
        SELECT $1,$2,now(),'user_input_recorded',a FROM unnest($3::bytea[]) a",
    )
    .bind(key.day)
    .bind(key.interaction_id)
    .bind(payloads)
    .execute(pool.primary())
    .await?;
    assert_eq!(backend.index_interaction(key).await?, 521);
    assert_eq!(backend.index_interaction(key).await?, 0);
    let (count,size,truncated)=sqlx::query_as::<_,(i32,i32,bool)>("SELECT segment_count,pg_column_size(strip(merged_tokens)),truncated FROM history_search_interactions WHERE interaction_id='large'").fetch_one(pool.primary()).await?;
    assert!(count > 520 && truncated && (900000..1048576).contains(&size));
    Ok(())
}

async fn gin_plans(
    pool: &DbPool,
    backend: &dyn HistorySearchIndexBackend,
    day: NaiveDate,
) -> Result<()> {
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
        SELECT partition_day,id,now(),'user_input_recorded',CASE n WHEN 1 THEN id WHEN 2 THEN 'other'||id ELSE 'common' END FROM interaction_observations CROSS JOIN generate_series(1,40) n WHERE principal='heavy'
        RETURNING partition_day,interaction_id,sequence,operation_id)
        INSERT INTO history_search_segments(partition_day,interaction_id,principal,root_id,occurred_at,event_sequence,segment_ordinal,role_weight,byte_start,byte_end,tokens)
        SELECT partition_day,interaction_id,'heavy','root',now(),sequence,0,1,0,length(operation_id),to_tsvector('simple',operation_id) FROM events").execute(&mut *tx).await?;
    assert_eq!(inserted.rows_affected(), 100000);
    tx.commit().await?;
    let m = PartitionMaintainer::new(pool.direct().clone());
    let cleaned = backend.clean_active_pending_lists().await?;
    let mut total = 0;
    for (table, column) in [
        ("history_search_interactions", "merged_tokens"),
        ("history_search_segments", "tokens"),
    ] {
        let leaves = m.list_leaf_gin_indexes(table).await?;
        total += leaves.len();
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
    let m = PartitionMaintainer::new(pool.direct().clone());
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
    for parent in ["observation_event_contents", "observation_events"] {
        m.detach_and_drop_partition_concurrently(parent, &format!("{parent}_p{suffix}"))
            .await?;
    }
    backend.prune_partition(key.day).await?;
    assert!(
        !m.list_child_partitions("history_search_interactions")
            .await?
            .contains(&format!("history_search_interactions_p{suffix}"))
    );
    Ok(())
}
