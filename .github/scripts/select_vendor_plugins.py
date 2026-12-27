#!/usr/bin/env python3
"""Select dedicated plugins against a completed selective-release ancestor."""
import argparse
from datetime import datetime
from functools import cache
import json
import os
import posixpath
import re
import subprocess
import tomllib
from pathlib import Path

from release_api import (
    ReleaseClient, is_stale_plugin_asset, pages, release_assets, verified_catalog_bytes,
)

MANIFEST = "backend/vendor-plugins.toml"
MARKER = "stravia-plugin-selection-v1.json"
WORKFLOW_PATHS = (".github/workflows/plugin-release.yml", ".github/workflows/release.yml")
PLUGIN_TAG = re.compile(r"plugins-([0-9]{8})\.(0|[1-9][0-9]*)(?:-beta\.(0|[1-9][0-9]*))?")
LEGACY = "v0.8.4"
REPOSITORY_ID = 1350654373


def git(*args):
    return subprocess.check_output(["git", *args]).decode()


@cache
def blob(rev, path):
    return subprocess.check_output(["git", "show", f"{rev}:{path}"])


def read_release_workflow(rev, files):
    for workflow_path in WORKFLOW_PATHS:
        if workflow_path in files:
            return blob(rev, workflow_path).decode()
    return blob(rev, WORKFLOW_PATHS[0]).decode()


def _is_wasm32_target_cfg(cfg):
    """Return True iff a Cargo [target.<cfg>] key applies to wasm32-wasip2 builds."""
    normalized = re.sub(r"\s+", "", cfg)
    if normalized in ("wasm32-wasip2", "wasm32-wasi", "wasm32-unknown-unknown"):
        return True
    if "not(" in normalized and (
        'target_arch="wasm32"' in normalized
        or 'target_family="wasm"' in normalized
        or 'target_os="wasi"' in normalized
    ):
        return False
    return (
        'target_arch="wasm32"' in normalized
        or 'target_family="wasm"' in normalized
        or 'target_os="wasi"' in normalized
    )


def _wasm32_prod_dep_names(manifest):
    """Extract package names of production + build dependencies for wasm32 builds.

    Excludes `[dev-dependencies]` and host-only `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]`
    so changes to host-side codec/platform/runtime crates never trigger plugin republishing.
    """
    names = set()

    def collect(table):
        if not isinstance(table, dict):
            return
        for key, spec in table.items():
            if isinstance(spec, dict) and isinstance(spec.get("package"), str):
                names.add(spec["package"])
            else:
                names.add(key)

    collect(manifest.get("dependencies"))
    collect(manifest.get("build-dependencies"))
    for cfg, target_table in manifest.get("target", {}).items():
        if isinstance(target_table, dict) and _is_wasm32_target_cfg(cfg):
            collect(target_table.get("dependencies"))
            collect(target_table.get("build-dependencies"))
    return names


def dedicated_plugins(rev):
    plugins = {}
    for entry in tomllib.loads(blob(rev, MANIFEST).decode())["plugins"]:
        if entry.get("bundled", False):
            continue
        name, package = entry["vendor_id"], entry["package"]
        if name in plugins or package in plugins.values():
            raise ValueError(f"Duplicate dedicated plugin: {name} ({package})")
        plugins[name] = package
    return plugins


