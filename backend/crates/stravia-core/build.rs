use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::Deserialize;
use stravia_runtime_contract::protocol::ir::canonical::{hash_bytes, hash_hex};

#[path = "../stravia-vendor-sdk/build-support/messages.rs"]
mod messages;

#[derive(Deserialize)]
struct ComponentRecord {
    vendor_id: String,
    version: String,
    file: String,
    sha256: String,
}

fn main() -> anyhow::Result<()> {
    messages::generate().expect("compile host language catalogs");
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").context("missing CARGO_MANIFEST_DIR")?,
    );
    // sqlx::migrate! 只跟踪已有文件；目录跟踪确保新增迁移也触发重新嵌入。
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("migrations").display()
    );
    let root = manifest_dir
        .ancestors()
        .nth(3)
        .context("Core is outside the workspace layout")?;
    let output = PathBuf::from(std::env::var_os("OUT_DIR").context("missing OUT_DIR")?);
    println!("cargo:rerun-if-env-changed=STRAVIA_NO_BUNDLED_VENDORS");
    if cfg!(feature = "no-bundled-vendors")
        || std::env::var_os("STRAVIA_NO_BUNDLED_VENDORS")
            .is_some_and(|value| !value.is_empty() && value != "0")
    {
        let empty = "pub(crate) struct BundledComponent {\n\
             \x20   pub(crate) vendor_id: &'static str,\n\
             \x20   pub(crate) sha256: &'static str,\n\
             \x20   pub(crate) uncompressed_len: usize,\n\
             \x20   pub(crate) zstd_bytes: &'static [u8],\n\
             }\n\n\
             pub(crate) static COMPONENTS: &[BundledComponent] = &[];\n";
        fs::write(output.join("vendor_components.rs"), empty)?;
        return Ok(());
    }
    let bundle_all = cfg!(feature = "bundled-vendors");
    let directory = root.join(if bundle_all {
        "target/vendor-plugins-all"
    } else {
        "target/vendor-plugins"
    });
    let manifest = directory.join("manifest.json");
    println!("cargo:rerun-if-changed={}", manifest.display());
    let records: Vec<ComponentRecord> =
        serde_json::from_slice(&fs::read(&manifest).with_context(|| {
            let task = if bundle_all {
                "task build:vendors:all"
            } else {
                "task build:vendors"
            };
            format!("builtin components are missing; run `{task}` before invoking Cargo directly")
        })?)?;
    let zstd_level = if std::env::var("OPT_LEVEL").as_deref() == Ok("3") {
        19
    } else {
        9
    };
    let mut seen = BTreeSet::new();
    let mut selected = Vec::new();
    // 按 manifest.json 声明打包组件（由 backend/vendor-plugins.toml 驱动，不再硬编码厂商名）。
    for record in records {
        ensure!(
            seen.insert(record.vendor_id.clone()),
            "duplicate builtin vendor id"
        );
        ensure!(
            !record.vendor_id.is_empty()
                && record
                    .vendor_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)),
            "invalid builtin vendor id"
        );
        ensure!(
            !record.version.is_empty(),
            "builtin component version is missing"
        );
        ensure!(
            Path::new(&record.file)
                .file_name()
                .is_some_and(|name| name == record.file.as_str()),
            "builtin component filename must not contain a directory"
        );
        let path = directory.join(&record.file);
        println!("cargo:rerun-if-changed={}", path.display());
        let precompressed_path = directory.join(format!("{}.zst", record.file));
        if precompressed_path.is_file() {
            println!("cargo:rerun-if-changed={}", precompressed_path.display());
        }
        selected.push((record, path, precompressed_path));
    }

    // 按原始声明顺序并行校验与压缩，保留确定性的生成代码顺序；
    // 若存在由上游预生成的同摘要 .wasm.zst（如 Nix 独立 vendorPlugins 层），
    // 解压校验字节完全一致后直接复用，避免重复执行高压缩级 zstd。
    let prepared: Vec<(String, String, usize, PathBuf)> = std::thread::scope(|scope| {
        let handles: Vec<_> = selected
            .into_iter()
            .map(|(record, path, precompressed_path)| {
                let output = &output;
                scope.spawn(move || -> anyhow::Result<(String, String, usize, PathBuf)> {
                    let component = fs::read(&path).with_context(|| {
                        format!("missing builtin component for {}", record.vendor_id)
                    })?;
                    ensure!(
                        hash_hex(&hash_bytes(&component)) == record.sha256,
                        "builtin component digest mismatch for {}; rebuild with `task build:vendors`",
                        record.vendor_id
                    );
                    let compressed = if precompressed_path.is_file() {
                        let precompressed = fs::read(&precompressed_path).with_context(|| {
                            format!(
                                "read precompressed builtin component for {}",
                                record.vendor_id
                            )
                        })?;
                        let decompressed =
                            zstd::bulk::decompress(&precompressed, component.len()).with_context(
                                || {
                                    format!(
                                        "verify precompressed builtin component for {}",
                                        record.vendor_id
                                    )
                                },
                            )?;
                        ensure!(
                            decompressed == component,
                            "precompressed builtin component mismatch for {}",
                            record.vendor_id
                        );
                        precompressed
                    } else {
                        zstd::bulk::compress(&component, zstd_level).with_context(|| {
                            format!("compress builtin component for {}", record.vendor_id)
                        })?
                    };
                    let compressed_path = output.join(format!("{}.wasm.zst", record.vendor_id));
                    fs::write(&compressed_path, &compressed)?;
                    Ok((
                        record.vendor_id,
                        record.sha256,
                        component.len(),
                        compressed_path,
                    ))
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("builtin component worker panicked")))
            })
            .collect::<anyhow::Result<Vec<_>>>()
    })?;

    let mut source = String::from(
        "pub(crate) struct BundledComponent {\n\
         \x20   pub(crate) vendor_id: &'static str,\n\
         \x20   pub(crate) sha256: &'static str,\n\
         \x20   pub(crate) uncompressed_len: usize,\n\
         \x20   pub(crate) zstd_bytes: &'static [u8],\n\
         }\n\n\
         pub(crate) static COMPONENTS: &[BundledComponent] = &[\n",
    );
    for (vendor_id, sha256, uncompressed_len, compressed_path) in prepared {
        source.push_str(&format!(
            "    BundledComponent {{\n\
             \x20       vendor_id: {:?},\n\
             \x20       sha256: {:?},\n\
             \x20       uncompressed_len: {},\n\
             \x20       zstd_bytes: include_bytes!({:?}),\n\
             \x20   }},\n",
            vendor_id,
            sha256,
            uncompressed_len,
            compressed_path.to_string_lossy()
        ));
    }
    source.push_str("];\n");
    fs::write(output.join("vendor_components.rs"), source)?;
    Ok(())
}
