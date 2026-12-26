"""只使用合成仓库、临时 target 和归档，不访问真实 Seed。"""

import contextlib
import fcntl
import io
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time
import unittest


SCRIPT = Path(__file__).with_name("devenv-cache-seed.py")
seed = runpy.run_path(str(SCRIPT))


class CacheTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.put(
            "Cargo.toml",
            """
[workspace]
members = ["backend/crates/stravia-base"]
[workspace.metadata.patch]
crates = ["tls@1.0.0"]
[workspace.dependencies]
serde = "1"
[patch.crates-io]
tls = { path = "target/patch/tls-1.0.0" }
""",
        )
        self.lock = self.put(
            "Cargo.lock",
            """
[[package]]
name = "tls"
version = "1.0.0"
[[package]]
name = "stravia-base"
version = "1"
dependencies = ["serde", "unrelated"]
[[package]]
name = "serde"
version = "1"
checksum = "serde-v1"
[[package]]
name = "unrelated"
version = "2"
checksum = "other-v2"
""",
        )
        self.patch = self.put("patches/tls+1.0.0.patch", "first")
        self.put("backend/vendor-plugins.toml", '[[plugins]]\npackage="stravia-base"\nbundled=true')
        self.put(
            "backend/crates/stravia-base/Cargo.toml",
            """
[package]
name="stravia-base"
[dependencies]
serde.workspace = true
[dev-dependencies]
unrelated = "2"
""",
        )
        self.src = self.put("backend/crates/stravia-base/src/lib.rs", "// original")

    def put(self, name, value=""):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(value)
        return path

    def fingerprint(self, task="build-vendors"):
        return seed["compute_task_inputs_sha256"](self.root, task)

    def prepare(self):
        cmd = """from pathlib import Path
out = Path("target/patch/tls-1.0.0/Cargo.toml")
out.parent.mkdir(parents=True, exist_ok=True)
out.write_text(Path("patches/tls+1.0.0.patch").read_text())
with Path("runs").open("a") as log: log.write("x")
"""
        with contextlib.chdir(self.root):
            args = seed["build_parser"]().parse_args(
                ["run-task", "prepare-crates", "--", sys.executable, "-c", cmd]
            )
            self.assertEqual(args.func(args), 0)
        return self.root / "target/patch/tls-1.0.0/Cargo.toml"

    def test_patch_rebuilds_only_for_relevant_changes(self):
        os.utime(self.patch, (100, 100))
        output = self.prepare()
        vendor = self.fingerprint()
        self.lock.write_text(self.lock.read_text().replace("other-v2", "other-v3"))
        self.put("Taskfile.yml", "unrelated: true")
        with (self.root / "Cargo.toml").open("a") as toml:
            toml.write("\n[profile.dev]\ndebug=0\n")
        self.prepare()
        self.assertEqual((self.root / "runs").read_text(), "x")
        self.assertEqual(output.stat().st_mtime, 100)
        self.assertEqual(self.fingerprint(), vendor)
        self.patch.write_text("second")
        self.assertEqual(self.prepare().read_text(), "second")
        self.assertEqual(self.fingerprint(), vendor)
        self.lock.write_text(self.lock.read_text().replace("1.0.0", "1.0.1"))
        self.prepare()
        self.assertEqual((self.root / "runs").read_text(), "xxx")
        self.assertEqual(output.stat().st_mtime_ns, self.patch.stat().st_mtime_ns)

    def test_unrelated_change_keeps_staged_plugin_and_patch(self):
        self.prepare()
        self.put("target/vendor-plugins/manifest.json", "[]")
        staging = self.root / "staging"
        seed["copy_filtered_target"](self.root / "target", staging, source_repo_root=self.root)
        seed["save_seed_metadata"](self.root, staging, ("debug",), {})
        self.lock.write_text(self.lock.read_text().replace("other-v2", "other-v3"))
        _, invalid = seed["prepare_staged_target_and_checksum_plan"](
            staging,
            self.root,
            source_fingerprints=seed["_load_seed_fingerprints"](staging),
            load_source_checksum=lambda _: None,
            bcachefs_bin=None,
        )
        self.assertNotIn("prepare-crates", invalid)
        self.assertNotIn("build-vendors", invalid)
        self.assertTrue((staging / "patch/tls-1.0.0/Cargo.toml").is_file())
        self.assertTrue((staging / "vendor-plugins/manifest.json").is_file())

    def test_vendor_source_and_lock_invalidate(self):
        vendor = self.fingerprint()
        self.src.write_text("// changed")
        self.assertNotEqual(vendor, self.fingerprint())
        vendor = self.fingerprint()
        self.lock.write_text(self.lock.read_text().replace("serde-v1", "serde-v2"))
        self.assertNotEqual(vendor, self.fingerprint())

    def test_v2_seed_keeps_workspace_libraries_without_incremental(self):
        unit = "debug/build/stravia-base/0123456789abcdef"
        files = [f"{unit}/out/libstravia_base.{ext}" for ext in ("rlib", "rmeta")]
        files.append(f"{unit}/fingerprint/lib-stravia_base.json")
        for name in files:
            self.put(f"target/{name}", name)
        for extra in (
            "debug/incremental/x",
            f"{unit}/incremental/y",
            "debug/build/stravia-old/0123456789abcdef/out/libold.rlib",
            "debug/build/foo-0123456789abcdef/out/foo",
        ):
            self.put(f"target/{extra}")
        dst = self.root / "staging"
        seed["copy_filtered_target"](self.root / "target", dst, source_repo_root=self.root)
        self.assertEqual(
            sorted(str(p.relative_to(dst)) for p in dst.rglob("*") if p.is_file()), sorted(files)
        )
        self.assertFalse(list(dst.rglob("incremental")))

    def clean(self, *opts):
        args = seed["build_parser"]().parse_args(
            ["clean-incremental", "--archive-root", str(self.root), *opts]
        )
        with contextlib.redirect_stdout(io.StringIO()) as output:
            args.func(args)
        return output.getvalue()

    def test_archive_thresholds_and_dry_run(self):
        cache = self.put("target/debug/incremental/file")
        old = time.time() - 20 * 86400
        for path in (cache, cache.parent):
            os.utime(path, (old, old))
        self.assertIn("dry-run", self.clean())
        self.assertIn("dry-run", self.clean("--dry-run"))
        self.clean("--days", "30", "--apply")
        self.clean("--min-mib", "1", "--apply")
        self.assertTrue(cache.exists())
        self.clean("--apply")
        self.assertFalse(cache.parent.exists())

    def test_archive_refuses_checkout_lock_and_symlink(self):
        self.put("target/debug/incremental/file")
        with self.put("target/debug/.cargo-build-lock").open() as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(SystemExit, "busy"):
                self.clean("--apply")
        (self.root / "target/debug/incremental/link").symlink_to(self.src)
        with self.assertRaisesRegex(SystemExit, "symlink"):
            self.clean("--apply")
        self.put(".git")
        with self.assertRaisesRegex(SystemExit, "Git checkout"):
            self.clean("--apply")
        self.assertTrue(self.src.exists())
