"""在隔离用户目录中运行真实 OpenClaw，不继承外部凭据、服务或插件配置。"""
from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess

BINARY = "openclaw"
TOOL_NAMES = {"web_search": "stravia_web_search"}


def invoke(binary: str, home: Path, cwd: Path, *args: str) -> str:
    state = home / ".openclaw"
    env = {
        "PATH": os.environ["PATH"], "HOME": str(home), "TMPDIR": str(home / "tmp"),
        "OPENCLAW_HOME": str(home), "OPENCLAW_STATE_DIR": str(state),
        "OPENCLAW_CONFIG_PATH": str(state / "openclaw.json"),
        "XDG_CONFIG_HOME": str(home / ".config"), "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_DATA_HOME": str(home / ".local/share"), "XDG_STATE_HOME": str(home / ".local/state"),
        "OPENCLAW_OFFLINE": "1", "OPENCLAW_NO_AUTO_UPDATE": "1", "OPENCLAW_DISABLE_BONJOUR": "1",
        "OPENCLAW_SKIP_CHANNELS": "1", "OPENCLAW_EXEC_SHELL_SNAPSHOT": "0", "CLAWHUB_DISABLE_TELEMETRY": "1",
        "NO_COLOR": "1", "NO_PROXY": "localhost,127.0.0.1,::1", "no_proxy": "localhost,127.0.0.1,::1",
        **{key: "http://127.0.0.1:1" for key in ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy")},
    }
    key = json.loads((state / "stravia.json").read_text(encoding="utf8"))["apiKey"]
    result = subprocess.run([binary, *args], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=120)
    if result.returncode:
        detail = re.sub(r"(?i)Bearer\s+\S+", "Bearer <redacted>", result.stderr + result.stdout)
        raise RuntimeError(f"openclaw {args[0]} failed ({result.returncode}): {detail.replace(key, '<redacted>')[-2400:]}")
    if key in result.stdout or key in result.stderr:
        raise RuntimeError("OpenClaw exposed the project API key in CLI output")
    return result.stdout


def run(binary: str, home: Path, cwd: Path, model: str, prompt: str, *, native_search=False) -> str:
    # 夹具按直接工具名发起调用，不使用 Tool Search。只调整本轮工具展示，不改下载的配置或授权。
    overrides = {"tools": {"toolSearch": False}, "agents": {"defaults": {"contextInjection": "never"}}}
    if native_search:
        overrides["tools"]["web"] = {"search": {"provider": "stravia", "enabled": True}}
    result = json.loads(invoke(
        binary, home, cwd, "agent", "exec", "--config", str(home / ".openclaw/openclaw.json"),
        "--cwd", str(cwd), "--model", f"stravia/{model}", "--code-mode", "direct", "--thinking", "off",
        "--timeout", "90", "--json", "--config-override", json.dumps(overrides), prompt,
    ))
    assert result["ok"] and result["status"] == "ok", result.get("error")
    return result["final"]
