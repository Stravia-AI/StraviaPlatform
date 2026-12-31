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
        Self::configured(v18, false)
    }
    fn configured(v18: bool, desktop: bool) -> Result<Self> {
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
            "-F -c listen_addresses='' -k {} {}",
            root.path().display(),
            if desktop { "-c max_connections=16" } else { "" }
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
        assert_eq!(
            report["violations"],
            serde_json::json!({"backend_kind":0,"backend_identity_contract":0,"image_count":1,"input_characters":0,"audio_duration_ms":0})
        );
    }
    if let Some(expected) = failure {
        if expected == "SHA-256 mismatch" {
            assert!(
                msg.contains("expected=")
                    && msg.contains("actual=")
                    && msg.contains("usage_rollups_15m")
            );
        }
        ensure!(
            !output.status.success() && msg.contains(expected),
            "expected {expected}: {msg}"
        );
    } else {
        ensure!(output.status.success(), "{cmd}: {msg}");
        // 0017、0018 分别把两张引用表折叠进归属表，不再独立计入报告。
        let tables = report["tables"].as_object().expect("table summaries");
        assert_eq!(tables.len(), 85);
        for (parent, folded) in [
            ("turn_nodes", "turn_node_contents"),
            ("observation_events", "observation_event_contents"),
        ] {
            assert!(tables.contains_key(parent));
            assert!(!tables.contains_key(folded));
        }
        assert_eq!(
            report["tables"]["provider_model_fingerprints"][0]["summary"]["metrics"]["rows"],
            "2"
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
 INSERT INTO vendor_plugins(vendor_id,version,source,descriptor,digest,revision,data_epoch,installed_at) VALUES ('fixture','1','local','{}','test',173,1,1706745600000);
 INSERT INTO provider_cost_plans(id,provider_id,effective_from,basis,created_at) VALUES ('b','p',1706745601000,'payg','2024-02-01T00:00:01Z'),('a','p',1706745600000,'payg','2024-02-01T00:00:00Z');
 INSERT INTO history_markers(reference,principal,kind,activity,tool_id,call_payload,execution_state,execution_deadline,created_at,updated_at) VALUES ('marker','p','platform','test','tool','{}','completed',1706745600000,1706745600000,1706745600000);
 INSERT INTO reversible_redaction_mappings(reference,principal,secret,created_at,last_detected_at) VALUES ('mapping','p','fixture',1706745600000,1706745600000);
 INSERT INTO turn_node_gc VALUES (31);
 INSERT INTO native_compaction_gc VALUES ('n');
 INSERT INTO history_marker_gc VALUES ('marker');
 INSERT INTO redaction_mapping_gc VALUES ('mapping');
 INSERT INTO vendor_plugin_check_sequence(id,generation) VALUES(1,98) ON CONFLICT(id) DO UPDATE SET generation=98;
 INSERT INTO providers(id,name,protocol,base_url,api_key) VALUES ('p','p','openai','','');
 INSERT INTO provider_models(provider_id,model_id,source_kind,presence,metadata_json) VALUES ('p','m','manual','present','{}'),('p','idle','manual','present','{}');
 INSERT INTO provider_model_fingerprints(provider_id,model_id,updated_at_unix_ms) VALUES ('p','idle',0);
 INSERT INTO provider_model_fingerprints(provider_id,model_id,target_mode,manual_target_id,top_k,min_confidence,reasoning_effort,
    last_run_id,last_checked_at_unix_ms,last_expected_target_id,last_target_match_kind,last_outcome,last_inconclusive_reason,
    last_top1_model_id,last_top1_confidence,last_scores_json,last_samples_json,last_bank_version,last_bank_sha256,revision,updated_at_unix_ms)
 VALUES ('p','m','manual','模型''甲',5,1,'high','run',-1,'模型''甲','manual','mismatch',NULL,
    'other',0.12345678901234567,'[ {\"score\":0.25, \"id\":\"模型\"} ]','[null, {\"n\":9007199254740993}]','v1','digest',9007199254740993,1706745600123);
 INSERT INTO provider_model_allowance_suspensions(provider_id,model_id,observed_at_micros,until_ms) VALUES ('p','m',1706745600000001,1706745601001);
 INSERT INTO provider_allowance_guards(provider_id,allowance_key) VALUES ('p','q');
 INSERT INTO provider_allowance_samples(id,provider_id,allowance_key,sampled_at) VALUES ('sample','p','v1:opaque',1706745600001);
 INSERT INTO provider_allowance_suspensions VALUES ('p',true,'2024-02-01T00:00:00Z','[\"q\"]',1706745900000,1706745600000001);
 INSERT INTO provider_account_holds(provider_id,held,updated_at,evidence_at_micros) VALUES ('p',false,'2024-01-01T00:00:00Z',1706745600000001);
 INSERT INTO vendor_data_recovery VALUES ('p','models');
 INSERT INTO interaction_observations(id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at) VALUES ('i','p','i','r','x','completed',1706745599999,1706745600010),('j','p','j','s','x','completed',1706745600000,1706745600010);
 INSERT INTO history_search_progress VALUES ('i',77,true);
 INSERT INTO observation_events(sequence,interaction_id,occurred_at,kind) VALUES (77,'i',1706745600010,'started'),(78,'i',1706745600011,'started');
";
async fn roundtrip(pg: bool, source: &str) -> Result<()> {
    let target = Cluster::start(true)?;
    let url = target.url();
    command("migrate-v2", pg, source, &url, None)?;
    command("verify-v2", pg, source, &url, None)?;
    let pool = PgPool::connect(&url).await?;
    let migrated: bool = sqlx::query_scalar("SELECT
        (SELECT max(version)=21 FROM _stravia_migrations)
        AND (SELECT prev_checkpoint_pk IS NULL FROM turn_nodes WHERE node_pk=31)
        AND (SELECT octet_length(digest)=32 AND digest<>legacy_digest AND encode(legacy_digest,'hex')='4891f7ef07d4eebbf571a6ac0a12f07be2e983317254cb14355e0388ab278ee1' FROM contents WHERE id=101)
        AND (SELECT count(*)=2 FROM pg_partitioned_table WHERE partrelid IN ('usage_rollups_15m'::regclass,'model_rollups_15m'::regclass))
        AND NOT EXISTS (SELECT dead,retry_at FROM stats_rollup_outbox)")
        .fetch_one(&pool).await?;
    assert!(migrated);
    let ok:bool=sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM pg_partitioned_table WHERE partdefid<>0) AND (SELECT owner_user_id='u' AND cost_custom_nanos=9007199254740993 FROM usage_rollups_15m WHERE scope='api_key') AND (SELECT guarded_allowance_keys=ARRAY['q'] AND vendor_recovery_kinds=ARRAY['models'] FROM providers WHERE id='p') AND NOT EXISTS(SELECT FROM provider_allowance_samples_v2) AND (SELECT count(*)=1 FROM provider_allowance_samples) AND (SELECT partition_day='2024-01-31' FROM observation_events WHERE sequence=77) AND nextval(pg_get_serial_sequence('observation_events','sequence'))=79").fetch_one(&pool).await?;
    assert!(ok);
    let indexed:bool=sqlx::query_scalar("SELECT segment_count=1 AND merged_tokens='abc def'::tsvector AND (SELECT tokens='abc:1 def:2'::tsvector FROM history_search_segments WHERE id=1) FROM history_search_interactions WHERE interaction_id='i'").fetch_one(&pool).await?;
    assert!(indexed);
    let folds:bool=sqlx::query_scalar("SELECT (SELECT count(*)=2 FROM artifact_derivatives) AND (SELECT atomic_checkpoint_id='cp' FROM native_compactions WHERE id='n') AND (SELECT embedding_space_id='space' FROM models WHERE id='route') AND (SELECT change_types=ARRAY['added'] FROM model_changes WHERE id='c') AND (SELECT request_count=45 FROM model_rollups_15m WHERE model_key='r') AND (SELECT encode(payload,'hex')='00ff' AND deleting AND atomic_checkpoint_id='cp' FROM turn_nodes WHERE node_pk=31) AND (SELECT count(*)=2 FROM provider_allowance_suspensions) AND (SELECT extract(epoch FROM evidence_at)*1000000=1706745600000001 FROM provider_account_holds) AND nextval('vendor_plugin_check_seq')=174 AND (SELECT count(*)=3 FROM spend_ledgers) AND (SELECT next_reset_at='2024-02-01T00:00:01Z' FROM spend_ledgers WHERE owner_kind=3)").fetch_one(&pool).await?;
    if !pg {
        let counts: (i64, i64) =
            sqlx::query_as("SELECT count(*),max(cumulative) FROM instance_window_counts")
                .fetch_one(&pool)
                .await?;
        assert_eq!(counts, (1026, 11024));
        // 新增观测行会触发用量汇总。另用一份源和空集群，保留上面财务夹具的精确断言。
        let tmp = tempfile::tempdir()?;
        let snapshot = tmp.path().join("observations.db");
        fs::write(&snapshot, fs::read(source)?)?;
        let extra =
            SqlitePool::connect_with(SqliteConnectOptions::new().filename(&snapshot)).await?;
        sqlx::raw_sql(DIRECT_ROWS).execute(&extra).await?;
        extra.close().await;
        let source = snapshot.to_str().expect("path");
        let direct_cluster = Cluster::start(true)?;
        let url = direct_cluster.url();
        command("migrate-v2", false, source, &url, None)?;
        command("verify-v2", false, source, &url, None)?;
        let pool = PgPool::connect(&url).await?;
        // 逐表污染副本，复核必须先报源列错误，不能落到目标指纹不匹配。
        let dirty = tmp.path().join("dirty.db");
        for (table, column) in [
            ("vendor_atomic_lineages", "boundary_head"),
            ("vendor_atomic_checkpoints", "lease_id"),
            ("prompt_admissions", "controls_digest"),
            ("history_markers", "activity"),
            ("turn_nodes", "id"),
            ("instance_window_counts", "instance_id"),
            ("observation_events", "kind"),
            ("observation_event_contents", "tool_id"),
            ("target_attempt_observations", "target_id"),
            // route_id 还会进入统计桶，改用不参与派生的状态列隔离直传校验。
            ("model_turn_observations", "status"),
            ("observation_tail_sources", "last_unit_hash"),
        ] {
            fs::copy(source, &dirty)?;
            let src =
                SqlitePool::connect_with(SqliteConnectOptions::new().filename(&dirty)).await?;
            let corrupt=match table {
                "observation_events"=>"INSERT INTO observation_events(sequence,interaction_id,occurred_at,kind) VALUES (80,'i',1,CAST(x'80' AS TEXT))".to_owned(),
                "observation_event_contents"=>"INSERT INTO observation_event_contents(sequence,ordinal,content_id,tool_id,is_error) VALUES(76,1,101,CAST(x'80' AS TEXT),1)".to_owned(),
                _=>format!("UPDATE {table} SET {column}=CAST(x'80' AS TEXT)"),
            };
            assert!(
                sqlx::query(sqlx::AssertSqlSafe(corrupt))
                    .execute(&src)
                    .await?
                    .rows_affected()
                    > 0
            );
            src.close().await;
            command(
                "verify-v2",
                false,
                dirty.to_str().expect("path"),
                &url,
                Some(&format!("{table}.{column}: invalid_utf8")),
            )?;
        }
        let direct:bool=sqlx::query_scalar(r#"SELECT (SELECT branched AND extract(epoch FROM created_at)*1000=-1 FROM vendor_atomic_lineages WHERE admission_id='a')
            AND (SELECT atomic_lineage_created AND created_at=TIMESTAMPTZ '2000-01-01 00:00:00Z' AND user_prompt_created_at IS NULL FROM prompt_admissions WHERE id='a')
            AND (SELECT extract(epoch FROM created_at)*1000=1706745599999 FROM vendor_atomic_checkpoints WHERE checkpoint_id='cp')
            AND (SELECT call_payload='{"a":[true,null],"b":9007199254740993}'::jsonb FROM history_markers WHERE reference='marker')
            AND (SELECT partition_day='2024-01-31' AND usage_recorded AND cost_usd_nanos=9007199254740993 FROM target_attempt_observations WHERE id='t')
            AND (SELECT partition_day='2024-01-31' AND finished_at IS NULL FROM model_turn_observations WHERE id='turn')
            AND (SELECT partition_day='2024-01-31' AND content_ids=ARRAY[101::bigint] AND tool_ids=ARRAY['tool'] AND tool_is_errors=ARRAY[true] FROM observation_events WHERE sequence=76)
            AND (SELECT partition_day='2024-01-31' AND extract(epoch FROM expires_at)*1000=1706745600011 FROM observation_tail_sources WHERE run_id='r')
            AND NOT EXISTS(SELECT FROM pg_class WHERE relnamespace=quote_ident(current_schema())::regnamespace AND starts_with(relname,'_stravia_v1_'))"#).fetch_one(&pool).await?;
        assert!(direct);
        pool.close().await;
    }
    assert!(folds);
    let gc:bool=sqlx::query_scalar("SELECT (SELECT gc_candidate_at<=now() FROM contents WHERE id=101)
        AND (SELECT gc_candidate_at<=now() FROM turn_nodes WHERE node_pk=31)
        AND (SELECT gc_candidate_at<=now() FROM native_compactions WHERE id='n')
        AND (SELECT gc_candidate_at<=now() FROM history_markers WHERE reference='marker')
        AND (SELECT gc_candidate_at<=now() FROM reversible_redaction_mappings WHERE reference='mapping')
        AND (SELECT effective_to='2024-02-01T00:00:01Z' FROM provider_cost_plans WHERE id='a')
        AND (SELECT effective_to IS NULL FROM provider_cost_plans WHERE id='b')").fetch_one(&pool).await?;
    assert!(gc);
    let fingerprints: bool = sqlx::query_scalar(
        r#"SELECT (SELECT target_mode='auto' AND top_k=1 AND min_confidence=0 AND reasoning_effort='low'
                    AND last_checked_at IS NULL AND last_scores_json IS NULL AND revision=1 AND updated_at=to_timestamp(0)
                   FROM provider_model_fingerprints WHERE provider_id='p' AND model_id='idle')
           AND (SELECT target_mode='manual' AND manual_target_id='模型''甲' AND top_k=5 AND min_confidence=1
                    AND last_top1_confidence=0.12345678901234567::float8 AND last_inconclusive_reason IS NULL
                    AND last_scores_json='[{"id":"模型","score":0.25}]'::jsonb
                    AND last_samples_json='[null,{"n":9007199254740993}]'::jsonb AND revision=9007199254740993
                    AND extract(epoch FROM last_checked_at)*1000=-1 AND extract(epoch FROM updated_at)*1000=1706745600123
                FROM provider_model_fingerprints WHERE provider_id='p' AND model_id='m')"#,
    )
    .fetch_one(&pool)
    .await?;
    assert!(fingerprints);
    sqlx::query("UPDATE provider_model_fingerprints SET last_samples_json='[]' WHERE provider_id='p' AND model_id='m'")
        .execute(&pool)
        .await?;
    command(
        "verify-v2",
        pg,
        source,
        &url,
        Some("provider_model_fingerprints: row count, aggregate or SHA-256 mismatch"),
    )?;
    sqlx::query(r#"UPDATE provider_model_fingerprints SET last_samples_json='[null,{"n":9007199254740993}]' WHERE provider_id='p' AND model_id='m'"#)
        .execute(&pool)
        .await?;
    sqlx::query("CREATE TABLE _stravia_ee_migrations(version int)")
        .execute(&pool)
        .await?;
    command("verify-v2", pg, source, &url, Some("EE target"))?;
    command("migrate-v2", pg, source, &url, Some("EE target"))?;
    sqlx::query("DROP TABLE _stravia_ee_migrations")
        .execute(&pool)
        .await?;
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
    // 按 try_consume 的快照条件消费尾部及新增事件，不使用 ON CONFLICT 掩盖重复索引。
    let (sequence,xid):(i64,String)=sqlx::query_as("INSERT INTO observation_events(partition_day,interaction_id,occurred_at,kind) VALUES ('2024-01-31','i',now(),'started') RETURNING sequence,commit_xid::text").fetch_one(&pool).await?;
    // 前一 CLI 连接退出时可能仍在回收临时表，待实际安全水位越过这次提交再消费一次。
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT pg_snapshot_xmin(pg_current_snapshot()) > $1::text::xid8",
        )
        .bind(&xid)
        .fetch_one(&pool)
        .await?
        {
            tokio::task::yield_now().await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await??;
    let indexed:Vec<i64>=sqlx::query_scalar("INSERT INTO history_search_segments
       (partition_day,interaction_id,principal,root_id,event_sequence,occurred_at,segment_ordinal,role_weight,byte_start,byte_end,tokens)
       SELECT e.partition_day,e.interaction_id,h.principal,h.root_id,e.sequence,e.occurred_at,0,1,0,3,'new:1'::tsvector
       FROM observation_events e JOIN history_search_interactions h USING(partition_day,interaction_id)
       WHERE e.interaction_id='i' AND e.commit_xid>h.last_commit_xid AND e.commit_xid<pg_snapshot_xmin(pg_current_snapshot())
       ORDER BY e.commit_xid,e.sequence RETURNING event_sequence").fetch_all(&pool).await?;
    assert_eq!(indexed, [78, sequence]);
    pool.close().await;
    Ok(())
}
fn hash(path: &Path) -> Result<Vec<u8>> {
    Ok(Sha256::digest(fs::read(path)?).to_vec())
}
async fn sqlite_fixture(db: &Path) -> Result<SqlitePool> {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(db)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .create_if_missing(true),
    )
    .await?;
    stravia_core::migrations::migrate_sqlite(&pool, None).await?;
    sqlx::raw_sql(FIXTURE).execute(&pool).await?;
    sqlx::raw_sql("INSERT INTO contents(id,scope_id,digest,format,raw_len,body) VALUES (101,17,X'4891f7ef07d4eebbf571a6ac0a12f07be2e983317254cb14355e0388ab278ee1',0,2,X'00ff0000000000020000000000000001'); INSERT INTO content_gc VALUES (101); INSERT INTO turn_node_payloads VALUES (31,X'00FF'); INSERT INTO history_search_segments VALUES (1,'i','p','i',77,0,1,1706745600010,0,7); INSERT INTO history_search_segments_fts(rowid,tokens) VALUES (1,'abc def')").execute(&pool).await?;
    Ok(pool)
}
const DIRECT_ROWS: &str = r#"INSERT INTO vendor_atomic_lineages(principal,admission_id,created_at_ms,branched) VALUES ('p','a',-1,1);
        INSERT INTO prompt_admissions(id,principal,atomic_lineage_created,ordinal,history_count,prefix_digest,controls_digest,created_at_ms,conversation_id,conversation_created_at_ms,logical_turn_id,logical_turn_created_at_ms) VALUES ('a','p',1,0,0,'p','c',946684800000,'c',-1,'l',0);
        UPDATE history_markers SET call_payload='{"b":9007199254740993, "a":[true,null]}' WHERE reference='marker';
        INSERT INTO inference_run_observations(id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at) VALUES ('r','i','openai','x','completed',0,1706745599999,1706745600000);
        INSERT INTO model_turn_observations(id,run_id,interaction_id,route_id,status,started_at,last_event_sequence) VALUES ('turn','r','i','x','completed',1706745600000,77);
        INSERT INTO target_attempt_observations(id,model_turn_id,run_id,interaction_id,target_id,provider_id,provider_name,upstream_model,protocol,status,started_at,last_event_sequence,usage_recorded,cost_usd_nanos) VALUES ('t','turn','r','i','target','p','p','m','openai','completed',1706745600000,77,1,9007199254740993);
        INSERT INTO observation_events(sequence,interaction_id,run_id,occurred_at,kind) VALUES (76,'i','r',1706745600010,'client_tool_result');
        INSERT INTO observation_event_contents(sequence,ordinal,content_id,tool_id,is_error) VALUES(76,0,101,'tool',1);
        INSERT INTO observation_tail_sources(run_id,interaction_id,principal,last_unit_hash,expires_at) VALUES ('r','i','p','hash',1706745600011)"#;

#[tokio::test]
#[ignore = "isolated PG18 binaries"]
async fn sqlite_to_pg18() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("source.db");
    let pool = sqlite_fixture(&db).await?;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1025)
        INSERT INTO instance_window_counts SELECT 'inst',1706745599999+i,9999+i FROM n",
    )
    .execute(&pool)
    .await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await?;
    pool.close().await;
    let snapshot = || -> Result<std::collections::BTreeMap<_, _>> {
        fs::read_dir(root.path())?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.file_name(), hash(&entry.path())?))
            })
            .collect()
    };
    let before = snapshot()?;
    assert_eq!(before.len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&db, fs::Permissions::from_mode(0o444))?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o555))?;
    }
    let result = roundtrip(false, db.to_str().expect("path")).await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600))?;
    }
    result?;
    assert_eq!(before, snapshot()?);
    let source = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&db)).await?;
    sqlx::query("INSERT INTO settings(name,value) VALUES ('wal_test','committed')")
        .execute(&source)
        .await?;
    assert!(fs::metadata(root.path().join("source.db-wal"))?.len() > 0);
    let with_wal = snapshot()?;
    command(
        "migrate-v2",
        false,
        db.to_str().expect("path"),
        "invalid",
        Some("wal_checkpoint(TRUNCATE)"),
    )?;
    assert_eq!(with_wal, snapshot()?);
    sqlx::query("UPDATE provider_cost_plans SET effective_from=1706745600000 WHERE id='b'")
        .execute(&source)
        .await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&source)
        .await?;
    command(
        "migrate-v2",
        false,
        db.to_str().expect("path"),
        "invalid",
        Some("provider_cost_plans: duplicate effective_from"),
    )?;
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
async fn sparse(days: i64, desktop: bool) -> Result<()> {
    let src = Cluster::start(false)?;
    let pool = PgPool::connect(&src.url()).await?;
    stravia_core::migrations::migrate_postgres(&pool, None).await?;
    sqlx::raw_sql(FIXTURE).execute(&pool).await?;
    sqlx::query("INSERT INTO turn_node_payloads VALUES (31,decode('00ff','hex'))")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE interaction_observations SET started_at=1706745599999+$1,last_active_at=1706745599999+$1 WHERE id='j'").bind(days*86400000).execute(&pool).await?;
    let target = Cluster::configured(true, desktop)?;
    let dest = PgPool::connect(&target.url()).await?;
    let locks: i32 = sqlx::query_scalar("SELECT current_setting('max_locks_per_transaction')::int")
        .fetch_one(&dest)
        .await?;
    assert_eq!(locks, 64);
    command("migrate-v2", true, &src.url(), &target.url(), None)?;
    command("verify-v2", true, &src.url(), &target.url(), None)?;
    let historical:i64=sqlx::query_scalar("SELECT count(*) FROM pg_inherits WHERE inhparent='interaction_observations'::regclass AND inhrelid::regclass::text LIKE '%_p2024%'").fetch_one(&dest).await?;
    assert!(historical <= 2, "created empty days: {historical}");
    dest.close().await;
    pool.close().await;
    Ok(())
}
#[tokio::test]
#[ignore = "PG16 + PG18 desktop configuration"]
async fn sparse_desktop() -> Result<()> {
    sparse(90, true).await
}
#[tokio::test]
#[ignore = "PG16 + PG18 default configuration"]
async fn sparse_server() -> Result<()> {
    sparse(365, false).await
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
    sqlx::raw_sql("INSERT INTO contents(id,scope_id,digest,format,raw_len,body) VALUES (101,17,decode('4891f7ef07d4eebbf571a6ac0a12f07be2e983317254cb14355e0388ab278ee1','hex'),0,2,decode('00ff0000000000020000000000000001','hex')); INSERT INTO content_gc VALUES (101); INSERT INTO turn_node_payloads VALUES (31,decode('00ff','hex')); INSERT INTO history_search_segments VALUES (1,'i','p','i',77,0,1,1706745600010,0,7,'abc:1 def:2'); ALTER DATABASE postgres SET default_transaction_read_only=on").execute(&pool).await?;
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
