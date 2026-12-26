"""只使用合成仓库、临时 target 和归档，不访问真实 Seed。"""

import contextlib
import fcntl
import io
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("devenv-cache-seed.py")
seed = runpy.run_path(str(SCRIPT))


class AutoIncrementalTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.main = root / "main"
        self.linked = root / "linked"
        self.state = root / "state"
        self.now = int(time.time())
        self.enterContext(
            patch.dict(
                os.environ,
                {
                    "XDG_STATE_HOME": str(self.state),
                    "STRAVIA_DISABLE_AUTO_INC_CLEAN": "0",
                    "GIT_CONFIG_GLOBAL": os.devnull,
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "PATH": os.environ["PATH"],
                    "HOME": str(root),
                },
                clear=True,
            )
        )
        git = ["git", "-c", "core.hooksPath=" + os.devnull]
        subprocess.run([*git, "init", "-q", str(self.main)], check=True)
        subprocess.run(
            [*git, "-C", str(self.main), "worktree", "add", "-q", "--orphan", str(self.linked)],
            check=True,
        )
        self.enterContext(contextlib.chdir(self.linked))
        self.enterContext(patch("time.time", return_value=self.now))

    def session(self, *, profile="debug", name="s-abc-123-def", age=7 * 86400, root=None):
        path = (root or self.main) / "target" / profile / "incremental" / "sample-abc" / name
        path.mkdir(parents=True)
        cache = path / "dep-graph.bin"
        cache.write_bytes(b"cache")
        for entry in (cache, path):
            os.utime(entry, (self.now - age,) * 2)
        return path

    def run_auto(self):
        args = seed["build_parser"]().parse_args(["auto-clean-incremental"])
        self.assertEqual(args.func(args), 0)

    def test_linked_shell_only_collects_old_main_sessions(self):
        old = self.session(profile="test-development/debug")
        keep = [
            self.session(age=7 * 86400 - 1),
            self.session(root=self.linked),
            self.session(profile="patch/debug"),
            self.session(name="s-abc-123-working"),
            self.session(name="not-a-session"),
        ]
        for ext in ("rlib", "rmeta"):
            lib = self.main / f"target/debug/libtest.{ext}"
            lib.touch()
            keep.append(lib)
        touched = self.session(name="s-abc-123-xyz")
        (touched / "dep-graph.bin").touch()
        keep.append(touched)
        self.run_auto()
        self.assertFalse(old.exists())
        for path in keep:
            self.assertTrue(path.exists(), path)

    def test_stamp_and_sweep_lock(self):
        self.session(age=0)
        self.run_auto()
        (stamp,) = self.state.rglob("*.stamp")
        old = self.session(profile="release")
        os.utime(stamp, (self.now - 86399,) * 2)
        self.run_auto()
        self.assertTrue(old.exists())
        os.utime(stamp, (self.now - 86400,) * 2)
        with stamp.with_suffix(".lock").open() as handle:
            fcntl.flock(handle, fcntl.LOCK_EX)
            self.run_auto()
            self.assertTrue(old.exists())
        self.run_auto()
        self.assertFalse(old.exists())

    def test_cargo_busy(self):
        old = self.session()
        (self.main / "target/release").mkdir()
        for name in (
            ".cargo-lock",
            ".cargo-build-lock",
            "debug/.cargo-artifact-lock",
            "debug/.cargo-build-lock",
            "release/.cargo-lock",
        ):
            with (self.main / "target" / name).open("w") as handle:
                fcntl.flock(handle, fcntl.LOCK_EX)
                self.run_auto()
                self.assertTrue(old.exists())
            (stamp,) = self.state.rglob("*.stamp")
            os.utime(stamp, (self.now - 86400,) * 2)
        self.run_auto()
        self.assertFalse(old.exists())

    def test_disabled(self):
        old = self.session()
        with patch.dict(os.environ, STRAVIA_DISABLE_AUTO_INC_CLEAN="1"):
            self.run_auto()
        self.assertTrue(old.exists())
        self.assertFalse(self.state.exists())

    def test_symlinked_target(self):
        old = self.session(root=self.linked)
        (self.main / "target").symlink_to(self.linked / "target")
        self.run_auto()
        self.assertTrue(old.exists())
        self.assertFalse(self.state.exists())

    def test_symlink_escape(self):
        external = self.session(root=self.linked)
        internal = self.session()
        (internal / "escape").symlink_to(external)
        os.utime(internal, (self.now - 8 * 86400,) * 2)
        (internal.parent / "s-abc-123-link").symlink_to(external)
        (self.main / "target/release").symlink_to(self.linked / "target/debug")
        self.run_auto()
        self.assertTrue(internal.exists())
        self.assertTrue(external.exists())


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
        self.put(".task/checksum/build-vendors", self.fingerprint())
        self.put("target/vendor-plugins-all/manifest.json", "[]")
        self.put(".task/checksum/build-vendors-all", "other-toolchain")
        staging = self.root / "staging"
        seed["copy_filtered_target"](
            self.root / "target", staging, source_repo_root=self.root, unit_key=(1, [])
        )
        seed["save_seed_metadata"](self.root, staging, ("debug",), {})
        self.lock.write_text(self.lock.read_text().replace("other-v2", "other-v3"))
        _, invalid = seed["prepare_staged_target_and_checksum_plan"](
            staging,
            self.root,
            source_fingerprints=seed["_load_seed_fingerprints"](staging, self.root),
            load_source_checksum=lambda name: seed["_load_file_payload"](
                staging / seed["META_DIR_NAME"] / "checksums" / name
            ),
            bcachefs_bin=None,
        )
        self.assertNotIn("prepare-crates", invalid)
        self.assertNotIn("build-vendors", invalid)
        self.assertIn("build-vendors-all", invalid)
        self.assertFalse((staging / "vendor-plugins-all").exists())
        self.assertTrue((staging / "patch/tls-1.0.0/Cargo.toml").is_file())
        self.assertTrue((staging / "vendor-plugins/manifest.json").is_file())

    def test_vendor_source_and_lock_invalidate(self):
        vendor = self.fingerprint()
        self.src.write_text("// changed")
        self.assertNotEqual(vendor, self.fingerprint())
        vendor = self.fingerprint()
        self.lock.write_text(self.lock.read_text().replace("serde-v1", "serde-v2"))
        self.assertNotEqual(vendor, self.fingerprint())

    def test_seed_namespaces_and_manifest_require_exact_toolchain(self):
        base = str(self.root / "isolated-seeds")
        old = self.put("isolated-seeds/current.ro", "legacy")
        with patch("subprocess.check_output", return_value=b"rustc 1.100.1\\ncommit-hash: stable"):
            stable = seed["toolchain_seed_dir"](base, self.root)
            seed["save_seed_metadata"](self.root, stable, ("debug",), {})
            self.assertEqual(seed["_load_seed_fingerprints"](stable, self.root), {})
            vendor = self.fingerprint()
            prepare = self.fingerprint("prepare-crates")
        with patch("subprocess.check_output", return_value=b"rustc nightly\\ncommit-hash: abc"):
            nightly = seed["toolchain_seed_dir"](base, self.root)
            self.assertNotEqual(stable, nightly)
            self.assertIsNone(seed["_load_seed_fingerprints"](stable, self.root))
            self.assertNotEqual(self.fingerprint(), vendor)
            self.assertEqual(self.fingerprint("prepare-crates"), prepare)
            for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC_WRAPPER"):
                with patch.dict(os.environ, {key: "other"}):
                    self.assertNotEqual(nightly, seed["toolchain_seed_dir"](base, self.root))
        with patch("subprocess.check_output", return_value=b"rustc nightly\\ncommit-hash: def"):
            self.assertNotEqual(nightly, seed["toolchain_seed_dir"](base, self.root))
        self.assertEqual(old.read_text(), "legacy")

    def test_mixed_target_keeps_only_compatible_units(self):
        for i, data in enumerate(
            (
                '{"rustc":1,"rustflags":[]}',
                '{"rustc":2,"rustflags":[]}',
                '{"rustc":1,"rustflags":["-Copt-level=2"]}',
            )
        ):
            self.put(f"target/debug/build/serde/{i:016x}/fingerprint/lib-serde.json", data)
        dst = self.root / "staging"
        seed["copy_filtered_target"](
            self.root / "target", dst, source_repo_root=self.root, unit_key=(1, [])
        )
        self.assertEqual(
            [p.name for p in (dst / "debug/build/serde").iterdir()], ["0000000000000000"]
        )
        self.assertEqual(len(list((self.root / "target/debug/build/serde").iterdir())), 3)

    def test_v2_seed_keeps_workspace_libraries_without_incremental(self):
        unit = "debug/build/stravia-base/0123456789abcdef"
        files = [f"{unit}/out/libstravia_base.{ext}" for ext in ("rlib", "rmeta")]
        files.append(f"{unit}/fingerprint/lib-stravia_base.json")
        for name in files:
            self.put(
                f"target/{name}", '{"rustc":1,"rustflags":[]}' if name.endswith(".json") else name
            )
        for extra in (
            "debug/incremental/x",
            f"{unit}/incremental/y",
            "debug/build/stravia-old/0123456789abcdef/out/libold.rlib",
            "debug/build/foo-0123456789abcdef/out/foo",
        ):
            self.put(f"target/{extra}")
        dst = self.root / "staging"
        seed["copy_filtered_target"](
            self.root / "target", dst, source_repo_root=self.root, unit_key=(1, [])
        )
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
