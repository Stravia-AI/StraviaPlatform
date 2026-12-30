//! 额度配置与所有者同事务写入；用统一账本的行锁保护并发入账。
use super::{Connection, map_sqlx_error};
use crate::storage::{
    spend::{Owner, SpendChange},
    traits::{ApiKeySpend, UserSpend, UserSpendChange},
};
use anyhow::Context;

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
        && let Some(hook) = store.before_key_deleted.get()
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
) -> anyhow::Result<ApiKeySpend> {
    let parent = match owner {
        Owner::Key => "SELECT id FROM api_keys WHERE id=$1 FOR KEY SHARE",
        Owner::Project => {
            "SELECT id FROM projects WHERE id=$1 AND tenant_id='default' FOR KEY SHARE"
        }
    };
    sqlx::query(parent)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx_error)?
        .with_context(|| match owner {
            Owner::Key => format!("api key not found: {id}"),
            Owner::Project => format!("project not found: {id}"),
        })?;
    let kind = kind(owner);
    let mut row = lock(conn, kind, id).await?;
    row.spend
        .apply_change(change, chrono::Utc::now().timestamp())?;
    save(conn, kind, id, &row).await?;
    Ok(row.spend)
}

const COLUMNS: &str = r#"spend_limit_nanos,spent_custom_nanos,spent_usd_unconverted_nanos,
            to_char(reset_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS"Z"') AS reset_at,
            reset_policy, floor(extract(epoch FROM next_reset_at))::bigint AS next_reset_at"#;

pub(super) async fn get(
    store: &super::Pg18DomainStore,
    owner: Option<Owner>,
    id: &str,
) -> anyhow::Result<UserSpend> {
    let mut row = sqlx::query_as::<_, UserSpend>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM spend_ledgers WHERE owner_kind=$1 AND owner_id=$2"
    )))
    .bind(owner.map_or(3, kind))
    .bind(id)
    .fetch_optional(store.pool.primary())
    .await
    .map_err(map_sqlx_error)?
    .unwrap_or_default();
    row.spend.advance(chrono::Utc::now().timestamp())?;
    Ok(row)
}

pub(super) async fn change_user(
    conn: &mut Connection,
    id: &str,
    change: UserSpendChange,
    expected: &UserSpend,
) -> anyhow::Result<UserSpend> {
    let mut row = lock(conn, 3, id).await?;
    row.apply_checked(change, expected)?;
    save(conn, 3, id, &row).await?;
    Ok(row)
}

async fn lock(conn: &mut Connection, kind: i16, id: &str) -> anyhow::Result<UserSpend> {
    let select = || {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM spend_ledgers WHERE owner_kind=$1 AND owner_id=$2 FOR UPDATE"
        )))
        .bind(kind)
        .bind(id)
    };
    if let Some(row) = select()
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx_error)?
    {
        return Ok(row);
    }
    sqlx::query(
        "INSERT INTO spend_ledgers(owner_kind,owner_id) VALUES ($1,$2) ON CONFLICT DO NOTHING",
    )
    .bind(kind)
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(map_sqlx_error)?;
    Ok(select().fetch_one(conn).await.map_err(map_sqlx_error)?)
}

async fn save(conn: &mut Connection, kind: i16, id: &str, row: &UserSpend) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE spend_ledgers SET spent_custom_nanos=$3,spent_usd_unconverted_nanos=$4,
        reset_at=$5::text::timestamptz,reset_policy=$6,updated_at=now(),
        next_reset_at=CASE WHEN next_reset_at IS DISTINCT FROM to_timestamp($7::bigint)
                           THEN to_timestamp($7::bigint) ELSE next_reset_at END,spend_limit_nanos=$8
        WHERE owner_kind=$1 AND owner_id=$2",
    )
    .bind(kind)
    .bind(id)
    .bind(row.spend.spent_custom_nanos)
    .bind(row.spend.spent_usd_unconverted_nanos)
    .bind(&row.spend.reset_at)
    .bind(&row.spend.reset_policy)
    .bind(row.spend.next_reset_at)
    .bind(row.spend_limit_nanos)
    .execute(conn)
    .await
    .map_err(map_sqlx_error)?;
    Ok(())
}
