//! 额度配置与所有者同事务写入；用统一账本的行锁保护并发入账。
use super::{Connection, map_sqlx_error};
use crate::storage::{
    spend::{Owner, SpendChange},
    traits::ApiKeySpend,
};

fn kind(owner: Owner) -> i16 {
    match owner {
        Owner::Key => 1,
        Owner::Project => 2,
    }
}

/// 统一账本没有所有者外键。先锁父行，再用新语句快照删除等待期间提交的账本；
/// 不能合成一条可写 CTE，否则会漏掉原快照不可见的首次入账。
pub(super) async fn delete_owner(
    store: &super::Pg18DomainStore,
    owner: Owner,
    id: &str,
) -> anyhow::Result<()> {
    let (lock, delete) = match owner {
        Owner::Key => (
            "SELECT id FROM api_keys WHERE id=$1 FOR UPDATE",
            "DELETE FROM api_keys WHERE id=$1",
        ),
        Owner::Project => (
            "SELECT id FROM projects WHERE id=$1 AND tenant_id='default' FOR UPDATE",
            "DELETE FROM projects WHERE id=$1",
        ),
    };
    let mut tx = store.pool.begin_tx().await?;
    if sqlx::query(lock)
        .bind(id)
        .fetch_optional(&mut **tx.as_inner_mut())
        .await
        .map_err(map_sqlx_error)?
        .is_none()
    {
        tx.rollback().await?;
        return Ok(());
    }
    if let Owner::Key = owner
        && let Some(hook) = &store.before_key_deleted
    {
        hook.before_key_deleted(&mut tx, id).await?;
    }
    let conn = &mut **tx.as_inner_mut();
    sqlx::query("DELETE FROM spend_ledgers WHERE owner_kind=$1 AND owner_id=$2")
        .bind(kind(owner))
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
    let removed = sqlx::query(delete)
        .bind(id)
        .execute(conn)
        .await
        .map_err(map_sqlx_error)?;
    anyhow::ensure!(removed.rows_affected() == 1, "locked owner not deleted");
    tx.commit().await?;
    Ok(())
}

pub(super) async fn change(
    conn: &mut Connection,
    owner: Owner,
    id: &str,
    change: SpendChange,
) -> anyhow::Result<()> {
    let parent = match owner {
        Owner::Key => "SELECT id FROM api_keys WHERE id=$1 FOR KEY SHARE",
        Owner::Project => {
            "SELECT id FROM projects WHERE id=$1 AND tenant_id='default' FOR KEY SHARE"
        }
    };
    sqlx::query(parent)
        .bind(id)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;
    let kind = kind(owner);
    let mut row = sqlx::query_as::<_, ApiKeySpend>(
        r#"INSERT INTO spend_ledgers(owner_kind,owner_id) VALUES ($1,$2)
        ON CONFLICT(owner_kind,owner_id) DO UPDATE SET updated_at=now()
        RETURNING spent_custom_nanos,spent_usd_unconverted_nanos,
            to_char(reset_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS"Z"') AS reset_at,
            reset_policy, floor(extract(epoch FROM next_reset_at))::bigint AS next_reset_at"#,
    )
    .bind(kind)
    .bind(id)
    .fetch_one(&mut *conn)
    .await
    .map_err(map_sqlx_error)?;
    row.apply_change(change, chrono::Utc::now().timestamp())?;
    sqlx::query(
        "UPDATE spend_ledgers SET spent_custom_nanos=$3,spent_usd_unconverted_nanos=$4,
        reset_at=$5::text::timestamptz,reset_policy=$6,next_reset_at=to_timestamp($7::bigint)
        WHERE owner_kind=$1 AND owner_id=$2",
    )
    .bind(kind)
    .bind(id)
    .bind(row.spent_custom_nanos)
    .bind(row.spent_usd_unconverted_nanos)
    .bind(row.reset_at)
    .bind(row.reset_policy)
    .bind(row.next_reset_at)
    .execute(conn)
    .await
    .map_err(map_sqlx_error)?;
    Ok(())
}
