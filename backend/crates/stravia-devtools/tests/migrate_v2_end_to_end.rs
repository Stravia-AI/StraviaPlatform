#![cfg(feature = "full")]
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, SqlitePool, sqlite::SqliteConnectOptions};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

struct Cluster {
    bin: PathBuf,
    root: tempfile::TempDir,
}
impl Cluster {
    fn start(v18: bool) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let bin = if v18 {
            std::env::var_os("STRAVIA_TEST_PG_BIN")
                .expect("set STRAVIA_TEST_PG_BIN")
                .into()
        } else {
            std::env::var_os("STRAVIA_TEST_PG16_BIN")
                .map(PathBuf::from)
                .unwrap_or_default()
        };
        let mut init = Command::new(bin.join("initdb"));
        init.args([
            "-U",
            "postgres",
            "-A",
            "trust",
            "-E",
            "UTF8",
            "--no-locale",
            "-D",
        ])
        .arg(root.path());
        if v18 {
            init.args(["--locale-provider=builtin", "--builtin-locale=C.UTF-8"]);
        }
        ensure!(init.output()?.status.success(), "initdb failed");
        let opts = format!(
            "-F -c listen_addresses='' -k {} -c max_locks_per_transaction=512",
            root.path().display()
        );
        ensure!(
            Command::new(bin.join("pg_ctl"))
                .arg("-D")
                .arg(root.path())
                .arg("-l")
                .arg(root.path().join("server.log"))
                .args(["-o", &opts, "-w", "start"])
                .output()?
                .status
                .success(),
            "pg_ctl failed"
        );
        Ok(Self { root, bin })
    }
    fn url(&self) -> String {
        format!(
            "postgresql://postgres@localhost/postgres?host={}",
            self.root.path().display()
        )
    }
}
impl Drop for Cluster {
    fn drop(&mut self) {
        assert!(
            Command::new(self.bin.join("pg_ctl"))
                .arg("-D")
                .arg(self.root.path())
                .args(["-m", "immediate", "-w", "stop"])
                .output()
                .expect("stop fixture")
                .status
                .success()
        );
    }
}

