//! 额度配置与所有者同事务写入；用统一账本的行锁保护并发入账。
use super::{Connection, map_sqlx_error};
use crate::storage::{
    spend::{Owner, SpendChange},
    traits::ApiKeySpend,
};

pub(super) async fn change(
    conn: &mut Connection,
    owner: Owner,
    id: &str,
    change: SpendChange,
) -> anyhow::Result<()> {
    let kind: i16 = match owner {
        Owner::Key => 1,
        Owner::Project => 2,
    };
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
