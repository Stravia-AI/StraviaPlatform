//! PostgreSQL COPY binary：每个字段均带长度，-1 专指 NULL。仅编码基础类型，
//! 复杂类型由原投影交给 PostgreSQL 处理，复核直接使用服务端规范二进制表示。
use crate::{MigrationError, Pg, Safe, preflight};
use anyhow::{Result, bail, ensure};
use aws_lc_rs::digest;
use futures::TryStreamExt;
use sqlx::{Row, SqliteConnection, ValueRef};
use std::sync::atomic::{AtomicBool, Ordering};

pub const HEADER: &[u8] = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0";
pub const END: &[u8] = &[255, 255];
pub fn field(buf: &mut Vec<u8>, value: Option<&[u8]>) -> Result<()> {
    if let Some(bytes) = value {
        buf.extend(i32::try_from(bytes.len())?.to_be_bytes());
        buf.extend_from_slice(bytes);
    } else {
        buf.extend((-1i32).to_be_bytes());
    }
    Ok(())
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub rows: u64,
    sum: [u64; 4],
}
impl Fingerprint {
    fn add(&mut self, row: &[u8]) {
        self.rows += 1;
        let digest = digest::digest(&digest::SHA256, row);
        let mut carry = false;
        for (limb, bytes) in self
            .sum
            .iter_mut()
            .rev()
            .zip(digest.as_ref().rchunks_exact(8))
        {
            let n = u64::from_be_bytes(bytes.try_into().expect("eight bytes"));
            let next = limb.wrapping_add(n).wrapping_add(u64::from(carry));
            carry = next < *limb || (carry && next == *limb);
            *limb = next;
        }
    }
    pub fn hex(&self) -> String {
        hex::encode(self.sum.map(u64::to_be_bytes).concat())
    }
}

pub fn check(stop: &AtomicBool) -> Result<()> {
    ensure!(!stop.load(Ordering::Acquire), MigrationError::Cancelled);
    Ok(())
}

pub async fn fingerprint(
    db: &mut Pg,
    from: &str,
    columns: &str,
    stop: &AtomicBool,
) -> Result<Fingerprint> {
    // 仅对数据库在导入时生成的值使用跨会话稳定的状态。
    let columns = columns
        .split(',')
        .map(|c| match c {
            "\"commit_xid\"" => "(commit_xid>'3'::xid8)",
            "\"gc_candidate_at\"" => "(gc_candidate_at IS NOT NULL)",
            _ => c,
        })
        .collect::<Vec<_>>()
        .join(",");
    let mut stream = db
        .copy_out_raw(&format!(
            "COPY (SELECT {columns} FROM {from}) TO STDOUT (FORMAT binary)"
        ))
        .await?;
    let mut fp = Fingerprint::default();
    let mut header = true;
    let mut end = false;
    // PG CopyOut 每个 CopyData 对应一行；首条可能携带文件头，最后独立发 trailer。
    while let Some(msg) = stream.try_next().await? {
        check(stop)?;
        ensure!(!end, "data after COPY trailer");
        let mut row = msg.as_ref();
        if header {
            row = row
                .strip_prefix(HEADER)
                .ok_or_else(|| anyhow::anyhow!("invalid COPY header"))?;
            header = false;
        }
        if row == END {
            end = true;
        } else if !row.is_empty() {
            fp.add(row);
        }
    }
    ensure!(end, "missing COPY trailer");
    Ok(fp)
}

pub const DIRECT: &[&str] = &[
    "contents",
    "vendor_atomic_cells",
    "vendor_atomic_checkpoint_cells",
    "turn_node_contents",
    "history_marker_contents",
    "turn_node_markers",
];

