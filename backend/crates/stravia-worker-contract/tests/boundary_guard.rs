use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const CRATE_NAME: &str = "stravia-worker-contract";
const EXPECTED_LICENSE: &str = "MIT OR Apache-2.0";
const EXPECTED_VERSION: &str = "1.0.0";

const FORBIDDEN_TRANSITIVE_CRATES: &[&str] = &[
    "tokio", "reqwest", "axum", "sqlx", "wasmtime", "tauri", "anyhow", "url",
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| {
        panic!("failed to read directory {}: {err}", dir.display());
    });
    for entry in entries {
        let entry = entry.unwrap_or_else(|err| {
            panic!("failed to read directory entry in {}: {err}", dir.display());
        });
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn license_and_transitive_dependency_closure_guard() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--manifest-path")
        .arg(&manifest_path)
        .output()
        .expect("failed to execute cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let metadata: Value =
        serde_json::from_slice(&output.stdout).expect("cargo metadata returned invalid JSON");

    let packages = metadata["packages"]
        .as_array()
        .expect("cargo metadata missing packages array");
    let mut pkg_by_id: BTreeMap<&str, &Value> = BTreeMap::new();
    let mut root_id: Option<&str> = None;

    for pkg in packages {
        let id = pkg["id"].as_str().expect("package missing id");
        let name = pkg["name"].as_str().expect("package missing name");
        pkg_by_id.insert(id, pkg);
        if name == CRATE_NAME {
            assert!(
                root_id.is_none(),
                "found duplicate {CRATE_NAME} package entries in cargo metadata"
            );
            root_id = Some(id);
        }
    }

    let root_id = root_id.expect("stravia-worker-contract missing from cargo metadata");
    let root_pkg = pkg_by_id[root_id];
    assert_eq!(
        root_pkg["license"].as_str(),
        Some(EXPECTED_LICENSE),
        "{CRATE_NAME} must declare independent license {EXPECTED_LICENSE}"
    );
    assert_eq!(
        root_pkg["version"].as_str(),
        Some(EXPECTED_VERSION),
        "{CRATE_NAME} must declare independent version {EXPECTED_VERSION}"
    );

    let nodes = metadata["resolve"]["nodes"]
        .as_array()
        .expect("cargo metadata missing resolve.nodes");
    let mut deps_by_id: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for node in nodes {
        let id = node["id"].as_str().expect("resolve node missing id");
        let deps = node["dependencies"]
            .as_array()
            .expect("resolve node missing dependencies")
            .iter()
            .map(|dep| dep.as_str().expect("dependency id must be string"))
            .collect();
        deps_by_id.insert(id, deps);
    }

    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    visited.insert(root_id);
    queue.push_back(root_id);

    while let Some(pkg_id) = queue.pop_front() {
        if let Some(deps) = deps_by_id.get(pkg_id) {
            for &dep_id in deps {
                if visited.insert(dep_id) {
                    queue.push_back(dep_id);
                }
            }
        }
    }

    // Sanity check: serde + serde_json + thiserror transitive closure is non-trivial.
    assert!(
        visited.len() > 3,
        "unexpectedly small transitive dependency closure: {:?}",
        visited
    );

    for pkg_id in visited {
        let pkg = pkg_by_id
            .get(pkg_id)
            .unwrap_or_else(|| panic!("resolved package id missing from packages: {pkg_id}"));
        let name = pkg["name"].as_str().expect("package missing name");
        let license = pkg["license"].as_str().unwrap_or_default();
        let license_upper = license.to_ascii_uppercase();

        assert!(
            !license.trim().is_empty(),
            "transitive dependency {name} ({pkg_id}) has empty/missing SPDX license"
        );
        assert!(
            !license_upper.contains("GPL"),
            "transitive dependency {name} ({pkg_id}) has forbidden copyleft license: {license}"
        );

        if pkg_id != root_id {
            assert!(
                !name.starts_with("stravia-"),
                "{CRATE_NAME} must not depend on other workspace crate {name}"
            );
            assert!(
                !FORBIDDEN_TRANSITIVE_CRATES.contains(&name),
                "{CRATE_NAME} must not pull forbidden heavy dependency {name}"
            );
        }
    }
}

#[test]
fn source_tree_contains_zero_commercial_or_browser_identifiers() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut rs_files = Vec::new();
    collect_rs_files(&src_dir, &mut rs_files);
    rs_files.sort();

    assert!(
        !rs_files.is_empty(),
        "expected at least one .rs file under {}",
        src_dir.display()
    );

    // Constructed dynamically so forbidden terms do not appear verbatim in this test file.
    let forbidden_terms: Vec<String> = vec![
        ["ir", "is"].concat(),
        ["stravia_", "browser"].concat(),
        ["browser_", "profile"].concat(),
        ["browser_", "session"].concat(),
        ["takeover_", "grant"].concat(),
        ["ee_", "browser"].concat(),
        ["pro_", "lease"].concat(),
        ["enterprise_", "license"].concat(),
    ];

    let mut violations = Vec::new();
    for file in &rs_files {
        let content = fs::read_to_string(file)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file.display()));
        let lowered = content.to_ascii_lowercase();
        for term in &forbidden_terms {
            if lowered.contains(term.as_str()) {
                violations.push(format!(
                    "{}: matched forbidden term `{term}`",
                    file.display()
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "CE boundary violation(s) detected in src/:\n{}",
        violations.join("\n")
    );
}
