use super::*;
use crate::{Progress, Source};
use sqlx::{Connection, SqliteConnection};
use std::sync::atomic::AtomicBool;
use stravia_db::test_harness::LocalPg18Cluster;

async fn stage(db: &mut Pg, text: &str) -> Result<Vec<Value>> {
    let file = tempfile::NamedTempFile::new()?;
    let mut sqlite = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(file.path()),
    )
    .await?;
    // 生产 ascii tokenizer 会拆开标点；这里让词项实际包含这些字符以覆盖序列化边界。
    sqlx::raw_sql(r#"CREATE TABLE history_search_segments(id INTEGER PRIMARY KEY, interaction_id TEXT);
        INSERT INTO history_search_segments VALUES(41,'interaction'),(42,'interaction');
        CREATE VIRTUAL TABLE history_search_segments_fts USING fts5(tokens, content='', tokenize="ascii tokenchars '\'' :'");"#)
        .execute(&mut sqlite).await?;
    sqlx::query("INSERT INTO history_search_segments_fts(rowid,tokens) VALUES(41,?)")
        .bind(text)
        .execute(&mut sqlite)
        .await?;
    // 用旧实现计算测试预言值，只比较 PG 解析后的词位，不依赖文本词序。
    sqlx::query("CREATE VIRTUAL TABLE temp.vocab USING fts5vocab(main,history_search_segments_fts,instance)").execute(&mut sqlite).await?;
    let reference:String=sqlx::query_scalar("WITH terms AS (
        SELECT term,group_concat(offset+1,',' ORDER BY offset) positions FROM temp.vocab GROUP BY term,doc)
        SELECT group_concat(quote(replace(term,char(92),char(92,92)))||':'||positions,' ') FROM terms").fetch_one(&mut sqlite).await?;
    let mut source = Source::Sqlite(sqlite);
    let mut completions = 0;
    let warnings = source
        .export_fts(
            db,
            crate::Staging::Private,
            &mut Progress::new(&AtomicBool::new(false), |e| {
                if e.total == Some(e.completed) {
                    completions += 1;
                }
            }),
        )
        .await?;
    source
        .stage(
            db,
            "history_search_segments",
            &mut Progress::new(&AtomicBool::new(false), |_| {}),
            crate::Staging::Private,
        )
        .await?;
    assert_eq!(completions, 1);
    let matches:bool=sqlx::query_scalar("SELECT (SELECT pg_typeof(tokens)='tsvector'::regtype AND tokens=$1::tsvector FROM _stravia_v1_history_search_segments WHERE id='41')
        AND (SELECT tokens='' FROM _stravia_v1_history_search_segments WHERE id='42')
        AND (SELECT n=2 AND merged=strip($1::tsvector) FROM _stravia_v1_search_words)").bind(reference).fetch_one(db).await?;
    assert!(matches);
    Ok(warnings)
}

#[tokio::test]
#[ignore = "requires isolated PG18"]
async fn parallel_shards_keep_interactions_and_progress_separate() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let mut sqlite = SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(file.path()),
    )
    .await?;
    sqlx::raw_sql(
        "CREATE TABLE history_search_segments(id INTEGER PRIMARY KEY, interaction_id TEXT);
        WITH RECURSIVE docs(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM docs WHERE id<130)
        INSERT INTO history_search_segments SELECT id,'i'||(id%65) FROM docs;
        CREATE VIRTUAL TABLE history_search_segments_fts USING fts5(tokens, content='');
        INSERT INTO history_search_segments_fts(rowid,tokens)
        SELECT id,interaction_id||' shared shared' FROM history_search_segments;",
    )
    .execute(&mut sqlite)
    .await?;
    let cluster = LocalPg18Cluster::start()?;
    let mut db = Pg::connect(cluster.admin_url()).await?;
    let mut completed = 0;
    let mut source = Source::Sqlite(sqlite);
    let warnings = source
        .export_fts(
            &mut db,
            crate::Staging::Private,
            &mut Progress::new(&AtomicBool::new(false), |e| {
                if e.total.is_some() {
                    assert!(e.completed >= completed);
                    completed = e.completed;
                }
            }),
        )
        .await?;
    source
        .stage(
            &mut db,
            "history_search_segments",
            &mut Progress::new(&AtomicBool::new(false), |_| {}),
            crate::Staging::Private,
        )
        .await?;
    assert_eq!(completed, 130);
    assert!(warnings.is_empty());
    let valid: bool = sqlx::query_scalar("SELECT
        (SELECT count(*)=65 AND bool_and(n=2 AND merged=(interaction_id||' shared')::tsvector) FROM _stravia_v1_search_words)
        AND (SELECT count(*)=130 AND bool_and(tokens=(interaction_id||':1 shared:2,3')::tsvector) FROM _stravia_v1_history_search_segments)")
        .fetch_one(&mut db).await?;
    assert!(valid);
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn fts_words_positions_and_vector_limits() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let mut db = Pg::connect(cluster.admin_url()).await?;
    stage(&mut db, &"a".repeat(2047)).await?;
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT lexeme FROM _stravia_v1_history_search_segments, LATERAL unnest(tokens::tsvector)"
        )
        .fetch_one(&mut db)
        .await?,
        "a".repeat(2047)
    );
    let clear = "DROP VIEW _stravia_v1_history_search_segments;DROP TABLE _stravia_v1_fts_segments,_stravia_v1_search_words,_stravia_v1_segment_meta";
    sqlx::raw_sql(clear).execute(&mut db).await?;
    let error = stage(&mut db, &"a".repeat(2048)).await.unwrap_err();
    let report = MigrationError::sanitize(error).report();
    assert_eq!(report.details["category"], "token_too_long");
    assert_eq!(report.details["rowid"], 41);
    sqlx::query("DROP TABLE _stravia_v1_fts_segments,_stravia_v1_search_words")
        .execute(&mut db)
        .await?;
    stage(&mut db, &"a|".repeat(257)).await?;
    sqlx::raw_sql(clear).execute(&mut db).await?;
    let mut text = String::from(r"a\b|c'd|e f|h:i");
    for i in 5..=16384 {
        use std::fmt::Write;
        write!(text, "|w{i}")?;
    }
    text.push_str(&"|wrepeat".repeat(257));
    let warnings = stage(&mut db, &text).await?;
    assert_eq!(warnings[0]["category"], "position_clamped");
    assert_eq!(warnings[0]["ids"], json!([41]));
    assert_eq!(warnings[1]["category"], "positions_truncated");
    assert_eq!(warnings[1]["ids"], json!([41]));
    let terms: Vec<(String,Vec<i16>)> = sqlx::query_as("SELECT lexeme, positions FROM _stravia_v1_history_search_segments, LATERAL unnest(tokens::tsvector) WHERE lexeme NOT LIKE 'w%' OR lexeme='w16384' ORDER BY positions")
        .fetch_all(&mut db).await?;
    assert_eq!(
        terms,
        [
            (r"a\b".into(), vec![1]),
            ("c'd".into(), vec![2]),
            ("e f".into(), vec![3]),
            ("h:i".into(), vec![4]),
            ("w16384".into(), vec![16383])
        ]
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT n FROM _stravia_v1_search_words")
            .fetch_one(&mut db)
            .await?,
        2
    );
    sqlx::raw_sql(
        "DROP VIEW _stravia_v1_history_search_segments; DROP TABLE _stravia_v1_search_words; CREATE TEMP TABLE _stravia_v1_history_search_segments(id text,interaction_id text,tokens text);
        INSERT INTO _stravia_v1_history_search_segments(id, interaction_id, tokens)
        SELECT i::text,'interaction',i::text||repeat('x',2000) FROM generate_series(1,530) i",
    )
    .execute(&mut db)
    .await?;
    let error = vectors(&mut db, crate::Staging::Private).await.unwrap_err();
    let report = MigrationError::sanitize(error).report();
    assert_eq!(report.details["category"], "tsvector_too_large");
    assert_eq!(report.details["interaction_id"], "interaction");
    db.close().await?;
    Ok(())
}
