// Supplemental storage seams: deterministic timestamps and database-trigger faults cannot
// reliably be driven through the wall-clock HTTP inference boundary. Production queries,
// Observation retention/clear transactions, and both migrated databases remain real.
use crate::interaction_observation::{
    store::{Admission, Admitted, ObservationStore},
    types::{ConfirmedUsage, ForestQuery, RunEvent, RunStart, UsageCoverage},
};
use crate::{
    db::models::{StatsFilter, StatsWindow},
    pricing::{Amount, AttemptAmounts, BillingOutcome, CostBasis},
    storage::{Storage, UsageStatsStore, postgres::PostgresStorage, sqlite::SqliteStorage},
};

mod pg18;

const KEY_SPEND: &str = "SELECT COALESCE(SUM(spent_usd_unconverted_nanos),0)::bigint FROM spend_ledgers WHERE owner_kind=1 AND owner_id='key'";
const QUARTER: i64 = 900_000;
const START: i64 = 1_800_000;
const BATCH: i64 = START + 10 * QUARTER;

// All interpolated SQL values below are test-owned literals, never external input.
enum Database {
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}
impl Database {
    async fn execute(&self, sql: impl Into<String>) -> anyhow::Result<()> {
        let sql = sql.into();
        match self {
            Self::Sqlite(pool) => {
                let mut connection = pool.begin_write().await?;
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(&mut *connection)
                    .await?;
                connection.commit().await?;
            }
            Self::Postgres(pool) => {
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }
    async fn scalar(&self, sql: &'static str) -> anyhow::Result<i64> {
        Ok(match self {
            Self::Sqlite(pool) => sqlx::query_scalar(sql).fetch_one(pool).await?,
            Self::Postgres(pool) => sqlx::query_scalar(sql).fetch_one(pool).await?,
        })
    }
    async fn scalar_with(&self, sql: impl Into<String>) -> anyhow::Result<i64> {
        let sql = sql.into();
        Ok(match self {
            Self::Sqlite(pool) => {
                sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                    .fetch_one(pool)
                    .await?
            }
            Self::Postgres(pool) => {
                sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                    .fetch_one(pool)
                    .await?
            }
        })
    }
    fn observation(&self, directory: &std::path::Path) -> anyhow::Result<ObservationStore> {
        let engine = crate::flight_recorder::FlightRecorderEngine::new(directory.to_path_buf(), 7)?;
        match self {
            Self::Sqlite(pool) => ObservationStore::new(Some(pool.clone()), None, engine),
            Self::Postgres(pool) => ObservationStore::new(None, Some(pool.clone()), engine),
        }
    }
    async fn seed(
        &self,
        id: &str,
        run_at: i64,
        turn_at: i64,
        duration: i64,
        output: i64,
        first: i64,
    ) -> anyhow::Result<()> {
        let finished = turn_at + duration;
        self.execute(format!("INSERT INTO interaction_observations (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at) VALUES ('{id}','owner','key','Test key','{id}','{id}','route','completed',{run_at},{finished});
INSERT INTO inference_run_observations (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence) VALUES ('{id}','{id}','responses','route','completed',false,{run_at},{finished},{finished},0);
INSERT INTO model_turn_observations (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence) VALUES ('{id}','{id}','{id}','route','Test model','key','Test key','completed',{turn_at},{finished},0);
INSERT INTO target_attempt_observations (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,first_token_ms,input_tokens,output_tokens,cache_read_tokens,usage_recorded,last_event_sequence) VALUES ('{id}','{id}','{id}','{id}','target','provider','Provider','upstream','responses','completed',{turn_at},{finished},{duration},{first},12,{output},5,true,0);" )).await
    }
    async fn install_fault(&self, table: &str, event: &str) -> anyhow::Result<()> {
        match self {
            Self::Sqlite(_) => self.execute(format!("CREATE TRIGGER hard_case_fault BEFORE {event} ON {table} BEGIN SELECT RAISE(ABORT,'supplemental summary fault'); END;")).await,
            Self::Postgres(_) => self.execute(format!("CREATE FUNCTION hard_case_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'supplemental summary fault' USING ERRCODE='P0001'; END $$; CREATE TRIGGER hard_case_fault BEFORE {event} ON {table} FOR EACH ROW EXECUTE FUNCTION hard_case_fault();")).await,
        }
    }
    async fn remove_fault(&self, table: &str) -> anyhow::Result<()> {
        match self {
            Self::Sqlite(_) => self.execute("DROP TRIGGER hard_case_fault").await,
            Self::Postgres(_) => {
                self.execute(format!(
                    "DROP TRIGGER hard_case_fault ON {table}; DROP FUNCTION hard_case_fault();"
                ))
                .await
            }
        }
    }
}
fn window(start: i64, end: i64) -> StatsWindow {
    StatsWindow {
        start_at: Some(start),
        end_at: Some(end),
    }
}

async fn purge_expired(observation: &ObservationStore, cutoff: i64) -> anyhow::Result<Vec<String>> {
    let mut removed = Vec::new();
    for _ in 0..1024 {
        let batch = observation.purge_expired_batch(cutoff).await?;
        removed.extend(batch.removed_interactions);
        if !batch.has_more {
            return Ok(removed);
        }
    }
    anyhow::bail!("retention did not finish the bounded fixture")
}

async fn cross_quarter_and_weighted_metrics(
    db: &Database,
    stats: &dyn UsageStatsStore,
) -> anyhow::Result<()> {
    // Request, turn and attempt each start in a different quarter. The model
    // turn includes preparation time; the successful attempt lasts one second.
    db.seed(
        "cross",
        START + QUARTER - 1,
        START + 2 * QUARTER - 1000,
        10000,
        20,
        0,
    )
    .await?;
    db.execute(format!("UPDATE target_attempt_observations SET started_at={},finished_at={},duration_ms=1000 WHERE id='cross'", START + 2 * QUARTER, START + 2 * QUARTER + 1000)).await?;
    let provider_request = stats
        .stats_by_provider(window(START, START + QUARTER))
        .await?;
    assert_eq!(provider_request.len(), 1);
    assert_eq!(provider_request[0].upstream_request_count, 0);
    assert_eq!(provider_request[0].avg_output_tps, None);
    let provider_turn = stats
        .stats_by_provider(window(START + QUARTER, START + 2 * QUARTER))
        .await?;
    assert_eq!(provider_turn.len(), 1);
    // 上游尝试按所属 Model Turn 起点入桶，运行来源不贡献上游计数。
    assert_eq!(provider_turn[0].upstream_request_count, 1);
    assert_eq!(provider_turn[0].avg_output_tps, Some(20.0));
    assert!(
        stats
            .stats_by_provider(window(START + 2 * QUARTER, START + 3 * QUARTER))
            .await?
            .is_empty()
    );
    // Two samples in the next bucket ensure averages cannot be averages of bucket means.
    db.seed(
        "long",
        START + 2 * QUARTER,
        START + 2 * QUARTER,
        9000,
        30,
        900,
    )
    .await?;
    db.seed(
        "short",
        START + 2 * QUARTER + 1,
        START + 2 * QUARTER + 1,
        2000,
        10,
        300,
    )
    .await?;
    assert_weighted_metrics(stats).await
}

async fn assert_weighted_metrics(stats: &dyn UsageStatsStore) -> anyhow::Result<()> {
    let before = stats
        .stats_overview(window(START, START + QUARTER), StatsFilter::All)
        .await?;
    assert_eq!(before.total_requests, 1);
    assert_eq!(before.total_output_tokens, None);
    assert_eq!(before.avg_duration_ms, None);
    let turns = stats
        .stats_overview(
            window(START + QUARTER, START + 3 * QUARTER),
            StatsFilter::All,
        )
        .await?;
    assert_eq!(turns.total_requests, 2);
    assert_eq!(turns.total_input_tokens, Some(21));
    assert_eq!(turns.total_output_tokens, Some(60));
    assert_eq!(turns.avg_duration_ms, Some(7000.0));
    assert_eq!(turns.avg_first_token_ms, Some(400.0));
    assert_eq!(turns.avg_output_tps, Some(5.0));
    let all = window(START, START + 4 * QUARTER);
    let series = stats.stats_series(all, StatsFilter::All, QUARTER).await?;
    assert_eq!(series.len(), 3);
    assert_eq!(
        series
            .iter()
            .map(|point| point.bucket_start)
            .collect::<Vec<_>>(),
        vec![START, START + QUARTER, START + 2 * QUARTER]
    );
    assert_eq!(
        series
            .iter()
            .map(|point| point.request_count)
            .collect::<Vec<_>>(),
        vec![1, 0, 2]
    );
    assert_eq!(
        series
            .iter()
            .map(|point| point.total_output_tokens)
            .collect::<Vec<_>>(),
        vec![None, Some(20), Some(40)]
    );
    assert_eq!(series[1].avg_output_tps, Some(20.0));
    assert!((series[2].avg_output_tps.unwrap() - 40.0 / 11.0).abs() < 1e-12);
    let coarse = stats
        .stats_series(all, StatsFilter::All, 8 * QUARTER)
        .await?;
    assert_eq!(coarse.len(), 1);
    assert_eq!(coarse[0].request_count, 3);
    assert_eq!(coarse[0].total_output_tokens, Some(60));
    assert_eq!(coarse[0].avg_duration_ms, Some(7000.0));
    assert_eq!(coarse[0].avg_first_token_ms, Some(400.0));
    assert_eq!(coarse[0].avg_output_tps, Some(5.0));
    assert_eq!(
        stats.stats_by_model(all, StatsFilter::All).await?[0].avg_duration_ms,
        Some(7000.0)
    );
    assert_eq!(
        stats.stats_by_api_key(all, None).await?[0].total_output_tokens,
        Some(60)
    );
    Ok(())
}

async fn expire_completed(
    db: &Database,
    stats: &dyn UsageStatsStore,
    observation: &ObservationStore,
) -> anyhow::Result<()> {
    let selected = window(START, START + 4 * QUARTER);
    // 清理只由调用方给的截止时间决定，不依赖到期列，也不缩短 TTL 或真实等待。
    db.execute("UPDATE interaction_observations SET status='running' WHERE id='long'; UPDATE inference_run_observations SET status='running',finished_at=NULL WHERE id='long'").await?;
    let cutoff = START + 3 * QUARTER;
    let batch = observation
        .purge_expired_batch(cutoff - 2 * QUARTER)
        .await?;
    assert!(batch.removed_interactions.is_empty());
    assert!(!batch.has_more);
    let mut removed = purge_expired(observation, cutoff).await?;
    removed.sort();
    assert_eq!(removed, vec!["cross", "short"]);
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM interaction_observations WHERE id='long'")
            .await?,
        1
    );
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM target_attempt_observations WHERE id IN ('cross','short')")
            .await?,
        0
    );
    assert_eq!(
        stats
            .stats_overview(selected, StatsFilter::All)
            .await?
            .total_requests,
        3
    );
    assert_eq!(
        stats
            .stats_overview(selected, StatsFilter::All)
            .await?
            .total_output_tokens,
        Some(60)
    );
    assert_eq!(
        stats
            .stats_overview(selected, StatsFilter::All)
            .await?
            .avg_output_tps,
        Some(5.0)
    );
    assert_eq!(
        stats.stats_by_model(selected, StatsFilter::All).await?[0].request_count,
        3
    );
    assert_eq!(
        stats.stats_by_model(selected, StatsFilter::All).await?[0].avg_duration_ms,
        Some(7000.0)
    );
    assert_eq!(
        stats.stats_by_api_key(selected, None).await?[0].total_output_tokens,
        Some(60)
    );
    assert_eq!(
        stats.stats_by_provider(selected).await?[0].upstream_request_count,
        3
    );
    let batch = observation.purge_expired_batch(cutoff).await?;
    assert!(batch.removed_interactions.is_empty());
    assert!(!batch.has_more);
    observation.update_retention(30).await?;
    assert_eq!(
        stats
            .stats_overview(selected, StatsFilter::All)
            .await?
            .total_output_tokens,
        Some(60)
    );

    Ok(())
}

async fn legacy_failed_clear(
    db: &Database,
    stats: &dyn UsageStatsStore,
    observation: &ObservationStore,
) -> anyhow::Result<()> {
    let selected = window(START, START + 4 * QUARTER);
    db.seed("protected", START, START, 1000, 7, 0).await?;
    // A summary write error must roll back the source revision, not commit uncounted usage.
    db.install_fault("stats_usage_buckets", "UPDATE").await?;
    assert!(
        db.execute("UPDATE target_attempt_observations SET output_tokens=99 WHERE id='protected'")
            .await
            .is_err()
    );
    assert_eq!(
        db.scalar("SELECT output_tokens FROM target_attempt_observations WHERE id='protected'")
            .await?,
        7
    );
    assert_eq!(
        stats
            .stats_overview(selected, StatsFilter::All)
            .await?
            .total_output_tokens,
        Some(67)
    );
    db.remove_fault("stats_usage_buckets").await?;
    // 回收和归档同事务：失败不得丢失可修订的贡献，重试也不能重复入账。
    const MODEL_OUTPUT: &str = "SELECT CAST(SUM(output_tokens_sum) AS BIGINT) FROM stats_model_breakdown_buckets WHERE filter_scope='api_key' AND filter_id='key' AND model_kind='route'";
    let before_clear = db.scalar(MODEL_OUTPUT).await?;
    assert_eq!(before_clear, 67);
    db.install_fault("stats_model_breakdown_archive", "INSERT")
        .await?;
    assert!(observation.purge_clear_rows().await.is_err());
    assert_eq!(db.scalar(MODEL_OUTPUT).await?, before_clear);
    db.remove_fault("stats_model_breakdown_archive").await?;
    db.execute("UPDATE target_attempt_observations SET output_tokens=9 WHERE id='protected'")
        .await?;
    assert_eq!(db.scalar(MODEL_OUTPUT).await?, 69);
    db.execute("UPDATE target_attempt_observations SET output_tokens=7 WHERE id='protected'")
        .await?;
    // Checkpoint reclamation is part of the same real clear transaction. Its failure
    // must preserve source facts and expose failure instead of reporting a successful clear.
    db.install_fault("stats_usage_checkpoints", "DELETE")
        .await?;
    assert!(observation.purge_clear_rows().await.is_err());
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM interaction_observations WHERE id='protected'")
            .await?,
        1
    );
    assert_eq!(
        db.scalar("SELECT output_tokens FROM target_attempt_observations WHERE id='protected'")
            .await?,
        7
    );
    assert_eq!(
        stats
            .stats_overview(selected, StatsFilter::All)
            .await?
            .total_output_tokens,
        Some(67)
    );
    db.remove_fault("stats_usage_checkpoints").await?;
    let (removed, counts) = observation.purge_clear_rows().await?;
    assert_eq!(removed, vec!["protected"]);
    assert_eq!(counts.deleted_interactions, 1);
    assert_eq!(db.scalar(MODEL_OUTPUT).await?, before_clear);
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM interaction_observations WHERE id='long'")
            .await?,
        1
    );
    assert_eq!(
        stats
            .stats_overview(selected, StatsFilter::All)
            .await?
            .total_output_tokens,
        Some(67)
    );
    assert_eq!(
        stats
            .stats_overview(StatsWindow::default(), StatsFilter::All)
            .await?
            .total_output_tokens,
        Some(67)
    );
    Ok(())
}

