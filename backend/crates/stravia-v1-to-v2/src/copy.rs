//! PostgreSQL COPY binary：每个字段均带长度，-1 专指 NULL。仅编码基础类型，
//! 复杂类型由原投影交给 PostgreSQL 处理，复核直接使用服务端规范二进制表示。
use crate::{MigrationError, Pg, preflight};
use anyhow::{Result, ensure};
use aws_lc_rs::digest;
use futures::TryStreamExt;
#[cfg(test)]
use sqlx::SqliteConnection;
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

mod direct;
pub use direct::{DIRECT, NODE_PARTS, direct};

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
    sqlx::raw_sql("CREATE TABLE vendor_atomic_cells(id INTEGER, label TEXT, payload BLOB,flag INTEGER,n INTEGER,at_ms INTEGER);
       INSERT INTO vendor_atomic_cells VALUES(1,NULL,X'00FF',1,-2147483648,-1),(2,'',NULL,NULL,NULL,NULL),(3,'a'||char(10)||'b',X'',0,2147483647,946684800000);
       CREATE TABLE provider_account_holds(created_at TEXT,held_at TEXT,amount TEXT,details TEXT);
       INSERT INTO provider_account_holds VALUES('1700000000123456','2024-02-01T01:00:01+01:00','12345678901234567890.001','{\"k\":true}');
       CREATE TABLE admin_sessions(started_at INTEGER); INSERT INTO admin_sessions VALUES(1700000000);
       CREATE TABLE history_markers(reference TEXT,created_at INTEGER,segment_payload BLOB); INSERT INTO history_markers VALUES('m',-1,X'00FF');").execute(&mut src).await?;
    sqlx::raw_sql("CREATE TEMP TABLE vendor_atomic_cells(id bigint,label text,payload bytea,flag boolean,n integer,at timestamptz);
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
    assert!(sqlx::query_scalar::<_,bool>("SELECT bool_and(CASE id WHEN 1 THEN flag AND n=-2147483648 AND extract(epoch FROM at)*1000=-1 WHEN 2 THEN flag IS NULL AND n IS NULL AND at IS NULL ELSE NOT flag AND n=2147483647 AND at='2000-01-01T00:00:00Z' END) FROM vendor_atomic_cells").fetch_one(&mut db).await?);
    for (bad, category) in [
        ("flag=2", "invalid_boolean"),
        ("n=-2147483649", "integer_range"),
        ("n=2147483648", "integer_range"),
        ("at_ms=9223372036854775807", "timestamp_range"),
        ("at_ms=-9223372036854775808", "timestamp_range"),
    ] {
        let mut tx = src.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE vendor_atomic_cells SET {bad} WHERE id=1"
        )))
        .execute(&mut *tx)
        .await?;
        let error = direct(&mut db, &mut tx, "vendor_atomic_cells", false, &stop)
            .await
            .unwrap_err();
        assert_eq!(
            MigrationError::sanitize(error).report().details["category"],
            category
        );
        tx.rollback().await?;
    }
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
