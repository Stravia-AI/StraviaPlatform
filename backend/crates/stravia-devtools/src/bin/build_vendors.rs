use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
}

#[derive(Deserialize)]
struct VendorPluginsManifest {
    plugins: Vec<PluginEntry>,
}

#[derive(Deserialize)]
struct PluginEntry {
    vendor_id: String,
    package: String,
    #[serde(default)]
    bundled: bool,
}

#[derive(Serialize)]
struct ComponentRecord<'a> {
    vendor_id: &'a str,
    version: &'a str,
    file: String,
    sha256: String,
}

fn main() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .context("devtools crate is outside the expected workspace layout")?;

    let mut manifest_path = root.join("backend/vendor-plugins.toml");
    let mut output_override: Option<PathBuf> = None;
    let mut all = false;
    let mut only: Option<Vec<String>> = None;

    for argument in std::env::args().skip(1) {
        if argument == "--all" {
            all = true;
        } else if let Some(names) = argument.strip_prefix("--only=") {
            let parsed: Vec<String> = names
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
            ensure!(!parsed.is_empty(), "empty --only plugin selection");
            only = Some(parsed);
            all = true;
        } else if let Some(path) = argument.strip_prefix("--manifest=") {
            manifest_path = PathBuf::from(path);
        } else if let Some(path) = argument.strip_prefix("--output=") {
            output_override = Some(PathBuf::from(path));
        } else {
            anyhow::bail!("unknown argument: {argument}");
        }
    }

    let manifest_raw = fs::read_to_string(&manifest_path).with_context(|| {
        format!(
            "cannot read vendor plugin manifest {}",
            manifest_path.display()
        )
    })?;
    let manifest: VendorPluginsManifest = toml::from_str(&manifest_raw).with_context(|| {
        format!(
            "cannot parse vendor plugin manifest {}",
            manifest_path.display()
        )
    })?;

    let mut seen_ids = BTreeSet::new();
    for entry in &manifest.plugins {
        ensure!(
            !entry.vendor_id.is_empty() && !entry.package.is_empty(),
            "vendor plugin manifest entry must specify non-empty vendor_id and package"
        );
        ensure!(
            seen_ids.insert(entry.vendor_id.as_str()),
            "duplicate vendor_id `{}` in {}",
            entry.vendor_id,
            manifest_path.display()
        );
    }

    if let Some(selected_ids) = &only {
        for name in selected_ids {
            let valid = manifest
                .plugins
                .iter()
                .any(|entry| !entry.bundled && entry.vendor_id == *name);
            ensure!(valid, "invalid plugin selection: {name}");
        }
    }

    let selected: Vec<&PluginEntry> = manifest
        .plugins
        .iter()
        .filter(|entry| {
            if let Some(selected_ids) = &only {
                selected_ids.iter().any(|name| name == &entry.vendor_id)
            } else if all {
                true
            } else {
                entry.bundled
            }
        })
        .collect();

    let output = output_override.unwrap_or_else(|| {
        root.join(if only.is_some() {
            "target/vendor-plugins-selected"
        } else if all {
            "target/vendor-plugins-all"
        } else {
            "target/vendor-plugins"
        })
    });
    // 不使用父 cargo run 的 target 锁；guest 构建也不能继承本机链接器参数。
    let guest_target = root.join("target/vendor-guest-build");
    fs::create_dir_all(&output)?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());

    let metadata = Command::new(&cargo)
        .current_dir(root)
        .args(["metadata", "--locked", "--no-deps", "--format-version=1"])
        .output()?;
    ensure!(
        metadata.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&metadata.stderr)
    );
    let packages = serde_json::from_slice::<Metadata>(&metadata.stdout)?.packages;
    let versions: BTreeMap<_, _> = packages.into_iter().map(|p| (p.name, p.version)).collect();

    // 独立 Cargo 进程保持 guest feature 隔离；分道避免争用 target 锁。
    // 只并发编译，仍按清单顺序校验与发布。
    let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
    let lane_target = |lane: usize| {
        if lane == 0 {
            guest_target.clone()
        } else {
            guest_target.join(format!("lane-{lane}"))
        }
    };
    let build = |lane: usize| -> anyhow::Result<()> {
        let target = lane_target(lane);
        for entry in selected.iter().skip(lane).step_by(lanes) {
            let mut command = Command::new(&cargo);
            command
                .current_dir(root)
                .args([
                    "build",
                    "--locked",
                    "--profile",
                    "wasm-release",
                    "--lib",
                    "--target",
                    "wasm32-wasip2",
                    "--target-dir",
                ])
                .arg(&target)
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_ENCODED_RUSTFLAGS");
            command.args(["--package", &entry.package]);
            let status = command
                .status()
                .context("cannot start vendor component build")?;
            ensure!(
                status.success(),
                "vendor component build failed: {}",
                entry.package
            );
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..lanes.min(selected.len()))
            .map(|lane| scope.spawn(move || build(lane)))
            .collect();
        for handle in handles {
            handle
                .join()
                .map_err(|_| anyhow::anyhow!("vendor build worker panicked"))??;
        }
        Ok::<_, anyhow::Error>(())
    })?;
    let mut records = Vec::with_capacity(selected.len());
    for (index, entry) in selected.into_iter().enumerate() {
        let version = versions
            .get(&entry.package)
            .with_context(|| format!("unknown workspace package {}", entry.package))?;
        let source = lane_target(index % lanes)
            .join("wasm32-wasip2/wasm-release")
            .join(format!("{}.wasm", entry.package.replace('-', "_")));
        let artifact_digest = digest(&source)?;
        let filename = format!("{}-{artifact_digest}.wasm", entry.vendor_id);
        let destination = output.join(&filename);
        if !destination.exists() || digest(&destination)? != artifact_digest {
            let pending = PendingFile::new(&output);
            fs::copy(&source, &pending.path)?;
            OpenOptions::new()
                .write(true)
                .open(&pending.path)?
                .sync_all()?;
            fs::rename(&pending.path, &destination)?;
        }
        records.push(ComponentRecord {
            vendor_id: &entry.vendor_id,
            version,
            file: filename,
            sha256: artifact_digest,
        });
    }
    // 全部成功后才发布索引，旧索引始终指向完整、不可变的产物集合。
    let pending = PendingFile::new(&output);
    let mut file = File::create(&pending.path)?;
    serde_json::to_writer_pretty(&mut file, &records)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&pending.path, output.join("manifest.json"))?;
    println!(
        "Built {} self-contained vendor components in {}",
        records.len(),
        output.display()
    );
    Ok(())
}

fn digest(path: &Path) -> anyhow::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let length = file.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(hex)
}

struct PendingFile {
    path: PathBuf,
}

impl PendingFile {
    fn new(directory: &Path) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self {
            path: directory.join(format!(".pending-{}-{nanos}-{seq}", std::process::id())),
        }
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "could not remove pending component file {}: {error}",
                self.path.display()
            );
        }
    }
}
