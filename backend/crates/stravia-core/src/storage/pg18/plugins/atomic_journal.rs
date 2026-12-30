use super::*;
use crate::{
    content_store::{self, Content},
    storage_codec,
};

const LIMIT: i64 = 64 * 1024 * 1024;
#[derive(Clone, Copy)]
pub struct Journal<'a> {
    pub lease: Lease<'a>,
    pub vendor: &'a str,
    pub provider: &'a str,
    pub epoch: i64,
    pub fence: i64,
    pub key: &'a str,
}
#[derive(Default, sqlx::FromRow)]
pub struct Snapshot {
    pub revision: i64,
    pub payload: Option<Vec<u8>>,
    pub journal_head: Option<String>,
}
impl Journal<'_> {
    async fn lock(&self, conn: &mut Connection) -> Result<()> {
        if self.key.len() > 128 {
            return Err(PluginError::Limit);
        }
        required(&[self.key])?;
        owner(conn, self.vendor, self.provider, self.epoch).await?;
        sqlx::query(
            "SELECT FROM vendor_atomic_provider_fences WHERE provider_id=$1 AND generation=$2 FOR \
             SHARE",
        )
        .bind(self.provider)
        .bind(self.fence)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(PluginError::Stale)?;
        self.lease.lock(conn).await
    }
    async fn pinned(&self, conn: &mut Connection, id: &str) -> Result<(i64, Option<String>, i64)> {
        required(&[id])?;
        sqlx::query_as(
            "SELECT n.logical_size,n.previous_id,n.content_id FROM vendor_atomic_journal_nodes n \
             JOIN vendor_atomic_journal_pins p USING(node_id) WHERE p.principal=$1 AND \
             p.admission_id=$2 AND p.lease_id=$3 AND n.node_id=$4 AND n.principal=$1 AND \
             n.vendor_id=$5 AND n.provider_id=$6 AND n.data_epoch=$7 FOR KEY SHARE OF n",
        )
        .bind(self.lease.principal)
        .bind(self.lease.admission)
        .bind(self.lease.id)
        .bind(id)
        .bind(self.vendor)
        .bind(self.provider)
        .bind(self.epoch)
        .fetch_optional(conn)
        .await?
        .ok_or(PluginError::Stale)
    }
    async fn pin(&self, conn: &mut Connection, id: &str, bytes: i64) -> Result<()> {
        sqlx::query(
            "SELECT FROM vendor_atomic_journal_nodes WHERE principal=$1 AND node_id=$2 AND \
             vendor_id=$3 AND provider_id=$4 AND data_epoch=$5 FOR KEY SHARE",
        )
        .bind(self.lease.principal)
        .bind(id)
        .bind(self.vendor)
        .bind(self.provider)
        .bind(self.epoch)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(PluginError::Stale)?;
        sqlx::query(
            "INSERT INTO \
             vendor_atomic_journal_pins(principal,admission_id,lease_id,node_id,staged_bytes) \
             VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(self.lease.principal)
        .bind(self.lease.admission)
        .bind(self.lease.id)
        .bind(id)
        .bind(bytes)
        .execute(conn)
        .await?;
        Ok(())
    }
}
impl Pg18DomainStore {
    pub async fn advance_plugin_fence(
        &self,
        vendor: &str,
        provider: &str,
        epoch: i64,
    ) -> Result<Revision> {
        let mut tx = self.pool.primary().begin().await?;
        owner(&mut tx, vendor, provider, epoch).await?;
        let (previous, current) = sqlx::query_as(
            "INSERT INTO vendor_atomic_provider_fences(provider_id,generation) VALUES($1,1) ON \
             CONFLICT(provider_id) DO UPDATE SET \
             generation=vendor_atomic_provider_fences.generation+1 RETURNING \
             OLD.generation,NEW.generation",
        )
        .bind(provider)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Revision { previous, current })
    }
    pub async fn load_journal(&self, j: Journal<'_>) -> Result<Snapshot> {
        let mut tx = self.pool.primary().begin().await?;
        j.lock(&mut tx).await?;
        let state = sqlx::query_as::<_, Snapshot>(
            "SELECT revision,payload,journal_head FROM vendor_atomic_cells WHERE principal=$1 AND \
             admission_id=$2 AND vendor_id=$3 AND provider_id=$4 AND cell_key=$5",
        )
        .bind(j.lease.principal)
        .bind(j.lease.admission)
        .bind(j.vendor)
        .bind(j.provider)
        .bind(j.key)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or_default();
        if let Some(id) = &state.journal_head {
            j.pin(&mut tx, id, 0).await?;
        }
        tx.commit().await?;
        Ok(state)
    }
    /// node 是重入键：仅同一租约、前驱及内容摘要允许重放，不重复计入暂存额度。
    pub async fn append_journal(
        &self,
        j: Journal<'_>,
        node: &str,
        previous: Option<&str>,
        text: &str,
    ) -> Result<bool> {
        required(&[node])?;
        if previous == Some(node) {
            return Err(PluginError::Invalid);
        }
        let size = i64::try_from(text.len()).map_err(|_| PluginError::Limit)?;
        if size > LIMIT {
            return Err(PluginError::Limit);
        }
        let body = Content::text(text);
        let encoded =
            storage_codec::encode(text.as_bytes().into()).map_err(|_| PluginError::Invalid)?;
        let mut tx = self.pool.primary().begin().await?;
        j.lock(&mut tx).await?;
        if let Some((prev, digest)) = sqlx::query_as::<_, (Option<String>, Vec<u8>)>(
            "SELECT n.previous_id,c.digest FROM vendor_atomic_journal_nodes n JOIN contents c ON \
             c.id=n.content_id WHERE node_id=$1",
        )
        .bind(node)
        .fetch_optional(&mut *tx)
        .await?
        {
            j.pinned(&mut tx, node).await?;
            if prev.as_deref() != previous || digest != body.digest() {
                return Err(PluginError::Conflict);
            }
            tx.commit().await?;
            return Ok(false);
        }
        let old = if let Some(id) = previous {
            j.pinned(&mut tx, id).await?.0
        } else {
            0
        };
        let staged: i64 = sqlx::query_scalar(
            "SELECT coalesce(sum(staged_bytes),0)::bigint FROM vendor_atomic_journal_pins WHERE \
             principal=$1 AND admission_id=$2 AND lease_id=$3",
        )
        .bind(j.lease.principal)
        .bind(j.lease.admission)
        .bind(j.lease.id)
        .fetch_one(&mut *tx)
        .await?;
        if old > LIMIT - size || staged > LIMIT - size.max(1) {
            return Err(PluginError::Limit);
        }
        let scope = super::super::turn_nodes::resolve_scope(&mut tx, j.lease.principal).await?;
        let mut content = None;
        for _ in 0..4 {
            content = sqlx::query_scalar(
                "WITH hit AS MATERIALIZED (
                    SELECT id FROM contents WHERE scope_id=$1 AND digest=$2 AND storage_kind=0
                    AND gc_candidate_at IS NULL FOR KEY SHARE
                ), added AS (
                    INSERT INTO contents(scope_id,digest,format,raw_len,body)
                    SELECT $1,$2,$3,$4,$5 WHERE NOT EXISTS (SELECT FROM hit)
                    ON CONFLICT(scope_id,digest) DO UPDATE SET gc_candidate_at=NULL,gc_mark_xid=NULL
                    WHERE contents.gc_candidate_at IS NOT NULL AND contents.storage_kind=0 RETURNING id
                ) SELECT id FROM hit UNION ALL SELECT id FROM added",
            )
            .bind(scope)
            .bind(body.digest().as_slice())
            .bind(i16::from(content_store::format_code(body.format())))
            .bind(size)
            .bind(&encoded)
            .fetch_optional(&mut *tx)
            .await?;
            if content.is_some() {
                break;
            }
        }
        let content: i64 = content.ok_or(PluginError::Stale)?;
        sqlx::query(
            "INSERT INTO \
             vendor_atomic_journal_nodes(node_id,principal,vendor_id,provider_id,data_epoch,\
             previous_id,content_id,logical_size,document_size) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(node)
        .bind(j.lease.principal)
        .bind(j.vendor)
        .bind(j.provider)
        .bind(j.epoch)
        .bind(previous)
        .bind(content)
        .bind(old + size)
        .bind(size)
        .execute(&mut *tx)
        .await?;
        j.pin(&mut tx, node, size.max(1)).await?;
        tx.commit().await?;
        Ok(true)
    }
    pub async fn read_journal(
        &self,
        j: Journal<'_>,
        node: &str,
    ) -> Result<(String, Option<String>)> {
        let mut tx = self.pool.primary().begin().await?;
        j.lock(&mut tx).await?;
        let (_, prev, id) = j.pinned(&mut tx, node).await?;
        let row = sqlx::query_as(
            "SELECT c.id,digest,format::bigint,raw_len,body FROM contents c JOIN content_scopes s \
             ON s.id=c.scope_id WHERE c.id=$1 AND s.principal=$2 AND storage_kind=0",
        )
        .bind(id)
        .bind(j.lease.principal)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PluginError::Stale)?;
        let body = content_store::decode_body(row).map_err(|_| PluginError::Invalid)?;
        let text = body.text().map_err(|_| PluginError::Invalid)?.to_owned();
        if let Some(id) = &prev {
            j.pin(&mut tx, id, 0).await?;
        }
        tx.commit().await?;
        Ok((text, prev))
    }
    pub async fn cas_journal(
        &self,
        j: Journal<'_>,
        expected: i64,
        payload: Option<&[u8]>,
        head: Option<&str>,
    ) -> Result<i64> {
        if expected < 0 {
            return Err(PluginError::Invalid);
        }
        if payload.is_some_and(|p| p.len() > stravia_vendor_sdk::state::MAX_PAYLOAD_BYTES) {
            return Err(PluginError::Limit);
        }
        let mut tx = self.pool.primary().begin().await?;
        j.lock(&mut tx).await?;
        let size = if let Some(id) = head {
            j.pinned(&mut tx, id).await?.0
        } else {
            0
        };
        let (revision, count, used): (i64, i64, i64) = sqlx::query_as(
            "SELECT coalesce(max(c.revision) FILTER(WHERE \
             (c.vendor_id,c.provider_id,c.cell_key)=($3,$4,$5)),0),count(*) FILTER(WHERE \
             c.vendor_id=$3 AND c.provider_id=$4),coalesce(sum(n.logical_size) FILTER(WHERE \
             (c.vendor_id,c.provider_id,c.cell_key)<>($3,$4,$5)),0)::bigint FROM \
             vendor_atomic_cells c LEFT JOIN vendor_atomic_journal_nodes n ON \
             n.node_id=c.journal_head WHERE c.principal=$1 AND c.admission_id=$2",
        )
        .bind(j.lease.principal)
        .bind(j.lease.admission)
        .bind(j.vendor)
        .bind(j.provider)
        .bind(j.key)
        .fetch_one(&mut *tx)
        .await?;
        if revision != expected {
            return Err(PluginError::Stale);
        }
        if (expected == 0 && count >= 16) || used > LIMIT - size {
            return Err(PluginError::Limit);
        }
        let next = sqlx::query_scalar(
            "INSERT INTO \
             vendor_atomic_cells(principal,admission_id,vendor_id,provider_id,cell_key,payload,\
             journal_head,revision) VALUES($1,$2,$3,$4,$5,$6,$7,1) ON \
             CONFLICT(vendor_id,provider_id,principal,admission_id,cell_key) DO UPDATE SET \
             payload=$6,journal_head=$7,revision=vendor_atomic_cells.revision+1 RETURNING \
             NEW.revision",
        )
        .bind(j.lease.principal)
        .bind(j.lease.admission)
        .bind(j.vendor)
        .bind(j.provider)
        .bind(j.key)
        .bind(payload)
        .bind(head)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(next)
    }
}
