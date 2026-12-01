import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "cargo_target_cache.py"


class CargoTargetCacheTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.output_file = self.tmp / "github_output.txt"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run(self, *extra_args: str, env_override: dict[str, str] | None = None) -> tuple[dict[str, str], str]:
        if self.output_file.exists():
            self.output_file.unlink()
        env = dict(os.environ, GITHUB_OUTPUT=str(self.output_file))
        if env_override:
            env.update(env_override)
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "prune", *extra_args],
            cwd=self.tmp,
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        outputs: dict[str, str] = {}
        if self.output_file.exists():
            for line in self.output_file.read_text(encoding="utf-8").splitlines():
                if "=" in line:
                    k, v = line.split("=", 1)
                    outputs[k] = v
        return outputs, proc.stdout

    def test_prunes_workspace_top_level_debug_and_stale_hashes_while_keeping_third_party(self) -> None:
        profile = self.tmp / "target" / "debug"
        deps = profile / "deps"
        build = profile / "build"
        fp = profile / ".fingerprint"
        inc = profile / "incremental"
        for d in (deps, build, fp, inc):
            d.mkdir(parents=True)

        # Top-level volatile files/dirs
        (profile / "stravia-server").write_bytes(b"bin")
        (inc / "session").write_bytes(b"inc")

        # Workspace artifacts in deps/build/.fingerprint should be stripped
        (deps / "libstravia_core-0123456789abcdef.rlib").write_bytes(b"core")
        (deps / "stravia_server-0123456789abcdef").write_bytes(b"srv")
        (build / "stravia-core-0123456789abcdef").mkdir()
        (fp / "stravia-core-0123456789abcdef").mkdir()

        # Symbol bundles should be stripped
        (deps / "foo.pdb").write_bytes(b"pdb")

        # Third-party proc-macro and build output should be preserved
        proc_macro = deps / "libserde_derive-1111111111111111.so"
        proc_macro.write_bytes(b"so")
        aws_out = build / "aws-lc-sys-2222222222222222" / "out"
        aws_out.mkdir(parents=True)
        (aws_out / "libcrypto.a").write_bytes(b"crypto")

        # 3 distinct hashes for serde -> keep newest 2, prune oldest 1
        hashes = [
            ("aaaaaaaaaaaaaaaa", 1000),
            ("bbbbbbbbbbbbbbbb", 2000),
            ("cccccccccccccccc", 3000),
        ]
        for digest, mtime in hashes:
            h_fp = fp / f"serde-{digest}"
            h_fp.mkdir()
            (h_fp / "lib-serde").write_bytes(b"fp")
            os.utime(h_fp / "lib-serde", (mtime, mtime))
            os.utime(h_fp, (mtime, mtime))
            (deps / f"libserde-{digest}.rlib").write_bytes(b"rlib")
            h_build = build / f"serde-{digest}"
            h_build.mkdir()

        outputs, stdout = self._run("--profile-dir", str(profile), "--keep-hashes", "2")
        self.assertEqual(outputs["should_save"], "true")
        self.assertIn("should_save=true", stdout)

        # Top-level and workspace stripped
        self.assertFalse((profile / "stravia-server").exists())
        self.assertFalse(inc.exists())
        self.assertFalse((deps / "libstravia_core-0123456789abcdef.rlib").exists())
        self.assertFalse((deps / "stravia_server-0123456789abcdef").exists())
        self.assertFalse((build / "stravia-core-0123456789abcdef").exists())
        self.assertFalse((fp / "stravia-core-0123456789abcdef").exists())
        self.assertFalse((deps / "foo.pdb").exists())

        # Third-party kept
        self.assertTrue(proc_macro.exists())
        self.assertTrue((aws_out / "libcrypto.a").exists())

        # Oldest serde hash pruned, newest 2 kept
        self.assertFalse((fp / "serde-aaaaaaaaaaaaaaaa").exists())
        self.assertFalse((deps / "libserde-aaaaaaaaaaaaaaaa.rlib").exists())
        self.assertFalse((build / "serde-aaaaaaaaaaaaaaaa").exists())
        self.assertTrue((fp / "serde-bbbbbbbbbbbbbbbb").exists())
        self.assertTrue((deps / "libserde-bbbbbbbbbbbbbbbb.rlib").exists())
        self.assertTrue((fp / "serde-cccccccccccccccc").exists())
        self.assertTrue((deps / "libserde-cccccccccccccccc.rlib").exists())

    def test_skips_when_primary_cache_hit(self) -> None:
        profile = self.tmp / "target" / "debug"
        (profile / "deps").mkdir(parents=True)
        marker = profile / "stravia-server"
        marker.write_bytes(b"keep-untouched")

        outputs, _ = self._run("--profile-dir", str(profile), "--cache-hit", "true")
        self.assertEqual(outputs["should_save"], "false")
        self.assertTrue(marker.exists())

    def test_skips_when_size_exceeds_limit(self) -> None:
        profile = self.tmp / "target" / "debug"
        deps = profile / "deps"
        deps.mkdir(parents=True)
        (deps / "libbig-1111111111111111.rlib").write_bytes(b"x" * (2 * 1024 * 1024))

        outputs, stdout = self._run("--profile-dir", str(profile), "--max-size-mb", "1")
        self.assertEqual(outputs["should_save"], "false")
        self.assertIn("exceeds limit", stdout)


if __name__ == "__main__":
    unittest.main()
