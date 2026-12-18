#!/usr/bin/env python3
"""本地打包、检查六个 CLI 归档或在目标机上从可信归档运行冒烟，不调用发布服务。"""

import argparse
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile

from generate_updater_manifest import SEMVER

# 平台后缀与 Server / Desktop 一致。机器码依次取自 ELF、Mach-O 和 PE。
TARGETS = {
    "x86_64-unknown-linux-gnu": ("linux-x86_64-gnu", 0x3E),
    "aarch64-unknown-linux-gnu": ("linux-aarch64-gnu", 0xB7),
    "x86_64-apple-darwin": ("darwin-x86_64", 0x01000007),
    "aarch64-apple-darwin": ("darwin-aarch64", 0x0100000C),
    "x86_64-pc-windows-msvc": ("windows-x86_64", 0x8664),
    "aarch64-pc-windows-msvc": ("windows-aarch64", 0xAA64),
}


def _verify_machine(binary: Path, target: str) -> None:
    # Windows 原生冒烟不能假定装有 file、LLVM 或 Visual Studio。
    suffix, machine = TARGETS[target]
    with binary.open("rb") as src:
        header = src.read(64)
        if suffix.startswith("linux-"):
            valid = header.startswith(b"\x7fELF\x02\x01") and header[18:20] == machine.to_bytes(2, "little")
        elif suffix.startswith("darwin-"):
            valid = header.startswith(b"\xcf\xfa\xed\xfe" + machine.to_bytes(4, "little"))
        else:
            src.seek(int.from_bytes(header[60:64], "little"))
            valid = header.startswith(b"MZ") and src.read(6) == b"PE\0\0" + machine.to_bytes(2, "little")
    if not valid:
        raise SystemExit(f"Wrong executable format or architecture: expected {target} in {binary}")


def _pack(binary: Path, archive: Path, root: str, target: str) -> None:
    _verify_machine(binary, target)
    license_file = Path(__file__).resolve().parents[2] / "LICENSE"
    archive.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=archive.parent) as work:
        output = Path(work) / archive.name
        if archive.suffix == ".zip":
            with zipfile.ZipFile(output, "w", zipfile.ZIP_DEFLATED) as bundle:
                bundle.write(binary, f"{root}/stravia.exe")
                bundle.write(license_file, f"{root}/LICENSE")
        else:
            if target.endswith("-apple-darwin"):
                # 仅对临时副本做 ad-hoc 签名，不沿用桌面应用的 Wasm 权限。
                signed = Path(work) / "stravia"
                if sys.platform == "darwin":
                    shutil.copy2(binary, signed)
                    subprocess.run(["codesign", "--force", "--sign", "-", signed], check=True)
                else:
                    subprocess.run(["rcodesign", "sign", binary, signed], check=True)
                binary = signed
            with tarfile.open(output, "w:gz", compresslevel=6) as bundle:
                for path, mode in ((binary, 0o755), (license_file, 0o644)):
                    info = bundle.gettarinfo(str(path), f"{root}/{path.name}")
                    info.mode = mode
                    info.uid = info.gid = info.mtime = 0
                    info.uname = info.gname = ""
                    with path.open("rb") as src:
                        bundle.addfile(info, src)
        output.replace(archive)
    print(archive)


def _unpack(archive: Path, root: str, binary: Path) -> None:
    # 只写入指定的临时文件；不把归档中的路径、链接或特殊权限用于解包。
    name = f"{root}/{binary.name}"
    expected = sorted((name, f"{root}/LICENSE"))
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as bundle:
            if sorted(bundle.namelist()) != expected:
                raise SystemExit(f"Unexpected contents in {archive}")
            with bundle.open(name) as src, binary.open("xb") as dst:
                shutil.copyfileobj(src, dst)
    else:
        with tarfile.open(archive, "r:gz") as bundle:
            if sorted(bundle.getnames()) != expected or not all(m.isfile() for m in bundle):
                raise SystemExit(f"Unexpected contents in {archive}")
            if bundle.getmember(name).mode != 0o755:
                raise SystemExit(f"Not executable: {name}")
            with bundle.extractfile(name) as src, binary.open("xb") as dst:
                shutil.copyfileobj(src, dst)
            binary.chmod(0o755)


def _smoke(binary: Path, version: str, target: str) -> None:
    system = platform.system().lower()
    machine = platform.machine().lower()
    arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(machine, machine)
    if not TARGETS[target][0].startswith(f"{system}-{arch}"):
        raise SystemExit(f"Cannot smoke {target} on {system}-{arch}; use a matching native host")
    if system == "darwin":
        if subprocess.check_output(["sysctl", "-in", "sysctl.proc_translated"]).strip() == b"1":
            raise SystemExit("Run smoke from a native shell, not Rosetta")
        subprocess.run(["codesign", "--verify", "--strict", binary], check=True)

    home = binary.parent / "home"
    home.mkdir()
    env = {"HOME": str(home), "USERPROFILE": str(home), "PATH": ""}
    if system == "windows":
        env["SystemRoot"] = os.environ["SystemRoot"]

    def run(option: str, code: int = 0) -> subprocess.CompletedProcess:
        result = subprocess.run(
            [binary, option], cwd=home, env=env, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=15,
        )
        if result.returncode != code:
            raise SystemExit(f"{option}: expected exit {code}, got {result.returncode}: {result.stderr}")
        return result

    if run("--version").stdout.strip() != f"stravia {version}":
        raise SystemExit(f"Expected stravia {version}")
    help_text = run("--help").stdout
    if not all(item in help_text for item in ("login", "logout", "status", "--json", "--text")):
        raise SystemExit("Missing CLI commands or output options in --help")
    status = run("status", 3)
    if status.stdout or "stravia login" not in status.stderr:
        raise SystemExit("Expected login instructions on stderr and empty stdout")
    print(f"Passed {target}: stravia {version}, --help, signed-out status (exit 3)")


def _main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["pack", "check", "smoke"])
    parser.add_argument("--version", required=True)
    parser.add_argument("--target", choices=TARGETS, help="required for pack and smoke")
    parser.add_argument("--output-dir", type=Path, default=Path("target/cli-dist"))
    parser.add_argument("--target-dir", type=Path, default=os.getenv("CARGO_TARGET_DIR", "target"))
    args = parser.parse_args()
    if not SEMVER.fullmatch(args.version):
        parser.error("expected a SemVer version without the v prefix")
    if (args.action == "check") != (args.target is None):
        parser.error("pack and smoke require --target; check always checks all six targets")
    for target in TARGETS if args.target is None else [args.target]:
        suffix, _ = TARGETS[target]
        windows = suffix.startswith("windows-")
        root = f"stravia-cli-v{args.version}-{suffix}"
        archive = args.output_dir / (root + (".zip" if windows else ".tar.gz"))
        binary = "stravia.exe" if windows else "stravia"
        if args.action == "pack":
            _pack(args.target_dir / target / "release" / binary, archive, root, target)
            continue
        if not archive.is_file():
            raise SystemExit(f"Missing CLI package: {archive}")
        with tempfile.TemporaryDirectory() as work:
            executable = Path(work).resolve() / binary
            _unpack(archive, root, executable)
            _verify_machine(executable, target)
            print(f"Checked archive and architecture: {archive}")
            if args.action == "smoke":
                _smoke(executable, args.version, target)


if __name__ == "__main__":
    _main()