def snapshot(rev, package, allow_missing=False):
    """Fingerprint only source inputs and the plugin's wasm32 locked dependency closure."""
    files = git("ls-tree", "-r", "--name-only", rev).splitlines()
    lock = tomllib.loads(blob(rev, "Cargo.lock").decode())
    root = tomllib.loads(blob(rev, "Cargo.toml").decode())
    workspace = root["workspace"]
    members = {}
    member_prod_deps = {}
    inherited = set()
    manifests = {}
    for path in workspace.get("members", []):
        manifest = tomllib.loads(blob(rev, f"{path}/Cargo.toml").decode())
        metadata = manifest["package"]
        name = metadata["name"]
        members[name] = path
        manifests[name] = manifest
        member_prod_deps[name] = _wasm32_prod_dep_names(manifest)
        if metadata.get("version") == {"workspace": True}:
            inherited.add(name)
    if allow_missing and package not in members:
        return None
    metadata = manifests[package]["package"]
    if package in inherited:
        metadata["version"] = workspace["package"]["version"]
    by_name = {}
    for item in lock["package"]:
        by_name.setdefault(item["name"], []).append(item)

    def resolve(dependency):
        parts = dependency.split(" ", 2)
        matches = by_name.get(parts[0], [])
        if len(parts) > 1:
            matches = [item for item in matches if item["version"] == parts[1]]
        if len(parts) > 2:
            source = parts[2].removeprefix("(").removesuffix(")")
            matches = [item for item in matches if item.get("source") == source]
        if len(matches) != 1:
            raise ValueError(f"Cannot resolve locked dependency {dependency!r}")
        return matches[0]

    pending = [resolve(package)]
    seen_ids = set()
    seen = set()
    records = []
    while pending:
        item = pending.pop()
        identity = (item["name"], item["version"], item.get("source"))
        if identity in seen_ids:
            continue
        seen_ids.add(identity)
        name = item["name"]
        seen.add(name)
        record = dict(item)
        if (name in inherited or name == package) and "source" not in item:
            record.pop("version", None)
        dependencies = record.get("dependencies", [])
        if name in member_prod_deps:
            allowed = member_prod_deps[name]
            dependencies = [
                dep for dep in dependencies if dep.split(" ", 1)[0] in allowed
            ]
        resolved = [(dep, resolve(dep)) for dep in dependencies]
        # Only inherited workspace versions are host release metadata.
        record["dependencies"] = sorted(
            target["name"] if target["name"] in inherited and "source" not in target else dep
            for dep, target in resolved
        )
        pending.extend(target for _, target in resolved)
        records.append(record)
    config = {
        "manifest": manifests[package],
        "package": {k: v for k, v in workspace.get("package", {}).items() if k != "version"},
        "dependencies": {k: v for k, v in workspace.get("dependencies", {}).items()
                         if k in seen or (isinstance(v, dict) and v.get("package") in seen)},
        "patch": {registry: {name: value for name, value in entries.items() if name in seen}
                  for registry, entries in root.get("patch", {}).items()},
        "profile": root.get("profile", {}),
        "locked": sorted(records, key=lambda x: (x["name"], x.get("version", ""), x.get("source", ""))),
    }
    prefixes = [f"{members[name]}/" for name in seen if name in members]

    def is_crate_input(path, prefix):
        if not path.startswith(prefix):
            return False
        relative = path[len(prefix):]
        if relative.startswith("wit/released/"):
            return False
        return relative in ("Cargo.toml", "build.rs") or relative.startswith(
            ("src/", "messages/", "wit/", "build-support/")
        )

    selected = [path for path in files if any(is_crate_input(path, p) for p in prefixes)]
    selected += [p for p in files if p.startswith("patches/")
                 and p.rsplit("/", 1)[-1].split("+", 1)[0] in seen]
    taskfile = blob(rev, "Taskfile.yml").decode()
    config["patch_tool"] = taskfile.split("  brand:generate:", 1)[0]
    selected.remove(f"{members[package]}/Cargo.toml")
    selected += [p for p in ("rust-toolchain.toml", ".cargo/config.toml") if p in files]
    if MANIFEST in files:
        entries = tomllib.loads(blob(rev, MANIFEST).decode())["plugins"]
        entry = next((p for p in entries if p["package"] == package), None)
        if entry is None and allow_missing:
            return None
        if entry is None:
            raise ValueError(f"Missing plugin declaration: {package}")
        if rev == LEGACY:
            entry.setdefault("host_version_req", ">=0.8.4")
        config["plugin"] = entry
    # Rust's literal includes can reference assets outside the crate (e.g. UI icons).
    # Traverse them so newly added includes remain tracked after their first release.
    queue = list(selected)
    known = set(selected)
    while queue:
        path = queue.pop()
        if not path.endswith(".rs"):
            continue
        text = blob(rev, path).decode("utf-8")
        for target in re.findall(r'include_(?:str|bytes)!\s*\(\s*"([^"\n]+)"', text):
            resource = posixpath.normpath(posixpath.join(posixpath.dirname(path), target))
            if resource in files and resource not in known:
                known.add(resource)
                selected.append(resource)
                queue.append(resource)
    workflow = read_release_workflow(rev, files)
    config["tool_versions"] = re.findall(r'^  (?:RUST_VERSION|TASK_VERSION):.*$', workflow, re.M)
    return metadata["version"], json.dumps(config, sort_keys=True), [(p, blob(rev, p)) for p in sorted(set(selected))]


def choose_baseline(releases, head="HEAD", *, prerelease=False):
    """Only compare against releases visible on the target update channel."""
    candidates = []
    for release in releases:
        if release.get("draft") or not release.get("published_at"):
            continue
        tag = release["tag_name"]
        match = PLUGIN_TAG.fullmatch(tag)
        if not match or (not prerelease and (release.get("prerelease") or match[3])):
            continue
        commit = git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}").strip()
        ancestry = subprocess.run(["git", "merge-base", "--is-ancestor", commit, head])
        if ancestry.returncode == 1:
            continue
        ancestry.check_returncode()
        count = int(git("rev-list", "--count", f"{commit}..{head}"))
        candidates.append((count, commit))
    if candidates:
        return min(candidates)[1]
    # All eight guests shipped in the last combined release. Never republish
    # them as new packages merely because the release family changed.
    subprocess.run(["git", "merge-base", "--is-ancestor", f"refs/tags/{LEGACY}", head], check=True)
    return LEGACY


def version_key(version):
    match = re.fullmatch(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-beta\.(0|[1-9]\d*))?", version)
    if not match:
        raise ValueError(f"Expected X.Y.Z or X.Y.Z-beta.N: {version}")
    return (*map(int, match.groups()[:3]), match[4] is None, int(match[4] or 0))


