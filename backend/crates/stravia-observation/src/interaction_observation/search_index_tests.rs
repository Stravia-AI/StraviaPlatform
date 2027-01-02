//! SQLite 与显式配置的 PostgreSQL 共用索引生命周期不变量。

use std::time::Duration;

use serde_json::json;
use sqlx::{PgPool, SqlitePool};

use super::{InteractionObservation, content_refs, store};
use crate::history_recall::index::tests::{insert_pg_user_event, seed_pg_interaction};
use crate::history_recall::index::{index_postgres, index_sqlite, index_sqlite_batch};

#[derive(Clone)]
enum Db {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

struct Fixture {
    db: Db,
    observation: InteractionObservation,
    _directory: tempfile::TempDir,
    isolated: Option<stravia_db::test_harness::IsolatedTestDb>,
}

impl Fixture {
    async fn sqlite() -> anyhow::Result<Self> {
        let pool = crate::test_db::migrated_sqlite_pool().await?;
        Self::new(Db::Sqlite(pool), None).await
    }

    async fn postgres() -> anyhow::Result<Self> {
        let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")
            .expect("set STRAVIA_TEST_POSTGRES_URL to an isolated PostgreSQL test database");
        let (isolated, pool) = crate::test_db::pg18_fixture(&url, 0, 4).await?;
        Self::new(Db::Postgres(pool), Some(isolated)).await
    }

    async fn new(
        db: Db,
        isolated: Option<stravia_db::test_harness::IsolatedTestDb>,
    ) -> anyhow::Result<Self> {
        let directory = tempfile::tempdir()?;
        let (sqlite, postgres) = match &db {
            Db::Sqlite(pool) => (Some(pool.clone()), None),
            Db::Postgres(pool) => (None, Some(pool.clone())),
        };
        let observation = InteractionObservation::new(
            sqlite,
            postgres,
            directory.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            true,
            crate::test_db::noop_generations(),
        )
        .await;
        Ok(Self {
            db,
            observation,
            _directory: directory,
            isolated,
        })
    }

    async fn execute(&self, sql: &'static str) -> anyhow::Result<()> {
        match &self.db {
            Db::Sqlite(pool) => {
                let mut tx = pool.begin_write().await?;
                sqlx::raw_sql(sql).execute(&mut *tx).await?;
                tx.commit().await?;
            }
            Db::Postgres(pool) => {
                sqlx::raw_sql(sql).execute(pool).await?;
            }
        }
        Ok(())
    }

    async fn wait_for_index_fixture(&self) -> anyhow::Result<()> {
        if let Db::Postgres(pool) = &self.db {
            crate::history_recall::index::tests::wait_for_index_fixture(pool).await?;
        }
        Ok(())
    }

    async fn index(&self) -> anyhow::Result<bool> {
        match &self.db {
            Db::Sqlite(pool) => index_sqlite(pool, "i").await,
            Db::Postgres(pool) => index_postgres(pool, "i").await,
        }
    }

    async fn user_event(&self, sequence: i64, text: &str) -> anyhow::Result<()> {
        match &self.db {
            Db::Sqlite(pool) => {
                let mut tx = pool.begin_write().await?;
                let mut content = [content_refs::text_content(text)];
                let ids = content_refs::intern_sqlite(&mut tx, "owner", &mut content).await?;
                sqlx::query("INSERT INTO observation_events(sequence,occurred_at,interaction_id,kind) VALUES ($1,$1,'i','user_input_recorded')")
                    .bind(sequence).execute(&mut *tx).await?;
                sqlx::query("INSERT INTO observation_event_contents(sequence,ordinal,content_id) VALUES ($1,0,$2)")
                    .bind(sequence).bind(ids[0]).execute(&mut *tx).await?;
                tx.commit().await?;
            }
            Db::Postgres(pool) => insert_pg_user_event(pool, "i", sequence, text).await?,
        }
        Ok(())
    }

