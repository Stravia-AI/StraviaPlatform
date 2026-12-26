use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::Deserialize;
use stravia_runtime_contract::protocol::ir::canonical::{hash_bytes, hash_hex};

#[derive(Deserialize)]
struct ComponentRecord {
    vendor_id: String,
    version: String,
    file: String,
    sha256: String,
}

fn main() -> anyhow::Result<()> {
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").context("missing CARGO_MANIFEST_DIR")?,
    );
    let output = PathBuf::from(std::env::var_os("OUT_DIR").context("missing OUT_DIR")?);
    let zstd_level = if matches!(std::env::var("OPT_LEVEL").as_deref(), Ok("3" | "s" | "z")) {
        19
    } else {
        9
    };

    pack_migrations(
        &manifest_dir,
        "migrations/sqlite",
        &output.join("sqlite_migrations.zst"),
        zstd_level,
    )?;
    pack_migrations(
        &manifest_dir,
        "migrations/postgres",
        &output.join("postgres_migrations.zst"),
        zstd_level,
    )?;
    compress_asset(
        &manifest_dir,
        "assets/providers.stravia.json",
        &output.join("providers.stravia.json.zst"),
        zstd_level,
    )?;
    compress_asset(
        &manifest_dir,
        "assets/canonical-models.stravia.json",
        &output.join("canonical-models.stravia.json.zst"),
        zstd_level,
    )?;

    let root = manifest_dir
        .ancestors()
        .nth(3)
        .context("Core is outside the workspace layout")?;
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
    let (target_subdir, rel_dir) = if bundle_all {
        (
            "target/vendor-plugins-all",
            "../../../target/vendor-plugins-all",
        )
    } else {
        ("target/vendor-plugins", "../../../target/vendor-plugins")
    };
    let directory = root.join(target_subdir);
    let manifest = directory.join("manifest.json");
    println!("cargo:rerun-if-changed={rel_dir}/manifest.json");
    let records: Vec<ComponentRecord> =
        serde_json::from_slice(&fs::read(&manifest).with_context(|| {
            let task = if bundle_all {
                "task build:vendors:all"
            } else {
                "task build:vendors"
            };
            format!("builtin components are missing; run `{task}` before invoking Cargo directly")
        })?)?;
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
        println!("cargo:rerun-if-changed={rel_dir}/{}", record.file);
        let precompressed_path = directory.join(format!("{}.zst", record.file));
        if precompressed_path.is_file() {
            println!("cargo:rerun-if-changed={rel_dir}/{}.zst", record.file);
        }
        selected.push((record, path, precompressed_path));
    }

    // 按原始声明顺序并行校验与压缩，保留确定性的生成代码顺序；
    // 若存在由上游预生成的同摘要 .wasm.zst（如 Nix 独立 vendorPlugins 层），
    // 解压校验字节完全一致后直接复用，避免重复执行高压缩级 zstd。
    let prepared: Vec<(String, String, usize, String)> = std::thread::scope(|scope| {
        let handles: Vec<_> = selected
            .into_iter()
            .map(|(record, path, precompressed_path)| {
                let output = &output;
                scope.spawn(move || -> anyhow::Result<(String, String, usize, String)> {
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
                    let compressed_name = format!("{}.wasm.zst", record.vendor_id);
                    let compressed_path = output.join(&compressed_name);
                    fs::write(&compressed_path, &compressed)?;
                    Ok((
                        record.vendor_id,
                        record.sha256,
                        component.len(),
                        compressed_name,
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
    for (vendor_id, sha256, uncompressed_len, compressed_name) in prepared {
        let include_rel = format!("/{compressed_name}");
        source.push_str(&format!(
            "    BundledComponent {{\n\
             \x20       vendor_id: {:?},\n\
             \x20       sha256: {:?},\n\
             \x20       uncompressed_len: {},\n\
             \x20       zstd_bytes: include_bytes!(concat!(env!(\"OUT_DIR\"), {:?})),\n\
             \x20   }},\n",
            vendor_id, sha256, uncompressed_len, include_rel
        ));
    }
    source.push_str("];\n");
    fs::write(output.join("vendor_components.rs"), source)?;
    Ok(())
}

/// 将指定目录下的 SQLx 迁移脚本按与 `sqlx::migrate!` 一致的规则解析并经 zstd 打包。
fn pack_migrations(
    manifest_dir: &Path,
    rel_dir: &str,
    out_path: &Path,
    zstd_level: i32,
) -> anyhow::Result<()> {
    let dir = manifest_dir.join(rel_dir);
    println!("cargo:rerun-if-changed={rel_dir}");
    let mut entries: Vec<(i64, String, String, String, bool)> = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy().into_owned();
        let Some((ver_str, rest)) = file_name.split_once('_') else {
            ensure!(
                !file_name.ends_with(".sql"),
                "invalid migration filename {}",
                path.display()
            );
            continue;
        };
        if !rest.ends_with(".sql") {
            continue;
        }
        ensure!(
            !rest.ends_with(".up.sql") && !rest.ends_with(".down.sql"),
            "reversible migrations are not supported by packed migrator: {}",
            path.display()
        );
        let version: i64 = ver_str
            .parse()
            .with_context(|| format!("parse migration version in {}", path.display()))?;
        let description = rest.trim_end_matches(".sql").replace('_', " ");
        let sql = fs::read_to_string(&path)
            .with_context(|| format!("read migration {}", path.display()))?;
        let no_tx = sql.starts_with("-- no-transaction");
        entries.push((version, file_name, description, sql, no_tx));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut raw = Vec::new();
    raw.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (version, file_name, description, sql, no_tx) in &entries {
        println!("cargo:rerun-if-changed={rel_dir}/{file_name}");
        raw.extend_from_slice(&version.to_le_bytes());
        raw.push(u8::from(*no_tx));
        raw.extend_from_slice(&(description.len() as u32).to_le_bytes());
        raw.extend_from_slice(description.as_bytes());
        raw.extend_from_slice(&(sql.len() as u32).to_le_bytes());
        raw.extend_from_slice(sql.as_bytes());
    }
    let compressed = zstd::bulk::compress(&raw, zstd_level)
        .with_context(|| format!("compress migrations from {}", dir.display()))?;
    fs::write(out_path, compressed)?;
    Ok(())
}

fn compress_asset(
    manifest_dir: &Path,
    rel_src: &str,
    out_path: &Path,
    zstd_level: i32,
) -> anyhow::Result<()> {
    let src = manifest_dir.join(rel_src);
    println!("cargo:rerun-if-changed={rel_src}");
    let raw = fs::read(&src).with_context(|| format!("read asset {}", src.display()))?;
    let compressed = zstd::bulk::compress(&raw, zstd_level)
        .with_context(|| format!("compress asset {}", src.display()))?;
    fs::write(out_path, compressed)?;
    Ok(())
}
