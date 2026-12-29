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
    path::{Path, PathBuf},
};
use tokio::sync::mpsc::Sender;
const TABLE: &str = "history_search_segments";
const SHARDS: usize = 32;

enum Event {
    Scan(u64),
    Batch(Batch, Vec<u8>, u64),
}
#[derive(Clone, Copy)]
enum Batch {
    Segments,
    Interactions,
}
fn flush(tx: &Sender<Event>, kind: Batch, buf: &mut Vec<u8>, done: u64) -> Result<()> {
    if !buf.is_empty() {
        tx.blocking_send(Event::Batch(kind, std::mem::take(buf), done))
            .map_err(|_| MigrationError::Cancelled)?;
    }
    Ok(())
}
fn quote(out: &mut String, word: &str) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push('\'');
    if !word.contains(['\'', '\\']) {
        out.push_str(word);
    } else {
        for c in word.chars() {
            if matches!(c, '\'' | '\\') {
                out.push(c);
            }
            out.push(c);
        }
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
fn shards(snapshot: &Path) -> Result<Vec<BufWriter<std::fs::File>>> {
    use crate::orchestrator::{DiskSpace, SystemSpace};
    use std::io::ErrorKind;
    let parent = snapshot.parent().context("missing snapshot directory")?;
    let create = |dir: &Path| {
        (0..SHARDS)
            .map(|_| tempfile::tempfile_in(dir).map(|f| BufWriter::with_capacity(128 << 10, f)))
            .collect::<std::io::Result<Vec<_>>>()
    };
    match create(parent) {
        Ok(files) => Ok(files),
        // 手动 CLI 允许提供整个目录只读的源。仅此时另选工作卷并独立预检，
        // 不得在已预检的暂存卷空间不足时转移写入。
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            let dir = std::env::temp_dir();
            let (_, available_bytes) = SystemSpace.available(&dir)?;
            let required_bytes = snapshot
                .metadata()?
                .len()
                .div_ceil(2)
                .saturating_add(128 << 20);
            if available_bytes < required_bytes {
                bail!(MigrationError::DiskSpace {
                    required_bytes,
                    available_bytes,
                    path: dir
                });
            }
            Ok(create(&dir)?)
        }
        Err(error) => Err(error.into()),
    }
}

fn scan(path: PathBuf, tx: Sender<Event>) -> Result<Vec<Value>> {
    let mut uri = url::Url::from_file_path(&path)
        .map_err(|_| anyhow::anyhow!("invalid FTS snapshot path"))?;
    uri.set_query(Some("immutable=1"));
    let db = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch("PRAGMA cache_size=-65536; PRAGMA mmap_size=536870912; CREATE VIRTUAL TABLE temp.vocab USING fts5vocab(main,history_search_segments_fts,instance)")?;
    let mut docs = HashMap::new();
    let mut ids = HashMap::new();
    let mut groups: [Vec<Interaction>; SHARDS] = std::array::from_fn(|_| Vec::new());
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
        let shard = ids.len() % SHARDS;
        let (shard, idx) = *ids.entry(key.to_owned()).or_insert_with(|| {
            let items = &mut groups[shard];
            items.push(Interaction {
                id: key.into(),
                ..Default::default()
            });
            (shard, items.len() - 1)
        });
        groups[shard][idx].n += 1;
        docs.insert(doc, (shard, idx));
    }
    drop(ids);
    let mut files = shards(&path)?;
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
        if let Some(&(shard, _)) = docs.get(&doc) {
            let file = &mut files[shard];
            file.write_all(&doc.to_le_bytes())?;
            file.write_all(&pos.min(16383).to_le_bytes())?;
            let term = if first { word.as_bytes() } else { &[] };
            file.write_all(&(term.len() as u16).to_le_bytes())?;
            file.write_all(term)?;
        }
    }
    // 每个交互只属于一个分片。限制同时驻留的向量数，COPY 仍由同一事务串行消费。
    let mut jobs = files
        .into_iter()
        .zip(groups)
        .filter(|(_, items)| !items.is_empty())
        .peekable();
    while jobs.peek().is_some() {
        std::thread::scope(|scope| -> Result<()> {
            let mut workers = Vec::new();
            for (file, items) in jobs.by_ref().take(crate::parallelism()) {
                let docs = &docs;
                let tx = &tx;
                workers.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || merge(file, items, docs, tx))?,
                );
            }
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("FTS merge worker failed"))??;
            }
            Ok(())
        })?;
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