async fn seed_retention_batches(db: &Database) -> anyhow::Result<()> {
    // 两类 owner 均须清完，不能把任一类的耗尽误当作整个清理结束。
    for index in 0..205 {
        db.seed(&format!("batch-{index:04}"), START, START, 1000, 2, 0)
            .await?;
    }
    for id in ["batch-running", "batch-fresh", "batch-waiting"] {
        db.seed(id, START, START, 1000, 2, 0).await?;
    }
    db.execute(
        "UPDATE interaction_observations SET last_active_at=1 WHERE id LIKE 'batch-%';
UPDATE interaction_observations SET status='running' WHERE id='batch-running';
UPDATE interaction_observations SET status='waiting_client' WHERE id='batch-waiting';
UPDATE interaction_observations SET last_active_at=2 WHERE id='batch-fresh';",
    )
    .await?;
    for index in 0..305 {
        db.execute(format!("INSERT INTO rejected_request_observations (id,occurred_at,method,path,ingress_protocol,stage,code,status_code,debug_enabled,last_event_sequence) VALUES ('batch-rejected-{index:04}',1,'POST','/v1/responses','responses','admission','rejected',400,false,0)"))
            .await?;
    }
    Ok(())
}

async fn retention_across_batches(
    db: &Database,
    stats: &dyn UsageStatsStore,
    observation: &ObservationStore,
) -> anyhow::Result<()> {
    let before = stats
        .stats_overview(StatsWindow::default(), StatsFilter::All)
        .await?;
    let mut removed = Vec::new();
    let mut finished = false;
    for _ in 0..1024 {
        let batch = observation.purge_expired_batch(1).await?;
        removed.extend(batch.removed_interactions);
        let after = stats
            .stats_overview(StatsWindow::default(), StatsFilter::All)
            .await?;
        assert_eq!(after.total_requests, before.total_requests);
        assert_eq!(after.total_output_tokens, before.total_output_tokens);
        if !batch.has_more {
            finished = true;
            break;
        }
    }
    assert!(finished, "retention did not finish the bounded fixture");
    assert_eq!(
        db.scalar(
            "SELECT COUNT(*) FROM rejected_request_observations WHERE id LIKE 'batch-rejected-%'"
        )
        .await?,
        0
    );
    removed.sort();
    let mut expected: Vec<_> = (0..205).map(|index| format!("batch-{index:04}")).collect();
    expected.push("batch-waiting".to_owned());
    assert_eq!(removed, expected);
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM interaction_observations WHERE id LIKE 'batch-%'")
            .await?,
        2
    );
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM interaction_observations WHERE id IN ('batch-running','batch-fresh')")
            .await?,
        2
    );
    for sql in [
        "SELECT COUNT(*) FROM inference_run_observations WHERE id LIKE 'batch-%'",
        "SELECT COUNT(*) FROM model_turn_observations WHERE id LIKE 'batch-%'",
        "SELECT COUNT(*) FROM target_attempt_observations WHERE id LIKE 'batch-%'",
    ] {
        assert_eq!(db.scalar(sql).await?, 2);
    }
    Ok(())
}

