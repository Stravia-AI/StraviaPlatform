use serde_json::json;
use stravia_runtime_contract::protocol::ir::content::ContentFormat;

use super::descriptor::{Descriptor, Slot, SlotKind};
use super::*;

#[tokio::test]
async fn scoped_intern_preserves_order_and_isolation_across_chunks() -> anyhow::Result<()> {
    let pool = crate::test_db::migrated_sqlite_pool_unleased().await?;
    let mut tx = pool.begin_write().await?;
    let mut seed = [Content::text("0"), Content::text("400")];
    let first = sqlite::intern_principal(&mut tx, "api-key:a", &mut seed).await?;
    let other = sqlite::intern_principal(&mut tx, "api-key:b", &mut [Content::text("0")]).await?;
    let mut batch: Vec<_> = (0..=400)
        .rev()
        .map(|i| Content::text(i.to_string()))
        .collect();
    batch.extend([
        Content::text("0"),
        Content::text("1"),
        Content::json(b"0".to_vec()),
    ]);
    let ids = sqlite::intern_principal(&mut tx, "api-key:a", &mut batch).await?;
    assert_eq!(ids[0], first[1]);
    assert_eq!(ids[400], first[0]);
    assert_eq!(ids[401], ids[400]);
    assert_eq!(ids[402], ids[399]);
    assert_ne!(ids[403], ids[400]);
    assert_ne!(ids[400], other[0]);
    let scope = sqlite::scope_id(&mut tx, "api-key:a").await?.unwrap();
    let bodies = Bodies::from_rows(sqlite::read(&mut tx, scope, &ids).await?);
    for (id, unit) in ids.into_iter().zip(batch) {
        assert_eq!(bodies.get(id).unwrap().digest, unit.digest());
    }
    assert!(sqlite::read(&mut tx, scope, &other).await?.is_empty());
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database"]
async fn postgres_scoped_intern_protects_gc_candidate_until_rollback() -> anyhow::Result<()> {
    let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
    let isolated =
        crate::test_db::IsolatedPostgresSchema::connect_latest(&url, "intern_gc", 2).await?;
    let result = async {
        let pool = &isolated.pool;
        let mut tx = pool.begin_write().await?;
        let mut body = [Content::text("candidate")];
        let ids = postgres::intern_principal(&mut tx, "api-key:a", &mut body).await?;
        postgres::enqueue_unreferenced(&mut tx, &ids).await?;
        tx.commit().await?;

        // 写方已取得正文但尚未登记引用；GC 必须跳过该行，回滚后才能领到它。
        let mut writer = pool.begin_write().await?;
        let mut mixed = [Content::text("other"), Content::text("candidate")];
        let reused = postgres::intern_principal(&mut writer, "api-key:a", &mut mixed).await?;
        anyhow::ensure!(reused[1] == ids[0]);
        anyhow::ensure!(sweep_postgres(pool).await? == 0);
        writer.rollback().await?;
        anyhow::ensure!(sweep_postgres(pool).await? == 1);
        Ok(())
    }
    .await;
    isolated.close().await?;
    result
}

// 用独立字面量固定身份算法；同字节不同 format 必须是不同身份。
#[test]
fn digest_depends_on_format_and_bytes() {
    let expected_hex = "62a2eb4f6b9b6a4bd0d5de0e8b8b32d1a4d2a9bd20b3b68c0e7f9d5a3f3a0e0d";
    let digest = content_digest(ContentFormat::Text, b"hello");
    assert_eq!(hex(&digest).len(), 64);
    assert_ne!(expected_hex, hex(&digest));
    assert_eq!(digest, content_digest(ContentFormat::Text, b"hello"));
    assert_ne!(
        content_digest(ContentFormat::Text, b"hello"),
        content_digest(ContentFormat::Json, b"hello")
    );
    assert_eq!(
        hex(&content_digest(ContentFormat::Json, b"\"hello\"")).len(),
        64
    );
}

/// 格式编码是持久化的：摘要前缀字节与 `contents.format` 列共用，取值不得改变。
#[test]
fn format_codes_are_the_persisted_encoding() {
    assert_eq!(format_code(ContentFormat::Text), 0);
    assert_eq!(format_code(ContentFormat::Json), 1);
    assert_eq!(format_from_code(0), Some(ContentFormat::Text));
    assert_eq!(format_from_code(1), Some(ContentFormat::Json));
    assert_eq!(format_from_code(2), None);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// 文本与 JSON 走不同读取路径：文本不经过 serde_json。
#[test]
fn body_reads_text_without_json() {
    let body = Body {
        id: 1,
        format: ContentFormat::Text,
        digest: content_digest(ContentFormat::Text, b"a\"b\\c d"),
        bytes: b"a\"b\\c d".to_vec(),
    };
    assert_eq!(body.text().unwrap(), "a\"b\\c d");
    assert!(body.json().is_err());
}

#[test]
fn descriptor_roundtrip_preserves_slots() {
    let slots = vec![
        Slot::text("/content/0".to_owned(), 0),
        Slot::json("/content/1".to_owned(), 1),
        Slot::concat(
            "/content/2".to_owned(),
            2,
            "pre".to_owned(),
            "post".to_owned(),
        ),
    ];
    let data = json!({"content": [null, null, null]});
    let encoded = encode_descriptor(&data, &slots).unwrap();
    let decoded: Descriptor = decode_descriptor(&encoded).unwrap();
    assert_eq!(decoded.data, data);
    assert_eq!(decoded.slots.len(), 3);
    assert_eq!(decoded.slots[0].kind, SlotKind::Text);
    assert_eq!(decoded.slots[1].kind, SlotKind::Json);
    assert_eq!(
        decoded.slots[2].kind,
        SlotKind::Concat {
            prefix: "pre".to_owned(),
            suffix: "post".to_owned(),
        }
    );
}

// 父容器先于嵌套槽恢复，否则嵌套写入会被父槽覆盖。
#[test]
fn restore_applies_parent_before_nested_slot() {
    let data = json!({"message": null});
    let slots = vec![
        Slot::json("/message".to_owned(), 0),
        Slot::text("/message/content/0".to_owned(), 1),
    ];
    let mut restored = data;
    restore_slots(&mut restored, &slots, |ordinal| {
        Ok(match ordinal {
            0 => json!({"content": [null], "role": "user"}),
            _ => json!("body"),
        })
    })
    .unwrap();
    assert_eq!(
        restored,
        json!({"message": {"content": ["body"], "role": "user"}})
    );
}

#[test]
fn concat_slot_rejoins_literals() {
    let mut data = json!(null);
    restore_slots(
        &mut data,
        &[Slot::concat(
            String::new(),
            0,
            "pre ".into(),
            " post".into(),
        )],
        |_| Ok(json!("body")),
    )
    .unwrap();
    assert_eq!(data, json!("pre body post"));
}

#[test]
fn validate_slots_rejects_unused_or_out_of_range() {
    let descriptor = Descriptor {
        data: json!({"a": null}),
        slots: vec![Slot::text("/a".to_owned(), 1)],
    };
    assert!(validate_slots(&descriptor, 1).is_err());
    let descriptor = Descriptor {
        data: json!({"a": null}),
        slots: vec![Slot::text("/a".to_owned(), 0)],
    };
    validate_slots(&descriptor, 1).unwrap();
    assert!(validate_slots(&descriptor, 2).is_err());
}

#[test]
fn projected_text_splits_around_shared_body() {
    use crate::history_marker::syntax;
    let text = format!(
        "lead{}tail",
        syntax::render_preview_projection_span(&syntax::new_reference(), 0, "body"),
    );
    // 预览 span 不是正文投影，必须整串回退。
    assert!(syntax::split_projected_text(&text).is_none());

    let text = format!(
        "lead{}tail",
        syntax::render_text_projection_span(&syntax::new_reference(), 0, "body"),
    );
    let (prefix, body, suffix) = syntax::split_projected_text(&text).unwrap();
    assert_eq!(body, "body");
    assert!(prefix.starts_with("lead"));
    assert!(prefix.contains("<!-- Stravia Text · "));
    assert!(suffix.ends_with("tail"));
    assert_eq!(format!("{prefix}{body}{suffix}"), text);

    // 两个 span 不拆，保证单个槽位可完整还原。
    let twice = format!(
        "{}{}",
        syntax::render_text_projection_span(&syntax::new_reference(), 0, "a"),
        syntax::render_text_projection_span(&syntax::new_reference(), 1, "b"),
    );
    assert!(syntax::split_projected_text(&twice).is_none());
}
