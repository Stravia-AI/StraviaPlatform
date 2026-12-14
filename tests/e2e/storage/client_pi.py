"""Isolated non-interactive driver for the pi coding agent (@earendil-works/pi-coding-agent)."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess

BINARY = "pi"

_ENV_PASSTHROUGH = (
    "PATH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
)


def _isolated_env(home: Path) -> dict[str, str]:
    tmp_dir = home / "tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    env = {key: value for key in _ENV_PASSTHROUGH if (value := os.environ.get(key))}
    env.update(
        {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "XDG_DATA_HOME": str(home / ".local" / "share"),
            "TMPDIR": str(tmp_dir),
            "PI_OFFLINE": "1",
            "PI_TELEMETRY": "0",
        }
    )
    return env


def run(binary: str, home: Path, cwd: Path, model: str, prompt: str) -> str:
    """Run pi non-interactively against the Stravia provider configured under home/.pi/agent."""
    cmd = [
        binary,
        "--print",
        "--no-session",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--no-context-files",
        "--offline",
        "--provider",
        "stravia",
        "--model",
        model,
        prompt,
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
    if completed.returncode != 0:
        stderr = completed.stderr.strip()[-2000:]
        stdout = completed.stdout.strip()[-2000:]
        raise RuntimeError(
            f"pi exited with status {completed.returncode}\n"
            f"stderr: {stderr}\nstdout: {stdout}"
        )
    output = completed.stdout.strip()
    if not output:
        stderr = completed.stderr.strip()[-2000:]
        raise RuntimeError(f"pi returned empty output\nstderr: {stderr}")
    return output