async fn seed_atomic_retention(db: &Database) -> anyhow::Result<()> {
    db.seed("atomic-retention", START, START, 1000, 11, 0)
        .await?;
    let payload = match db {
        Database::Sqlite(_) => "X'7b7d'",
        Database::Postgres(_) => "decode('7b7d','hex')",
    };
    db.execute(format!(
        "UPDATE interaction_observations SET last_active_at=0 WHERE id='atomic-retention';
INSERT INTO observation_events (sequence,occurred_at,interaction_id,run_id,kind,attrs) VALUES (900000,0,'atomic-retention','atomic-retention','fixture',{payload});
INSERT INTO observation_pending_tools (principal,tool_id,run_id,interaction_id,expires_at) VALUES ('owner','atomic-tool','atomic-retention','atomic-retention',0);
INSERT INTO observation_delivered_markers (principal,marker_reference,run_id,interaction_id,expires_at) VALUES ('owner','abcdefghijklmnopqrstuvwxyzab','atomic-retention','atomic-retention',0);
INSERT INTO observation_tail_sources (run_id,interaction_id,principal,last_unit_hash,expires_at) VALUES ('atomic-retention','atomic-retention','owner','fixture',0);"
    ))
    .await?;
    Ok(())
}

async fn failed_parent_delete_restores_children_and_usage(
    db: &Database,
    stats: &dyn UsageStatsStore,
    observation: &ObservationStore,
) -> anyhow::Result<()> {
    let (tool, marker, pending) = match db {
        Database::Sqlite(_) => (
            "SELECT COUNT(*) FROM observation_pending_tools WHERE interaction_id='atomic-retention'",
            "SELECT COUNT(*) FROM observation_delivered_markers WHERE interaction_id='atomic-retention'",
            "SELECT COUNT(*) FROM stats_usage_checkpoints WHERE source_id='atomic-retention'",
        ),
        Database::Postgres(_) => (
            "SELECT COUNT(*) FROM observation_ephemeral_refs WHERE interaction_id='atomic-retention' AND ref_kind=2",
            "SELECT COUNT(*) FROM observation_ephemeral_refs WHERE interaction_id='atomic-retention' AND ref_kind=1",
            "SELECT COUNT(*) FROM stats_rollup_outbox WHERE source_id='atomic-retention'",
        ),
    };
    let before = stats
        .stats_overview(StatsWindow::default(), StatsFilter::All)
        .await?;
    // 父记录删除失败时，前面显式删除的叶子和统计 checkpoint 必须一起回滚。
    db.install_fault("interaction_observations", "DELETE")
        .await?;
    assert!(observation.purge_expired_batch(1).await.is_err());
    for sql in [
        "SELECT COUNT(*) FROM interaction_observations WHERE id='atomic-retention'",
        "SELECT COUNT(*) FROM inference_run_observations WHERE id='atomic-retention'",
        "SELECT COUNT(*) FROM model_turn_observations WHERE id='atomic-retention'",
        "SELECT COUNT(*) FROM target_attempt_observations WHERE id='atomic-retention'",
        "SELECT COUNT(*) FROM observation_events WHERE interaction_id='atomic-retention'",
        tool,
        marker,
        "SELECT COUNT(*) FROM observation_tail_sources WHERE interaction_id='atomic-retention'",
    ] {
        assert_eq!(db.scalar(sql).await?, 1);
    }
    assert_eq!(
        stats
            .stats_overview(StatsWindow::default(), StatsFilter::All)
            .await?
            .total_output_tokens,
        before.total_output_tokens
    );
    db.remove_fault("interaction_observations").await?;
    assert_eq!(
        purge_expired(observation, 1).await?,
        vec!["atomic-retention"]
    );
    for sql in [
        "SELECT COUNT(*) FROM observation_events WHERE interaction_id='atomic-retention'",
        tool,
        marker,
        "SELECT COUNT(*) FROM observation_tail_sources WHERE interaction_id='atomic-retention'",
        pending,
    ] {
        assert_eq!(db.scalar(sql).await?, 0);
    }
    let after = stats
        .stats_overview(StatsWindow::default(), StatsFilter::All)
        .await?;
    assert_eq!(after.total_requests, before.total_requests);
    assert_eq!(after.total_output_tokens, before.total_output_tokens);
    Ok(())
}

