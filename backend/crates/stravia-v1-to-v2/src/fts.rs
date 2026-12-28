//! FTS5 的单列 instance 游标按 (term,doc,offset) 排列。只遍历一次，
//! 将同一交互的词位写到同一匿名分片，逐片生成段向量和无位置的交互向量。
use crate::{MigrationError, MigrationStage, Pg, Progress, copy, exec, preflight};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
    io::{BufReader, BufWriter, Read, Seek, Write},
    path::PathBuf,
};
use tokio::sync::mpsc::Sender;
const TABLE: &str = "history_search_segments";
const SHARDS: usize = 32;

enum Event {
    Scan(u64),
    Batch(Vec<u8>, u64),
}
fn quote(out: &mut String, word: &str) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push('\'');
    for c in word.chars() {
        if matches!(c, '\'' | '\\') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
}
#[derive(Default)]
struct Interaction {
    id: String,
    n: i64,
    words: String,
    bytes: usize,
    last_term: u64,
}
impl Interaction {
    fn add(&mut self, term: u64, word: &str) -> Result<()> {
        if self.last_term == term {
            return Ok(());
        }
        self.last_term = term;
        self.bytes += word.len();
        if self.bytes >= 1 << 20 {
            bail!(preflight::violation(
                "history_search_interactions",
                "merged_tokens",
                "tsvector_too_large",
                json!({"interaction_id":self.id})
            ));
        }
        quote(&mut self.words, word);
        Ok(())
    }
}
fn scan(path: PathBuf, tx: Sender<Event>) -> Result<Vec<Value>> {
    let mut uri =
        url::Url::from_file_path(path).map_err(|_| anyhow::anyhow!("invalid FTS snapshot path"))?;
    uri.set_query(Some("immutable=1"));
    let db = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch("PRAGMA cache_size=-65536; PRAGMA mmap_size=536870912; CREATE VIRTUAL TABLE temp.vocab USING fts5vocab(main,history_search_segments_fts,instance)")?;
    let mut docs = HashMap::new();
    let mut ids = HashMap::new();
    let mut interactions = Vec::<Interaction>::new();
    let mut stmt = db.prepare("SELECT id,interaction_id FROM history_search_segments")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if tx.is_closed() {
            bail!(MigrationError::Cancelled);
        }
        let doc = row.get::<_, i64>(0)?;
        let key = std::str::from_utf8(copy::text(
            row.get_ref(1)?.as_bytes()?,
            TABLE,
            "interaction_id",
            doc,
        )?)?;
        let idx = *ids.entry(key.to_owned()).or_insert_with(|| {
            interactions.push(Interaction {
                id: key.into(),
                ..Default::default()
            });
            interactions.len() - 1
        });
        interactions[idx].n += 1;
        docs.insert(doc, idx);
    }
    drop(ids);
    let mut files = (0..SHARDS)
        .map(|_| tempfile::tempfile().map(|f| BufWriter::with_capacity(128 << 10, f)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut clamped = BTreeSet::new();
    let mut truncated = BTreeSet::new();
    let mut stmt = db.prepare("SELECT term,doc,offset FROM temp.vocab")?;
    let mut rows = stmt.query([])?;
    let mut prev = String::new();
    let mut last = None;
    let mut count = 0u64;
    let mut positions = 0;
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        let word = row.get_ref(0)?.as_str()?;
        let doc = row.get::<_, i64>(1)?;
        let pos = row
            .get::<_, u32>(2)?
            .checked_add(1)
            .context("invalid FTS position")?;
        if word.len() > 2047 {
            bail!(preflight::row(TABLE, "tokens", "token_too_long", doc));
        }
        if word != prev {
            ensure!(word > prev.as_str(), "unexpected FTS term order");
            prev.clear();
            prev.push_str(word);
            last = None;
        }
        ensure!(
            last.is_none_or(|p| p < (doc, pos)),
            "unexpected FTS position order"
        );
        let first = last.is_none_or(|(id, _)| id != doc);
        let saturated = !first && last.is_some_and(|(_, p)| p >= 16383);
        last = Some((doc, pos));
        positions = if first { 1 } else { positions + 1 };
        if pos > 16383 {
            clamped.insert(doc);
        }
        if positions > 256 {
            truncated.insert(doc);
        }
        count += 1;
        bytes += word.len() + 16;
        if count.is_multiple_of(4096) || bytes >= 4 << 20 {
            tx.blocking_send(Event::Scan(count))
                .map_err(|_| MigrationError::Cancelled)?;
            bytes = 0;
        }
        // PG 保留每词最早的 256 个不同位置，钳位到 16383 之后没有新位置。
        if saturated || positions > 256 {
            continue;
        }
        if let Some(idx) = docs.get(&doc) {
            let file = &mut files[idx % SHARDS];
            file.write_all(&doc.to_le_bytes())?;
            file.write_all(&pos.min(16383).to_le_bytes())?;
            let term = if first { word.as_bytes() } else { &[] };
            file.write_all(&(term.len() as u16).to_le_bytes())?;
            file.write_all(term)?;
        }
    }
    let mut done = 0;
    for (shard, file) in files.into_iter().enumerate() {
        let mut file = file.into_inner().map_err(|e| e.into_error())?;
        file.rewind()?;
        let mut reader = BufReader::with_capacity(128 << 10, file);
        let mut vectors = HashMap::<i64, String>::new();
        let mut term = 0;
        let mut prev = String::new();
        let mut word = [0; 2047];
        let mut record = [0; 14];
        use std::io::BufRead;
        while !reader.fill_buf()?.is_empty() {
            if tx.is_closed() {
                bail!(MigrationError::Cancelled);
            }
            reader.read_exact(&mut record)?;
            let doc = i64::from_le_bytes(record[..8].try_into()?);
            let pos = u32::from_le_bytes(record[8..12].try_into()?);
            let n = u16::from_le_bytes(record[12..].try_into()?) as usize;
            ensure!(n <= word.len(), "invalid FTS shard");
            let vector = vectors.entry(doc).or_default();
            if n != 0 {
                reader.read_exact(&mut word[..n])?;
                let s = std::str::from_utf8(&word[..n])?;
                if s != prev {
                    term += 1;
                    prev.clear();
                    prev.push_str(s);
                }
                interactions[docs[&doc]].add(term, s)?;
                quote(vector, s);
                vector.push(':');
            } else {
                vector.push(',');
            }
            write!(vector, "{pos}")?;
        }
        let mut buf = Vec::new();
        for (doc, tokens) in vectors {
            buf.extend(5i16.to_be_bytes());
            copy::field(&mut buf, Some(&doc.to_be_bytes()))?;
            copy::field(&mut buf, Some(tokens.as_bytes()))?;
            for _ in 0..3 {
                copy::field(&mut buf, None)?;
            }
            if buf.len() >= 1 << 20 {
                tx.blocking_send(Event::Batch(std::mem::take(&mut buf), done))
                    .map_err(|_| MigrationError::Cancelled)?;
            }
        }
        for item in interactions.iter_mut().skip(shard).step_by(SHARDS) {
            buf.extend(5i16.to_be_bytes());
            copy::field(&mut buf, None)?;
            copy::field(&mut buf, None)?;
            copy::field(&mut buf, Some(item.id.as_bytes()))?;
            copy::field(&mut buf, Some(&item.n.to_be_bytes()))?;
            copy::field(&mut buf, Some(item.words.as_bytes()))?;
            item.words = String::new();
            done += item.n as u64;
            if buf.len() >= 1 << 20 {
                tx.blocking_send(Event::Batch(std::mem::take(&mut buf), done))
                    .map_err(|_| MigrationError::Cancelled)?;
            }
        }
        tx.blocking_send(Event::Batch(buf, done))
            .map_err(|_| MigrationError::Cancelled)?;
    }
    let mut warnings = Vec::new();
    for (ids, limit, category) in [
        (clamped, 16383, "position_clamped"),
        (truncated, 256, "positions_truncated"),
    ] {
        if !ids.is_empty() {
            warnings.push(json!({"table":TABLE,"column":"tokens","category":category,"limit":limit,"ids":ids}));
        }
    }
    Ok(warnings)
}

