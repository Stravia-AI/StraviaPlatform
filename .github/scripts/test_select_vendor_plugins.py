import importlib.util
import json
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from release_api import CATALOG, SIGNATURE

spec = importlib.util.spec_from_file_location(
    "selector", Path(__file__).with_name("select_vendor_plugins.py")
)
selector = importlib.util.module_from_spec(spec)
spec.loader.exec_module(selector)
MANIFEST = (Path(__file__).resolve().parents[2] / selector.MANIFEST).read_bytes()
PLUGINS = {p["vendor_id"]: p["package"] for p in tomllib.loads(MANIFEST.decode())["plugins"]
           if not p.get("bundled")}


def tree(version="1.0.0", without=(), workflow_path=".github/workflows/release.yml"):
    names = [
        package for package in PLUGINS.values() if package not in without
    ] + ["stravia-vendor-common", "stravia-vendor-platform", "stravia-protocol-codec"]
    paths = [f"backend/crates/{name}" for name in names]
    files = {
        "Cargo.toml": (
            f'[workspace]\nmembers = {json.dumps(paths)}\n'
            f'[workspace.package]\nversion = "{version}"\nedition = "2024"\n'
            f'[workspace.dependencies]\nserde = "1"\n'
        ),
        "Taskfile.yml": "tasks:\n  brand:generate:\n",
        workflow_path: '  RUST_VERSION: "1"\n',
        "frontend/stravia-webui/src/unrelated.ts": "ui",
    }
    lock = ["version = 4\n"]
    for name, path in zip(names, paths):
        if name == "stravia-vendor-common":
            manifest = (
                f'[package]\nname = "{name}"\nversion.workspace = true\n'
                '[target.\'cfg(not(target_arch = "wasm32"))\'.dependencies]\n'
                'stravia-vendor-platform = { path = "../stravia-vendor-platform" }\n'
            )
            deps = 'dependencies = ["stravia-vendor-platform"]\n'
        elif name in ("stravia-vendor-platform", "stravia-protocol-codec"):
            manifest = f'[package]\nname = "{name}"\nversion.workspace = true\n'
            deps = ""
        else:
            manifest = (
                f'[package]\nname = "{name}"\nversion.workspace = true\n'
                '[dependencies]\n'
                'stravia-vendor-common = { path = "../stravia-vendor-common" }\n'
                'serde = "1"\n'
                '[dev-dependencies]\n'
                'stravia-protocol-codec = { path = "../stravia-protocol-codec" }\n'
            )
            deps = (
                'dependencies = ["stravia-vendor-common", "stravia-protocol-codec", "serde 1.0.0"]\n'
            )
        if name in PLUGINS.values():
            manifest = manifest.replace("version.workspace = true", 'version = "1.0.0"')
        files[f"{path}/Cargo.toml"] = manifest
        files[f"{path}/src/lib.rs"] = name
        lock.append(f'[[package]]\nname = "{name}"\nversion = "{version}"\n{deps}')
    for number in ("1.0.0", "2.0.0"):
        lock.append(
            f'[[package]]\nname = "serde"\nversion = "{number}"\n'
            f'source = "registry+https://example.com"\n'
        )
    files["Cargo.lock"] = "".join(lock)
    files[selector.MANIFEST] = MANIFEST.decode()
    files["backend/crates/stravia-vendor-codex/src/lib.rs"] += (
        'include_str!("../../../../frontend/stravia-webui/src/assets/icons/openai.svg")'
    )
    files["frontend/stravia-webui/src/assets/icons/openai.svg"] = "icon"
    return {k: v.encode() for k, v in files.items()}


def catalog(tag, *identities):
    timestamp = "2026-12-22T00:00:00Z"
    return json.dumps({
        "generated_at": timestamp, "schema_version": 2, "repository_id": 1350654373, "release_tag": tag,
        "releases": [{"vendor_id": name, "version": version,
                      "display_name": name, "published_at": timestamp,
                      "compatibility": {"host_version_req": ">=0.8.4", "wit_version": "0.6.0",
                                        "canonical_format_version": 1},
                      "artifact": {"filename": f"stravia-vendor-{name}-v{version}.wasm.zst",
                                   "compression": "zstd", "media_type": "application/zstd",
                                   "size": 9, "sha256": "b" * 64},
                      "component": {"sha256": "a" * 64, "size": 10}}
                     for name, version in identities],
    }).encode()


def release(number, tag):
    return {"id": number, "tag_name": tag, "published_at": "today", "updated_at": "today", "draft": False, "assets": []}