fn confirmed_usage(
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
) -> ConfirmedUsage {
    ConfirmedUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens: None,
        ..Default::default()
    }
}

fn attempt_finished(
    turn: &str,
    attempt: &str,
    usage: Option<ConfirmedUsage>,
    amounts: Option<AttemptAmounts>,
) -> RunEvent {
    RunEvent::TargetAttemptFinished {
        model_turn_id: turn.into(),
        attempt_id: attempt.into(),
        status: "completed".into(),
        status_code: None,
        error_code: None,
        error: None,
        duration_ms: 1000,
        first_token_ms: None,
        usage,
        amounts,
    }
}

fn usage_confirmed(turn: &str, attempt: &str, usage: ConfirmedUsage) -> RunEvent {
    RunEvent::UsageConfirmed {
        model_turn_id: turn.into(),
        attempt_id: attempt.into(),
        usage,
    }
}

fn charged_amounts() -> AttemptAmounts {
    AttemptAmounts {
        cost_basis: CostBasis::Usage,
        cost: Some(Amount {
            usd_nanos: 100,
            custom_nanos: None,
        }),
        billing: Some(BillingOutcome::Charged(Amount {
            usd_nanos: 40,
            custom_nanos: None,
        })),
    }
}

async fn persist_batch(
    observation: &ObservationStore,
    run: &str,
    events: Vec<RunEvent>,
) -> anyhow::Result<()> {
    let batch: Vec<_> = events
        .into_iter()
        .map(|event| (event, None, BATCH))
        .collect();
    observation
        .persist_ordered_run_events(run, run, &batch, &[])
        .await?;
    Ok(())
}

