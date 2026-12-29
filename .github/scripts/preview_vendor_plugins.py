#!/usr/bin/env python3
"""Preview final guest bytes on each declared minimum released host, without installing."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
from urllib.request import Request, urlopen

from tests.common.helpers import (
    SERVER_STARTUP_TIMEOUT, initialize_server, start_stravia_server,
    stop_stravia_server, wait_for_setup_token, wait_until_ready,
)


def extract_host(version, directory):
    name = f"stravia-server-v{version}-linux-x86_64-gnu"
    filename = name + ".tar.gz"
    base = f"https://github.com/{os.environ['GITHUB_RELEASE_REPOSITORY']}/releases/download/v{version}"
    with urlopen(f"{base}/SHA256SUMS", timeout=30) as response:
        checksums = {path: digest for digest, path in (line.split() for line in response.read().decode().splitlines())}
    archive = Path("target/min-hosts") / filename
    if not archive.exists():
        archive.parent.mkdir(parents=True, exist_ok=True)
        with urlopen(f"{base}/{filename}", timeout=180) as response, archive.open("wb") as output:
            shutil.copyfileobj(response, output)
    with archive.open("rb") as source:
        if hashlib.file_digest(source, "sha256").hexdigest() != checksums[filename]:
            raise ValueError(f"Invalid released host digest: {filename}")
    with tarfile.open(archive) as bundle:
        # 旧版插件仍须在其声明的最低宿主版本上预览。
        executable = f"{name}/bin/stravia-server"
        if executable not in bundle.getnames():
            executable = f"{name}/stravia-server"
        binary = directory / executable
        members = [item for item in bundle if item.name == executable
                   or item.name.startswith(f"{name}/lib/stravia/pg18/")]
        if not bundle.getmember(executable).isfile() or any(
            not (item.isdir() or item.isfile()) for item in members
        ):
            raise ValueError("Expected regular host package files")
        bundle.extractall(directory, members=members, filter="data")
    binary.chmod(0o700)
    return binary


def preview(binary, directory, guests):
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise RuntimeError("Plugin preview requires a loopback-only network namespace")
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    proc, logs = start_stravia_server(
        stravia_binary=binary, cwd=directory,
        args=["--host", "127.0.0.1", "--port", "0", "--data-dir", str(directory)],
    )
    try:
        token = wait_for_setup_token(logs, proc, timeout=SERVER_STARTUP_TIMEOUT)
        address = next(match[1] for line in logs if (match := re.search(
            r"Stravia startup listener opened .*?(127\.0\.0\.1:\d+)", line)))
        base = f"http://{address}"
        wait_until_ready(f"{base}/api/v1/auth/state")
        # backend/vendor-plugins.toml 目前声明的最低宿主都是 v0.8.x，使用这些发行版的首次设置契约。
        session = initialize_server(base, token, {"backend": "sqlite"})
        for guest in guests:
            component = Path(guest["file"]).read_bytes()
            request = Request(base + "/api/v1/vendor-plugins/import", data=component,
                              headers={**session.auth_headers(), "Content-Type": "application/wasm"})
            with urlopen(request, timeout=SERVER_STARTUP_TIMEOUT) as response:
                result = json.load(response)["data"]
            if result["vendor_id"] != guest["vendor_id"] or result["new_version"] != guest["version"]:
                raise ValueError(f"Unexpected preview for {guest['vendor_id']}")
    finally:
        stop_stravia_server(proc, logs)


def main():
    groups = {}
    for guest in json.loads(Path("plugin-input.json").read_text()):
        match = re.fullmatch(r">=([0-9]+\.[0-9]+\.[0-9]+)", guest["host_version_req"])
        if not match:
            raise ValueError("Expected an explicit >=X.Y.Z minimum host")
        groups.setdefault(match[1], []).append(guest)
    for version, guests in groups.items():
        print(f"Preview on v{version}: {[g['vendor_id'] for g in guests]}", flush=True)
        with tempfile.TemporaryDirectory() as work:
            directory = Path(work)
            binary = extract_host(version, directory)
            data_dir = directory / "data"
            data_dir.mkdir()
            # Both the client and the released server must be inside the new
            # namespace. A runner without unprivileged namespaces fails closed.
            subprocess.run(
                ["unshare", "-rn", sys.executable, __file__, "--isolated", str(binary), str(data_dir)],
                input=json.dumps(guests), text=True, check=True,
                env={"PATH": os.environ["PATH"], "PYTHONPATH": str(Path.cwd()),
                     "HOME": str(directory), "NO_PROXY": "*"},
            )


if __name__ == "__main__":
    if sys.argv[1:2] == ["--isolated"]:
        host = Path(sys.argv[2])
        preview(host, Path(sys.argv[3]), json.load(sys.stdin))
    else:
        main()
