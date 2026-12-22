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
import urllib.request
from pathlib import Path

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


def published_assets(history):
    # Asset names bind the package identity across both channels, including
    # legacy combined releases and releases outside the current ancestry.
    return {
        asset["name"]: release["tag_name"]
        for release in history if not release.get("draft") and release.get("published_at")
        for asset in release["assets"]
    }


def check_version(name, version, prerelease, published):
    if ("-" in version) != prerelease:
        channel = "beta" if prerelease else "stable"
        raise ValueError(f"{name}: {channel} release cannot publish {version}")
    filename = f"stravia-vendor-{name}-v{version}.wasm.zst"
    if filename in published:
        raise ValueError(f"{name} {version} already published in {published[filename]}")


def select(baseline, head="HEAD", *, prerelease=False, history=()):
    published = published_assets(history)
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


def releases():
    api_url = os.environ["GITHUB_API_URL"].rstrip("/")
    repo = os.environ["GITHUB_REPOSITORY"]
    token = os.environ["GITHUB_TOKEN"]
    page_size = 50
    result = []
    page = 1
    while True:
        url = f"{api_url}/repos/{repo}/releases?limit={page_size}&per_page={page_size}&page={page}"
        headers = {"Accept": "application/json"}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        request = urllib.request.Request(url, headers=headers)
        with urllib.request.urlopen(request, timeout=30) as response:
            batch = json.load(response)
        result.extend(batch)
        if len(batch) < page_size:
            return result
        page += 1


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
    history = releases()
    if args.check_catalog:
        catalog = json.loads(args.check_catalog.read_text())
        if catalog["release_tag"] != tag or not catalog["releases"]:
            raise ValueError("Expected a non-empty catalog for the current release")
        published = published_assets(history)
        for item in catalog["releases"]:
            check_version(item["vendor_id"], item["version"], prerelease, published)
        return
    baseline = choose_baseline(history, prerelease=prerelease)
    selected = select(baseline, prerelease=prerelease, history=history)
    if not selected:
        raise ValueError("No changed plugins to publish")
    print(f"Plugin baseline: {baseline}; selected: {', '.join(selected)}")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        output.write(f"selected={','.join(selected)}\n")
    Path(MARKER).write_text(json.dumps({"schema": 1}) + "\n")


if __name__ == "__main__":
    main()
