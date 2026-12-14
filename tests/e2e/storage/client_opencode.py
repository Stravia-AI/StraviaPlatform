"""Isolated OpenCode CLI driver for Stravia Connect Client E2E tests."""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess

BINARY = "opencode"


def _link_plugin_sdk(binary: str, config_dir: Path) -> None:
    """Reuse an already-installed @opencode-ai/plugin beside the binary for offline runs."""
    node_modules = config_dir / "node_modules"
    if node_modules.exists():
        return
    bin_path = Path(binary)
    for candidate in (bin_path.parent.parent, bin_path.resolve().parent.parent):
        plugin_pkg = candidate / "@opencode-ai" / "plugin" / "package.json"
        if plugin_pkg.is_file():
            version = json.loads(plugin_pkg.read_text()).get("version", "latest")
            os.symlink(candidate, node_modules)
            pkg_json = config_dir / "package.json"
            if not pkg_json.exists():
                pkg_json.write_text(json.dumps({"dependencies": {"@opencode-ai/plugin": version}}))
            lock_dst = config_dir / "package-lock.json"
            if not lock_dst.exists():
                lock_src = candidate.parent / "package-lock.json"
                if lock_src.is_file():
                    lock_dst.write_bytes(lock_src.read_bytes())
                else:
                    lock_dst.write_text(json.dumps({"lockfileVersion": 3, "packages": {}}))
            return


def run(binary: str, home: Path, cwd: Path, model: str, prompt: str) -> str:
    """Run OpenCode non-interactively in an isolated HOME and return its output."""
    tmp_dir = home / "tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    config_dir = home / ".config" / "opencode"
    if config_dir.is_dir():
        _link_plugin_sdk(binary, config_dir)
    model_ref = model if "/" in model else f"stravia/{model}"
    env = {
        "HOME": str(home),
        "TMPDIR": str(tmp_dir),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_STATE_HOME": str(home / ".local" / "state"),
        "PATH": os.environ.get("PATH", ""),
        "HTTP_PROXY": "http://127.0.0.1:1",
        "HTTPS_PROXY": "http://127.0.0.1:1",
        "http_proxy": "http://127.0.0.1:1",
        "https_proxy": "http://127.0.0.1:1",
        "NO_PROXY": "localhost,127.0.0.1",
        "no_proxy": "localhost,127.0.0.1",
        "OPENCODE_DISABLE_AUTOUPDATE": "true",
        "OPENCODE_DISABLE_MODELS_FETCH": "true",
        "npm_config_offline": "true",
        "npm_config_fetch_retries": "0",
        "npm_config_fetch_retry_mintimeout": "100",
        "npm_config_fetch_retry_maxtimeout": "200",
    }
    proc = subprocess.run(
        [binary, "run", "--model", model_ref, "--title", "stravia-e2e", prompt],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        timeout=90,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout)[-2000:]
        raise RuntimeError(f"opencode exited with {proc.returncode}: {detail}")
    return proc.stdout