async fn seed_batch_interaction(db: &Database, interaction: &str) -> anyhow::Result<()> {
    db.seed(interaction, BATCH, BATCH, 1000, 20, 0).await?;
    db.execute(format!(
        "UPDATE target_attempt_observations SET status='running', finished_at=NULL, duration_ms=NULL, first_token_ms=NULL, input_tokens=NULL, output_tokens=NULL, cache_read_tokens=NULL, usage_recorded=FALSE WHERE id='{interaction}';
         INSERT INTO target_attempt_observations (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,last_event_sequence) VALUES ('{interaction}-b','{interaction}','{interaction}','{interaction}','target','provider','Provider','upstream','responses','running',{BATCH},0)"
    ))
    .await
}

async fn seed_ordered_batches(db: &Database, stats: &dyn UsageStatsStore) -> anyhow::Result<i64> {
    db.execute("INSERT INTO api_keys (id,token,name) VALUES ('key','sk-test','Test key')")
        .await?;
    let spend_before: i64 = db
        .scalar("SELECT COALESCE(CAST(SUM(spent_usd_unconverted_nanos) AS BIGINT),0) FROM api_key_spend WHERE api_key_id='key'")
        .await?;
    let selected = window(BATCH, BATCH + QUARTER);
    let before = stats.stats_overview(selected, StatsFilter::All).await?;
    assert_eq!(before.total_requests, 0);
    assert_eq!(before.total_input_tokens, None);
    seed_batch_interaction(db, "batch-one").await?;
    seed_batch_interaction(db, "batch-split").await?;
    // 进行中且没有时长、成本或计费金额时，尝试贡献延后；上游请求不能漏记。
    assert_eq!(db.scalar("SELECT COUNT(*) FROM stats_usage_checkpoints WHERE source_kind='attempt' AND source_id='batch-one-b'").await?, 0);
    assert_eq!(db.scalar("SELECT request_count FROM stats_usage_checkpoints WHERE source_kind='run' AND source_id='batch-one' AND scope='provider' AND identity='provider'").await?, 1);

    Ok(spend_before)
}