fn command(cmd: &str, pg: bool, source: &str, target: &str, failure: Option<&str>) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("summary.json");
    let output = Command::new(env!("CARGO_BIN_EXE_stravia-tools"))
        .args([
            cmd,
            if pg {
                "--source-pg-url"
            } else {
                "--source-sqlite"
            },
            source,
            "--target-pg-url",
            target,
            "--report-json",
        ])
        .arg(&path)
        .output()?;
    let msg = String::from_utf8_lossy(&output.stderr);
    let summary = fs::read_to_string(path)?;
    ensure!(
        !msg.contains("sentinel-password")
            && !summary.contains("sentinel-password")
            && !String::from_utf8_lossy(&output.stdout).contains("sentinel-password"),
        "credential leaked"
    );
    let report: serde_json::Value = serde_json::from_str(&summary)?;
    assert_eq!(report["ok"], output.status.success());
    if failure == Some("target_attempt_observations") {
        assert_eq!(report["invalid_rows"], 1);
    }
    if let Some(expected) = failure {
        ensure!(
            !output.status.success() && msg.contains(expected),
            "expected {expected}: {msg}"
        );
    } else {
        ensure!(output.status.success(), "{cmd}: {msg}");
        assert_eq!(
            report["tables"].as_object().expect("table summaries").len(),
            86
        );
        assert_eq!(
            report["tables"]["spend_ledgers"][2]["summary"]["metrics"]["custom"],
            "9007199254740993"
        );
    }
    Ok(())
}
const FIXTURE:&str="
 INSERT INTO instance_window_clock VALUES ('inst',1706745599999);
 INSERT INTO instance_window_counts VALUES ('inst',1706745599999,9999);
 INSERT INTO user_spend(user_id,spend_limit_nanos,spent_custom_nanos,spent_usd_unconverted_nanos,next_reset_at) VALUES ('u',9007199254740995,9007199254740993,1,1706745601);
 INSERT INTO project_spend(project_id,spent_custom_nanos,updated_at) VALUES ('default',101,'2024-01-01T00:00:00Z') ON CONFLICT(project_id) DO UPDATE SET spent_custom_nanos=101;
 INSERT INTO deleted_personal_key_owners VALUES ('deleted','u');
 INSERT INTO stats_usage_buckets(scope,identity,bucket_start,entity_id,label,request_count,cost_custom_nanos,billing_custom_nanos,last_used_at) VALUES ('api_key','deleted',1706745600000,'deleted','label',42,9007199254740993,101,1706745600123);
 INSERT INTO stats_model_breakdown_archive(filter_scope,filter_id,model_kind,bucket_start,provider_id,model_key,label,request_count) VALUES ('project','default','route',1706745600000,'','r','model',42);
 INSERT INTO api_keys(id,token,name) VALUES ('k','fixture','fixture');
 INSERT INTO api_key_spend(api_key_id,spent_custom_nanos,updated_at,reset_policy) VALUES ('k',123,'2024-02-01T00:00:00.123456Z','{}') ON CONFLICT(api_key_id) DO UPDATE SET spent_custom_nanos=123;
 INSERT INTO stats_model_facts VALUES ('turn','t','route',1706745600000,'','r','model',NULL,NULL,NULL,'default',NULL,3,2,1,0,0,0,0,0,0,false);
 INSERT INTO models(id,model_id,purpose) VALUES ('route','route','embedding');
 INSERT INTO worker_text_route_spaces VALUES ('route','space');
 INSERT INTO model_changes(id,provider_id,checked_at,source,record_json) VALUES ('c','p','2024-01-01T00:00:00Z','manual','{}');
 INSERT INTO model_change_items VALUES ('c','name','model','added');
 INSERT INTO content_scopes(id,principal) VALUES (17,'p');
 INSERT INTO turn_nodes(node_pk,id,scope_id,kind,payload_version,created_at) VALUES (31,'node',17,'response',1,1706745599999);
 INSERT INTO turn_node_retention VALUES (31,true);
 INSERT INTO vendor_atomic_checkpoints(principal,checkpoint_id,admission_id,lease_id,created_at_ms) VALUES ('p','cp','a','l',1706745599999);
 INSERT INTO turn_node_atomic_checkpoints VALUES (31,'p','cp');
 INSERT INTO native_compactions(id,principal,operation_id,payload,created_at) VALUES ('n','p','op','{}',1706745599999);
 INSERT INTO native_compaction_atomic_checkpoints(record_id,principal,checkpoint_id) VALUES ('n','p','cp');
 INSERT INTO artifacts(id,principal,mime_type,size,backend_key,state,expires_at,created_at) VALUES ('a','p','text/plain',1,'a','ready',1706745600000,1706745599999),('b','p','text/plain',1,'b','ready',1706745600000,1706745599999);
 INSERT INTO media_derivatives(principal,source_artifact_id,derivative_artifact_id,created_at) VALUES ('p','a','b',1706745599999);
 INSERT INTO audio_transcript_derivatives VALUES ('a','r','hash','p','b',1,1706745599999);
 INSERT INTO vendor_plugin_check_sequence(id,generation) VALUES(1,98) ON CONFLICT(id) DO UPDATE SET generation=98;
 INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','p','openai','','');
 INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','m','manual','present','{}');
 INSERT INTO provider_model_allowance_suspensions(provider_id,model_id,observed_at_micros,until_ms) VALUES ('p','m',1706745600000001,1706745601001);
 INSERT INTO provider_allowance_guards(provider_id,allowance_key) VALUES ('p','q');
 INSERT INTO provider_allowance_samples(id,provider_id,allowance_key,sampled_at) VALUES ('sample','p','v1:opaque',1706745600001);
 INSERT INTO provider_allowance_suspensions VALUES ('p',true,'2024-02-01T00:00:00Z','[\"q\"]',1706745900000,1706745600000001);
 INSERT INTO provider_account_holds(provider_id,held,updated_at,evidence_at_micros) VALUES ('p',false,'2024-01-01T00:00:00Z',1706745600000001);
 INSERT INTO vendor_data_recovery VALUES ('p','models');
 INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at) VALUES ('i','p','i','r','x','completed',1706745599999,1706745600010),('j','p','j','s','x','completed',1706745600000,1706745600010);
 INSERT INTO history_search_progress VALUES ('i',77,true);
 INSERT INTO observation_events(sequence,interaction_id,occurred_at,kind) VALUES (77,'i',1706745600010,'started');
