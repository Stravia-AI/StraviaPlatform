import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


@unittest.skipUnless(os.name == "posix", "POSIX launchers")
class PrepareDev(unittest.TestCase):
    def test_path_version_replacement_and_permissions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            output = root / "custom target/lib/stravia/pg18/bin/postgres"

            def prepare(directory):
                return subprocess.run(
                    [sys.executable, Path(__file__).with_name("prepare_dev.py")],
                    cwd=root, capture_output=True, text=True,
                    env={**os.environ, "PATH": str(directory), "CARGO_TARGET_DIR": "custom target"},
                )

            def mock(directory, version):
                directory.mkdir(exist_ok=True)
                for name in ("postgres", "initdb", "pg_ctl"):
                    tool = directory / name
                    tool.write_text(f'#!/bin/sh\necho "{name} (PostgreSQL) {version}.1 $1"\n')
                    tool.chmod(0o755)

            first = root / "pg 'build' $"
            self.assertIn("Missing postgres", prepare(first).stderr)
            mock(first, 17)
            self.assertIn("PostgreSQL 18", prepare(first).stderr)
            self.assertFalse(output.exists())
            mock(first, 18)
            output.parent.mkdir(parents=True)
            output.symlink_to(first / "postgres")
            prepare(first).check_returncode()
            self.assertFalse(output.is_symlink())
            self.assertEqual(output.stat().st_mode & 0o777, 0o755)
            self.assertEqual(subprocess.check_output([output, "x y"]), b"postgres (PostgreSQL) 18.1 x y\n")
            inode = output.stat().st_ino
            prepare(first).check_returncode()
            self.assertEqual(output.stat().st_ino, inode)
            second = root / "new"
            mock(second, 18)
            prepare(second).check_returncode()
            self.assertIn(str(second), output.read_text())
