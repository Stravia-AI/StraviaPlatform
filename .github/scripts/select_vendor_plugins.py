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
import tempfile
import tomllib
from pathlib import Path

from release_api import ReleaseClient, is_stale_plugin_asset

PLUGINS = {
    "openai-codex": ("stravia-vendor-codex", "openai.svg"),
    "xai-grok": ("stravia-vendor-grok", "xai.svg"),
    "command-code": ("stravia-vendor-command-code", None),
    "devin": ("stravia-vendor-devin", None),
    "opencode-free": ("stravia-vendor-opencode-free", "opencode-logo-light.svg"),
    "claude-code": ("stravia-vendor-claudecode", "anthropic.svg"),
    "antigravity": ("stravia-vendor-antigravity", None),
    "kiro": ("stravia-vendor-kiro", None),
}
MARKER = "stravia-plugin-selection-v1.json"
WORKFLOW_PATHS = (".github/workflows/plugin-release.yml", ".github/workflows/release.yml")
PLUGIN_TAG = re.compile(r"plugins-([0-9]{8})\.(0|[1-9][0-9]*)(?:-beta\.(0|[1-9][0-9]*))?")
LEGACY = "v0.8.4"
CATALOG = "stravia-plugin-catalog.json"
SIGNATURE = CATALOG + ".minisig"
PUBLIC_KEY = Path(__file__).resolve().parents[2] / "backend/crates/stravia-core/assets/stravia-plugin-catalog.pub"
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


def snapshot(rev, package, icon, allow_missing=False):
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
    if "backend/vendor-plugins.toml" in files:
        entries = tomllib.loads(blob(rev, "backend/vendor-plugins.toml").decode())["plugins"]
        entry = next(p for p in entries if p["package"] == package)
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
    if icon:
        selected.append("frontend/stravia-webui/src/assets/icons/" + icon)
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


def pages(client, path):
    # Probe through the first empty page, even after a short page. A repeated
    # page or a short page followed by data cannot be a complete snapshot.
    page_size = 100
    seen = set()
    page = 1
    expected = False
    while True:
        headers = {}
        batch = client.request_json("GET", f"{path}?per_page={page_size}&page={page}",
                                    response_headers=headers)
        if not isinstance(batch, list) or len(batch) > page_size:
            raise ValueError(f"Invalid GitHub page for {path}")
        has_next = 'rel="next"' in headers.get("link", "")
        if not batch:
            if expected or has_next:
                raise ValueError(f"Missing GitHub page for {path}")
            return
        expected = has_next
        if len(seen) != (page - 1) * page_size:
            raise ValueError(f"Incomplete GitHub pagination for {path}")
        for item in batch:
            if item["id"] in seen:
                raise ValueError(f"Repeated GitHub record in {path}")
            seen.add(item["id"])
            yield item
        page += 1


def unique_fields(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("Duplicate catalog field")
    return result


def catalog_identities(data, tag):
    catalog = json.loads(data.decode("utf-8"), object_pairs_hook=unique_fields)
    if (catalog["schema_version"] != 2 or catalog["repository_id"] != REPOSITORY_ID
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
    assets = {}
    for asset in pages(client, f"/releases/{release['id']}/assets"):
        name = asset["name"]
        if name in assets:
            raise ValueError(f"Duplicate asset {name} in {tag}")
        assets[name] = asset
    # Combined releases with no guest changes legitimately have no catalog.
    # Never rely on the embedded assets list to discover historical catalogs.
    if (tag != LEGACY and not tag.startswith("plugins-")
            and not any(map(is_stale_plugin_asset, assets))
            and not any(is_stale_plugin_asset(a["name"]) for a in release["assets"])):
        return set()
    if not {CATALOG, SIGNATURE} <= assets.keys():
        raise ValueError(f"Missing signed catalog in {tag}")
    data = client.download_github_asset(assets[CATALOG], 256 * 1024)
    signature = client.download_github_asset(assets[SIGNATURE], 4096)
    with tempfile.TemporaryDirectory() as work:
        path = Path(work) / CATALOG
        path.write_bytes(data)
        (path.parent / SIGNATURE).write_bytes(signature)
        subprocess.run(["minisign", "-V", "-q", "-p", PUBLIC_KEY, "-m", path], check=True)
    return catalog_identities(data, tag)


def publication_history(client):
    history = [release for release in pages(client, "/releases")
               if not release["draft"] and release["published_at"]]
    if not any(release["tag_name"] == LEGACY for release in history):
        raise ValueError(f"Missing published baseline {LEGACY}")
    published = {}
    for release in history:
        tag = release["tag_name"]
        identities = verified_catalog(client, release)
        if tag == LEGACY and not {(name, LEGACY[1:]) for name in PLUGINS} <= identities:
            raise ValueError(f"Incomplete plugin baseline {LEGACY}")
        for identity in identities:
            published[identity] = tag
    return history, published


def check_version(name, version, prerelease, published):
    if ("-" in version) != prerelease:
        channel = "beta" if prerelease else "stable"
        raise ValueError(f"{name}: {channel} release cannot publish {version}")
    if (name, version) in published:
        raise ValueError(f"{name} {version} already published in {published[name, version]}")


def select(baseline, head="HEAD", *, published, prerelease=False):
    selected = []
    for name, (package, icon) in PLUGINS.items():
        old = snapshot(baseline, package, icon, allow_missing=True)
        new = snapshot(head, package, icon)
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
