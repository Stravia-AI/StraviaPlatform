import importlib.util
import json
import subprocess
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
    def select(self, old, new):
        trees = {"old": old, "new": new}

        def git(*args):
            return "\n".join(trees[args[-1]])

        def blob(rev, path):
            return trees[rev][path]

        with (
            patch.object(selector, "git", side_effect=git),
            patch.object(selector, "blob", side_effect=blob),
        ):
            return selector.select("old", "new")

    def test_first_release_and_host_only_change(self):
        self.assertEqual(selector.select(None), list(selector.PLUGINS))
        old, new = tree(), tree("3.0.0")
        new["frontend/stravia-webui/src/unrelated.ts"] = b"changed"
        self.assertEqual(self.select(old, new), [])

    def test_migrated_forgejo_workflow_matches_legacy_github_baseline(self):
        old = tree(workflow_path=".github/workflows/release.yml")
        new = tree(workflow_path=".github/workflows/release.yml")
        self.assertEqual(self.select(old, new), [])

    def test_new_plugin_selected_against_older_baseline(self):
        old = tree(without=("stravia-vendor-kiro",))
        self.assertEqual(self.select(old, tree()), ["kiro"])

    def test_single_plugin_and_shared_changes(self):
        old, new = tree(), tree()
        new["backend/crates/stravia-vendor-codex/src/lib.rs"] += b"changed"
        self.assertEqual(self.select(old, new), ["openai-codex"])
        new = tree()
        new["backend/crates/stravia-vendor-common/src/lib.rs"] += b"changed"
        self.assertEqual(self.select(old, new), list(selector.PLUGINS))
        new = tree()
        new["frontend/stravia-webui/src/assets/icons/openai.svg"] += b"changed"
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
        self.assertEqual(self.select(old, new), list(selector.PLUGINS))

    def test_release_baseline_selection(self):
        def release(tag, **kwargs):
            return {
                "tag_name": tag,
                "published_at": "today",
                "assets": [{"name": selector.MARKER}],
                **kwargs,
            }

        releases = [
            release("old"),
            release("draft", draft=True),
            release("fork"),
            release("near"),
        ]

        def git(*args):
            if args[0] == "rev-parse":
                return args[-1].split("/")[-1].split("^")[0]
            return {"old..HEAD": "10", "near..HEAD": "2"}[args[-1]]

        def run(args):
            return subprocess.CompletedProcess(args, 1 if args[-2] == "fork" else 0)

        with (
            patch.object(selector, "git", side_effect=git),
            patch.object(selector.subprocess, "run", side_effect=run),
        ):
            self.assertEqual(selector.choose_baseline(releases), "near")
            channels = [release("old"), release("near", prerelease=True)]
            self.assertEqual(selector.choose_baseline(channels), "old")
            self.assertEqual(selector.choose_baseline(channels, prerelease=True), "near")
            self.assertIsNone(selector.choose_baseline([release("near", prerelease=True)]))
            self.assertIsNone(
                selector.choose_baseline([release("near", assets=[]), release("old")])
            )
            self.assertIsNone(
                selector.choose_baseline([release("draft", draft=True), release("fork")])
            )
        with patch.object(
            selector, "git", side_effect=subprocess.CalledProcessError(1, "git")
        ):
            self.assertIsNone(selector.choose_baseline([release("unknown")]))

    def test_empty_or_duplicate_backfill_must_not_silently_skip_publication(self):
        for trailers in ["Plugin-Backfill: \n", "Plugin-Backfill: v1.2.2\nPlugin-Backfill:\n"]:
            with patch.object(selector, "git", return_value=trailers), self.assertRaises(ValueError):
                selector._backfill_target()

    def test_backfill_republishes_all_only_for_unchanged_stable_plugins(self):
        with patch.object(selector, "git", return_value="previous"), patch.object(
            selector, "select", return_value=[]
        ) as changed:
            self.assertEqual(
                selector.release_selection("previous", "1.2.3", "v1.2.2"),
                (list(selector.PLUGINS), "1.2.2"),
            )
            self.assertEqual(selector.release_selection("previous", "1.2.3", ""), ([], "1.2.3"))
            for version, target in [
                ("1.2.3-beta.1", "v1.2.2"),
                ("1.2.3", "v1.2.2-beta.1"),
                ("1.2.3", "v1.1.2"),
                ("1.2.3", "v1.2.4"),
            ]:
                with self.assertRaises(ValueError):
                    selector.release_selection("previous", version, target)
            with self.assertRaises(ValueError):
                selector.release_selection("other", "1.2.3", "v1.2.2")
            changed.return_value = ["kiro"]
            with self.assertRaises(ValueError):
                selector.release_selection("previous", "1.2.3", "v1.2.2")


if __name__ == "__main__":
    unittest.main()