async fn persist_and_check_revisions(observation: &ObservationStore) -> anyhow::Result<()> {
    // 同一批也保持收到顺序：首个尝试既有提前确认也有迟到修订，第二个在终态之后才收到确认。
    persist_batch(
        observation,
        "batch-one",
        vec![
            usage_confirmed(
                "batch-one",
                "batch-one",
                confirmed_usage(Some(10), Some(7), Some(0), None),
            ),
            attempt_finished(
                "batch-one",
                "batch-one",
                Some(confirmed_usage(Some(10), Some(7), Some(0), None)),
                Some(charged_amounts()),
            ),
            usage_confirmed(
                "batch-one",
                "batch-one",
                confirmed_usage(Some(15), Some(9), None, Some(2)),
            ),
            attempt_finished("batch-one", "batch-one-b", None, None),
            usage_confirmed(
                "batch-one",
                "batch-one-b",
                confirmed_usage(Some(5), Some(3), Some(1), None),
            ),
        ],
    )
    .await?;

    // The same facts across three ordered batches must converge identically and
    // turn the late confirmation into a durable terminal revision.
    persist_batch(
        observation,
        "batch-split",
        vec![
            usage_confirmed(
                "batch-split",
                "batch-split",
                confirmed_usage(Some(10), Some(7), Some(0), None),
            ),
            attempt_finished(
                "batch-split",
                "batch-split",
                Some(confirmed_usage(Some(10), Some(7), Some(0), None)),
                Some(charged_amounts()),
            ),
        ],
    )
    .await?;
    persist_batch(
        observation,
        "batch-split",
        vec![usage_confirmed(
            "batch-split",
            "batch-split",
            confirmed_usage(Some(15), Some(9), None, Some(2)),
        )],
    )
    .await?;
    persist_batch(
        observation,
        "batch-split",
        vec![
            attempt_finished("batch-split", "batch-split-b", None, None),
            usage_confirmed(
                "batch-split",
                "batch-split-b",
                confirmed_usage(Some(5), Some(3), Some(1), None),
            ),
        ],
    )
    .await?;

    let one = observation
        .get_interaction("batch-one", ForestQuery::default())
        .await?
        .unwrap();
    let split = observation
        .get_interaction("batch-split", ForestQuery::default())
        .await?
        .unwrap();
    let expected = ConfirmedUsage {
        // Attempt A: 15 input, 0 cache-read => 15 net. Attempt B: 5 input,
        // 1 cache-read => 4 net. Known zero cache-read must overwrite the seed.
        input_tokens: Some(19),
        output_tokens: Some(12),
        cache_read_tokens: Some(1),
        cache_write_tokens: Some(2),
        reasoning_tokens: None,
        image_count: None,
        input_characters: None,
        audio_duration_ms: None,
        coverage: Some(UsageCoverage {
            attempt_count: 2,
            missing_input_tokens: 0,
            missing_output_tokens: 0,
            missing_cache_read_tokens: 0,
            missing_cache_write_tokens: 1,
            missing_reasoning_tokens: 2,
        }),
    };
    assert_eq!(one.interaction.usage, expected);
    assert_eq!(split.interaction.usage, expected);
    assert_eq!(one.interaction.usage, split.interaction.usage);

    for (detail, id) in [(&one, "batch-one"), (&split, "batch-split")] {
        let revisions: Vec<_> = detail.runs[0]
            .events
            .iter()
            .filter(|event| {
                event.kind == "target_attempt_finished" && event.payload["attempt_id"] == id
            })
            .collect();
        let [original, revised] = revisions.as_slice() else {
            anyhow::bail!("expected original finish and its late revision for {id}");
        };
        assert!(original.sequence < revised.sequence);
        assert_eq!(original.payload["usage"]["input_tokens"], 10);
        assert_eq!(original.payload["usage"]["output_tokens"], 7);
        assert_eq!(revised.payload["usage"]["input_tokens"], 15);
        assert_eq!(revised.payload["usage"]["output_tokens"], 9);
        assert_eq!(revised.payload["usage"]["cache_read_tokens"], 0);
        assert_eq!(revised.payload["usage"]["cache_write_tokens"], 2);
    }

    Ok(())
}

async fn assert_batch_rollup(
    db: &Database,
    stats: &dyn UsageStatsStore,
    spend_before: i64,
) -> anyhow::Result<()> {
    let selected = window(BATCH, BATCH + QUARTER);
    let after = stats.stats_overview(selected, StatsFilter::All).await?;
    assert_eq!(after.total_requests, 2);
    assert_eq!(after.total_input_tokens, Some(38));
    assert_eq!(after.total_output_tokens, Some(24));
    assert_eq!(after.total_cache_read_tokens, Some(2));
    assert_eq!(after.total_cache_write_tokens, Some(4));
    assert_eq!(after.total_reasoning_tokens, None);
    assert_eq!(after.upstream_request_count, 4);
    let (buckets, at, spend) = match db {
        Database::Sqlite(_) => (
            "stats_usage_buckets",
            BATCH.to_string(),
            "SELECT COALESCE(CAST(SUM(spent_usd_unconverted_nanos) AS BIGINT),0) FROM api_key_spend WHERE api_key_id='key'",
        ),
        Database::Postgres(_) => (
            "usage_rollups_15m",
            format!("to_timestamp({BATCH}/1000.0)"),
            KEY_SPEND,
        ),
    };
    let billing: i64 = db
        .scalar_with(format!(
            "SELECT COALESCE(CAST(SUM(billing_usd_unconverted_nanos) AS BIGINT),0) FROM {buckets} WHERE scope='global' AND bucket_start={at}"
        ))
        .await?;
    assert_eq!(billing, 80, "each charged finish contributes once");
    let charged: i64 = db
        .scalar_with(format!(
            "SELECT COALESCE(CAST(SUM(billing_charged_count) AS BIGINT),0) FROM {buckets} WHERE scope='global' AND bucket_start={at}"
        ))
        .await?;
    assert_eq!(charged, 2);
    let cost: i64 = db
        .scalar_with(format!(
            "SELECT COALESCE(CAST(SUM(cost_usd_unconverted_nanos) AS BIGINT),0) FROM {buckets} WHERE scope='global' AND bucket_start={at}"
        ))
        .await?;
    assert_eq!(cost, 200);
    let spend_after: i64 = db.scalar(spend).await?;
    assert_eq!(
        spend_after - spend_before,
        80,
        "usage revisions must not recharge frozen billing"
    );
    Ok(())
}

async fn admit_with_follow_ups(
    observation: &ObservationStore,
    id: &str,
    follow_ups: &[RunEvent],
) -> anyhow::Result<Admitted> {
    let start = RunStart {
        id: id.into(),
        principal: "owner".into(),
        api_key_id: None,
        api_key_name: None,
        route_id: "route".into(),
        model_display_name: None,
        ingress_protocol: "responses".into(),
    };
    observation
        .admit(Admission {
            start: &start,
            metadata: None,
            interaction_id: id,
            generation_root_id: None,
            generation_parent_id: None,
            has_new_user: true,
            ingress_received_at: 0,
            parent_run_id: None,
            parent_interaction_id: None,
            debug_enabled: false,
            inferred_retry: false,
            grouping_reason: "new_root",
            diagnostic_source_run_id: None,
            interrupt_parent: false,
            follow_ups,
            now: 1,
        })
        .await
}