fn merge(
    file: BufWriter<std::fs::File>,
    mut interactions: Vec<Interaction>,
    docs: &HashMap<i64, (usize, usize)>,
    tx: &Sender<Event>,
) -> Result<()> {
    let mut file = file.into_inner().map_err(|e| e.into_error())?;
    file.rewind()?;
    let mut reader = BufReader::with_capacity(128 << 10, file);
    let mut vectors = HashMap::<i64, (usize, String)>::new();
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
        let (idx, vector) = vectors
            .entry(doc)
            .or_insert_with(|| (docs[&doc].1, String::new()));
        if n != 0 {
            reader.read_exact(&mut word[..n])?;
            let s = std::str::from_utf8(&word[..n])?;
            if s != prev {
                term += 1;
                prev.clear();
                prev.push_str(s);
            }
            interactions[*idx].add(term, s)?;
            quote(vector, s);
            vector.push(':');
        } else {
            vector.push(',');
        }
        write!(vector, "{pos}")?;
    }
    let mut buf = Vec::new();
    for (doc, (_, tokens)) in vectors {
        buf.extend(2i16.to_be_bytes());
        copy::field(&mut buf, Some(&doc.to_be_bytes()))?;
        copy::field(&mut buf, Some(tokens.as_bytes()))?;
        if buf.len() >= 1 << 20 {
            flush(tx, Batch::Segments, &mut buf, 0)?;
        }
    }
    flush(tx, Batch::Segments, &mut buf, 0)?;
    let mut done = 0;
    for item in interactions {
        buf.extend(3i16.to_be_bytes());
        copy::field(&mut buf, Some(item.id.as_bytes()))?;
        copy::field(&mut buf, Some(&item.n.to_be_bytes()))?;
        copy::field(&mut buf, Some(item.words.as_bytes()))?;
        done += item.n as u64;
        if buf.len() >= 1 << 20 {
            flush(tx, Batch::Interactions, &mut buf, done)?;
            done = 0;
        }
    }
    flush(tx, Batch::Interactions, &mut buf, done)
}

#[cfg(target_os = "linux")]
#[test]
fn anonymous_shards_stay_with_snapshot() -> Result<()> {
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir()?;
    let paths = shards(&dir.path().join("snapshot.db"))?;
    assert_eq!(paths.len(), SHARDS);
    for file in paths {
        let link = std::fs::read_link(format!("/proc/self/fd/{}", file.get_ref().as_raw_fd()))?;
        assert!(link.starts_with(dir.path().canonicalize()?));
    }
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
    Ok(())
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
    let dir = tempfile::tempdir()?;
    let file = tempfile::NamedTempFile::new_in(dir.path())?;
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
        crate::Staging::Private,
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
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM _stravia_v1_fts_segments")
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
    staging: crate::Staging,
    progress: &mut Progress<'_>,
) -> Result<Vec<Value>> {
    progress.emit(MigrationStage::FtsExport, 0, None, TABLE)?;
    staging.ddl(
        db,
        "CREATE TEMP TABLE _stravia_v1_fts_segments(doc bigint,tokens text STORAGE EXTERNAL);
        CREATE TEMP TABLE _stravia_v1_search_words(interaction_id text,n bigint,merged text STORAGE EXTERNAL)"
            .into(),
    )
    .await?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let job = tokio::task::spawn_blocking(move || scan(path, tx));
    let mut cancelled = false;
    let mut completed = 0;
    while let Some(event) = rx.recv().await {
        let status = match event {
            Event::Scan(n) => progress.emit(MigrationStage::FtsExport, n, None, TABLE),
            Event::Batch(kind, buf, n) => {
                let mut out = db
                    .copy_in_raw(match kind {
                        Batch::Segments => {
                            "COPY _stravia_v1_fts_segments FROM STDIN (FORMAT binary)"
                        }
                        Batch::Interactions => {
                            "COPY _stravia_v1_search_words FROM STDIN (FORMAT binary)"
                        }
                    })
                    .await?;
                out.send(copy::HEADER).await?;
                out.send(&buf[..]).await?;
                out.send(copy::END).await?;
                out.finish().await?;
                completed += n;
                if completed < total {
                    progress.emit(MigrationStage::FtsExport, completed, Some(total), TABLE)
                } else {
                    progress.check()
                }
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
        bail!(MigrationError::Cancelled);
    }
    if let Err(error) = result {
        return Err(if error.is::<MigrationError>() {
            error
        } else {
            error.context("reading SQLite FTS index")
        });
    }
    let warnings = result?;
    // 只解析一次；失败时回滚到保存点，定位违规段而不泄露词项。
    let mut tx = sqlx::Connection::begin(&mut *db).await?;
    if let Err(error) = exec(&mut tx,"ALTER TABLE _stravia_v1_fts_segments ALTER tokens TYPE tsvector USING tokens::tsvector, ADD PRIMARY KEY(doc)".into()).await {
        tx.rollback().await?;
        preflight::check_tokens(db, "_stravia_v1_fts_segments", "doc").await?;
        return Err(error);
    }
    tx.commit().await?;
    progress.check()?;
    exec(db,"ALTER TABLE _stravia_v1_search_words ALTER merged TYPE tsvector USING merged::tsvector, ADD PRIMARY KEY(interaction_id)".into()).await?;
    progress.emit(MigrationStage::FtsExport, total, Some(total), TABLE)?;
    Ok(warnings)
}
