use std::io::Read;
use stravia_admin::GatewayAdminExt;

use base64::Engine;
use futures::StreamExt;
use stravia_admin::{BundleRequest, BundleResourceKind, ObservationStream, ObservationUpdate};
use stravia_core::Gateway;

pub(crate) async fn finished_observation(
    gateway: &Gateway,
    observations: &mut ObservationStream,
) -> anyhow::Result<(String, String)> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut live = String::new();
        while let Some(update) = observations.next().await {
            if let ObservationUpdate::Change(event) = update {
                // 准备阶段失败只有结构化事件，不能仅检查已开始输出的文本块。
                live.push_str(&serde_json::to_string(&event)?);
                if event.kind == "run_finished" {
                    let id = event
                        .interaction_id
                        .expect("finished run has an interaction");
                    let detail = gateway
                        .admin()
                        .observation_interaction(&id, Default::default())
                        .await?;
                    live.push_str(&serde_json::to_string(&detail)?);
                    return Ok((id, live));
                }
            }
        }
        anyhow::bail!("observation stream ended before the run finished")
    })
    .await?
}

pub(crate) fn wire_payload_bytes(record: &serde_json::Value) -> anyhow::Result<Vec<u8>> {
    let payload = record["payload"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("wire record payload is not byte-backed"))?;
    if record["payload_encoding"] == "base64" {
        return base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(Into::into);
    }
    Ok(payload.as_bytes().to_vec())
}

pub(crate) async fn observation_bundle_records(
    gateway: &Gateway,
    interaction_id: &str,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let admin = gateway.admin();
    let ticket = admin
        .issue_observation_bundle_ticket(BundleRequest {
            kind: BundleResourceKind::Interaction,
            resource_id: interaction_id.to_owned(),
            through_sequence: None,
        })
        .await?;
    let token = ticket
        .download_url
        .rsplit('/')
        .next()
        .expect("bundle ticket URL contains its token");
    let mut stream = admin.consume_observation_bundle_ticket(token).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let mut records = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if !entry.name()?.ends_with("/events.jsonl") {
            continue;
        }
        let mut text = String::new();
        entry.read_to_string(&mut text)?;
        records.extend(
            text.lines()
                .map(serde_json::from_str)
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok(records)
}