async fn stored_events(
    observation: &ObservationStore,
    run: &str,
) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(observation
        .replay(0)
        .await?
        .into_iter()
        .filter(|event| event.run_id.as_deref() == Some(run))
        .map(|event| (event.sequence, event.kind))
        .collect())
}

/// 准入随附的缺口与尾源诊断和 `run_admitted` 同一次提交、序号连续；
/// 诊断写入故障只丢弃随附事件，准入与它的用量事实照常落库。
async fn admission_follow_ups_commit_with_the_admission(
    db: &Database,
    observation: &ObservationStore,
) -> anyhow::Result<()> {
    let gap = RunEvent::ObservationGap {
        reason: "generation_parent_observation_unavailable".into(),
    };
    let tail = RunEvent::RetainedTailAssociated {
        source_run_id: None,
        source_interaction_id: None,
        status: "no_match".into(),
        matched_units: 0,
        matched_bytes: 0,
        input_start: None,
        candidate_count: 0,
    };
    let admitted =
        admit_with_follow_ups(observation, "follow-ok", &[gap.clone(), tail.clone()]).await?;
    assert!(admitted.follow_up_failure.is_none());
    let published: Vec<_> = std::iter::once(&admitted.event)
        .chain(&admitted.follow_ups)
        .map(|event| (event.sequence, event.kind.clone()))
        .collect();
    let kinds: Vec<_> = published.iter().map(|(_, kind)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "run_admitted",
            "observation_gap",
            "retained_tail_associated"
        ]
    );
    assert!(published.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert_eq!(
        stored_events(observation, "follow-ok").await?,
        published,
        "published and replayed events agree"
    );
    let last = published.last().expect("published events").0;
    for table in ["inference_run_observations", "interaction_observations"] {
        assert_eq!(
            db.scalar_with(format!(
                "SELECT last_event_sequence FROM {table} WHERE id='follow-ok'"
            ))
            .await?,
            last,
            "{table} points at the newest event"
        );
    }
    assert_eq!(
        db.scalar(
            "SELECT CAST(CASE WHEN observation_gap THEN 1 ELSE 0 END AS BIGINT) FROM interaction_observations WHERE id='follow-ok'"
        )
        .await?,
        1
    );

    match db {
        Database::Sqlite(_) => db.execute("CREATE TRIGGER follow_up_fault BEFORE INSERT ON observation_events WHEN NEW.kind='retained_tail_associated' BEGIN SELECT RAISE(ABORT,'diagnostic unavailable'); END;").await?,
        Database::Postgres(_) => db.execute("CREATE FUNCTION follow_up_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'diagnostic unavailable' USING ERRCODE='P0001'; END $$; CREATE TRIGGER follow_up_fault BEFORE INSERT ON observation_events FOR EACH ROW WHEN (NEW.kind='retained_tail_associated') EXECUTE FUNCTION follow_up_fault();").await?,
    }
    let faulted = admit_with_follow_ups(observation, "follow-fault", &[gap, tail]).await;
    match db {
        Database::Sqlite(_) => db.execute("DROP TRIGGER follow_up_fault").await?,
        Database::Postgres(_) => {
            db.execute(
                "DROP TRIGGER follow_up_fault ON observation_events; DROP FUNCTION follow_up_fault();",
            )
            .await?
        }
    }
    let faulted = faulted?;
    assert!(
        faulted.follow_up_failure.is_some(),
        "the diagnostic fault is reported to the caller"
    );
    assert!(faulted.follow_ups.is_empty());
    assert_eq!(
        stored_events(observation, "follow-fault").await?,
        [(faulted.event.sequence, "run_admitted".to_owned())],
        "only the admission survives; its follow-ups roll back together"
    );
    for table in ["inference_run_observations", "interaction_observations"] {
        assert_eq!(
            db.scalar_with(format!(
                "SELECT last_event_sequence FROM {table} WHERE id='follow-fault'"
            ))
            .await?,
            faulted.event.sequence,
            "{table} must not refer to a rolled-back diagnostic"
        );
    }
    assert_eq!(
        db.scalar(
            "SELECT COUNT(*) FROM inference_run_observations WHERE id='follow-fault' AND status='running'"
        )
        .await?,
        1
    );
    Ok(())
}

/// 块标识不是规范 item 标识时写入失败，而不是静默落成 item 0。
async fn malformed_block_id_fails_the_write(
    db: &Database,
    observation: &ObservationStore,
) -> anyhow::Result<()> {
    let batch = [(
        RunEvent::ClientVisibleContent {
            text: "hi".into(),
            parts: Vec::new(),
            block_id: "plain-block".into(),
            item: serde_json::json!({"id": "x", "role": "assistant", "content": "hi"}),
            complete: true,
        },
        None,
        BATCH,
    )];
    let error = observation
        .persist_ordered_run_events("malformed-block", "malformed-block", &batch, &[])
        .await
        .expect_err("a non-canonical block id must not be stored");
    assert!(
        format!("{error:#}").contains("canonical item block id"),
        "{error:#}"
    );
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM observation_events WHERE run_id='malformed-block' AND kind='client_visible_content'")
            .await?,
        0
    );
    Ok(())
}

