//! 观测存储测试夹具。

use stravia_observation::history_marker::{HiddenHistorySegment, content, payload};

pub mod test_db;

pub fn render_preview_projection_span(reference: &str, ordinal: usize, visible: &str) -> String {
    use stravia_observation::history_marker::{render_md_thinking_end, render_md_thinking_start};

    format!(
        "{}{visible}{}",
        render_md_thinking_start(reference, ordinal),
        render_md_thinking_end()
    )
}

/// 只供旧领域 payload fixture 使用：逐个 Marker 经领域编码重写段载荷，不依赖内部 descriptor 布局。
pub async fn rewrite_segments(
    pool: &sqlx::SqlitePool,
    mut edit: impl FnMut(&mut serde_json::Value),
) -> anyhow::Result<()> {
    let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT reference, principal, segment_payload FROM history_markers \
         WHERE segment_payload IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    for (reference, principal, envelope) in rows {
        let segment = payload::sqlite::read_segments(
            pool,
            &principal,
            &[(reference.clone(), Some(envelope))],
        )
        .await?
        .pop()
        .flatten()
        .ok_or_else(|| anyhow::anyhow!("history marker segment is missing"))?;
        let mut value = serde_json::to_value(&segment)?;
        edit(&mut value);
        let segment: HiddenHistorySegment = serde_json::from_value(value)?;
        let payload = content::encode_segment(&segment)?;
        let mut transaction = pool.begin_write().await?;
        let (envelope, ids) =
            payload::sqlite::intern_segment(&mut transaction, &principal, payload).await?;
        payload::sqlite::replace_refs(&mut transaction, &reference, &ids).await?;
        sqlx::query("UPDATE history_markers SET segment_payload = ? WHERE reference = ?")
            .bind(envelope)
            .bind(&reference)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
    }
    Ok(())
}