    async fn tool_event(
        &self,
        sequence: i64,
        kind: &str,
        input: serde_json::Value,
    ) -> anyhow::Result<()> {
        let attrs =
            store::encode_attrs(&json!({"name":"lookup", "input":input, "tool_id":"tool"}))?;
        let sql = "INSERT INTO observation_events(sequence,occurred_at,interaction_id,kind,attrs) VALUES ($1,$1,'i',$2,$3)";
        match &self.db {
            Db::Sqlite(pool) => {
                let mut tx = pool.begin_write().await?;
                sqlx::query(sql)
                    .bind(sequence)
                    .bind(kind)
                    .bind(attrs)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            Db::Postgres(pool) => {
                sqlx::query("INSERT INTO observation_events(partition_day,sequence,occurred_at,interaction_id,kind,attrs) OVERRIDING SYSTEM VALUE VALUES (DATE '1970-01-01',$1,to_timestamp($1::bigint/1000.0),'i',$2,$3)")
                    .bind(sequence)
                    .bind(kind)
                    .bind(attrs)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    async fn segments(&self) -> anyhow::Result<Vec<(i64, i64, i64, i64, i64)>> {
        let sql = "SELECT event_sequence,segment_ordinal,CAST(role_weight AS BIGINT),byte_start,byte_end FROM history_search_segments WHERE interaction_id='i' ORDER BY event_sequence,segment_ordinal";
        Ok(match &self.db {
            Db::Sqlite(pool) => sqlx::query_as(sql).fetch_all(pool).await?,
            Db::Postgres(pool) => sqlx::query_as(sql).fetch_all(pool).await?,
        })
    }

    async fn counts(&self) -> anyhow::Result<(i64, i64)> {
        let sql = "SELECT (SELECT COUNT(*) FROM history_search_segments),(SELECT COUNT(*) FROM history_search_progress)";
        Ok(match &self.db {
            Db::Sqlite(pool) => {
                let counts: (i64, i64) = sqlx::query_as(sql).fetch_one(pool).await?;
                let fts: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM history_search_segments_fts")
                        .fetch_one(pool)
                        .await?;
                assert_eq!(fts, counts.0, "contentless FTS rows track segment rows");
                counts
            }
            Db::Postgres(pool) => sqlx::query_as("SELECT (SELECT COUNT(*) FROM history_search_segments),(SELECT COUNT(*) FROM history_search_interactions)").fetch_one(pool).await?,
        })
    }

    async fn close(self) -> anyhow::Result<()> {
        self.observation.shutdown().await;
        match self.db {
            Db::Sqlite(pool) => pool.close().await,
            Db::Postgres(pool) => pool.close().await,
        }
        if let Some(isolated) = self.isolated {
            isolated.cleanup().await?;
        }
        Ok(())
    }
}

async fn lifecycle(f: &Fixture) -> anyhow::Result<()> {
    let batch = match &f.db {
        Db::Sqlite(_) => {
            f.execute("INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) VALUES ('i','owner','i','run','route','running',0,0,0); INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES ('run','i','responses','route','running',false,0,0)").await?;
            500
        }
        Db::Postgres(pool) => {
            seed_pg_interaction(pool, "i", "run", "running", 0).await?;
            crate::pg18::history_search::BATCH
        }
    };
    // 两个后端都验证单批恰满后还剩一条的边界。
    let last = batch as i64 + 1;
    for sequence in 1..=last {
        f.user_event(sequence, "alpha beta").await?;
    }
    f.execute("UPDATE interaction_observations SET last_event_sequence=(SELECT max(sequence) FROM observation_events) WHERE id='i'")
        .await?;
    f.wait_for_index_fixture().await?;
    assert!(f.index().await?);
    assert_eq!(f.segments().await?.len(), batch);
    assert!(!f.index().await?);
    let incremental = f.segments().await?;
    assert_eq!(incremental.len(), batch + 1);
    assert!(
        incremental
            .iter()
            .enumerate()
            .all(|(i, row)| *row == ((i + 1) as i64, 0, 3, 0, 10))
    );
    assert!(!f.index().await?);
    assert_eq!(f.segments().await?, incremental);
    f.counts().await?;

    // 回看历史的调用不索引工具名或参数。
    f.tool_event(
        last + 1,
        "client_tool_handoff",
        json!({"path":"stravia://history/i"}),
    )
    .await?;
    f.tool_event(
        last + 2,
        "platform_tool_started",
        json!({"path":"stravia://history/i"}),
    )
    .await?;
    f.tool_event(last + 3, "client_tool_handoff", json!({"query":"needle"}))
        .await?;
    f.execute("UPDATE interaction_observations SET status='completed',last_event_sequence=(SELECT max(sequence) FROM observation_events) WHERE id='i'; UPDATE inference_run_observations SET status='completed', client_output_committed=true WHERE id='run'").await?;
    f.wait_for_index_fixture().await?;
    let (left, right) = tokio::join!(f.index(), f.index());
    assert!(!left?);
    assert!(!right?);
    let terminal = f.segments().await?;
    assert_eq!(&terminal[..batch + 1], incremental.as_slice());
    assert!(
        terminal
            .iter()
            .all(|row| row.0 != last + 1 && row.0 != last + 2)
    );
    assert_eq!(
        terminal
            .iter()
            .filter(|row| row.0 == last + 3 && row.2 == 1)
            .count(),
        1
    );
    f.counts().await?;

    // 终结后续写并重建的结果，应与从空索引重建全部已提交事件一致。
    f.user_event(last + 4, "later input").await?;
    f.user_event(last + 5, &"word ".repeat(260)).await?;
    f.execute("UPDATE interaction_observations SET last_event_sequence=(SELECT max(sequence) FROM observation_events) WHERE id='i'")
        .await?;
    f.wait_for_index_fixture().await?;
    assert!(!f.index().await?);
    let extended = f.segments().await?;
    assert!(extended.contains(&(last + 4, 0, 3, 0, 11)));
    assert!(extended.contains(&(last + 5, 0, 3, 0, 1279)));
    assert!(extended.contains(&(last + 5, 1, 3, 1205, 1299)));
    match &f.db {
        Db::Sqlite(_) => {
            f.execute("DELETE FROM history_search_segments; DELETE FROM history_search_progress;")
                .await?
        }
        Db::Postgres(_) => {
            f.execute(
                "DELETE FROM history_search_segments; DELETE FROM history_search_interactions;",
            )
            .await?;
            assert!(f.index().await?);
            assert_eq!(f.segments().await?.len(), batch);
        }
    }
    assert!(!f.index().await?);
    assert_eq!(f.segments().await?, extended);
    f.counts().await?;

    f.observation
        .sweep_history(200_000_000, Duration::from_secs(86_400))
        .await?;
    assert_eq!(f.counts().await?, (0, 0));
    match &f.db {
        Db::Sqlite(_) => f.execute("INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) VALUES ('i','owner','i','run','route','completed',0,0,1); INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) VALUES ('run','i','responses','route','completed',false,0,0,true)").await?,
        Db::Postgres(pool) => seed_pg_interaction(pool,"i","run","completed",1).await?,
    }
    f.user_event(1, "clear this").await?;
    f.wait_for_index_fixture().await?;
    assert!(!f.index().await?);
    assert_eq!(f.counts().await?, (1, 1));
    f.observation.clear_history().await?;
    assert_eq!(f.counts().await?, (0, 0));
    Ok(())
}

#[tokio::test]
async fn sqlite_batch_keeps_segments_and_progress_atomic() -> anyhow::Result<()> {
    let f = Fixture::sqlite().await?;
    let Db::Sqlite(pool) = &f.db else {
        unreachable!()
    };
    f.execute("INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) VALUES ('i','owner','i','run','route','running',0,0,1); INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES ('run','i','responses','route','running',false,0,0)").await?;
    f.user_event(1, "before").await?;
    let batch = [String::from("missing"), String::from("i")];
    index_sqlite_batch(pool, &batch).await?;
    assert_eq!(f.counts().await?, (1, 1));

    f.user_event(2, "after").await?;
    f.execute("UPDATE interaction_observations SET last_event_sequence=2; CREATE TRIGGER fail_progress BEFORE UPDATE ON history_search_progress BEGIN SELECT RAISE(ABORT, 'progress blocked'); END").await?;
    let error = index_sqlite_batch(pool, &batch).await.unwrap_err();
    assert!(error.to_string().contains("progress blocked"));
    assert_eq!(f.counts().await?, (1, 1));
    f.execute("DROP TRIGGER fail_progress").await?;
    index_sqlite_batch(pool, &batch).await?;
    assert_eq!(f.counts().await?, (2, 1));

    // 进度行不存在时，失去检索资格的 Interaction 仍须清除残留的 FTS 段。
    f.execute("DELETE FROM history_search_progress; UPDATE interaction_observations SET principal='anonymous'").await?;
    index_sqlite_batch(pool, &batch).await?;
    assert_eq!(f.counts().await?, (0, 0));
    f.close().await
}

#[tokio::test]
async fn sqlite_terminal_batch_matches_tokens_to_events_and_rechecks_eligibility()
-> anyhow::Result<()> {
    let f = Fixture::sqlite().await?;
    let Db::Sqlite(pool) = &f.db else {
        unreachable!()
    };
    f.execute("INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at,last_event_sequence) VALUES ('i','owner','i','run','route','completed',0,0,2), ('other','owner','other','other-run','route','completed',0,0,3);
        INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at,client_output_committed) VALUES ('run','i','responses','route','completed',false,0,0,true),('other-run','other','responses','route','completed',false,0,0,true)").await?;
    f.user_event(1, &"alpha ".repeat(4200)).await?;
    f.user_event(2, "bravo").await?;
    let ids = [String::from("other"), String::from("i")];
    index_sqlite_batch(pool, &ids).await?;
    let hits: Vec<(i64, i64)> = sqlx::query_as("SELECT s.event_sequence, s.segment_ordinal FROM history_search_segments_fts f JOIN history_search_segments s ON s.id=f.rowid WHERE f.tokens MATCH 'bravo'").fetch_all(pool).await?;
    assert_eq!(hits, [(2, 0)]);
    // 单个交互超过预处理预算后，重建不能截断跨批次的末尾命中。
    f.user_event(3, &format!("{}charlie", "alpha ".repeat(45000)))
        .await?;
    f.execute("UPDATE interaction_observations SET last_event_sequence=3 WHERE id='i'")
        .await?;
    index_sqlite_batch(pool, &ids).await?;
    let hit: (i64,i64) = sqlx::query_as("SELECT s.event_sequence, s.byte_end FROM history_search_segments_fts f JOIN history_search_segments s ON s.id=f.rowid WHERE f.tokens MATCH 'charlie'").fetch_one(pool).await?;
    assert_eq!(hit, (3, 270007));
    f.execute("DELETE FROM observation_events WHERE sequence=3")
        .await?;
    // 首项写入时模拟次项在读快照后失去资格，不能重新发布预处理的词元。
    f.execute("UPDATE interaction_observations SET last_event_sequence=4;
        CREATE TRIGGER revoke_member AFTER UPDATE ON history_search_progress WHEN NEW.interaction_id='other'
        BEGIN UPDATE interaction_observations SET principal='anonymous' WHERE id='i'; END").await?;
    index_sqlite_batch(pool, &ids).await?;
    assert_eq!(f.counts().await?, (0, 1));
    f.close().await
}

#[tokio::test]
async fn sqlite_index_lifecycle() -> anyhow::Result<()> {
    let fixture = Fixture::sqlite().await?;
    lifecycle(&fixture).await?;
    fixture.close().await
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database"]
async fn postgres_index_lifecycle() -> anyhow::Result<()> {
    let fixture = Fixture::postgres().await?;
    lifecycle(&fixture).await?;
    fixture.close().await
}