";
async fn roundtrip(pg: bool, source: &str) -> Result<()> {
    let target = Cluster::start(true)?;
    let url = target.url();
    command("migrate-v2", pg, source, &url, None)?;
    command("verify-v2", pg, source, &url, None)?;
    let pool = PgPool::connect(&url).await?;
    let ok:bool=sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM pg_partitioned_table WHERE partdefid<>0) AND (SELECT owner_user_id='u' AND cost_custom_nanos=9007199254740993 FROM usage_rollups_15m WHERE scope='api_key') AND (SELECT guarded_allowance_keys=ARRAY['q'] AND vendor_recovery_kinds=ARRAY['models'] FROM providers WHERE id='p') AND NOT EXISTS(SELECT FROM provider_allowance_samples_v2) AND (SELECT count(*)=1 FROM provider_allowance_samples) AND (SELECT partition_day='2024-01-31' FROM observation_events WHERE sequence=77) AND nextval(pg_get_serial_sequence('observation_events','sequence'))=78").fetch_one(&pool).await?;
    assert!(ok);
    let indexed:bool=sqlx::query_scalar("SELECT segment_count=1 AND merged_tokens='abc def'::tsvector AND (SELECT tokens='abc:1 def:2'::tsvector FROM history_search_segments WHERE id=1) FROM history_search_interactions WHERE interaction_id='i'").fetch_one(&pool).await?;
    assert!(indexed);
    let folds:bool=sqlx::query_scalar("SELECT (SELECT count(*)=2 FROM artifact_derivatives) AND (SELECT atomic_checkpoint_id='cp' FROM native_compactions WHERE id='n') AND (SELECT embedding_space_id='space' FROM models WHERE id='route') AND (SELECT change_types=ARRAY['added'] FROM model_changes WHERE id='c') AND (SELECT request_count=45 FROM model_rollups_15m WHERE model_key='r') AND (SELECT encode(payload,'hex')='00ff' AND deleting AND atomic_checkpoint_id='cp' FROM turn_nodes WHERE node_pk=31) AND (SELECT count(*)=2 FROM provider_allowance_suspensions) AND (SELECT extract(epoch FROM evidence_at)*1000000=1706745600000001 FROM provider_account_holds) AND nextval('vendor_plugin_check_seq')=99 AND (SELECT count(*)=3 FROM spend_ledgers) AND (SELECT next_reset_at='2024-02-01T00:00:01Z' FROM spend_ledgers WHERE owner_kind=3)").fetch_one(&pool).await?;
    assert!(folds);
    sqlx::query("UPDATE usage_rollups_15m SET owner_user_id='wrong' WHERE scope='api_key'")
        .execute(&pool)
        .await?;
    command("verify-v2", pg, source, &url, Some("SHA-256 mismatch"))?;
    sqlx::query("UPDATE usage_rollups_15m SET owner_user_id='u' WHERE scope='api_key'")
        .execute(&pool)
        .await?;
    command("migrate-v2", pg, source, &url, Some("empty"))?;
    sqlx::query(
        "UPDATE spend_ledgers SET spent_custom_nanos=spent_custom_nanos+1 WHERE owner_kind=3",
    )
    .execute(&pool)
    .await?;
    command("verify-v2", pg, source, &url, Some("spend_ledgers"))?;
    sqlx::raw_sql("UPDATE spend_ledgers SET spent_custom_nanos=spent_custom_nanos-1 WHERE owner_kind=3; DELETE FROM instance_window_counts").execute(&pool).await?;
    command(
        "verify-v2",
        pg,
        source,
        &url,
        Some("instance_window_counts"),
    )?;
    pool.close().await;
    Ok(())
}
fn hash(path: &Path) -> Result<Vec<u8>> {
    Ok(Sha256::digest(fs::read(path)?).to_vec())
}
#[tokio::test]
#[ignore = "isolated PG18 binaries"]
async fn sqlite_to_pg18() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("source.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true),
    )
    .await?;
    stravia_core::migrations::migrate_sqlite(&pool, None).await?;
    sqlx::raw_sql(FIXTURE).execute(&pool).await?;
    sqlx::raw_sql("INSERT INTO turn_node_payloads VALUES (31,X'00FF'); INSERT INTO history_search_segments VALUES (1,'i','p','i',77,0,1,1706745600010,0,7); INSERT INTO history_search_segments_fts(rowid,tokens) VALUES (1,'abc def')").execute(&pool).await?;
    pool.close().await;
    let before = hash(&db)?;
    roundtrip(false, db.to_str().expect("path")).await?;
    assert_eq!(before, hash(&db)?);
    let source = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&db)).await?;
    sqlx::query(
        "DELETE FROM _sqlx_migrations WHERE version=(SELECT max(version) FROM _sqlx_migrations)",
    )
    .execute(&source)
    .await?;
    source.close().await;
    command(
        "migrate-v2",
        false,
        db.to_str().expect("path"),
        "invalid",
        Some("latest v1 binary"),
    )?;
    Ok(())
}
#[tokio::test]
#[ignore = "isolated PG16 and PG18 binaries"]
async fn pg16_to_pg18() -> Result<()> {
    let src = Cluster::start(false)?;
    let url = src.url();
    let pool = PgPool::connect(&url).await?;
    let v: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int/10000")
        .fetch_one(&pool)
        .await?;
    assert_eq!(v, 16);
    stravia_core::migrations::migrate_postgres(&pool, None).await?;
    sqlx::raw_sql(FIXTURE).execute(&pool).await?;
    sqlx::raw_sql("INSERT INTO turn_node_payloads VALUES (31,decode('00ff','hex')); INSERT INTO history_search_segments VALUES (1,'i','p','i',77,0,1,1706745600010,0,7,'abc:1 def:2'); ALTER DATABASE postgres SET default_transaction_read_only=on").execute(&pool).await?;
    roundtrip(true, &url).await?;
    sqlx::raw_sql("ALTER TABLE target_attempt_observations DROP CONSTRAINT target_attempt_observations_image_count_check;
 INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES ('r','i','openai','x','completed',false,1706745599999,1706745600000);
 INSERT INTO model_turn_observations(id,run_id,interaction_id,route_id,status,started_at,last_event_sequence) VALUES ('turn','r','i','x','completed',1706745599999,77);
 INSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,last_event_sequence,image_count) VALUES ('bad','turn','r','i','target','p','p','m','openai','completed',1706745599999,77,-1);
 ALTER TABLE target_attempt_observations ADD CONSTRAINT target_attempt_observations_image_count_check CHECK(image_count>=0) NOT VALID").execute(&pool).await?;
    let target = Cluster::start(true)?;
    command(
        "migrate-v2",
        true,
        &url,
        &target.url(),
        Some("target_attempt_observations"),
    )?;
    let db = PgPool::connect(&target.url()).await?;
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.settings') IS NULL")
            .fetch_one(&db)
            .await?
    );
    db.close().await;
    command(
        "migrate-v2",
        true,
        "postgresql://invalid:sentinel-password@localhost:invalid/db",
        &target.url(),
        Some("source PostgreSQL"),
    )?;
    pool.close().await;
    Ok(())
}
