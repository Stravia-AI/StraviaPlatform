"""Isolated runner for real Nous Hermes Agent E2E sessions (non-collected helper)."""
from __future__ import annotations

import os
import subprocess
from pathlib import Path

BINARY = "hermes"
TOOL_NAMES = {"web_search": "stravia_web_search"}

_ENV_KEEP = (
    "PATH",
    "LANG",
    "LC_ALL",
    "TERM",
    "USER",
    "LOGNAME",
    "SSL_CERT_FILE",
    "NIX_SSL_CERT_FILE",
)


def _isolated_env(home: Path) -> dict[str, str]:
    # Hermes 会拒绝测试进程访问 $HOME/.hermes/state.db。把实际测试配置放在
    # 独立的 HERMES_HOME，保留宿主的生产库保护，不使用 guard bypass。
    user_home = home / "user"
    user_home.mkdir(exist_ok=True)
    tmp_dir = home / "tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    env = {key: value for key in _ENV_KEEP if (value := os.environ.get(key))}
    env.update(
        {
            "HOME": str(user_home),
            "HERMES_HOME": str(home / ".hermes"),
            "TMPDIR": str(tmp_dir),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "XDG_DATA_HOME": str(home / ".local" / "share"),
            "NO_COLOR": "1",
            "PYTHONUNBUFFERED": "1",
        }
    )
    return env


def run(binary: str, home: Path, cwd: Path, model: str, prompt: str) -> str:
    """Run Hermes Agent non-interactively against the installed Stravia plugin."""
    cmd = [
        binary,
        "chat",
        "--provider",
        "stravia",
        "--model",
        model,
        "--query",
        prompt,
        "--oneshot",
        "--quiet",
        "--in",
        str(cwd),
        "--ignore-rules",
        "--max-turns",
        "8",
        "--run-budget",
        "90",
    ]
    completed = subprocess.run(
        cmd,
        cwd=cwd,
        env=_isolated_env(home),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    stdout = completed.stdout or ""
    stderr = completed.stderr or ""
    if completed.returncode != 0:
        detail = (stderr.strip() or stdout.strip() or "no output")[:1200]
        raise RuntimeError(f"hermes exited with {completed.returncode}: {detail}")
    if not stdout.strip():
        detail = (stderr.strip() or "empty stdout")[:1200]
        raise RuntimeError(f"hermes produced no output: {detail}")
    return stdout
