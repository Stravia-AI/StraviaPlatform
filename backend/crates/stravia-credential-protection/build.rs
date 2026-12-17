use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("missing CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("missing OUT_DIR"));
    let zstd_level = if matches!(std::env::var("OPT_LEVEL").as_deref(), Ok("3" | "s" | "z")) {
        19
    } else {
        9
    };

    compress(
        &manifest_dir.join("src/detection/betterleaks.toml"),
        &out_dir.join("betterleaks.toml.zst"),
        zstd_level,
    );
    compress(
        &manifest_dir.join("src/detection/words.txt"),
        &out_dir.join("words.txt.zst"),
        zstd_level,
    );
}

fn compress(src: &Path, dst: &Path, level: i32) {
    println!("cargo:rerun-if-changed={}", src.display());
    let raw = fs::read(src).unwrap_or_else(|e| panic!("failed to read {}: {e}", src.display()));
    let compressed = zstd::bulk::compress(&raw, level)
        .unwrap_or_else(|e| panic!("failed to compress {}: {e}", src.display()));
    fs::write(dst, compressed).unwrap_or_else(|e| panic!("failed to write {}: {e}", dst.display()));
}