def catalog_client(*extra):
    client = Mock()
    history = [release(1, selector.LEGACY), *extra]
    catalogs = {1: catalog(selector.LEGACY, *((name, "0.8.4") for name in PLUGINS))}
    assets = {item["id"]: [{"id": 2 * item["id"], "name": CATALOG},
                           {"id": 2 * item["id"] + 1, "name": SIGNATURE}]
              for item in history}

    def get(method, path, response_headers):
        if path.endswith("&page=2"):
            return []
        if path.startswith("/releases?"):
            return history
        return assets[int(path.split("/")[2])]

    def download(asset, limit):
        return b"signature" if asset["name"] == SIGNATURE else catalogs[asset["id"] // 2]

    client.request_json.side_effect = get
    client.download_github_asset.side_effect = download
    return client, catalogs, assets


class SelectionTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.object(selector, "blob", return_value=MANIFEST))

    def test_dedicated_plugins_match_manifest(self):
        self.assertEqual(selector.dedicated_plugins("HEAD"), PLUGINS)
        self.assertNotIn("base", PLUGINS)

    def test_released_wit_is_not_a_build_input(self):
        old, new = tree(), tree()
        root = "backend/crates/stravia-vendor-common/wit/"
        new[root + "released/index.json"] = b"changed"
        new[root + "released/stravia-platform@2.0.0/platform.wit"] = b"new"
        self.assertEqual(self.select(old, new), [])
        new[root + "deps/stravia-platform/platform.wit"] = b"changed"
        with self.assertRaisesRegex(ValueError, "version above"):
            self.select(old, new)

    def select(self, old, new, **options):
        trees = {"old": old, "new": new}

        def git(*args):
            return "\n".join(trees[args[-1]])

        def blob(rev, path):
            return trees[rev][path]

        with (
            patch.object(selector, "git", side_effect=git),
            patch.object(selector, "blob", side_effect=blob),
        ):
            options.setdefault("published", {})
            return selector.select("old", "new", **options)

    def bump(self, files, *packages):
        for package in packages or PLUGINS.values():
            path = f"backend/crates/{package}/Cargo.toml"
            files[path] = files[path].replace(b'"1.0.0"', b'"1.0.1"')

    def test_host_only_change(self):
        old, new = tree(), tree("3.0.0")
        new["frontend/stravia-webui/src/unrelated.ts"] = b"changed"
        self.assertEqual(self.select(old, new), [])

    def test_migrated_forgejo_workflow_matches_legacy_github_baseline(self):
        old = tree(workflow_path=".github/workflows/release.yml")
        new = tree(workflow_path=".github/workflows/plugin-release.yml")
        self.assertEqual(self.select(old, new), [])

    def test_new_plugin_selected_against_older_baseline(self):
        old = tree(without=("stravia-vendor-kiro",))
        self.assertEqual(self.select(old, tree()), ["kiro"])

    def test_single_plugin_and_shared_changes(self):
        old, new = tree(), tree()
        new["backend/crates/stravia-vendor-codex/src/lib.rs"] += b"changed"
        with self.assertRaisesRegex(ValueError, "version above"):
            self.select(old, new)
        self.bump(new, "stravia-vendor-codex")
        self.assertEqual(self.select(old, new), ["openai-codex"])
        new = tree()
        new["backend/crates/stravia-vendor-common/src/lib.rs"] += b"changed"
        with self.assertRaisesRegex(ValueError, "version above"):
            self.select(old, new)
        self.bump(new)
        self.assertEqual(self.select(old, new), list(PLUGINS))
        new = tree()
        new["frontend/stravia-webui/src/assets/icons/openai.svg"] += b"changed"
        with self.assertRaisesRegex(ValueError, "version above"):
            self.select(old, new)
        self.bump(new, "stravia-vendor-codex")
        self.assertEqual(self.select(old, new), ["openai-codex"])

    def test_nested_fixtures_and_tests_are_not_inputs(self):
        old, new = tree(), tree()
        base = "backend/crates/stravia-vendor-common/"
        for path in (
            "fixtures/example/src/lib.rs",
            "fixtures/example/Cargo.toml",
            "fixtures/example/build.rs",
            "tests/src/helper.rs",
        ):
            old[base + path] = b"before"
            new[base + path] = b"after"
        self.assertEqual(self.select(old, new), [])
        new[base + "build-support/messages.rs"] = b"real build input"
        with self.assertRaisesRegex(ValueError, "version above"):
            self.select(old, new)
        self.bump(new)
        self.assertEqual(self.select(old, new), list(PLUGINS))

    def test_host_only_and_dev_dependencies_never_trigger_plugin_release(self):
        old, new = tree(), tree()
        new["backend/crates/stravia-vendor-platform/src/lib.rs"] += b"changed"
        new["backend/crates/stravia-protocol-codec/src/lib.rs"] += b"changed"
        self.assertEqual(self.select(old, new), [])

    def test_exact_lock_version_closure(self):
        old, new = tree(), tree()
        new["Cargo.lock"] = new["Cargo.lock"].replace(
            b'version = "2.0.0"\nsource', b'version = "2.1.0"\nsource'
        )
        self.assertEqual(self.select(old, new), [])
        new = tree()
        new["Cargo.lock"] = new["Cargo.lock"].replace(
            b'"serde 1.0.0"', b'"serde 2.0.0"'
        )
        with self.assertRaisesRegex(ValueError, "version above"):
            self.select(old, new)
        self.bump(new)
        self.assertEqual(self.select(old, new), list(PLUGINS))

    def test_release_baseline_selection(self):
        def release(tag, **kwargs):
            return {
                "tag_name": tag,
                "published_at": "today",
                "assets": [{"name": selector.MARKER}],
                **kwargs,
            }

        stable = "plugins-20261221.1"
        beta = "plugins-20261222.1-beta.1"
        releases = [release("v1.0.0"), release("cli-v1.0.0"), release(stable),
                    release(beta, prerelease=True), release("plugins-20261223.1", draft=True)]

        def git(*args):
            if args[0] == "rev-parse":
                return args[-1].split("/")[-1].split("^")[0]
            return {stable + "..HEAD": "10", beta + "..HEAD": "2"}[args[-1]]

        with (
            patch.object(selector, "git", side_effect=git),
            patch.object(selector.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)),
        ):
            self.assertEqual(selector.choose_baseline(releases), stable)
            self.assertEqual(selector.choose_baseline(releases, prerelease=True), beta)
            self.assertEqual(selector.choose_baseline(releases[:2]), "v0.8.4")

    def test_release_channel_must_match_each_changed_package(self):
        old, new = tree(), tree()
        self.bump(new, "stravia-vendor-kiro")
        with self.assertRaisesRegex(ValueError, "beta release cannot publish"):
            self.select(old, new, prerelease=True)
        path = "backend/crates/stravia-vendor-kiro/Cargo.toml"
        new[path] = new[path].replace(b'"1.0.1"', b'"1.0.1-beta.1"')
        with self.assertRaisesRegex(ValueError, "stable release cannot publish"):
            self.select(old, new)
        self.assertEqual(self.select(old, new, prerelease=True), ["kiro"])

    def test_v3_catalog_reserves_published_identity(self):
        tag = "plugins-20261221.1"
        client, catalogs, _ = catalog_client(release(2, tag))
        data = json.loads(catalog(tag, ("kiro", "1.0.1")))
        data["schema_version"] = 3
        data["releases"][0]["compatibility"]["wit_packages"] = {"stravia:platform": "2.0.0"}
        catalogs[2] = json.dumps(data).encode()
        with patch.object(selector.subprocess, "run"):
            _, published = selector.publication_history(client)
        self.assertEqual(published["kiro", "1.0.1"], tag)

    def test_other_channel_catalog_reserves_identity_even_without_package_asset(self):
        old, new = tree(), tree()
        self.bump(new, "stravia-vendor-kiro")
        beta = release(2, "plugins-20261221.1-beta.1")
        client, catalogs, _ = catalog_client(beta)
        catalogs[2] = catalog(beta["tag_name"], ("kiro", "1.0.1"))
        with patch.object(selector.subprocess, "run"):
            _, published = selector.publication_history(client)
            with self.assertRaisesRegex(ValueError, "already published"):
                self.select(old, new, published=published)
            beta["draft"] = True
            _, published = selector.publication_history(client)
            self.assertEqual(self.select(old, new, published=published), ["kiro"])

    def test_empty_or_unanchored_history_is_not_a_baseline(self):
        for batch in ([], [release(2, "v0.8.5")], [dict(release(1, selector.LEGACY), draft=True)]):
            client = Mock()
            client.request_json.side_effect = [batch, []]
            with self.assertRaisesRegex(ValueError, "Missing published baseline"):
                selector.publication_history(client)

    def test_release_published_or_modified_during_scan_aborts(self):
        baseline = release(1, selector.LEGACY)
        for after in ([baseline, release(2, "plugins-20261222.1")],
                      [dict(baseline, updated_at="later")], [dict(baseline, tag_name="v0.8.5")]):
            client, _, assets = catalog_client()
            client.request_json.side_effect = [[baseline], [], assets[1], [], after, []]
            with patch.object(selector.subprocess, "run"), self.assertRaisesRegex(ValueError, "changed during"):
                selector.publication_history(client)

    def test_scan_allows_missing_or_null_release_update_time(self):
        client, _, assets = catalog_client()
        baseline = release(1, selector.LEGACY)
        del baseline["updated_at"]
        baseline["assets"] = assets[1]
        after = dict(baseline, updated_at=None, assets=[
            dict(asset, download_count=1) for asset in reversed(assets[1])
        ])
        client.request_json.side_effect = [[baseline], [], assets[1], [], [after], []]
        with patch.object(selector.subprocess, "run"):
            _, published = selector.publication_history(client)
        self.assertEqual(published["kiro", "0.8.4"], selector.LEGACY)

    def test_asset_only_change_during_scan_aborts_without_release_timestamp(self):
        for change in ({"id": 10}, {"name": "other"}, {"size": 42},
                       {"updated_at": "later"}, {"digest": "sha256:" + "a" * 64}):
            with self.subTest(change=change):
                client, _, assets = catalog_client()
                baseline = dict(release(1, selector.LEGACY), updated_at=None, assets=assets[1])
                after = dict(baseline, assets=[dict(assets[1][0], **change), assets[1][1]])
                client.request_json.side_effect = [[baseline], [], assets[1], [], [after], []]
                with patch.object(selector.subprocess, "run"), self.assertRaisesRegex(ValueError, "changed during"):
                    selector.publication_history(client)

    def test_partial_repeated_and_invalid_pages_fail_closed(self):
        full = [{"id": i} for i in range(100)]
        for batches in ([full[:1], full[1:2]], [full, full[:1]], [None], [full, OSError()]):
            client = Mock()
            client.request_json.side_effect = batches
            with self.assertRaises((ValueError, OSError)):
                list(selector.pages(client, "/releases"))
        client.request_json.side_effect = [full, [{"id": 100}], []]
        self.assertEqual(len(list(selector.pages(client, "/releases"))), 101)

    def test_advertised_next_page_cannot_be_empty(self):
        def get(method, path, response_headers):
            if path.endswith("page=1"):
                response_headers["link"] = '<https://example.org/releases?page=2>; rel="next"'
                return [{"id": i} for i in range(100)]
            return []

        client = Mock()
        client.request_json.side_effect = get
        with self.assertRaisesRegex(ValueError, "Missing release page"):
            list(selector.pages(client, "/releases"))

    def test_missing_damaged_or_unreadable_catalog_fails_closed(self):
        tag = "plugins-20261221.1"
        client, catalogs, assets = catalog_client(release(2, tag))
        with patch.object(selector.subprocess, "run"):
            for data in (b"", b"{", catalog(tag), catalog("other", ("kiro", "1.0.1")),
                         catalog(tag, ("kiro", "invalid")), catalog(tag, ("kiro", "1.0.1")).replace(
                             b'1350654373', b'999')):
                catalogs[2] = data
                with self.assertRaises(ValueError):
                    selector.publication_history(client)
            assets[2] = []
            with self.assertRaisesRegex(ValueError, "Missing signed catalog"):
                selector.publication_history(client)
            catalogs[1] = catalog(selector.LEGACY, ("kiro", "0.8.4"))
            with self.assertRaisesRegex(ValueError, "Incomplete plugin baseline"):
                selector.publication_history(client)
        client, _, _ = catalog_client()
        with patch.object(selector.subprocess, "run", side_effect=subprocess.CalledProcessError(1, "minisign")):
            with self.assertRaises(subprocess.CalledProcessError):
                selector.publication_history(client)
        client.download_github_asset.side_effect = OSError("download failed")
        with self.assertRaises(OSError):
            selector.publication_history(client)

    def test_signed_catalog_rechecked_after_concurrent_publish(self):
        tag = "plugins-20261222.1"
        previous = release(2, "plugins-20261221.1")
        client, catalogs, _ = catalog_client(previous)
        previous["draft"] = True
        catalogs[2] = catalog(previous["tag_name"], ("kiro", "1.0.1"))
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "catalog.json"
            path.write_bytes(catalog(tag, ("kiro", "1.0.1")))
            with (
                patch.dict(selector.os.environ, GITHUB_REF_NAME=tag, GITHUB_API_URL="https://example.org",
                           GITHUB_REPOSITORY="o/r", GITHUB_TOKEN=""),
                patch("sys.argv", ["selector", "--check-catalog", str(path)]),
                patch.object(selector, "ReleaseClient", return_value=client),
                patch.object(selector.subprocess, "run"),
            ):
                selector.main()
                previous["draft"] = False
                with self.assertRaisesRegex(ValueError, "kiro 1.0.1 already published"):
                    selector.main()

    def test_numeric_version_order(self):
        key = selector.version_key
        self.assertLess(key("1.0.0-beta.2"), key("1.0.0-beta.10"))
        self.assertLess(key("1.0.0-beta.10"), key("1.0.0"))
        self.assertLess(key("1.0.9"), key("1.0.10"))


if __name__ == "__main__":
    unittest.main()
