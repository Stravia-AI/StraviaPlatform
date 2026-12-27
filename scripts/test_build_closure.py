"""用真实 Nix 求值器验证源码闭包；不下载 flake 或调用 Cargo。"""

import json
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def evaluate(root: Path) -> dict:
    result = subprocess.run(
        [
            "nix-instantiate", "--eval", "--strict", "--json", "--arg", "source", "./.",
            str(ROOT / "scripts/build-closure.nix"),
        ],
        cwd=root, capture_output=True, text=True,
    )
    if result.returncode:
        raise ValueError(result.stderr)
    return json.loads(result.stdout)


class BuildClosureTest(unittest.TestCase):
    def test_workspace(self):
        members = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["members"]
        manifests = {
            path.parent.relative_to(ROOT).as_posix()
            for pattern in ("backend/apps/*/Cargo.toml", "backend/crates/*/Cargo.toml",
                            "backend/crates/*/fixtures/*/Cargo.toml", "backend/tests/*/Cargo.toml")
            for path in ROOT.glob(pattern)
        }
        self.assertCountEqual(members, manifests)
        graph = evaluate(ROOT)
        self.assertIn("backend/crates/stravia-api-contract", graph["cliCrateDirs"])
        self.assertNotIn("backend/tests/vendor-acceptance", graph["coreCrateDirs"])
        for name in ("stravia-db", "stravia-pg-sidecar", "stravia-v1-to-v2", "stravia-sql", "stravia-host"):
            self.assertIn(f"backend/crates/{name}", graph["coreCrateDirs"])
        self.assertNotIn("backend/apps/stravia-server", graph["coreCrateDirs"])
        vendors = graph["vendorCrateDirs"]
        self.assertIn("backend/crates/stravia-protocol-contract", vendors)
        self.assertNotIn("backend/crates/stravia-vendor-platform", vendors)
        self.assertNotIn("backend/crates/stravia-protocol-codec", vendors)

    def fixture(self, extra_member=""):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        server = "backend/apps/stravia-server"
        cli = "backend/apps/stravia-cli"
        plugin = "backend/crates/stravia-vendor-demo"
        members = [server, cli, plugin]
        if extra_member:
            members.append(extra_member)
        (root / "Cargo.toml").write_text(f"[workspace]\nmembers = {json.dumps(members)}\n")
        for directory in members:
            path = root / directory
            path.mkdir(parents=True)
            (path / "Cargo.toml").write_text(f'[package]\nname = "{path.name}"\n')
        (root / "backend/vendor-plugins.toml").write_text('[[plugins]]\npackage = "stravia-vendor-demo"\n')
        with (root / plugin / "Cargo.toml").open("a") as manifest:
            manifest.write('[lib]\ncrate-type = ["cdylib"]\n')
        for app in (server, cli):
            with (root / app / "Cargo.toml").open("a") as manifest:
                manifest.write('[build-dependencies]\nhost = { package = "stravia-host", path = "../../crates/stravia-host" }\n')
        return root

    def test_new_member_reaches_both_app_overlays(self):
        host = "backend/crates/stravia-host"
        graph = evaluate(self.fixture(host))
        self.assertIn(host, graph["coreCrateDirs"])
        self.assertIn(host, graph["cliCrateDirs"])
        self.assertNotIn(host, graph["vendorCrateDirs"])

    def test_missing_member_fails(self):
        with self.assertRaisesRegex(ValueError, "stravia-host does not match a workspace member"):
            evaluate(self.fixture())

    def test_unlisted_plugin_fails(self):
        root = self.fixture("backend/crates/stravia-host")
        (root / "backend/vendor-plugins.toml").write_text("plugins = []\n")
        with self.assertRaisesRegex(ValueError, "vendor-plugins.toml does not match"):
            evaluate(root)