def unique_fields(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("Duplicate catalog field")
    return result


def catalog_identities(data, tag):
    catalog = json.loads(data.decode("utf-8"), object_pairs_hook=unique_fields)
    if (catalog["schema_version"] not in (2, 3) or catalog["repository_id"] != REPOSITORY_ID
            or catalog["release_tag"] != tag):
        raise ValueError(f"Invalid catalog identity for {tag}")
    items = catalog["releases"]
    if not isinstance(items, list) or not 0 < len(items) <= 100:
        raise ValueError(f"Expected a non-empty catalog for {tag}")
    identities = set()
    for item in items:
        name, version = item["vendor_id"], item["version"]
        version_key(version)
        if not re.fullmatch(r"[a-z0-9._-]+", name) or (name, version) in identities:
            raise ValueError(f"Invalid or duplicate plugin identity in {tag}")
        component = item["component"]
        if (not re.fullmatch(r"[0-9a-f]{64}", component["sha256"])
                or not 0 < component["size"] <= 64 * 1024 * 1024):
            raise ValueError(f"Invalid component digest or size in {tag}")
        identities.add((name, version))
    return identities


def verified_catalog(client, release):
    tag = release["tag_name"]
    assets = release_assets(client, release)
    # Combined releases with no guest changes legitimately have no catalog.
    # Never rely on the embedded assets list to discover historical catalogs.
    if (tag != LEGACY and not tag.startswith("plugins-")
            and not any(map(is_stale_plugin_asset, assets))
            and not any(is_stale_plugin_asset(a["name"]) for a in release["assets"])):
        return set()
    return catalog_identities(verified_catalog_bytes(client, assets, tag), tag)


def public_releases(client):
    return [release for release in pages(client, "/releases")
            if not release["draft"] and release["published_at"]]


def release_snapshot(history):
    release_fields = ("id", "tag_name", "draft", "prerelease", "published_at", "updated_at")
    asset_fields = ("id", "name", "size", "updated_at", "digest", "state")
    # Release timestamps may be absent. Ignore asset order and download counts,
    # which can change as a result of this scan itself.
    return {
        (tuple(item.get(key) for key in release_fields),
         frozenset(tuple(asset.get(key) for key in asset_fields)
                   for asset in item.get("assets", [])))
        for item in history
    }


def publication_history(client):
    history = public_releases(client)
    before = release_snapshot(history)
    if not any(release["tag_name"] == LEGACY for release in history):
        raise ValueError(f"Missing published baseline {LEGACY}")
    published = {}
    for release in history:
        tag = release["tag_name"]
        identities = verified_catalog(client, release)
        if tag == LEGACY and not {(name, LEGACY[1:]) for name in dedicated_plugins(LEGACY)} <= identities:
            raise ValueError(f"Incomplete plugin baseline {LEGACY}")
        for identity in identities:
            published[identity] = tag
    if release_snapshot(public_releases(client)) != before:
        raise ValueError("Published releases changed during catalog scan")
    return history, published


def check_version(name, version, prerelease, published):
    if ("-" in version) != prerelease:
        channel = "beta" if prerelease else "stable"
        raise ValueError(f"{name}: {channel} release cannot publish {version}")
    if (name, version) in published:
        raise ValueError(f"{name} {version} already published in {published[name, version]}")


def select(baseline, head="HEAD", *, published, prerelease=False):
    selected = []
    for name, package in dedicated_plugins(head).items():
        old = snapshot(baseline, package, allow_missing=True)
        new = snapshot(head, package)
        if old == new:
            continue
        version = version_key(new[0])
        if old and version <= version_key(old[0]):
            raise ValueError(f"{name}: changed plugin requires a version above {old[0]}")
        check_version(name, new[0], prerelease, published)
        selected.append(name)
    return selected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check-catalog", type=Path)
    args = parser.parse_args()
    tag = os.environ["GITHUB_REF_NAME"]
    match = PLUGIN_TAG.fullmatch(tag)
    if not match:
        raise ValueError("Expected plugins-YYYYMMDD.N or plugins-YYYYMMDD.N-beta.K")
    datetime.strptime(match[1], "%Y%m%d")
    prerelease = match[3] is not None
    client = ReleaseClient(os.environ["GITHUB_API_URL"], os.environ["GITHUB_REPOSITORY"],
                           os.environ["GITHUB_TOKEN"], platform="github")
    history, published = publication_history(client)
    if args.check_catalog:
        for name, version in catalog_identities(args.check_catalog.read_bytes(), tag):
            check_version(name, version, prerelease, published)
        return
    baseline = choose_baseline(history, prerelease=prerelease)
    selected = select(baseline, prerelease=prerelease, published=published)
    if not selected:
        raise ValueError("No changed plugins to publish")
    print(f"Plugin baseline: {baseline}; selected: {', '.join(selected)}")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        output.write(f"selected={','.join(selected)}\n")
    Path(MARKER).write_text(json.dumps({"schema": 1}) + "\n")


if __name__ == "__main__":
    main()