#[test]
fn merged_vector_limit_counts_distinct_unescaped_bytes() -> Result<()> {
    let mut item = Interaction::default();
    for n in 1..=512 {
        let word = format!("{n:04}{}", "\\".repeat(2043));
        item.add(n, &word)?;
        item.add(n, &word)?;
    }
    item.add(513, &"a".repeat(511))?;
    assert_eq!(item.bytes, 1048575);
    let err = MigrationError::sanitize(item.add(514, "b").unwrap_err());
    assert_eq!(err.report().details["category"], "tsvector_too_large");
    Ok(())
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires isolated PG18"]
async fn cancellation_stops_scan_and_releases_copy() -> Result<()> {
    use sqlx::Connection as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use stravia_db::test_harness::LocalPg18Cluster;
    let file = tempfile::NamedTempFile::new()?;
    let sqlite = Connection::open(file.path())?;
    sqlite.execute_batch(
        "CREATE TABLE history_search_segments(id INTEGER PRIMARY KEY,interaction_id TEXT);
            INSERT INTO history_search_segments VALUES(1,'i');
            CREATE VIRTUAL TABLE history_search_segments_fts USING fts5(tokens,content='');",
    )?;
    sqlite.execute(
        "INSERT INTO history_search_segments_fts(rowid,tokens) VALUES(1,?)",
        ["word ".repeat(50000)],
    )?;
    drop(sqlite);
    let cluster = LocalPg18Cluster::start()?;
    let mut pg = Pg::connect(cluster.admin_url()).await?;
    let stop = AtomicBool::new(false);
    let mut cancelled = None;
    let error = export(
        &mut pg,
        file.path().into(),
        1,
        &mut Progress::new(&stop, |e| {
            if e.completed >= 4096 {
                cancelled = Some(std::time::Instant::now());
                stop.store(true, Ordering::Release);
            }
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        MigrationError::sanitize(error),
        MigrationError::Cancelled
    ));
    let elapsed = cancelled.expect("scan cancellation").elapsed();
    eprintln!("FTS cancellation: {elapsed:?}");
    assert!(elapsed < std::time::Duration::from_secs(1));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM fts_export")
            .fetch_one(&mut pg)
            .await?,
        0
    );
    Ok(())
}

pub async fn export(
    db: &mut Pg,
    path: PathBuf,
    total: u64,
    progress: &mut Progress<'_>,
) -> Result<Vec<Value>> {
    progress.emit(MigrationStage::FtsExport, 0, None, TABLE)?;
    exec(db,"CREATE TEMP TABLE fts_export(doc bigint,tokens text STORAGE EXTERNAL,interaction_id text,n bigint,merged text STORAGE EXTERNAL)".into()).await?;
    let mut out = db
        .copy_in_raw("COPY fts_export FROM STDIN (FORMAT binary)")
        .await?;
    out.send(copy::HEADER).await?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let job = tokio::task::spawn_blocking(move || scan(path, tx));
    let mut cancelled = false;
    while let Some(event) = rx.recv().await {
        let status = match event {
            Event::Scan(n) => progress.emit(MigrationStage::FtsExport, n, None, TABLE),
            Event::Batch(buf, n) => {
                if !buf.is_empty() {
                    out.send(&buf[..]).await?;
                }
                progress.emit(MigrationStage::FtsExport, n, Some(total), TABLE)
            }
        };
        if status.is_err() {
            rx.close();
            cancelled = true;
            break;
        }
    }
    let result = job.await.context("FTS worker failed")?;
    if cancelled {
        out.abort("migration cancelled").await?;
        bail!(MigrationError::Cancelled);
    }
    if let Err(error) = result {
        out.abort("FTS export failed").await?;
        return Err(if error.is::<MigrationError>() {
            error
        } else {
            error.context("reading SQLite FTS index")
        });
    }
    let warnings = result?;
    out.send(copy::END).await?;
    out.finish().await?;
    exec(db,"CREATE UNIQUE INDEX ON fts_export(doc); CREATE TEMP VIEW search_words AS SELECT interaction_id,n,merged::tsvector AS merged FROM fts_export WHERE interaction_id IS NOT NULL".into()).await?;
    Ok(warnings)
}
