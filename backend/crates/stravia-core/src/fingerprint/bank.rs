use super::{
    FingerprintBankModel, FingerprintBankSummary, FingerprintProbeError as Error,
    detector::OfflineDetector,
};
use crate::outbound_proxy::ResolvedOutboundProxy;
use anyhow::{Context, ensure};
use arc_swap::ArcSwapOption;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stravia_web_access_contract::address_policy::{allows_url, is_public_ip};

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
                return load_offline(&root).map(Some);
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
    pub async fn refresh(&self, proxy: &ResolvedOutboundProxy) -> Result<(), Error> {
        let _guard = self.refresh.try_lock().map_err(|_| Error::InProgress)?;
        if self.offline {
            return Err(Error::BankUnavailable);
        }
        self.download_and_install(proxy)
            .await
            .map_err(|_| Error::RefreshFailed)
    }
    async fn download_and_install(&self, proxy: &ResolvedOutboundProxy) -> anyhow::Result<()> {
        let configure = proxy.reqwest_client_config()?;
        let client = configure(reqwest::Client::builder())
            .dns_resolver(Arc::new(BankResolver {
                direct: matches!(proxy, ResolvedOutboundProxy::Direct),
            }))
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
struct BankResolver {
    direct: bool,
}
impl Resolve for BankResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let self_direct = self.direct;
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            // 也覆盖系统代理绕过规则命中的直连；管理员配置的代理本身允许部署在内网。
            if self_direct
                || SOURCES.iter().any(|s| {
                    reqwest::Url::parse(s).expect("fixed bank URL").host_str()
                        == Some(name.as_str())
                })
            {
                validate_addresses(&addresses)?;
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}
fn validate_addresses(addresses: &[std::net::SocketAddr]) -> anyhow::Result<()> {
    ensure!(
        !addresses.is_empty() && addresses.iter().all(|a| is_public_ip(a.ip())),
        "invalid bank address"
    );
    Ok(())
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
fn verify(data: &[u8], bundle: &Value, require_digest: bool) -> anyhow::Result<(String, String)> {
    // bundle 的 bytes 是压缩大小，但 sha256 对应解压后的完整二进制。
    let sha = hex::encode(Sha256::digest(data));
    ensure!(
        (!require_digest && bundle.get("files").is_none()) || bundle["files"][BIN]["sha256"] == sha,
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
fn load_offline(root: &Path) -> anyhow::Result<LoadedBank> {
    // SDK 只接受 unified_bank.json。用只含两份有界快照的临时目录，避免修改离线源或校验后换文件。
    let bundled = root.join("bundle.json").try_exists()?;
    let name = if bundled { "bundle.json" } else { BANK };
    let raw = bounded(File::open(root.join(name))?, 16 * 1024 * 1024)?;
    let data = bounded(File::open(root.join(BIN))?, LIMIT)?;
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join(BANK), &raw)?;
    fs::write(dir.path().join(BIN), &data)?;
    decode_bank(dir.path(), &raw, &data, bundled)
}
fn load(path: &Path) -> anyhow::Result<LoadedBank> {
    decode_bank(
        path,
        &bounded(File::open(path.join(BANK))?, 16 * 1024 * 1024)?,
        &bounded(File::open(path.join(BIN))?, LIMIT)?,
        true,
    )
}
fn decode_bank(
    path: &Path,
    raw: &[u8],
    data: &[u8],
    require_digest: bool,
) -> anyhow::Result<LoadedBank> {
    let bundle: Value = serde_json::from_slice(raw)?;
    let (sha, base) = verify(data, &bundle, require_digest)?;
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
        let _ = stage.keep();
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
fn checked_url(raw: &str) -> anyhow::Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw)?;
    ensure!(allows_url(&url), "invalid bank URL");
    Ok(url)
}
async fn fetch(
    client: &reqwest::Client,
    url: String,
    bytes: &mut Vec<u8>,
    limit: usize,
) -> anyhow::Result<()> {
    let mut response = client.get(checked_url(&url)?).send().await?;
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
                &serde_json::json!({"files":{BIN:{"sha256":"bad"}}}),
                true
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
        let _guard = banks.refresh.lock().await;
        assert!(matches!(
            banks.refresh(&ResolvedOutboundProxy::Direct).await,
            Err(Error::InProgress)
        ));
        Ok(())
    }
    #[test]
    fn rejects_non_public_literals_and_mixed_dns() -> anyhow::Result<()> {
        let public = "1.1.1.1:443".parse()?;
        validate_addresses(&[public])?;
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "224.0.0.1",
            "[::1]",
            "[fe80::1]",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(checked_url(&format!("https://{host}/")).is_err());
            assert!(validate_addresses(&[public, format!("{host}:443").parse()?]).is_err());
        }
        Ok(())
    }
    #[test]
    fn offline_bank_formats_and_managed_integrity() -> anyhow::Result<()> {
        use serde_json::json;
        // 构造只有一个模型的 shared-detector-v2，维度遵循 lmfpd 的解码约束。
        let params = |n| json!({"mean":vec![0;n], "scale":vec![1;n]});
        let block = |n| json!({"feature_mean":vec![0;n],"feature_scale":vec![1;n],"centroids":[vec![0;n]],"nuisance_basis":[]});
        let mut ordered = block(74);
        ordered["environment_centroids"] = json!([[vec![0; 74]]]);
        let base = "a".repeat(64);
        let header = serde_json::to_vec(&json!({
            "schema":"shared-detector-v2", "model_ids":["m"], "response_counts":[1], "bank_built_at":"v1", "base_sha256":base,
            "ranker":{
                "head_params":[params(355),params(74)],"full_params":[params(355),params(74)],
                "lda_weights":[vec![0;429]],"lda_bias":[0],"references":[[vec![0;429]]],
                "bank":{"hellinger":block(355),"ordered_blocks":ordered},"blend":{"frequency":1,"positional":0},
                "positional":{"params":[params(355),params(74),params(102),params(220)],"weights":[vec![0;751]],"bias":[0]}
            }
        }))?;
        let mut data = (header.len() as u32).to_le_bytes().to_vec();
        data.extend(header);
        data.resize(data.len().next_multiple_of(4), 0);
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut bank = json!({"built_at":"v1","models":[{"id":"m","display_name":"M","family":"m","family_name":"M","response_count":1}]});
        fs::write(root.join(BIN), &data)?;
        fs::write(root.join(BANK), serde_json::to_vec(&bank)?)?;
        assert_eq!(load_offline(root)?.base, base);
        assert!(load(root).is_err());
        fs::rename(root.join(BANK), root.join("bundle.json"))?;
        assert!(load_offline(root).is_err());
        bank["files"] = json!({BIN:{"sha256":hex::encode(Sha256::digest(&data))}});
        fs::write(root.join("bundle.json"), serde_json::to_vec(&bank)?)?;
        assert_eq!(load_offline(root)?.models[0].id, "m");
        bank["files"][BIN]["sha256"] = json!("bad");
        fs::write(root.join("bundle.json"), serde_json::to_vec(&bank)?)?;
        assert!(load_offline(root).is_err());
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
