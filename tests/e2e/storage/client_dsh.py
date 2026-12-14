"""隔离 HOME，以 dsh headless 调用已安装的扩展。"""
from __future__ import annotations

import os
from pathlib import Path
import subprocess

BINARY = "dsh"
TOOL_NAMES = {"web_search": "stravia_web_search", "generate_image": "generate_image"}


def run(binary: str, home: Path, cwd: Path, model: str, prompt: str) -> str:
    dsh_home = home / ".dsh"
    temp_dir = home / "tmp"
    model_patch = temp_dir / "stravia-e2e-model.patch.yml"
    model_patch.write_text(
        "- id: session-title-llm\n"
        "  disabled: true\n"
        "- id: agent-default-model\n"
        "  config:\n"
        "    provider: stravia\n"
        f"    model: {model}\n",
        encoding="utf-8",
    )

    env = {
        "HOME": str(home),
        "DSH_HOME": str(dsh_home),
        "TMPDIR": str(temp_dir),
        "PATH": os.environ.get("PATH", ""),
        "NO_PROXY": "localhost,127.0.0.1",
        "DSH_TELEMETRY_DISABLED": "1",
    }
    if "NODE_EXTRA_CA_CERTS" in os.environ:
        env["NODE_EXTRA_CA_CERTS"] = os.environ["NODE_EXTRA_CA_CERTS"]

    command = [
        binary,
        "headless",
        "--patch",
        str(model_patch),
        "--approval-policy",
        "never",
        prompt,
    ]
    completed = subprocess.run(
        command,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    if completed.returncode != 0:
        stderr_tail = completed.stderr[-2000:].strip()
        stdout_tail = completed.stdout[-2000:].strip()
        raise RuntimeError(
            f"dsh headless failed (exit {completed.returncode}): "
            f"stderr={stderr_tail!r} stdout={stdout_tail!r}"
        )
    return completed.stdout
