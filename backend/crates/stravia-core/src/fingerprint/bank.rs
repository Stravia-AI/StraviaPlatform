use super::{FingerprintBankModel, FingerprintBankSummary, detector::OfflineDetector};
use anyhow::{Context, ensure};
use arc_swap::ArcSwapOption;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const SOURCES: [&str; 2] = [
    "https://lm.ikale.io/data/",
    "https://cdn.jsdmirror.com/npm/lmfpd-data@latest/",
];
const LIMIT: usize = 32 * 1024 * 1024;
const BUNDLE_LIMIT: usize = 256 * 1024;
const BANK: &str = "unified_bank.json";
const BIN: &str = "shared_detector.bin";

pub(super) struct LoadedBank {
    pub detector: OfflineDetector,
    pub models: Vec<FingerprintBankModel>,
    pub sha: String,
    pub(super) base: String,
}
pub(crate) struct Banks {
    root: PathBuf,
    offline: bool,
    pub(super) current: ArcSwapOption<LoadedBank>,
    refresh: tokio::sync::Mutex<()>,
}
impl Banks {
    pub fn new(root: PathBuf) -> Self {
        let dir = std::env::var_os("STRAVIA_FINGERPRINT_BANK_DIR").filter(|v| !v.is_empty());
        Self {
            offline: dir.is_some(),
            root: dir.map_or(root, PathBuf::from),
            current: Default::default(),
            refresh: Default::default(),
        }
    }
    pub fn summary(&self) -> FingerprintBankSummary {
        let bank = self.current.load();
        FingerprintBankSummary {
            available: bank.is_some(),
            read_only: self.offline,
            bank_version: bank.as_ref().map(|b| b.detector.version().into()),
            bank_sha256: bank.as_ref().map(|b| b.sha.clone()),
            models: bank.as_ref().map(|b| b.models.clone()).unwrap_or_default(),
        }
    }
    pub async fn open(&self) -> anyhow::Result<()> {
        let _guard = self.refresh.lock().await;
        if self.current.load().is_some() {
            return Ok(());
        }
        let root = self.root.clone();
        let offline = self.offline;
        let loaded = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<LoadedBank>> {
            if offline {
                return load(&root).map(Some);
            }
            let active = root.join("active.json");
            if !active.try_exists()? {
                return Ok(None);
            }
            let sha: String = serde_json::from_slice(&bounded(File::open(active)?, 256)?)?;
            ensure!(valid_sha(&sha));
            let b = load(&root.join("generations").join(&sha))?;
            ensure!(b.sha == sha);
            Ok(Some(b))
        })
        .await??;
        self.current.store(loaded.map(Arc::new));
        Ok(())
    }
    pub async fn refresh(&self) -> anyhow::Result<()> {
        let _guard = self.refresh.try_lock()?;
        ensure!(!self.offline, "read-only bank");
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(60))
            .build()?;
        for source in SOURCES {
            if let Ok((bundle, parts)) = download(&client, source).await {
                let root = self.root.clone();
                if let Ok(bank) =
                    tokio::task::spawn_blocking(move || install(&root, &bundle, &parts)).await?
                {
                    self.current.store(Some(Arc::new(bank)));
                    return Ok(());
                }
            }
        }
        anyhow::bail!("no valid fingerprint bank")
    }
}
fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn bounded(reader: impl Read, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit);
    Ok(bytes)
}
fn verify(data: &[u8], bundle: &Value) -> anyhow::Result<(String, String)> {
    // bundle 的 bytes 是压缩大小，但 sha256 对应解压后的完整二进制。
    let sha = hex::encode(Sha256::digest(data));
    ensure!(
        bundle["files"][BIN]["sha256"] == sha,
        "invalid detector digest"
    );
    let n = u32::from_le_bytes(data.first_chunk().context("invalid detector")?.to_owned()) as usize;
    let header: Value = serde_json::from_slice(
        data.get(4..)
            .and_then(|b| b.get(..n))
            .context("invalid header")?,
    )?;
    // lmfpd-data v1 不单独发布 base 摘要，校验受文件摘要覆盖的 header 与校准绑定。
    let base = header["base_sha256"]
        .as_str()
        .filter(|s| valid_sha(s))
        .context("invalid base digest")?;
    if !header["calibration"].is_null() {
        ensure!(header["calibration"]["binding"]["base_sha256"] == base)
    }
    if let Some(expected) = bundle.get("base_sha256") {
        ensure!(expected == base)
    }
    Ok((sha, base.into()))
}
fn load(path: &Path) -> anyhow::Result<LoadedBank> {
    let bundle: Value =
        serde_json::from_slice(&bounded(File::open(path.join(BANK))?, 16 * 1024 * 1024)?)?;
    let (sha, base) = verify(&bounded(File::open(path.join(BIN))?, LIMIT)?, &bundle)?;
    let models: Vec<FingerprintBankModel> = serde_json::from_value(bundle["models"].clone())?;
    ensure!(!models.is_empty() && models.iter().all(|m| !m.id.trim().is_empty()));
    let detector = OfflineDetector::load(path)?;
    Ok(LoadedBank {
        detector,
        models,
        sha,
        base,
    })
}
fn sync_dir(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
fn install(root: &Path, bundle: &[u8], compressed: &[u8]) -> anyhow::Result<LoadedBank> {
    let mut decoder = zstd::Decoder::new(compressed)?;
    decoder.window_log_max(25)?;
    let binary = bounded(decoder, LIMIT)?;
    let generations = root.join("generations");
    fs::create_dir_all(&generations)?;
    let stage = tempfile::tempdir_in(&generations)?;
    for (name, bytes) in [(BANK, bundle), (BIN, &binary[..])] {
        let mut f = File::create(stage.path().join(name))?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    let bank = load(stage.path())?;
    sync_dir(stage.path())?;
    let dest = generations.join(&bank.sha);
    if dest.try_exists()? {
        ensure!(load(&dest)?.sha == bank.sha)
    } else {
        fs::rename(stage.path(), dest)?;
        sync_dir(&generations)?;
    }
    let mut active = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut active, &bank.sha)?;
    active.as_file().sync_all()?;
    active.persist(root.join("active.json"))?;
    sync_dir(root)?;
    Ok(bank)
}
fn url(source: &str, part: Option<&str>) -> anyhow::Result<String> {
    ensure!(SOURCES.contains(&source));
    Ok(if let Some(p) = part {
        ensure!(
            p.starts_with("shared_detector.bin.")
                && p.ends_with(".zst")
                && p.len() < 160
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        );
        format!("{source}chunks/{p}")
    } else {
        format!("{source}bundle.json")
    })
}
async fn fetch(
    client: &reqwest::Client,
    url: String,
    bytes: &mut Vec<u8>,
    limit: usize,
) -> anyhow::Result<()> {
    let mut response = client.get(url).send().await?;
    ensure!(response.status() == 200);
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= limit - bytes.len());
        bytes.extend_from_slice(&chunk)
    }
    Ok(())
}
async fn download(client: &reqwest::Client, source: &str) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let mut raw = Vec::new();
    fetch(client, url(source, None)?, &mut raw, BUNDLE_LIMIT).await?;
    let bundle: Value = serde_json::from_slice(&raw)?;
    ensure!(
        bundle["schema"] == "lmfpd-data-v1" && bundle["detector_schema"] == "shared-detector-v2"
    );
    let file = &bundle["files"][BIN];
    let parts = file["parts"].as_array().context("missing parts")?;
    ensure!((1..=32).contains(&parts.len()));
    let mut bytes = Vec::new();
    for part in parts {
        fetch(
            client,
            url(source, Some(part.as_str().context("invalid part")?))?,
            &mut bytes,
            LIMIT,
        )
        .await?;
    }
    ensure!(file["bytes"] == bytes.len());
    Ok((raw, bytes))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_untrusted_data() {
        assert!(url("https://127.0.0.1/", None).is_err());
        assert!(url(SOURCES[0], Some("../bad")).is_err());
        assert!(
            verify(
                &[0; 4],
                &serde_json::json!({"files":{BIN:{"sha256":"bad"}}})
            )
            .is_err()
        );
        assert!(bounded(&[0; 10][..], 9).is_err());
    }
    #[tokio::test]
    async fn empty_cache_is_not_an_error() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let banks = Banks {
            root: dir.path().into(),
            offline: false,
            current: Default::default(),
            refresh: Default::default(),
        };
        banks.open().await?;
        assert!(!banks.summary().available);
        Ok(())
    }
    #[test]
    #[ignore = "requires a local lmfpd-data package"]
    fn local_package() -> anyhow::Result<()> {
        let path = PathBuf::from(std::env::var("LMFPD_TEST_PACKAGE")?);
        let bytes = fs::read(path.join("bundle.json"))?;
        let bundle: Value = serde_json::from_slice(&bytes)?;
        let mut compressed = Vec::new();
        for part in bundle["files"][BIN]["parts"].as_array().unwrap() {
            compressed.extend(fs::read(path.join("chunks").join(part.as_str().unwrap()))?);
        }
        let dir = tempfile::tempdir()?;
        let bank = install(dir.path(), &bytes, &compressed)?;
        assert!(!bank.models.is_empty());
        let mut bad = bundle;
        bad["files"][BIN]["sha256"] = Value::Null;
        assert!(install(dir.path(), &serde_json::to_vec(&bad)?, &compressed).is_err());
        assert_eq!(
            serde_json::from_slice::<String>(&fs::read(dir.path().join("active.json"))?)?,
            bank.sha
        );
        Ok(())
    }
}
