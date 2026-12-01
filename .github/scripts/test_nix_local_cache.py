import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "nix_local_cache.sh"


class NixLocalCacheTest(unittest.TestCase):
    def run_script(self, *args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        merged_env = os.environ.copy()
        if env:
            merged_env.update(env)
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            env=merged_env,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_substituters_filters_valid_cache_dirs_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            valid_a = root / "bun2nix"
            valid_a.mkdir()
            (valid_a / "nix-cache-info").write_text("StoreDir: /nix/store\n", encoding="utf-8")

            empty = root / "empty"
            empty.mkdir()

            missing = root / "missing"

            valid_b = root / "bun-deps"
            valid_b.mkdir()
            (valid_b / "nix-cache-info").write_text("StoreDir: /nix/store\n", encoding="utf-8")

            res = self.run_script("substituters", str(valid_a), str(empty), str(missing), str(valid_b))
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(
                res.stdout.strip(),
                f"file://{valid_a}?trusted=true&priority=10 file://{valid_b}?trusted=true&priority=10",
            )

    def test_substituters_outputs_empty_when_no_dir_is_ready(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            res = self.run_script("substituters", str(Path(tmp) / "nope"))
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(res.stdout, "")

    def test_export_skips_cleanly_when_store_path_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "cache" / "cargo-vendor"
            gh_out = root / "github_output"
            gh_out.write_text("", encoding="utf-8")

            res = self.run_script(
                "export",
                str(target),
                str(root / "not-materialized"),
                env={"OUTPUT_KEY": "save_cargo_vendor", "GITHUB_OUTPUT": str(gh_out)},
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(target.exists())
            self.assertEqual(gh_out.read_text(encoding="utf-8").strip(), "save_cargo_vendor=false")

    def test_export_replaces_stale_cache_atomically(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            store_obj = root / "fake-store-obj"
            store_obj.write_text("binary", encoding="utf-8")

            target = root / "cache" / "bun2nix"
            target.mkdir(parents=True)
            stale = target / "stale.narinfo"
            stale.write_text("old", encoding="utf-8")

            log_file = root / "nix_args.log"
            fake_nix = root / "fake-nix"
            fake_nix.write_text(
                f"""#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$@" > "{log_file}"
dest=""
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "--to" ]]; then
    dest="$2"
    shift 2
  else
    shift
  fi
done
dest_dir="${{dest#file://}}"
dest_dir="${{dest_dir%%\\?*}}"
mkdir -p "${{dest_dir}}/nar"
printf 'StoreDir: /nix/store\\n' > "${{dest_dir}}/nix-cache-info"
printf 'fresh\\n' > "${{dest_dir}}/fresh.narinfo"
""",
                encoding="utf-8",
            )
            fake_nix.chmod(fake_nix.stat().st_mode | stat.S_IXUSR)

            gh_out = root / "github_output"
            gh_out.write_text("", encoding="utf-8")

            res = self.run_script(
                "export",
                str(target),
                str(store_obj),
                env={
                    "NIX_BIN": str(fake_nix),
                    "OUTPUT_KEY": "save_bun2nix",
                    "GITHUB_OUTPUT": str(gh_out),
                },
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(stale.exists())
            self.assertTrue((target / "fresh.narinfo").exists())
            self.assertEqual(gh_out.read_text(encoding="utf-8").strip(), "save_bun2nix=true")

            recorded_args = log_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(recorded_args[0], "copy")
            self.assertEqual(recorded_args[1], "--to")
            self.assertTrue(recorded_args[2].startswith("file://"))
            self.assertTrue(recorded_args[2].endswith("?compression=none"))
            self.assertEqual(recorded_args[3], str(store_obj))

    def test_export_failure_preserves_existing_cache_and_cleans_staging(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            store_obj = root / "fake-store-obj"
            store_obj.write_text("binary", encoding="utf-8")

            target = root / "cache" / "bun-deps"
            target.mkdir(parents=True)
            existing = target / "existing.narinfo"
            existing.write_text("keep", encoding="utf-8")

            fake_nix = root / "failing-nix"
            fake_nix.write_text("#!/usr/bin/env bash\nexit 1\n", encoding="utf-8")
            fake_nix.chmod(fake_nix.stat().st_mode | stat.S_IXUSR)

            res = self.run_script(
                "export",
                str(target),
                str(store_obj),
                env={"NIX_BIN": str(fake_nix)},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertTrue(existing.exists())
            leftovers = [p.name for p in target.parent.iterdir() if p.name.startswith(".nix-cache-stage.")]
            self.assertEqual(leftovers, [])


if __name__ == "__main__":
    unittest.main()