pub async fn direct(
    db: &mut Pg,
    src: &mut SqliteConnection<'_>,
    table: &str,
    migrate: bool,
    stop: &AtomicBool,
) -> Result<(String, Fingerprint)> {
    let cols:Vec<(String,String)>=sqlx::query_as("SELECT attname::text,format_type(atttypid,atttypmod) FROM pg_attribute WHERE attrelid=to_regclass($1) AND attnum>0 AND NOT attisdropped AND attgenerated='' AND attname NOT IN ('storage_kind','external_key') ORDER BY attnum").bind(table).fetch_all(&mut *db).await?;
    let mut fields = Vec::new();
    let mut names = Vec::new();
    for (name, _) in &cols {
        ensure!(
            name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
            "unexpected column in {table}"
        );
        names.push(format!("\"{name}\""));
        fields.push(if name == "gc_candidate_at" {
            "CASE WHEN id IN (SELECT content_id FROM content_gc) THEN 1 END".to_owned()
        } else {
            format!("s.\"{name}\"")
        });
    }
    let columns = names.join(",");
    let now: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM now())*1000000)::bigint-946684800000000")
            .fetch_one(&mut *db)
            .await?;
    // PostgreSQL 禁止在分区父表上使用 COPY FREEZE。
    let freeze = if migrate
        && sqlx::query_scalar::<_, bool>(
            "SELECT relkind='r' FROM pg_class WHERE oid=to_regclass($1)",
        )
        .bind(table)
        .fetch_one(&mut *db)
        .await?
    {
        ", FREEZE"
    } else {
        ""
    };
    let mut sink = if migrate {
        Some(
            db.copy_in_raw(&format!(
                "COPY {table} ({columns}) FROM STDIN (FORMAT binary{freeze})"
            ))
            .await?,
        )
    } else {
        None
    };
    let mut stream = sqlx::query(Safe(format!(
        "SELECT {} FROM main.{table} s",
        fields.join(",")
    )))
    .fetch(src);
    let mut buf = HEADER.to_vec();
    let mut fp = Fingerprint::default();
    while let Some(row) = stream.try_next().await? {
        check(stop)?;
        let start = buf.len();
        buf.extend(i16::try_from(cols.len())?.to_be_bytes());
        let mut queued = None;
        for (i, (name, ty)) in cols.iter().enumerate() {
            let is_null = row.try_get_raw(i)?.is_null();
            if name == "gc_candidate_at" {
                ensure!(
                    ty == "timestamp with time zone" && i + 1 == cols.len(),
                    "unexpected GC column"
                );
                queued = Some((buf.len(), !is_null));
                field(&mut buf, Some(&[u8::from(!is_null)]))?;
                continue;
            }
            if is_null {
                field(&mut buf, None)?;
                continue;
            }
            match ty.as_str() {
                "bytea" => field(&mut buf, Some(row.try_get::<&[u8], _>(i)?))?,
                "text" => field(
                    &mut buf,
                    Some(text(
                        row.try_get_unchecked(i)?,
                        table,
                        name,
                        fp.rows as i64 + 1,
                    )?),
                )?,
                "bigint" => field(&mut buf, Some(&row.try_get::<i64, _>(i)?.to_be_bytes()))?,
                "smallint" => field(&mut buf, Some(&row.try_get::<i16, _>(i)?.to_be_bytes()))?,
                _ => bail!("unsupported direct column {table}.{name}"),
            }
        }
        fp.add(&buf[start..]);
        // 摘要与目标 IS NOT NULL 一致；落库时将末列布尔状态还原为时间或 NULL。
        if let Some((offset, present)) = queued {
            buf.truncate(offset);
            field(&mut buf, present.then_some(&now.to_be_bytes()))?;
        }
        if buf.len() >= 1 << 20 || fp.rows.is_multiple_of(4096) {
            if let Some(out) = &mut sink {
                out.send(&buf[..]).await?;
            }
            buf.clear();
        }
    }
    if let Some(mut out) = sink {
        buf.extend(END);
        out.send(&buf[..]).await?;
        ensure!(
            out.finish().await? == fp.rows,
            "COPY row count mismatch: {table}"
        );
    }
    Ok((columns, fp))
}

