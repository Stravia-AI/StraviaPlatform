use super::*;
use crate::{Progress, Source};
use sqlx::{Connection, SqliteConnection};
use std::sync::atomic::AtomicBool;
use stravia_db::test_harness::LocalPg18Cluster;

async fn stage(db: &mut Pg, text: &str) -> Result<Vec<Value>> {
    let mut sqlite = SqliteConnection::connect("sqlite::memory:").await?;
    // 生产 ascii tokenizer 会拆开标点；这里让词项实际包含这些字符以覆盖序列化边界。
    sqlx::raw_sql(r#"CREATE TABLE history_search_segments(id INTEGER PRIMARY KEY, interaction_id TEXT);
        INSERT INTO history_search_segments VALUES(41,'interaction');
        CREATE VIRTUAL TABLE history_search_segments_fts USING fts5(tokens, content='', tokenize="ascii tokenchars '\'' :'");"#)
        .execute(&mut sqlite).await?;
    sqlx::query("INSERT INTO history_search_segments_fts(rowid,tokens) VALUES(41,?)")
        .bind(text)
        .execute(&mut sqlite)
        .await?;
    let mut warnings = Vec::new();
    Source::Sqlite(sqlite)
        .stage(
            db,
            "history_search_segments",
            &mut Progress::new(&AtomicBool::new(false), |_| {}),
            &mut warnings,
        )
        .await?;
    Ok(warnings)
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_PG_BIN (PG 18)"]
async fn fts_words_positions_and_vector_limits() -> Result<()> {
    let cluster = LocalPg18Cluster::start()?;
    let mut db = Pg::connect(cluster.admin_url()).await?;
    stage(&mut db, &"a".repeat(2047)).await?;
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT lexeme FROM v1_history_search_segments, LATERAL unnest(tokens::tsvector)"
        )
        .fetch_one(&mut db)
        .await?,
        "a".repeat(2047)
    );
    sqlx::query("DROP TABLE v1_history_search_segments")
        .execute(&mut db)
        .await?;
    let error = stage(&mut db, &"a".repeat(2048)).await.unwrap_err();
    let report = MigrationError::sanitize(error).report();
    assert_eq!(report.details["category"], "token_too_long");
    assert_eq!(report.details["rowid"], 41);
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
    let terms: Vec<(String,Vec<i16>)> = sqlx::query_as("SELECT lexeme, positions FROM v1_history_search_segments, LATERAL unnest(tokens::tsvector) WHERE lexeme NOT LIKE 'w%' OR lexeme='w16384' ORDER BY positions")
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
    sqlx::raw_sql(
        "TRUNCATE v1_history_search_segments;
        INSERT INTO v1_history_search_segments(id, interaction_id, tokens)
        SELECT i::text,'interaction',i::text||repeat('x',2000) FROM generate_series(1,530) i",
    )
    .execute(&mut db)
    .await?;
    let error = vectors(&mut db).await.unwrap_err();
    let report = MigrationError::sanitize(error).report();
    assert_eq!(report.details["category"], "tsvector_too_large");
    assert_eq!(report.details["interaction_id"], "interaction");
    db.close().await?;
    Ok(())
}
