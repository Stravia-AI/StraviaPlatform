//! 将分发组件或合成夹具通过真实的预览、确认流程安装到测试 Gateway。
//! 先安装，再绑定 Provider，避免安装预览把既有连接判为不兼容。

use std::path::PathBuf;

use anyhow::Context as _;
use serde::Deserialize;

use crate::Gateway;
use crate::plugin::ConfirmPluginUpdate;

#[derive(Deserialize)]
struct DistributionRecord {
    vendor_id: String,
    file: String,
}

fn distribution_directory() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-plugins-all")
}

fn fixture_directory() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-test-fixtures")
}

/// Install a synthetic SDK test fixture Wasm (`target/vendor-test-fixtures/<fixture_name>.wasm`)
/// through the real preview + confirm path without depending on any dedicated vendor plugin.
pub async fn install_test_fixture_vendor(
    gateway: &Gateway,
    fixture_name: &str,
) -> anyhow::Result<String> {
    let artifact_path = fixture_directory().join(format!("{fixture_name}.wasm"));
    let component = std::fs::read(&artifact_path).with_context(|| {
        format!(
            "missing synthetic test fixture {}; run `task build:vendor-fixtures`",
            artifact_path.display()
        )
    })?;
    let preview = gateway.admin().preview_vendor_plugin(component).await?;
    let vendor_id = preview.vendor_id.clone();
    gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    Ok(vendor_id)
}

pub async fn install_distributed_vendor(gateway: &Gateway, vendor_id: &str) -> anyhow::Result<()> {
    let directory = distribution_directory();
    let manifest_path = directory.join("manifest.json");
    let records: Vec<DistributionRecord> =
        serde_json::from_slice(&std::fs::read(&manifest_path).with_context(|| {
            format!(
                "missing Vendor distribution manifest {}; run `task build:vendors:all`",
                manifest_path.display()
            )
        })?)?;
    let record = records
        .into_iter()
        .find(|record| record.vendor_id == vendor_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "vendor `{vendor_id}` is missing from distribution manifest {}; run `task build:vendors:all`",
                manifest_path.display()
            )
        })?;
    let artifact_path = directory.join(&record.file);
    let component = std::fs::read(&artifact_path).with_context(|| {
        format!(
            "missing Vendor distribution artifact {}; run `task build:vendors:all`",
            artifact_path.display()
        )
    })?;
    let preview = gateway.admin().preview_vendor_plugin(component).await?;
    anyhow::ensure!(
        preview.vendor_id == vendor_id,
        "distribution artifact for {vendor_id} previews as {}",
        preview.vendor_id
    );
    gateway
        .admin()
        .confirm_vendor_plugin(ConfirmPluginUpdate {
            preview_id: preview.id,
            allow_data_discard: false,
        })
        .await?;
    Ok(())
}