pub fn text<'a>(bytes: &'a [u8], table: &str, column: &str, id: i64) -> Result<&'a [u8]> {
    std::str::from_utf8(bytes).map_err(|_| preflight::row(table, column, "invalid_utf8", id))?;
    ensure!(
        !bytes.contains(&0),
        preflight::row(table, column, "nul", id)
    );
    Ok(bytes)
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires isolated PG18"]
async fn typed_copy_round_trip() -> Result<()> {
    use crate::{Progress, Source, mapping, source::Schema};
    use sqlx::Connection;
    let cluster = stravia_db::test_harness::LocalPg18Cluster::start()?;
    let mut db = Pg::connect(cluster.admin_url()).await?;
    let mut src = SqliteConnection::connect("sqlite::memory:").await?;
    sqlx::raw_sql("CREATE TABLE vendor_atomic_cells(id INTEGER, label TEXT, payload BLOB);
       INSERT INTO vendor_atomic_cells VALUES(1,NULL,X'00FF'),(2,'',NULL),(3,'a'||char(10)||'b',X'');
       CREATE TABLE provider_account_holds(created_at TEXT,held_at TEXT,amount TEXT,details TEXT);
       INSERT INTO provider_account_holds VALUES('1700000000123456','2024-02-01T01:00:01+01:00','12345678901234567890.001','{\"k\":true}');
       CREATE TABLE admin_sessions(started_at INTEGER); INSERT INTO admin_sessions VALUES(1700000000);
       CREATE TABLE history_markers(reference TEXT,created_at INTEGER,segment_payload BLOB); INSERT INTO history_markers VALUES('m',-1,X'00FF');").execute(&mut src).await?;
    sqlx::raw_sql("CREATE TEMP TABLE vendor_atomic_cells(id bigint,label text,payload bytea);
        CREATE TEMP TABLE provider_account_holds(created_at timestamptz,held_at timestamptz,amount numeric,details jsonb);
        CREATE TEMP TABLE admin_sessions(started_at timestamptz);
        CREATE TEMP TABLE _stravia_v1_history_marker_gc(reference text);
        INSERT INTO _stravia_v1_history_marker_gc VALUES ('m'),('m'),(NULL);
        CREATE TEMP TABLE history_markers(created_at timestamptz,segment_payload bytea,gc_candidate_at timestamptz)").execute(&mut db).await?;
    let stop = AtomicBool::new(false);
    let mut tx = db.begin().await?;
    sqlx::query("TRUNCATE vendor_atomic_cells")
        .execute(&mut *tx)
        .await?;
    let (cols, expected) = direct(&mut tx, &mut src, "vendor_atomic_cells", true, &stop).await?;
    tx.commit().await?;
    assert_eq!(
        expected,
        fingerprint(&mut db, "vendor_atomic_cells", &cols, &stop).await?
    );
    assert!(sqlx::query_scalar::<_,bool>("SELECT bool_and(CASE id WHEN 1 THEN label IS NULL AND payload=decode('00ff','hex') WHEN 2 THEN label='' AND payload IS NULL ELSE label=E'a\\nb' AND payload=''::bytea END) FROM vendor_atomic_cells").fetch_one(&mut db).await?);
    sqlx::query("UPDATE vendor_atomic_cells SET payload=set_bit(payload,0,1) WHERE id=1")
        .execute(&mut db)
        .await?;
    assert_ne!(
        expected,
        fingerprint(&mut db, "vendor_atomic_cells", &cols, &stop).await?
    );
    sqlx::raw_sql(
        "CREATE TABLE contents(id INTEGER); INSERT INTO contents VALUES(1),(2);
        CREATE TABLE content_gc(content_id INTEGER); INSERT INTO content_gc VALUES(2)",
    )
    .execute(&mut src)
    .await?;
    sqlx::query("CREATE TEMP TABLE contents(id bigint, gc_candidate_at timestamptz)")
        .execute(&mut db)
        .await?;
    let mut tx = db.begin().await?;
    sqlx::query("TRUNCATE contents").execute(&mut *tx).await?;
    let (cols, expected) = direct(&mut tx, &mut src, "contents", true, &stop).await?;
    tx.commit().await?;
    sqlx::query("UPDATE contents SET gc_candidate_at=now()+interval '1 day' WHERE id=2")
        .execute(&mut db)
        .await?;
    assert_eq!(
        expected,
        fingerprint(&mut db, "contents", &cols, &stop).await?
    );
    sqlx::query("UPDATE contents SET gc_candidate_at=NULL WHERE id=2")
        .execute(&mut db)
        .await?;
    assert_ne!(
        expected,
        fingerprint(&mut db, "contents", &cols, &stop).await?
    );
    let mut schema = Schema::new();
    let mut source = Source::Sqlite(src);
    let mut progress = Progress::new(&stop, |_| {});
    mapping::timestamps(&mut db, crate::Staging::Private).await?;
    for table in [
        "provider_account_holds",
        "admin_sessions",
        "history_markers",
    ] {
        let columns = source
            .stage(&mut db, table, &mut progress, crate::Staging::Private)
            .await?;
        schema.insert(table.into(), columns);
        mapping::project(&mut db, &schema, table, crate::Staging::Private).await?;
    }
    assert_eq!(
        sqlx::query_scalar::<_, bool>(
            "SELECT gc_candidate_at IS NOT NULL FROM _stravia_v1_expected_history_markers"
        )
        .fetch_all(&mut db)
        .await?,
        [true]
    );
    assert!(sqlx::query_scalar::<_,bool>("SELECT extract(epoch FROM p.created_at)=1700000000.123456 AND p.held_at='2024-02-01 00:00:01+00'::timestamptz AND amount=12345678901234567890.001 AND details->>'k'='true'
        AND extract(epoch FROM s.started_at)=1700000000 AND extract(epoch FROM m.created_at)=-0.001 AND m.segment_payload=decode('00ff','hex') FROM _stravia_v1_expected_provider_account_holds p,_stravia_v1_expected_admin_sessions s,_stravia_v1_expected_history_markers m").fetch_one(&mut db).await?);
    Ok(())
}

#[test]
fn multiset_preserves_multiplicity_and_boundaries() -> Result<()> {
    fn hash(values: &[Option<&[u8]>], count: usize) -> Result<Fingerprint> {
        let mut buf = Vec::new();
        for v in values {
            field(&mut buf, *v)?;
        }
        let mut fp = Fingerprint::default();
        for _ in 0..count {
            fp.add(&buf);
        }
        Ok(fp)
    }
    let pair = [Some(b"a".as_slice()), None];
    let two = hash(&pair, 2)?.sum;
    assert_ne!(two, hash(&pair, 4)?.sum);
    assert_ne!(two, [0; 4]);
    assert_ne!([0; 4], hash(&pair, 4)?.sum);
    for altered in [
        [Some(b"`".as_slice()), None],
        [None, pair[0]],
        [pair[0], Some(b"")],
    ] {
        assert_ne!(two, hash(&altered, 2)?.sum);
    }
    Ok(())
}
