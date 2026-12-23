use std::{env, fs, path::PathBuf};

#[path = "../../crates/stravia-credential-protection/src/detection/identity.rs"]
mod identity;

fn main() {
    const SOURCE: &str =
        "../../crates/stravia-credential-protection/src/detection/betterleaks.toml";
    println!("cargo:rerun-if-changed={SOURCE}");
    let source = fs::read_to_string(SOURCE).expect("read Betterleaks snapshot");
    let snapshot: toml::Table = toml::from_str(&source).expect("parse Betterleaks snapshot");
    let mut ids: Vec<_> = snapshot["rules"]
        .as_array()
        .expect("Betterleaks rules")
        .iter()
        .map(|rule| rule["id"].as_str().expect("Betterleaks rule ID"))
        .collect();
    ids.sort_unstable();
    let mut names: Vec<_> = ids.iter().map(|id| identity::display_name(id)).collect();
    names.sort_unstable();

    // 只嵌入可公开的身份，不把检测表达式、描述或检测引擎带入 CLI。
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("missing OUT_DIR"));
    fs::write(
        out.join("builtin_rule_identities.rs"),
        format!("const IDS: &[&str] = &{ids:?};\nconst NAMES: &[&str] = &{names:?};\n"),
    )
    .expect("write builtin rule identities");
}
