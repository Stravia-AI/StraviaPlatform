#!/usr/bin/env python3
"""StraviaPlatform devenv bcachefs 只读 Golden Seed 子卷池与 worktree 预热助手。

设计要点（Plan C）：
1. 集中只读 Seed 根目录位于工作树之外：
   ${STRAVIA_CACHE_SEED_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/stravia/golden/ce}/toolchains/<key>
   每个 rustc 版本、包装器与 rustflags 组合独立滚动，不切换旧版或其他工具链的 current.ro。
   绝不放入任何 worktree（或其祖先目录），避免 `rm -rf` 遇到只读快照报 EROFS。
2. 免疫 `cargo clean` 退化：
   在 Linux 6.18 + bcachefs 上，`rmdir` 空 subvolume 会直接销毁 subvolume；
   若直接把主仓 `target` 设为 subvolume，一次 `cargo clean` 就会将其退化为普通目录。
   将 O(1) 快照源解耦到受控 RO Seed 后，主仓或 worktree 执行 `cargo clean` 均不影响预热。
3. 1 代滚动 GC 与软链边界防护：
   `refresh-seed` 在 staging RW 子卷中仅收集第三方依赖和工作区库、`target/patch`、
   `target/vendor-plugins*`（彻底排除 `incremental/`、历史 `stravia*`、废弃 1.99.1 目录
   与 `bench-phase-a`），创建只读快照 `seed.<ts>.<pid>.ro` 后原子切换 `current.ro` 软链，
   并立即 `bcachefs subvolume delete` 回收旧 RO 快照，绝不积压多代快照，且严禁对 seed_dir
   外路径执行删除。
4. `init-worktree` 预热优先级：
   (1) 同挂载点 bcachefs `current.ro` -> O(1) RW 快照（~90ms），发布前按输入指纹清理不匹配的
       `patch` / `vendor-plugins*`，发布成功后再恢复匹配 `.task/checksum/*` 或清理过期 checksum；
   (2) 无可用 Seed 时回退到精简并发 crate 级 reflink（同样排除 `incremental/` 与废弃目录）；
   (3) 保留 `.stravia-dev` 的 bcachefs snapshot/reflink 逻辑；不动 `node_modules`。
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timezone
import errno
import glob
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
from typing import Callable, Iterable

if os.name == "posix":
    import fcntl

SCHEMA_VERSION = 2
DEFAULT_PROFILES = ("debug", "release")
HEX16_RE = re.compile(r"^[0-9a-f]{16}$")
META_DIR_NAME = ".stravia-seed-meta"
CURRENT_SYMLINK_NAME = "current.ro"

# 与 Taskfile.yml 保持一致的最小输入指纹定义，避免跨分支或 cargo clean 后误复用过期产物与 checksum。
CHECKSUM_SPECS: dict[str, dict[str, object]] = {
    "prepare-crates": {
        "required_target": ("patch", "dir"),
        "staged_cleanup": "patch",
        "globs": ("patches/*+*.patch",),
    },
    "build-vendors": {
        "required_target": ("vendor-plugins/manifest.json", "file"),
        "staged_cleanup": "vendor-plugins",
        "globs": (
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "frontend/stravia-webui/src/assets/icons/*.svg",
            "backend/crates/stravia-core/assets/providers.stravia.json",
            "backend/crates/stravia-devtools/src/bin/build_vendors.rs",
        ),
    },
    "build-vendors-all": {
        "required_target": ("vendor-plugins-all/manifest.json", "file"),
        "staged_cleanup": "vendor-plugins-all",
    },
}


def install_signal_handlers() -> None:
    """将 SIGINT/SIGTERM 转为 SystemExit，确保 finally 清理临时目录与未发布子卷。"""

    def _handle(signum: int, _frame: object) -> None:
        raise SystemExit(128 + signum)

    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, _handle)


@contextmanager
def defer_signals():
    """在极短原子切换窗口（symlink 替换）内暂缓 SIGINT/SIGTERM，离开后补发。"""
    deferred: list[int] = []
    prev_handlers: dict[int, object] = {}

    def _defer(signum: int, _frame: object) -> None:
        deferred.append(signum)

    for sig in (signal.SIGINT, signal.SIGTERM):
        prev_handlers[sig] = signal.getsignal(sig)
        signal.signal(sig, _defer)
    try:
        yield
    finally:
        for sig, handler in prev_handlers.items():
            signal.signal(sig, handler)  # type: ignore[arg-type]
        if deferred:
            raise SystemExit(128 + deferred[0])


def default_seed_dir() -> Path:
    explicit = os.environ.get("STRAVIA_CACHE_SEED_DIR")
    if explicit:
        return Path(explicit).expanduser()
    xdg_state = os.environ.get("XDG_STATE_HOME")
    base = Path(xdg_state).expanduser() if xdg_state else (Path.home() / ".local/state")
    return base / "stravia/golden/ce"


def toolchain_key(root: Path) -> str:
    """只把摘要写入路径和清单；不记录可能含私有参数的 rustflags。"""
    version = subprocess.check_output([os.environ.get("RUSTC") or "rustc", "-Vv"], cwd=root)
    flags = {
        k: v
        for k, v in os.environ.items()
        if k.endswith("RUSTFLAGS")
        or k in {"RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_TARGET"}
    }
    config = root / ".cargo/config.toml"
    digest = hashlib.sha256(version)
    digest.update(json.dumps(flags, sort_keys=True).encode())
    if config.is_file():
        digest.update(config.read_bytes())
    return digest.hexdigest()


def toolchain_seed_dir(base: str, root: Path) -> Path:
    base_dir = Path(base).expanduser().resolve()
    directory = base_dir / "toolchains" / toolchain_key(root)
    if directory.resolve() != directory:
        raise SystemExit("Refusing a symlinked toolchain seed directory")
    return directory


def find_bcachefs_bin() -> str | None:
    found = shutil.which("bcachefs")
    if found:
        return found
    nixos_default = "/run/current-system/sw/bin/bcachefs"
    if os.access(nixos_default, os.X_OK):
        return nixos_default
    return None


def find_coreutils_bin(name: str) -> str:
    env_override = os.environ.get(f"STRAVIA_{name.upper()}_BIN")
    if env_override and os.access(env_override, os.X_OK):
        return env_override
    found = shutil.which(name)
    if found:
        return found
    return name


def _unescape_mountinfo(field: str) -> str:
    return (
        field.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
    )


def get_mount_info(path: Path) -> tuple[str, str, str] | None:
    """返回 path 所在挂载点的 (mount_point, fs_type, mount_source)。"""
    resolved = path.resolve(strict=False)
    mountinfo = Path("/proc/self/mountinfo")
    if not mountinfo.is_file():
        return None

    best: tuple[int, str, str, str] | None = None
    resolved_str = str(resolved)
    for line in mountinfo.read_text(errors="replace").splitlines():
        if " - " not in line:
            continue
        left, right = line.split(" - ", 1)
        left_parts = left.split()
        right_parts = right.split()
        if len(left_parts) < 5 or len(right_parts) < 2:
            continue
        mount_point = _unescape_mountinfo(left_parts[4])
        fs_type = right_parts[0]
        mount_source = _unescape_mountinfo(right_parts[1])
        if mount_point == "/":
            matches = resolved_str.startswith("/")
        else:
            matches = resolved_str == mount_point or resolved_str.startswith(mount_point + "/")
        if matches:
            score = len(mount_point)
            if best is None or score > best[0]:
                best = (score, mount_point, fs_type, mount_source)
    if best is None:
        return None
    return best[1], best[2], best[3]


def is_same_bcachefs(path_a: Path, path_b: Path) -> bool:
    info_a = get_mount_info(path_a)
    info_b = get_mount_info(path_b)
    if not info_a or not info_b:
        return False
    return (
        info_a[1] == "bcachefs"
        and info_b[1] == "bcachefs"
        and info_a[2] == info_b[2]
    )


def delete_subvolume_or_tree(
    path: Path,
    bcachefs_bin: str | None,
    *,
    allow_rmtree: bool = True,
) -> bool:
    """安全删除 bcachefs 子卷（含只读子卷）或普通目录；返回是否实际删除成功。

    对只读 Seed 快照（`allow_rmtree=False`）仅允许 `bcachefs subvolume delete`，
    绝不静默回退 `shutil.rmtree`，并在删除失败时输出 stderr 告警。
    """
    if not os.path.lexists(path):
        return False
    if path.is_symlink() or not path.is_dir():
        try:
            path.unlink()
            return True
        except FileNotFoundError:
            return False
        except OSError as exc:
            print(f"warning: failed to remove {path}: {exc}", file=sys.stderr, flush=True)
            return False

    bcachefs_err = ""
    if bcachefs_bin:
        res = subprocess.run(
            [bcachefs_bin, "subvolume", "delete", str(path)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        if res.returncode == 0 or not os.path.lexists(path):
            return True
        bcachefs_err = (res.stderr or "").strip()

    if not allow_rmtree:
        detail = bcachefs_err or "bcachefs CLI unavailable"
        print(
            f"warning: failed to delete bcachefs subvolume {path}: {detail}",
            file=sys.stderr,
            flush=True,
        )
        return False

    try:
        shutil.rmtree(path)
        return True
    except OSError as exc:
        detail = f"bcachefs=({bcachefs_err}); rmtree=({exc})" if bcachefs_err else str(exc)
        print(f"warning: failed to delete {path}: {detail}", file=sys.stderr, flush=True)
        return False


@contextmanager
def staged_tempdir(parent: Path, prefix: str, bcachefs_bin: str | None):
    """创建临时目录，并在异常/信号退出时清理内部可能创建的 bcachefs 子卷与目录本身。"""
    temp_root = Path(tempfile.mkdtemp(prefix=prefix, dir=parent))
    tracked_subvols: list[Path] = []
    try:
        yield temp_root, tracked_subvols
    finally:
        for subvol in reversed(tracked_subvols):
            delete_subvolume_or_tree(subvol, bcachefs_bin)
        shutil.rmtree(temp_root, ignore_errors=True)


def load_workspace_crate_names(repo_root: Path) -> set[str]:
    """从工作区 Cargo.toml 解析所有成员 crate 名称；不可解析时返回空集（仍叠加 stravia* 规则）。"""
    names: set[str] = set()
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.is_file():
        return names
    try:
        workspace = tomllib.loads(cargo_toml.read_text()).get("workspace", {})
    except Exception:
        return names
    for member in workspace.get("members", []):
        member_toml = repo_root / member / "Cargo.toml"
        if not member_toml.is_file():
            continue
        try:
            pkg_name = tomllib.loads(member_toml.read_text()).get("package", {}).get("name")
            if isinstance(pkg_name, str) and pkg_name:
                names.add(pkg_name)
        except Exception:
            continue
    return names


def _has_cargo_1_100_hash_children(crate_dir: Path) -> bool:
    try:
        with os.scandir(crate_dir) as it:
            for child in it:
                if child.is_dir(follow_symlinks=False) and HEX16_RE.match(child.name):
                    return True
    except OSError:
        return False
    return False


def collect_filtered_build_crates(build_dir: Path, workspace_crates: set[str]) -> list[Path]:
    if not build_dir.is_dir():
        return []
    crates: list[Path] = []
    with os.scandir(build_dir) as it:
        for entry in it:
            if not entry.is_dir(follow_symlinks=False):
                continue
            if entry.name.startswith("stravia") and entry.name not in workspace_crates:
                continue
            if entry.name != "incremental" and _has_cargo_1_100_hash_children(Path(entry.path)):
                crates.append(Path(entry.path))
    crates.sort(key=lambda p: p.name)
    return crates


def _cp_reflink_mode(src: Path, dst_parent: Path) -> str:
    return "always" if is_same_bcachefs(src, dst_parent) else "auto"


def cargo_unit_key(root: Path) -> tuple[int, list[str]]:
    """通过无依赖离线探针读取 Cargo v2 的编译器标识和有效参数，不复刻 Cargo 的哈希算法。"""
    with tempfile.TemporaryDirectory(prefix="stravia-seed-probe-") as tmp:
        probe = Path(tmp)
        manifest = probe / "Cargo.toml"
        manifest.write_text(
            '[workspace]\n[package]\nname="seed-probe"\nversion="0.0.0"\nedition="2021"\n[lib]\npath="lib.rs"\n'
        )
        (probe / "lib.rs").touch()
        output = probe / "target"
        subprocess.run(
            [
                "cargo",
                "check",
                "--offline",
                "-q",
                "--manifest-path",
                str(manifest),
                "--target-dir",
                str(output),
            ],
            cwd=root,
            env={**os.environ, "CARGO_BUILD_BUILD_DIR": str(output)},
            check=True,
        )
        (fingerprint,) = output.rglob("lib-seed_probe.json")
        data = json.loads(fingerprint.read_bytes())
        return data["rustc"], data["rustflags"]


def _matches_unit(unit: Path, expected: tuple[int, list[str]]) -> bool:
    if not HEX16_RE.fullmatch(unit.name) or unit.is_symlink() or not unit.is_dir():
        return False
    for path in (unit / "fingerprint").glob("*.json"):
        try:
            data = json.loads(path.read_bytes())
        except (FileNotFoundError, json.JSONDecodeError):
            continue
        if isinstance(data, dict) and (data.get("rustc"), data.get("rustflags")) == expected:
            return True
    return False


def copy_filtered_target(
    source_target: Path,
    dest_target: Path,
    *,
    source_repo_root: Path,
    unit_key: tuple[int, list[str]],
    profiles: Iterable[str] = DEFAULT_PROFILES,
    max_workers: int | None = None,
) -> dict[str, int]:
    """只保留 v2 构建单元；工作区仅收集库和配套指纹，不带测试二进制。"""
    cp_bin = find_coreutils_bin("cp")
    dest_target.mkdir(parents=True, exist_ok=True)
    reflink_mode = _cp_reflink_mode(source_target, dest_target)
    profiles = tuple(profiles)
    if any(not re.fullmatch(r"[a-zA-Z0-9_-]+", name) for name in profiles):
        raise ValueError("Invalid Cargo profile name")
    workspace_crates = load_workspace_crate_names(source_repo_root)

    tasks: list[tuple[list[Path], Path, bool]] = []
    stats = {"top_dirs": 0, "build_crates": 0}

    # 1. 保留 target/patch（保 mtime）与 Wasm 插件成品。
    for top_name in ("patch", "vendor-plugins", "vendor-plugins-all"):
        src = source_target / top_name
        if src.is_dir():
            tasks.append(([src], dest_target / top_name, False))
            stats["top_dirs"] += 1

    # 2. Cargo 1.100 的 incremental 与 build 同级，不复制整个 profile。
    worker_count = max_workers or min(8, max(2, os.cpu_count() or 4))
    for profile in profiles:
        src_build = source_target / profile / "build"
        crates = collect_filtered_build_crates(src_build, workspace_crates)
        if not crates:
            continue
        dst_build = dest_target / profile / "build"
        dst_build.mkdir(parents=True, exist_ok=True)
        # 同一个 target 可能跨工具链使用。全匹配的第三方 crate 仍按整目录批量复制。
        whole_crates = []
        for crate in crates:
            entries = list(crate.iterdir())
            units = [unit for unit in entries if _matches_unit(unit, unit_key)]
            if not units:
                continue
            stats["build_crates"] += 1
            if crate.name not in workspace_crates:
                if len(units) == len(entries):
                    whole_crates.append(crate)
                else:
                    dst = dst_build / crate.name
                    dst.mkdir(exist_ok=True)
                    tasks.append((units, dst, True))
                continue
            for unit in units:
                out = unit / "out"
                fingerprint = unit / "fingerprint"
                if out.is_symlink() or fingerprint.is_symlink():
                    continue
                # 带 build.rs 的库还需要脚本及 OUT_DIR，否则 Cargo 会重新生成输入。
                if not (
                    any(out.glob("lib*.rlib"))
                    or any(out.glob("lib*.rmeta"))
                    or any(fingerprint.glob("*build-script-*.json"))
                ):
                    continue
                dst = dst_build / crate.name / unit.name
                dst.mkdir(parents=True, exist_ok=True)
                parts = [p for p in unit.iterdir() if p.name in {"out", "run", "fingerprint"}]
                tasks.append((parts, dst, True))
        crates = whole_crates
        # 轮询分片平衡大/小 crate，同时控制单次 cp 参数量。
        chunk_count = min(max(worker_count * 2, 1), len(crates))
        buckets: list[list[Path]] = [[] for _ in range(chunk_count)]
        for idx, crate_path in enumerate(crates):
            buckets[idx % chunk_count].append(crate_path)
        for bucket in buckets:
            for start in range(0, len(bucket), 64):
                tasks.append((bucket[start : start + 64], dst_build, True))

    def _run_copy(item: tuple[list[Path], Path, bool]) -> None:
        sources, destination, into_dir = item
        if into_dir:
            cmd = [
                cp_bin,
                "--archive",
                f"--reflink={reflink_mode}",
                "--target-directory",
                str(destination),
                "--",
                *(str(s) for s in sources),
            ]
        else:
            destination.parent.mkdir(parents=True, exist_ok=True)
            cmd = [
                cp_bin,
                "--archive",
                f"--reflink={reflink_mode}",
                "--",
                str(sources[0]),
                str(destination),
            ]
        subprocess.run(cmd, check=True)

    if len(tasks) > 1:
        pool = ThreadPoolExecutor(max_workers=min(worker_count, len(tasks)))
        try:
            futures = [pool.submit(_run_copy, item) for item in tasks]
            for future in futures:
                future.result()
        finally:
            # 异常或信号中断时立即取消未开始的拷贝批次，避免排队长尾阻塞退出。
            pool.shutdown(wait=True, cancel_futures=True)
    elif tasks:
        _run_copy(tasks[0])

    # 只在未发布的副本内过滤；不递归修改 build.rs 生成的任意 OUT_DIR 内容。
    for profile in profiles:
        build = dest_target / profile / "build"
        for pattern in ("*/incremental", "*/*/incremental"):
            for path in build.glob(pattern):
                if path.is_dir() and path.resolve() == path.absolute():
                    shutil.rmtree(path)
    return stats


def _vendor_inputs(root: Path, all_plugins: bool, manifest: dict, packages: list[dict]):
    """Seed 目标尚无 target/patch，不能运行 cargo metadata；沿 lock 已解析的边取保守闭包。"""
    plugins = tomllib.loads((root / "backend/vendor-plugins.toml").read_text(encoding="utf-8"))[
        "plugins"
    ]
    selected = [p for p in plugins if all_plugins or p.get("bundled")]
    workspace = manifest["workspace"]
    definitions = workspace.get("dependencies", {})
    patterns = list(CHECKSUM_SPECS["build-vendors"]["globs"])
    # Cargo.lock 的同名多版本依赖以 `name version` 区分；保留同版本不同源的所有候选。
    index: dict[str, list[dict]] = {}
    for pkg in packages:
        name = pkg["name"]
        index.setdefault(name, []).append(pkg)
        index.setdefault(f"{name} {pkg['version']}", []).append(pkg)
    pending = [p["package"] for p in selected]
    subset = {}
    inherited = {}
    while pending:
        key = pending.pop().split(" (", 1)[0]
        if key in subset:
            continue
        subset[key] = []
        for pkg in index.get(key, []):
            name = pkg["name"]
            edges = pkg.get("dependencies", [])
            member = f"backend/crates/{name}"
            if member in workspace["members"]:
                local = tomllib.loads((root / member / "Cargo.toml").read_text(encoding="utf-8"))
                local.pop("dev-dependencies", None)
                targets = local.get("target", {})
                targets.pop('cfg(not(target_arch = "wasm32"))', None)
                direct = set()
                for section in [local, *targets.values()]:
                    for kind in ("dependencies", "build-dependencies"):
                        for alias, spec in section.get(kind, {}).items():
                            if isinstance(spec, dict) and spec.get("workspace"):
                                spec = inherited[alias] = definitions[alias]
                            direct.add(
                                spec.get("package", alias) if isinstance(spec, dict) else alias
                            )
                edges = [edge for edge in edges if edge.split()[0] in direct]
                pkg = dict(pkg, dependencies=edges, manifest=local)
                patterns.extend(
                    f"{member}/{part}"
                    for part in (
                        "src/**/*",
                        "build.rs",
                        "build-support/**/*",
                        "wit/**/*",
                        "messages/*.json",
                        "egress-shape*.json",
                    )
                )
            if name in manifest.get("patch", {}).get("crates-io", {}):
                patterns.append(f"patches/{name}+*.patch")
            subset[key].append(pkg)
            pending.extend(edges)
    names = {key.split()[0] for key in subset}
    profiles = {}
    for profile in ("release", "wasm-release"):
        settings = manifest.get("profile", {}).get(profile, {}).copy()
        overrides = settings.pop("package", {})
        settings["package"] = {
            k: v for k, v in overrides.items() if k == "*" or k.split("@")[0] in names
        }
        profiles[profile] = settings
    return patterns, [
        selected,
        workspace.get("package"),
        workspace.get("resolver"),
        inherited,
        profiles,
        subset,
    ]


def compute_task_inputs_sha256(repo_root: Path, task_name: str) -> str | None:
    """Task 与 Seed 使用同一输入集合，不依赖工作树路径及 checkout 时间。"""
    if task_name not in CHECKSUM_SPECS:
        return None
    manifest = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    packages = tomllib.loads((repo_root / "Cargo.lock").read_text(encoding="utf-8"))["package"]
    if task_name == "prepare-crates":
        patterns = CHECKSUM_SPECS[task_name]["globs"]
        crates = manifest["workspace"]["metadata"]["patch"]["crates"]
        names = {crate.split("@")[0] for crate in crates}
        patches = manifest.get("patch", {}).get("crates-io", {})
        inputs = [
            crates,
            {name: patches.get(name) for name in names},
            [p for p in packages if p["name"] in names and "source" not in p],
        ]
    else:
        patterns, inputs = _vendor_inputs(
            repo_root, task_name == "build-vendors-all", manifest, packages
        )
        inputs.append(toolchain_key(repo_root))
    matched: set[str] = set()
    root_str = str(repo_root)
    for pattern in patterns:
        full_pattern = os.path.join(root_str, pattern)
        for hit in glob.iglob(full_pattern, recursive=True):
            if os.path.isfile(hit):
                matched.add(os.path.relpath(hit, root_str))
    if not matched:
        return None

    digest = hashlib.sha256(json.dumps(inputs, sort_keys=True).encode())
    for rel in sorted(matched):
        digest.update(rel.encode("utf-8"))
        digest.update(b"\0")
        with (repo_root / rel).open("rb") as fh:
            while chunk := fh.read(65536):
                digest.update(chunk)
        digest.update(b"\0")
    return digest.hexdigest()


def _patch_outputs(root: Path):
    for patch in (root / "patches").glob("*+*.patch"):
        yield patch, root / "target/patch" / patch.stem.replace("+", "-", 1)


def cmd_run_task(args: argparse.Namespace) -> int:
    root = Path.cwd()
    name = args.task
    checksum = root / ".task/checksum" / name
    digest = compute_task_inputs_sha256(root, name)
    outputs = list(_patch_outputs(root)) if name == "prepare-crates" else []
    if not digest:
        raise SystemExit(f"Missing inputs for {name}")
    if (
        checksum.is_file()
        and checksum.read_bytes() == digest.encode()
        and _target_artifact_present(root / "target", name)
        and all((path / "Cargo.toml").is_file() for _, path in outputs)
    ):
        return 0
    checksum.unlink(missing_ok=True)
    subprocess.run(args.cmd, check=True)
    for patch, directory in outputs:
        # patch-crate --force 会重新解压全部包；只有对应补丁变化才推进源文件时间。
        if directory.is_symlink() or not (directory / "Cargo.toml").is_file():
            raise SystemExit(f"Invalid patch output: {directory}")
        stamp = patch.stat().st_mtime_ns
        for path in directory.rglob("*"):
            if not path.is_symlink() and path.is_file() and ".git" not in path.parts:
                os.utime(path, ns=(stamp, stamp))
    checksum.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=checksum.parent) as tmp:
        staged = Path(tmp) / name
        staged.write_bytes(digest.encode())
        staged.replace(checksum)
    return 0


def _target_artifact_present(target_dir: Path, task_name: str) -> bool:
    spec = CHECKSUM_SPECS[task_name]
    rel, kind = spec["required_target"]  # type: ignore[misc]
    candidate = target_dir / rel
    return candidate.is_dir() if kind == "dir" else candidate.is_file()


def save_seed_metadata(
    source_root: Path, staging_dir: Path, profiles: tuple[str, ...], stats: dict[str, int]
) -> None:
    meta_dir = staging_dir / META_DIR_NAME
    checksums_dir = meta_dir / "checksums"
    meta_dir.mkdir(parents=True, exist_ok=True)

    task_fingerprints: dict[str, str] = {}
    for task_name in CHECKSUM_SPECS:
        if not _target_artifact_present(staging_dir, task_name):
            continue
        fp = compute_task_inputs_sha256(source_root, task_name)
        if not fp:
            continue
        task_fingerprints[task_name] = fp
        src_checksum = source_root / ".task/checksum" / task_name
        if src_checksum.is_file():
            checksums_dir.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src_checksum, checksums_dir / task_name)

    manifest = {
        "schema_version": SCHEMA_VERSION,
        "toolchain_key": toolchain_key(source_root),
        "created_at": datetime.now(timezone.utc).isoformat(),
        "source_root": str(source_root.resolve()),
        "profiles": list(profiles),
        "stats": stats,
        "task_input_fingerprints": task_fingerprints,
    }
    (meta_dir / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")


def _load_file_payload(path: Path) -> tuple[bytes, int, int] | None:
    if not path.is_file():
        return None
    st = path.stat()
    return path.read_bytes(), st.st_atime_ns, st.st_mtime_ns


def prepare_staged_target_and_checksum_plan(
    staged_target: Path,
    dest_root: Path,
    *,
    source_fingerprints: dict[str, str | None],
    load_source_checksum: Callable[[str], tuple[bytes, int, int] | None],
    bcachefs_bin: str | None,
) -> tuple[dict[str, tuple[bytes, int, int]], list[str]]:
    """发布前按任务输入指纹净化 staged 中的产物，并计算发布成功后要恢复/失效的 checksum 计划。

    - 指纹匹配：保留 staged 对应产物，并将源 checksum 预读入内存（待 publish 成功后写入）；
    - 指纹不匹配（或源缺失指纹）：发布前直接移除 staged 内的过期 patch/vendor-plugins*，
      并标记发布成功后清理 dest_root/.task/checksum/<task>。
    """
    to_restore: dict[str, tuple[bytes, int, int]] = {}
    to_invalidate: list[str] = []

    for task_name, spec in CHECKSUM_SPECS.items():
        source_fp = source_fingerprints.get(task_name)
        dest_fp = compute_task_inputs_sha256(dest_root, task_name)
        matched = (
            isinstance(source_fp, str)
            and bool(source_fp)
            and dest_fp == source_fp
            and _target_artifact_present(staged_target, task_name)
        )
        # 主检出可能刚切换工具链。不能用当前 rustc 重新给旧 Wasm 成品背书。
        payload = load_source_checksum(task_name) if matched else None
        if task_name != "prepare-crates" and matched:
            matched = payload is not None and payload[0] == source_fp.encode()
        if matched:
            if payload is not None:
                to_restore[task_name] = payload
        else:
            cleanup_rel = spec.get("staged_cleanup")
            if isinstance(cleanup_rel, str):
                delete_subvolume_or_tree(staged_target / cleanup_rel, bcachefs_bin)
            to_invalidate.append(task_name)

    meta_dir = staged_target / META_DIR_NAME
    if os.path.lexists(meta_dir):
        delete_subvolume_or_tree(meta_dir, bcachefs_bin)

    return to_restore, to_invalidate


def apply_checksum_plan(
    dest_root: Path,
    to_restore: dict[str, tuple[bytes, int, int]],
    to_invalidate: list[str],
) -> None:
    """仅在 target 原子发布成功后执行 checksum 恢复与过期标记清理。"""
    for task_name in to_invalidate:
        dst_checksum = dest_root / ".task/checksum" / task_name
        if os.path.lexists(dst_checksum):
            try:
                dst_checksum.unlink()
            except FileNotFoundError:
                pass

    for task_name, (content, atime_ns, mtime_ns) in to_restore.items():
        dst_checksum = dest_root / ".task/checksum" / task_name
        dst_checksum.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=dst_checksum.parent) as tmp_dir:
            staged_file = Path(tmp_dir) / dst_checksum.name
            staged_file.write_bytes(content)
            os.utime(staged_file, ns=(atime_ns, mtime_ns))
            staged_file.replace(dst_checksum)


class CargoTargetBusy(SystemExit):
    """手动操作显式报错，后台清理遇忙直接退出。"""


@contextmanager
def check_cargo_target_idle(
    source_target: Path,
    *,
    profiles: Iterable[str],
    force: bool,
):
    """通过 O_RDONLY + 非阻塞 flock 检查 Cargo 1.100 根目录及分 profile 锁文件。"""
    if force:
        yield
        return

    lock_candidates: list[Path] = []
    seen_profiles: set[str] = set()
    for profile in (".", *profiles):
        if not profile or profile in seen_profiles:
            continue
        seen_profiles.add(profile)
        profile_dir = source_target / profile
        lock_candidates.extend(
            (
                profile_dir / ".cargo-lock",
                profile_dir / ".cargo-build-lock",
                profile_dir / ".cargo-artifact-lock",
            )
        )

    opened_fds: list[int] = []
    try:
        for lock_path in lock_candidates:
            if not lock_path.is_file():
                continue
            try:
                fd = os.open(lock_path, os.O_RDONLY | os.O_NOFOLLOW)
            except FileNotFoundError:
                continue
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                os.close(fd)
                if exc.errno in (errno.EACCES, errno.EAGAIN):
                    raise CargoTargetBusy(
                        f"Target cache is busy (Cargo holds {lock_path}); "
                        "wait for active Cargo builds to finish or pass --force."
                    ) from None
                raise
            opened_fds.append(fd)
        yield
    finally:
        for fd in opened_fds:
            try:
                fcntl.flock(fd, fcntl.LOCK_UN)
            finally:
                os.close(fd)


def _is_safe_seed_subvol_path(seed_dir: Path, path: Path) -> bool:
    """确认路径严格位于 seed_dir 直接子项下、以 seed. 开头且非软链，阻断软链逃逸越界删除。"""
    seed_root = seed_dir.resolve(strict=False)
    name = path.name
    if (
        not name
        or name in (".", "..")
        or "/" in name
        or os.sep in name
        or (os.altsep is not None and os.altsep in name)
        or not name.startswith("seed.")
    ):
        return False
    if path.is_symlink():
        return False
    return path.parent.resolve(strict=False) == seed_root


def resolve_current_ro_seed(seed_dir: Path) -> Path | None:
    """解析 current.ro 软链并严格校验为 seed_dir 内不含路径分隔符与 .. 的 seed.* 直接子目录。"""
    seed_root = seed_dir.resolve(strict=False)
    link = seed_root / CURRENT_SYMLINK_NAME
    if not link.is_symlink():
        return None
    try:
        raw_target = os.readlink(link)
    except OSError:
        return None

    if (
        not raw_target
        or raw_target in (".", "..")
        or ".." in raw_target
        or "/" in raw_target
        or os.sep in raw_target
        or (os.altsep is not None and os.altsep in raw_target)
        or not raw_target.startswith("seed.")
    ):
        print(
            f"warning: ignoring unsafe {CURRENT_SYMLINK_NAME} target {raw_target!r} in {seed_root}",
            file=sys.stderr,
            flush=True,
        )
        return None

    candidate = seed_root / raw_target
    if candidate.is_symlink():
        print(
            f"warning: ignoring chained symlink seed entry {candidate}",
            file=sys.stderr,
            flush=True,
        )
        return None
    try:
        resolved = candidate.resolve(strict=True)
    except FileNotFoundError:
        return None
    if (
        resolved.parent != seed_root
        or resolved.name != raw_target
        or not resolved.name.startswith("seed.")
        or not resolved.is_dir()
    ):
        print(
            f"warning: ignoring out-of-bounds seed target {resolved} for {seed_root}",
            file=sys.stderr,
            flush=True,
        )
        return None
    return resolved


def sweep_unreferenced_seed_entries(
    seed_dir: Path, keep_resolved: Path | None, bcachefs_bin: str
) -> list[str]:
    """清理 seed_dir 下除当前活跃 RO 快照与锁/软链外的残留 staging 与旧代 RO 快照（严格 1 代滚动 GC）。"""
    seed_root = seed_dir.resolve(strict=True)
    removed: list[str] = []
    protected_names = {CURRENT_SYMLINK_NAME, "refresh.lock", "switch.lock"}
    keep_name = (
        keep_resolved.name
        if keep_resolved and keep_resolved.parent.resolve(strict=False) == seed_root
        else None
    )
    for entry in list(seed_root.iterdir()):
        name = entry.name
        if name in protected_names or name == keep_name:
            continue
        if name.startswith("seed."):
            if not _is_safe_seed_subvol_path(seed_root, entry):
                print(
                    f"warning: skipping unsafe seed entry during GC: {entry}",
                    file=sys.stderr,
                    flush=True,
                )
                continue
            if delete_subvolume_or_tree(entry, bcachefs_bin, allow_rmtree=False):
                removed.append(name)
        elif name.startswith((".staging.", ".current.ro.tmp.")):
            if delete_subvolume_or_tree(entry, bcachefs_bin, allow_rmtree=True):
                removed.append(name)
    return removed


def _collect_repo_worktree_roots(source_root: Path) -> list[Path]:
    """收集 source_root 及同仓库全部 linked worktree 根目录，防止将 Seed 建于任意工作树内或祖先目录。"""
    roots: list[Path] = [source_root]
    git_bin = shutil.which("git")
    if not git_bin:
        return roots
    git_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    res = subprocess.run(
        [git_bin, "-C", str(source_root), "worktree", "list", "--porcelain", "-z"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=git_env,
    )
    if res.returncode != 0:
        return roots
    seen = {source_root}
    for record in res.stdout.split(b"\0"):
        if record.startswith(b"worktree "):
            wt_path = Path(os.fsdecode(record.removeprefix(b"worktree "))).resolve(strict=False)
            if wt_path not in seen:
                seen.add(wt_path)
                roots.append(wt_path)
    return roots


def validate_seed_dir_outside_repo(seed_dir_candidate: Path, forbidden_roots: list[Path]) -> None:
    """在创建目录前校验 seed_dir 不得位于任何仓库 worktree 之内或为仓库的祖先目录。"""
    resolved = seed_dir_candidate.expanduser().resolve(strict=False)
    for wt_root in forbidden_roots:
        if resolved == wt_root or resolved.is_relative_to(wt_root):
            raise SystemExit(
                f"Refusing to place read-only seed inside worktree ({resolved} within {wt_root}); "
                "use a directory outside the repository such as ~/.local/state/stravia/golden/ce."
            )
        if wt_root.is_relative_to(resolved):
            raise SystemExit(
                f"Refusing to use ancestor directory of worktree as seed root ({resolved} contains {wt_root}); "
                "use a dedicated leaf directory such as ~/.local/state/stravia/golden/ce."
            )


def cmd_refresh_seed(args: argparse.Namespace) -> int:
    source_root = Path(args.source_root).resolve(strict=True)
    source_target = source_root / "target"
    if not source_target.is_dir():
        raise SystemExit(f"Source target directory does not exist: {source_target}")

    # 先校验路径合法性（非本仓/其他 worktree 内、非其祖先目录），再执行 mkdir。
    forbidden_roots = _collect_repo_worktree_roots(source_root)
    raw_seed_dir = toolchain_seed_dir(args.seed_dir, source_root)
    validate_seed_dir_outside_repo(raw_seed_dir, forbidden_roots)
    raw_seed_dir.mkdir(parents=True, exist_ok=True)
    seed_dir = raw_seed_dir.resolve(strict=True)
    validate_seed_dir_outside_repo(seed_dir, forbidden_roots)

    bcachefs_bin = find_bcachefs_bin()
    if not bcachefs_bin:
        raise SystemExit("bcachefs CLI not found in PATH or /run/current-system/sw/bin/bcachefs")
    if not is_same_bcachefs(source_target, seed_dir):
        raise SystemExit(
            f"Source target ({source_target}) and seed directory ({seed_dir}) "
            "must reside on the same bcachefs filesystem."
        )

    profiles = tuple(p.strip() for p in args.profiles.split(",") if p.strip()) or DEFAULT_PROFILES

    with (seed_dir / "refresh.lock").open("a") as refresh_lock:
        fcntl.flock(refresh_lock.fileno(), fcntl.LOCK_EX)

        # 先清扫上次异常中断留下的孤儿 staging/旧快照。
        current_before = resolve_current_ro_seed(seed_dir)
        sweep_unreferenced_seed_entries(seed_dir, current_before, bcachefs_bin)

        with check_cargo_target_idle(source_target, profiles=profiles, force=args.force):
            ts = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            pid = os.getpid()
            staging = seed_dir / f".staging.{pid}"
            new_ro_name = f"seed.{ts}.{pid}.ro"
            new_ro = seed_dir / new_ro_name
            tmp_link = seed_dir / f".current.ro.tmp.{pid}"
            gc_removed = 0

            try:
                subprocess.run([bcachefs_bin, "subvolume", "create", str(staging)], check=True)
                stats = copy_filtered_target(
                    source_target,
                    staging,
                    source_repo_root=source_root,
                    unit_key=cargo_unit_key(source_root),
                    profiles=profiles,
                )
                save_seed_metadata(source_root, staging, profiles, stats)
                subprocess.run(
                    [bcachefs_bin, "subvolume", "snapshot", "-r", str(staging), str(new_ro)],
                    check=True,
                )
                # staging RW 子卷已完成只读定格，立即删除以免双份占用。
                delete_subvolume_or_tree(staging, bcachefs_bin)

                # 仅在原子切换软链 + 删除旧 RO 快照期间短持 switch.lock，避免阻塞预热。
                with (seed_dir / "switch.lock").open("a") as switch_lock:
                    fcntl.flock(switch_lock.fileno(), fcntl.LOCK_EX)
                    old_ro = resolve_current_ro_seed(seed_dir)
                    # 在软链切换窗口暂缓信号，避免刚切完 current.ro 即被中断导致悬空。
                    with defer_signals():
                        if os.path.lexists(tmp_link):
                            tmp_link.unlink()
                        os.symlink(new_ro_name, tmp_link)
                        os.replace(tmp_link, seed_dir / CURRENT_SYMLINK_NAME)
                    if (
                        old_ro
                        and old_ro != new_ro
                        and _is_safe_seed_subvol_path(seed_dir, old_ro)
                    ):
                        if delete_subvolume_or_tree(old_ro, bcachefs_bin, allow_rmtree=False):
                            gc_removed += 1
                    swept = sweep_unreferenced_seed_entries(seed_dir, new_ro, bcachefs_bin)
                    gc_removed += len(swept)
            finally:
                if os.path.lexists(tmp_link):
                    try:
                        tmp_link.unlink()
                    except FileNotFoundError:
                        pass
                delete_subvolume_or_tree(staging, bcachefs_bin)
                # 以磁盘真实状态为准：仅当 current.ro 未指向 new_ro 时才清理未发布的新快照。
                if (
                    os.path.lexists(new_ro)
                    and resolve_current_ro_seed(seed_dir) != new_ro
                    and _is_safe_seed_subvol_path(seed_dir, new_ro)
                ):
                    delete_subvolume_or_tree(new_ro, bcachefs_bin, allow_rmtree=False)

    print(
        f"Published read-only seed: {seed_dir / CURRENT_SYMLINK_NAME} -> {new_ro_name} "
        f"(top_dirs={stats['top_dirs']}, third_party_crates={stats['build_crates']}, "
        f"gc_removed={gc_removed})"
    )
    return 0


def _atomic_publish(staged: Path, destination: Path) -> bool:
    """原子发布 staged -> destination；返回 True 表示确实发布成功，False 表示目标已存在（并发冲突）。"""
    mv_bin = find_coreutils_bin("mv")
    cmd = [
        mv_bin,
        "--update=none-fail",
        "--no-target-directory",
        "--",
        str(staged),
        str(destination),
    ]
    res = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    if res.returncode != 0 and "unrecognized option" in (res.stderr or ""):
        # 兼容较旧版本 coreutils：回退 --no-clobber 并用 staged 是否仍存在判定冲突。
        cmd = [
            mv_bin,
            "--no-clobber",
            "--no-target-directory",
            "--",
            str(staged),
            str(destination),
        ]
        res = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)

    if res.returncode == 0:
        return (not os.path.lexists(staged)) and os.path.lexists(destination)
    if os.path.lexists(destination) and os.path.lexists(staged):
        return False
    raise subprocess.CalledProcessError(res.returncode, cmd, output="", stderr=res.stderr)


def init_stravia_dev(main_root: Path, dest_root: Path, bcachefs_bin: str | None) -> str:
    source = main_root / ".stravia-dev"
    destination = dest_root / ".stravia-dev"
    if os.path.lexists(destination) or not source.is_dir():
        return "skipped"

    cp_bin = find_coreutils_bin("cp")
    with staged_tempdir(dest_root, ".devenv-worktree-init-", bcachefs_bin) as (temp_root, tracked):
        staged = temp_root / ".stravia-dev"
        resolved_source = source.resolve()
        snapshotted = False
        if bcachefs_bin and is_same_bcachefs(resolved_source, dest_root):
            res = subprocess.run(
                [bcachefs_bin, "subvolume", "snapshot", str(resolved_source), str(staged)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if res.returncode == 0:
                tracked.append(staged)
                snapshotted = True
        if not snapshotted:
            reflink_mode = _cp_reflink_mode(resolved_source, temp_root)
            subprocess.run(
                [
                    cp_bin,
                    "--archive",
                    f"--reflink={reflink_mode}",
                    "--",
                    str(resolved_source),
                    str(staged),
                ],
                check=True,
            )
        if not _atomic_publish(staged, destination):
            return "skipped-race"
        if staged in tracked:
            tracked.remove(staged)
        return "snapshot" if snapshotted else "reflink"


def _load_seed_fingerprints(staged_target: Path, dest_root: Path) -> dict[str, str | None] | None:
    manifest_path = staged_target / META_DIR_NAME / "manifest.json"
    try:
        manifest = json.loads(manifest_path.read_bytes())
    except (OSError, ValueError):
        return None
    if (
        not isinstance(manifest, dict)
        or manifest.get("schema_version") != SCHEMA_VERSION
        or manifest.get("toolchain_key") != toolchain_key(dest_root)
    ):
        return None
    raw = manifest.get("task_input_fingerprints", {})
    if not isinstance(raw, dict):
        return None
    return {k: v for k, v in raw.items() if isinstance(k, str) and isinstance(v, str)}


def init_target(
    dest_root: Path,
    *,
    main_root: Path | None,
    seed_dir: Path,
    bcachefs_bin: str | None,
) -> str:
    destination = dest_root / "target"
    if os.path.lexists(destination):
        return "skipped"

    # 优先级 1：同挂载点 bcachefs 只读 Golden Seed O(1) RW 快照。
    if bcachefs_bin and seed_dir.is_dir():
        switch_lock_path = seed_dir / "switch.lock"
        lock_fh = None
        try:
            if switch_lock_path.exists():
                lock_fh = switch_lock_path.open("rb")
                fcntl.flock(lock_fh.fileno(), fcntl.LOCK_SH)
            elif os.access(seed_dir, os.W_OK):
                lock_fh = switch_lock_path.open("a")
                fcntl.flock(lock_fh.fileno(), fcntl.LOCK_SH)

            seed_target = resolve_current_ro_seed(seed_dir)
            if seed_target and is_same_bcachefs(seed_target, dest_root):
                with staged_tempdir(dest_root, ".devenv-worktree-init-", bcachefs_bin) as (
                    temp_root,
                    tracked,
                ):
                    staged = temp_root / "target"
                    res = subprocess.run(
                        [bcachefs_bin, "subvolume", "snapshot", str(seed_target), str(staged)],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    if res.returncode == 0:
                        tracked.append(staged)
                        seed_fps = _load_seed_fingerprints(staged, dest_root)
                        if seed_fps is None:
                            return "incompatible-seed"
                        checksums_dir = staged / META_DIR_NAME / "checksums"
                        to_restore, to_invalidate = prepare_staged_target_and_checksum_plan(
                            staged,
                            dest_root,
                            source_fingerprints=seed_fps,
                            load_source_checksum=lambda name: _load_file_payload(
                                checksums_dir / name
                            ),
                            bcachefs_bin=bcachefs_bin,
                        )
                        if not _atomic_publish(staged, destination):
                            # 冲突未发布：保留 staged 在 tracked，退出时 O(1) 删除子卷，且不触碰目标 checksum。
                            return "skipped-race"
                        tracked.remove(staged)
                        apply_checksum_plan(dest_root, to_restore, to_invalidate)
                        return "ro-seed-snapshot"
        finally:
            if lock_fh is not None:
                try:
                    fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)
                finally:
                    lock_fh.close()

    # 优先级 2：回退到与只读 Seed 相同的库级过滤。
    if main_root is None:
        return "no-source"
    source_target = main_root / "target"
    if not source_target.is_dir():
        return "no-source"

    with staged_tempdir(dest_root, ".devenv-worktree-init-", bcachefs_bin) as (temp_root, _tracked):
        staged = temp_root / "target"
        copy_filtered_target(
            source_target,
            staged,
            source_repo_root=main_root,
            unit_key=cargo_unit_key(dest_root),
        )
        main_fps = {
            name: compute_task_inputs_sha256(main_root, name) for name in CHECKSUM_SPECS
        }
        to_restore, to_invalidate = prepare_staged_target_and_checksum_plan(
            staged,
            dest_root,
            source_fingerprints=main_fps,
            load_source_checksum=lambda name: _load_file_payload(
                main_root / ".task/checksum" / name
            ),
            bcachefs_bin=bcachefs_bin,
        )
        if not _atomic_publish(staged, destination):
            return "skipped-race"
    apply_checksum_plan(dest_root, to_restore, to_invalidate)
    return "slim-reflink"


def cmd_init_worktree(args: argparse.Namespace) -> int:
    dest_root = Path(args.dest_root).resolve(strict=True)
    main_root = Path(args.main_root).resolve(strict=True) if args.main_root else None
    state_dir = Path(args.state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)
    seed_dir = toolchain_seed_dir(args.seed_dir, dest_root)
    bcachefs_bin = find_bcachefs_bin()

    print("Checking linked worktree initialization", file=sys.stderr, flush=True)
    # 锁文件保留原 inode，避免等待者与新进程锁住不同文件。
    with (state_dir / "worktree-init.lock").open("a") as lock:
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
        if main_root is not None:
            init_stravia_dev(main_root, dest_root, bcachefs_bin)
        mode = init_target(
            dest_root,
            main_root=main_root,
            seed_dir=seed_dir,
            bcachefs_bin=bcachefs_bin,
        )
        (state_dir / "worktree-initialized").touch()
    if args.verbose:
        print(f"target_init_mode={mode}", file=sys.stderr, flush=True)
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    seed_dir = toolchain_seed_dir(args.seed_dir, Path.cwd())
    bcachefs_bin = find_bcachefs_bin()
    current = resolve_current_ro_seed(seed_dir) if seed_dir.is_dir() else None
    payload: dict[str, object] = {
        "seed_dir": str(seed_dir),
        "bcachefs_bin": bcachefs_bin,
        "current_seed": str(current) if current else None,
        "seed_entries": sorted(p.name for p in seed_dir.iterdir()) if seed_dir.is_dir() else [],
    }
    if current:
        manifest_path = current / META_DIR_NAME / "manifest.json"
        if manifest_path.is_file():
            payload["manifest"] = json.loads(manifest_path.read_text())
    print(json.dumps(payload, indent=2, ensure_ascii=False))
    return 0


def _incremental_candidates(target: Path, cutoff: float) -> tuple[set[str], list[Path]]:
    """只认 rustc 已完成的 incremental/<crate>/s-<时间>-<随机值>-<摘要>，保留 working 和锁。"""
    profiles: set[str] = set()
    sessions: list[Path] = []
    for base, dirs, files in os.walk(target, onerror=_raise_walk_error):
        path = Path(base)
        if "Cargo.toml" in files or ".git" in dirs or ".git" in files:
            dirs.clear()
            continue
        if any(name.startswith(".cargo-") and name.endswith("lock") for name in files):
            profiles.add(str(path.relative_to(target)))
            # Cargo 的编译输出和 build.rs 的 OUT_DIR 不是独立 profile。
            dirs[:] = [d for d in dirs if d not in {"build", "deps", ".fingerprint"}]
        if "patch" in dirs:
            dirs.remove("patch")
        if path.name != "incremental":
            continue
        profiles.add(str(path.parent.relative_to(target)))
        dirs.clear()
        for crate in path.iterdir():
            if crate.is_symlink() or not crate.is_dir() or crate.is_mount():
                continue
            for session in crate.glob("s-*-*-*"):
                if not re.fullmatch(r"s-[a-z0-9]+-[a-z0-9]+-[a-z0-9]+", session.name):
                    continue
                if (
                    session.name.endswith("-working")
                    or session.is_symlink()
                    or session.resolve() != session
                ):
                    continue
                if (
                    session.is_dir()
                    and not session.is_mount()
                    and session.stat().st_mtime <= cutoff
                ):
                    sessions.append(session.relative_to(target))
    return profiles, sessions


def _remove_idle_session(target: Path, session: Path, cutoff: float) -> None:
    # 从 target 逐级打开并固定父目录，避免扫描后替换任意中间目录为软链。
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    parent = os.open(target, flags)
    try:
        for component in session.parent.parts:
            child = os.open(component, flags, dir_fd=parent)
            os.close(parent)
            parent = child
        info = os.stat(session.name, dir_fd=parent, follow_symlinks=False)
        if not stat.S_ISDIR(info.st_mode) or info.st_mtime > cutoff:
            return
        # 仅删除 rustc 扁平缓存文件；遇到新文件、软链、目录或未知产物就保留整个 session。
        fd = os.open(session.name, flags, dir_fd=parent)
        try:
            names = []
            with os.scandir(fd) as entries:
                for entry in entries:
                    if (
                        not entry.is_file(follow_symlinks=False)
                        or not entry.name.endswith((".bin", ".o", ".dwo", ".obj"))
                        or entry.stat(follow_symlinks=False).st_mtime > cutoff
                    ):
                        return
                    names.append(entry.name)
            for name in names:
                os.unlink(name, dir_fd=fd)
        finally:
            os.close(fd)
        os.rmdir(session.name, dir_fd=parent)
    finally:
        os.close(parent)


def cmd_auto_clean_incremental(args: argparse.Namespace) -> int:
    if os.environ.get("STRAVIA_DISABLE_AUTO_INC_CLEAN") == "1" or os.name != "posix":
        return 0
    # 不信任继承的 Git 定位变量，也不接受调用者提供的待删路径。
    common = Path(
        subprocess.check_output(
            ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
            env={k: v for k, v in os.environ.items() if not k.startswith("GIT_")},
            text=True,
        ).rstrip("\n")
    )
    if common.name != ".git" or common.resolve(strict=True) != common or not common.is_dir():
        return 0
    main = common.parent
    target = main / "target"
    if target.resolve() != target or not target.is_dir() or target.is_mount():
        return 0
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    if not state.is_absolute() or state.resolve().is_relative_to(main):
        return 0
    state = state / "stravia/incremental-clean"
    if state.resolve() != state:
        return 0
    state.mkdir(parents=True, mode=0o700, exist_ok=True)
    key = hashlib.sha256(os.fsencode(main)).hexdigest()
    stamp = state / f"{key}.stamp"
    lock = os.open(state / f"{key}.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return 0
        now = time.time()
        if stamp.is_symlink() or (stamp.exists() and now - stamp.stat().st_mtime < 86400):
            return 0
        # 记录检查时间而非删除时间，Cargo 忙时当天不再反复扫描。
        with tempfile.TemporaryDirectory(dir=state) as tmp:
            done = Path(tmp) / "done"
            done.touch()
            done.replace(stamp)
        cutoff = now - 7 * 86400
        profiles, sessions = _incremental_candidates(target, cutoff)
        try:
            with check_cargo_target_idle(target, profiles=profiles, force=False):
                for session in sessions:
                    _remove_idle_session(target, session, cutoff)
        except CargoTargetBusy:
            return 0
    finally:
        os.close(lock)
    return 0


def cmd_clean_incremental(args: argparse.Namespace) -> int:
    """只删除归档副本中完整的 incremental 目录，拒绝 Git 检出和软链。"""
    if os.name != "posix" or not shutil.rmtree.avoids_symlink_attacks:
        raise SystemExit("Requires POSIX Cargo locks and symlink-safe rmtree")
    if args.days < 1 or args.min_mib < 0:
        raise SystemExit("Expected --days >= 1 and --min-mib >= 0")
    root = Path(args.archive_root or ".").resolve(strict=True)
    if args.apply and (
        not args.archive_root
        or any(os.path.lexists(parent / ".git") for parent in (root, *root.parents))
    ):
        raise SystemExit("--apply requires --archive-root outside any Git checkout")
    target = root / "target"
    cutoff = time.time() - args.days * 86400
    for profile in DEFAULT_PROFILES:
        cache = target / profile / "incremental"
        if cache.resolve() != cache or cache.is_mount():
            raise SystemExit(f"Refusing symlink or mount: {cache}")
        if not cache.is_dir():
            continue
        with check_cargo_target_idle(target, profiles=[profile], force=False):
            latest = cache.stat().st_mtime
            size = 0
            for base, dirs, files in os.walk(cache, onerror=_raise_walk_error):
                for name in dirs + files:
                    path = Path(base) / name
                    if path.is_symlink() or (path.is_dir() and path.is_mount()):
                        raise SystemExit(f"Refusing symlink or mount: {path}")
                    stat = path.stat()
                    latest = max(latest, stat.st_mtime)
                    size += stat.st_size
            if latest <= cutoff and size >= args.min_mib * 1024**2:
                print(f"{'remove' if args.apply else 'dry-run'} {cache} ({size} bytes)")
                if args.apply:
                    shutil.rmtree(cache)
    return 0


def _raise_walk_error(error: OSError) -> None:
    raise error


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Manage StraviaPlatform bcachefs read-only golden Cargo cache seeds."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    auto = sub.add_parser("auto-clean-incremental", help="Sweep idle main checkout sessions daily.")
    auto.set_defaults(func=cmd_auto_clean_incremental)

    clean = sub.add_parser(
        "clean-incremental", help="Preview idle target/{debug,release}/incremental directories."
    )
    clean.add_argument(
        "--archive-root", help="Closed archive containing target/, outside Git for --apply"
    )
    clean.add_argument("--days", type=int, default=14, help="Minimum idle days (default 14)")
    clean.add_argument("--min-mib", type=int, default=0, help="Minimum size per profile in MiB")
    mode = clean.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="Preview only (default)")
    mode.add_argument("--apply", action="store_true", help="Delete matching archived caches")
    clean.set_defaults(func=cmd_clean_incremental)

    p_task = sub.add_parser("run-task", help="Run a Cargo preparation task on cache miss.")
    p_task.add_argument("task", choices=CHECKSUM_SPECS)
    p_task.add_argument("cmd", nargs=argparse.REMAINDER)
    p_task.set_defaults(func=cmd_run_task)

    p_refresh = sub.add_parser(
        "refresh-seed", help="Build and atomically publish a clean RO seed subvolume."
    )
    p_refresh.add_argument("--source-root", default=".", help="Repository root containing target/.")
    p_refresh.add_argument(
        "--seed-dir", default=str(default_seed_dir()), help="Controlled RO seed directory."
    )
    p_refresh.add_argument(
        "--profiles",
        default=",".join(DEFAULT_PROFILES),
        help="Comma-separated Cargo profiles to include from target/ (default: debug,release).",
    )
    p_refresh.add_argument(
        "--force", action="store_true", help="Skip Cargo lock check before sampling target/."
    )
    p_refresh.set_defaults(func=cmd_refresh_seed)

    p_init = sub.add_parser(
        "init-worktree", help="Prewarm a linked worktree from RO seed or slim reflink."
    )
    p_init.add_argument("--dest-root", required=True, help="Destination worktree root.")
    p_init.add_argument(
        "--main-root", default=None, help="Main worktree root for .stravia-dev and fallback."
    )
    p_init.add_argument(
        "--state-dir", required=True, help="devenv state directory ($DEVENV_STATE)."
    )
    p_init.add_argument(
        "--seed-dir", default=str(default_seed_dir()), help="Controlled RO seed directory."
    )
    p_init.add_argument("--verbose", action="store_true", help="Print target init mode to stderr.")
    p_init.set_defaults(func=cmd_init_worktree)

    p_status = sub.add_parser("status", help="Inspect current RO seed status.")
    p_status.add_argument(
        "--seed-dir", default=str(default_seed_dir()), help="Controlled RO seed directory."
    )
    p_status.set_defaults(func=cmd_status)

    return parser


def main(argv: list[str] | None = None) -> int:
    install_signal_handlers()
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
