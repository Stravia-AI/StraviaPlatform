import importlib.util
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "selector", Path(__file__).with_name("select_vendor_plugins.py")
)
selector = importlib.util.module_from_spec(spec)
spec.loader.exec_module(selector)


def tree(version="1.0.0", without=(), workflow_path=".github/workflows/release.yml"):
    names = [
        package for package, _ in selector.PLUGINS.values() if package not in without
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
        if name in {package for package, _ in selector.PLUGINS.values()}:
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
    for _, icon in selector.PLUGINS.values():
        if icon:
            files[f"frontend/stravia-webui/src/assets/icons/{icon}"] = "icon"
    return {k: v.encode() for k, v in files.items()}


class SelectionTests(unittest.TestCase):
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
            return selector.select("old", "new", **options)

    def bump(self, files, *packages):
        for package in packages or [p for p, _ in selector.PLUGINS.values()]:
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
        self.assertEqual(self.select(old, new), list(selector.PLUGINS))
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
        self.assertEqual(self.select(old, new), list(selector.PLUGINS))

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
        self.assertEqual(self.select(old, new), list(selector.PLUGINS))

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

    def test_other_channel_already_published_same_identity(self):
        old, new = tree(), tree()
        self.bump(new, "stravia-vendor-kiro")
        release = {"tag_name": "plugins-20261221.1-beta.1", "prerelease": True,
                   "published_at": "today", "assets": [{"name": "stravia-vendor-kiro-v1.0.1.wasm.zst"}]}
        with self.assertRaisesRegex(ValueError, "already published"):
            self.select(old, new, history=[release])
        self.assertEqual(self.select(old, new, history=[dict(release, draft=True)]), ["kiro"])
        self.assertEqual(self.select(old, new, history=[dict(release, assets=[
            {"name": "stravia-vendor-devin-v1.0.1.wasm.zst"}])]), ["kiro"])

    def test_signed_catalog_rechecked_after_concurrent_publish(self):
        tag = "plugins-20261222.1"
        previous = {"tag_name": "plugins-20261221.1", "published_at": "today",
                    "assets": [{"name": "stravia-vendor-kiro-v1.0.1.wasm.zst"}]}
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "catalog.json"
            path.write_text(json.dumps({"release_tag": tag, "releases": [
                {"vendor_id": "kiro", "version": "1.0.1"}]}))
            with (
                patch.dict(selector.os.environ, GITHUB_REF_NAME=tag),
                patch("sys.argv", ["selector", "--check-catalog", str(path)]),
                patch.object(selector, "releases", side_effect=[[], [previous]]),
            ):
                selector.main()
                with self.assertRaisesRegex(ValueError, "kiro 1.0.1 already published"):
                    selector.main()

    def test_numeric_version_order(self):
        key = selector.version_key
        self.assertLess(key("1.0.0-beta.2"), key("1.0.0-beta.10"))
        self.assertLess(key("1.0.0-beta.10"), key("1.0.0"))
        self.assertLess(key("1.0.9"), key("1.0.10"))


if __name__ == "__main__":
    unittest.main()
