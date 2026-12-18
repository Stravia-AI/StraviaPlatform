#!/usr/bin/env python3
"""Select dedicated plugins against a completed selective-release ancestor."""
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
WORKFLOW_PATHS = (".github/workflows/release.yml",)


def git(*args):
    return subprocess.check_output(["git", *args]).decode()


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
    for path in workspace.get("members", []):
        manifest = tomllib.loads(blob(rev, f"{path}/Cargo.toml").decode())
        metadata = manifest["package"]
        name = metadata["name"]
        members[name] = path
        member_prod_deps[name] = _wasm32_prod_dep_names(manifest)
        if metadata.get("version") == {"workspace": True}:
            inherited.add(name)
    if allow_missing and package not in members:
        return None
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
        if name in inherited and "source" not in item:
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
    selected += [p for p in ("rust-toolchain.toml", ".cargo/config.toml",
                 "backend/vendor-plugins.toml",
                 "backend/crates/stravia-devtools/src/bin/build_vendors.rs") if p in files]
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
    return json.dumps(config, sort_keys=True), [(p, blob(rev, p)) for p in sorted(set(selected))]


def choose_baseline(releases, head="HEAD", *, prerelease=False):
    """Only compare against releases visible on the target update channel."""
    candidates = []
    for release in releases:
        if release.get("draft") or not release.get("published_at"):
            continue
        tag = release["tag_name"]
        if not prerelease and (release.get("prerelease") or "-" in tag):
            continue
        try:
            commit = git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}").strip()
        except subprocess.CalledProcessError:
            # An unresolved published tag cannot safely be ruled out as the baseline.
            return None
        if subprocess.run(["git", "merge-base", "--is-ancestor", commit, head]).returncode:
            continue
        count = int(git("rev-list", "--count", f"{commit}..{head}"))
        if count:
            marked = any(a.get("name") == MARKER for a in release.get("assets", []))
            candidates.append((count, commit, marked))
    if not candidates:
        return None
    _, commit, marked = min(candidates)
    return commit if marked else None


def select(baseline, head="HEAD"):
    if baseline is None:
        return list(PLUGINS)
    return [name for name, (package, icon) in PLUGINS.items()
            if snapshot(baseline, package, icon, allow_missing=True) != snapshot(head, package, icon)]


def releases():
    api_url = (
        os.environ.get("FORGEJO_API_URL")
        or os.environ.get("GITHUB_API_URL")
        or "https://api.github.com"
    ).rstrip("/")
    repo = os.environ.get("FORGEJO_REPOSITORY") or os.environ["GITHUB_REPOSITORY"]
    token = (
        os.environ.get("FORGEJO_TOKEN")
        or os.environ.get("GITHUB_TOKEN")
        or os.environ.get("GH_TOKEN", "")
    )
    auth_scheme = "Bearer" if "api.github.com" in api_url else "token"
    page_size = 50
    result = []
    page = 1
    while True:
        url = f"{api_url}/repos/{repo}/releases?limit={page_size}&per_page={page_size}&page={page}"
        headers = {"Accept": "application/json"}
        if token:
            headers["Authorization"] = f"{auth_scheme} {token}"
        request = urllib.request.Request(url, headers=headers)
        with urllib.request.urlopen(request, timeout=30) as response:
            batch = json.load(response)
        result.extend(batch)
        if len(batch) < page_size:
            return result
        page += 1


def _backfill_target():
    trailers = git("log", "-1", "--format=%(trailers:key=Plugin-Backfill)").strip()
    if not trailers:
        return ""
    target = trailers.partition(":")[2].strip()
    if not target or "\n" in trailers:
        raise ValueError("Expected a single non-empty Plugin-Backfill trailer")
    return target


def release_selection(baseline, version, backfill):
    """Return plugin IDs and minimum host version, rejecting unsafe backfills."""
    if not backfill:
        return select(baseline), version

    # A release commit may explicitly cover the previous stable patch, but only
    # when its entire guest input set is unchanged (apart from release metadata).
    series, _, patch = version.rpartition(".")
    target = re.fullmatch(rf"v{re.escape(series)}\.(0|[1-9][0-9]*)", backfill)
    if "-" in version or not target or int(target[1]) >= int(patch):
        raise ValueError("Plugin-Backfill requires an earlier stable patch in the same series")
    if git("rev-parse", "--verify", f"refs/tags/{backfill}^{{commit}}").strip() != baseline:
        raise ValueError("Plugin-Backfill must name the latest marked stable ancestor")
    if select(baseline):
        raise ValueError("Cannot backfill plugins with changed build inputs")
    return list(PLUGINS), backfill[1:]


def main():
    version = os.environ["RELEASE_VERSION"]
    baseline = None
    backfill = ""
    if os.environ.get("PUBLISH") == "true":
        baseline = choose_baseline(releases(), prerelease="-" in version)
        backfill = _backfill_target()
    selected, minimum = release_selection(baseline, version, backfill)
    print(f"Plugin baseline: {baseline or 'none'}; minimum host: {minimum}; selected: {', '.join(selected) or 'none'}")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        output.write(f"minimum_host={minimum}\n")
        output.write(f"selected={','.join(selected)}\nhas_plugins={str(bool(selected)).lower()}\n")
    Path(MARKER).write_text(json.dumps({"schema": 1}) + "\n")


if __name__ == "__main__":
    main()