async fn seed_project_history(db: &Database) -> anyhow::Result<()> {
    // Same key and route in a single time bucket; neither current ownership nor the
    // marginal key/model totals can distinguish these interleaved observations.
    for (id, project, output) in [
        ("alpha-one", "alpha", 19),
        ("beta-one", "beta", 17),
        ("alpha-two", "alpha", 9),
    ] {
        db.execute(format!("INSERT INTO interaction_observations (id,principal,api_key_id,api_key_name,root_id,root_run_id,first_route_id,status,started_at,last_active_at,project_id) VALUES ('{id}','owner','key','Test key','{id}','{id}','route','completed',1800000,1800010,'{project}');
INSERT INTO inference_run_observations (id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,finished_at,last_event_sequence) VALUES ('{id}','{id}','responses','route','completed',false,1800000,1800010,1800010,0);
INSERT INTO model_turn_observations (id,run_id,interaction_id,route_id,model_display_name,api_key_id,api_key_name,status,started_at,finished_at,last_event_sequence,project_id) VALUES ('{id}','{id}','{id}','route','Test model','key','Test key','completed',1800000,1800010,0,'{project}');
INSERT INTO target_attempt_observations (id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,finished_at,duration_ms,input_tokens,output_tokens,cache_read_tokens,usage_recorded,last_event_sequence,project_id,billing_state,billing_usd_nanos) VALUES ('{id}','{id}','{id}','{id}','target','provider','Provider','upstream','responses','completed',1800000,1800010,10,12,{output},5,true,0,'{project}','charged',{output} * 1000);")).await?;
    }
    Ok(())
}

async fn project_key_history(
    stats: &dyn UsageStatsStore,
    observation: &ObservationStore,
) -> anyhow::Result<()> {
    let selected = window(START, START + QUARTER);
    for clear in [false, true] {
        if clear {
            observation.purge_clear_rows().await?;
        }
        for (project, requests, output) in [("alpha", 2, 28), ("beta", 1, 17)] {
            let keys = stats.stats_by_api_key(selected, Some(project)).await?;
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].request_count, requests);
            assert_eq!(keys[0].total_output_tokens, Some(output));
            assert_eq!(keys[0].money.billing_usd_unconverted_nanos, output * 1000);
            let filter = StatsFilter::Projects(vec![project.to_owned()]);
            let overview = stats.stats_overview(selected, filter.clone()).await?;
            assert_eq!(overview.total_requests, requests);
            assert_eq!(overview.money.billing_usd_unconverted_nanos, output * 1000);
            let models = stats.stats_by_model(selected, filter).await?;
            assert_eq!(models.len(), 1);
            assert_eq!(models[0].request_count, requests);
            assert_eq!(models[0].total_output_tokens, Some(output));
        }
        assert!(
            stats
                .stats_by_api_key(selected, Some("empty"))
                .await?
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_durable_usage_hard_cases() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage = SqliteStorage::from_pool(pool.clone());
    let db = Database::Sqlite(pool.clone());
    let observation = db.observation(directory.path())?;
    let result = async {
        cross_quarter_and_weighted_metrics(&db, storage.usage_stats()).await?;
        expire_completed(&db, storage.usage_stats(), &observation).await?;
        legacy_failed_clear(&db, storage.usage_stats(), &observation).await?;
        seed_retention_batches(&db).await?;
        retention_across_batches(&db, storage.usage_stats(), &observation).await?;
        seed_atomic_retention(&db).await?;
        failed_parent_delete_restores_children_and_usage(&db, storage.usage_stats(), &observation)
            .await?;
        let spend = seed_ordered_batches(&db, storage.usage_stats()).await?;
        persist_and_check_revisions(&observation).await?;
        assert_batch_rollup(&db, storage.usage_stats(), spend).await?;
        admission_follow_ups_commit_with_the_admission(&db, &observation).await?;
        db.seed("malformed-block", BATCH, BATCH, 1000, 20, 0)
            .await?;
        malformed_block_id_fails_the_write(&db, &observation).await?;
        seed_project_history(&db).await?;
        project_key_history(storage.usage_stats(), &observation).await
    }
    .await;
    pool.close().await;
    result
}

#[tokio::test]
async fn postgres_durable_usage_hard_cases() -> anyhow::Result<()> {
    let Ok(url) = std::env::var("DB_URL") else {
        eprintln!("skip PostgreSQL durable usage hard cases: DB_URL is not set");
        return Ok(());
    };
    let isolated = crate::test_support::IsolatedPostgresSchema::connect_latest(
        &url,
        "stravia_usage_hard_cases",
        1,
    )
    .await?;
    let isolated_url = isolated.isolated_url()?;
    let schema = isolated.schema().to_owned();
    let result = async {
        // Connect through PostgresStorage to preserve the real storage URL parser contract.
        let storage = PostgresStorage::connect(crate::storage::sql::config::SqlBackendConfig {
            url: isolated_url,
            max_connections: 1,
            min_connections: 0,
            ..Default::default()
        })
        .await?;
        let pool = storage.pool().clone();
        let result = async {
            // Fail before data changes if isolation is ever lost again.
            let current_schema: Option<String> = sqlx::query_scalar("SELECT current_schema()")
                .fetch_one(&pool)
                .await?;
            anyhow::ensure!(
                current_schema.as_deref() == Some(schema.as_str()),
                "PostgreSQL hard-case fixture did not select its isolated schema"
            );
            // 保留原有 URL 解析和隔离校验，并验证 v1 PG 触发器生成的加权历史口径。
            let db = Database::Postgres(pool.clone());
            cross_quarter_and_weighted_metrics(&db, storage.usage_stats()).await?;
            pg18::exercise().await
        }
        .await;
        pool.close().await;
        result
    }
    .await;
    let cleanup = isolated.close().await;
    result?;
    cleanup?;
    Ok(())
}
