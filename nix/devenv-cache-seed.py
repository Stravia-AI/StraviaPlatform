#!/usr/bin/env python3
"""StraviaPlatform devenv bcachefs 只读 Golden Seed 子卷池与 worktree 预热助手。

设计要点（Plan C）：
1. 集中只读 Seed 根目录位于工作树之外：
   ${STRAVIA_CACHE_SEED_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/stravia/golden/ce}
   绝不放入任何 worktree，避免 `rm -rf` 遇到只读快照报 EROFS。
2. 免疫 `cargo clean` 退化：
   在 Linux 6.18 + bcachefs 上，`rmdir` 空 subvolume 会直接销毁 subvolume；
   若直接把主仓 `target` 设为 subvolume，一次 `cargo clean` 就会将其退化为普通目录。
   将 O(1) 快照源解耦到受控 RO Seed 后，主仓或 worktree 执行 `cargo clean` 均不影响预热。
3. 1 代滚动 GC：
   `refresh-seed` 在 staging RW 子卷中仅收集白名单第三方依赖、`target/patch`、
   `target/vendor-plugins*`（彻底排除 `incremental/`、历史 `stravia*`、废弃 1.99.1 目录
   与 `bench-phase-a`），创建只读快照 `seed.<ts>.<pid>.ro` 后原子切换 `current.ro` 软链，
   并立即 `bcachefs subvolume delete` 回收旧 RO 快照，绝不积压多代快照。
4. `init-worktree` 预热优先级：
   (1) 同挂载点 bcachefs `current.ro` -> O(1) RW 快照（~90ms）+ 校验匹配时恢复 `.task/checksum/*`；
   (2) 无可用 Seed 时回退到精简并发 crate 级 reflink（同样排除 `incremental/`、`stravia*` 与废弃目录）；
   (3) 保留 `.stravia-dev` 的 bcachefs snapshot/reflink 逻辑；不动 `node_modules`。
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timezone
import errno
import fcntl
import glob
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from typing import Iterable

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - Python 3.11+ 内置
    tomllib = None

SCHEMA_VERSION = 1
DEFAULT_PROFILES = ("debug", "release")
LEGACY_BUILD_DIR_RE = re.compile(r"^.+-[0-9a-f]{16}$")
HEX16_RE = re.compile(r"^[0-9a-f]{16}$")
META_DIR_NAME = ".stravia-seed-meta"
CURRENT_SYMLINK_NAME = "current.ro"

# 与 Taskfile.yml 保持一致的最小输入指纹定义，避免跨分支误拷贝过期 checksum。
CHECKSUM_SPECS: dict[str, dict[str, object]] = {
    "prepare-crates": {
        "required_target": ("patch", "dir"),
        "globs": (
            "Cargo.toml",
            "Cargo.lock",
            "Taskfile.yml",
            "patches/*+*.patch",
        ),
    },
    "build-vendors": {
        "required_target": ("vendor-plugins/manifest.json", "file"),
        "globs": (
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "patches/*+*.patch",
            "backend/crates/stravia-vendor-base/Cargo.toml",
            "backend/crates/stravia-vendor-base/build.rs",
            "backend/crates/stravia-vendor-base/src/**/*.rs",
            "backend/crates/stravia-vendor-base/src/assets/**/*.svg",
            "frontend/stravia-webui/src/assets/icons/*.svg",
            "backend/crates/stravia-vendor-base/messages/*.json",
            "backend/crates/stravia-core/assets/providers.stravia.json",
            "backend/crates/stravia-vendor-common/Cargo.toml",
            "backend/crates/stravia-vendor-common/src/**/*.rs",
            "backend/crates/stravia-vendor-sdk/Cargo.toml",
            "backend/crates/stravia-vendor-sdk/src/**/*.rs",
            "backend/crates/stravia-vendor-sdk/build-support/**/*.rs",
            "backend/crates/stravia-vendor-sdk/wit/**/*.wit",
            "backend/vendor-plugins.toml",
            "backend/crates/stravia-devtools/src/bin/build_vendors.rs",
            "backend/crates/stravia-protocol-contract/Cargo.toml",
            "backend/crates/stravia-protocol-contract/src/**/*.rs",
        ),
    },
    "build-vendors-all": {
        "required_target": ("vendor-plugins-all/manifest.json", "file"),
        "globs": (
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "patches/*+*.patch",
            ".cargo/config.toml",
            "backend/vendor-plugins.toml",
            "backend/crates/stravia-devtools/src/bin/build_vendors.rs",
            "backend/crates/stravia-vendor-*/Cargo.toml",
            "backend/crates/stravia-vendor-*/build.rs",
            "backend/crates/stravia-vendor-*/src/**/*.rs",
            "backend/crates/stravia-vendor-*/src/assets/**/*.svg",
            "backend/crates/stravia-vendor-*/egress-shape*.json",
            "backend/crates/stravia-vendor-*/messages/*.json",
            "frontend/stravia-webui/src/assets/icons/*.svg",
            "backend/crates/stravia-vendor-sdk/build-support/**/*.rs",
            "backend/crates/stravia-vendor-sdk/wit/**/*.wit",
            "backend/crates/stravia-protocol-contract/Cargo.toml",
            "backend/crates/stravia-protocol-contract/src/**/*.rs",
            "backend/crates/stravia-core/assets/providers.stravia.json",
        ),
    },
}


def install_signal_handlers() -> None:
    """将 SIGINT/SIGTERM 转为 SystemExit，确保 finally 清理临时目录与未发布子卷。"""

    def _handle(signum: int, _frame: object) -> None:
        raise SystemExit(128 + signum)

    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, _handle)


def default_seed_dir() -> Path:
    explicit = os.environ.get("STRAVIA_CACHE_SEED_DIR")
    if explicit:
        return Path(explicit).expanduser()
    xdg_state = os.environ.get("XDG_STATE_HOME")
    base = Path(xdg_state).expanduser() if xdg_state else (Path.home() / ".local/state")
    return base / "stravia/golden/ce"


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
    resolved = path.resolve()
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


def delete_subvolume_or_tree(path: Path, bcachefs_bin: str | None) -> None:
    """安全删除 bcachefs 子卷（含只读子卷）或普通目录，不存在则忽略。"""
    if not os.path.lexists(path):
        return
    if path.is_symlink() or not path.is_dir():
        try:
            path.unlink()
        except FileNotFoundError:
            pass
        return
    if bcachefs_bin:
        res = subprocess.run(
            [bcachefs_bin, "subvolume", "delete", str(path)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if res.returncode == 0 or not os.path.lexists(path):
            return
    shutil.rmtree(path, ignore_errors=True)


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
    if tomllib is None or not cargo_toml.is_file():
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


def is_excluded_build_entry(entry: os.DirEntry[str], workspace_crates: set[str]) -> bool:
    name = entry.name
    if name in workspace_crates or name.startswith("stravia"):
        return True
    # 排除 Cargo 1.99.1 遗留的扁平 `<crate>-<16hex>` 构建脚本目录，同时避免误伤正常 crate。
    if LEGACY_BUILD_DIR_RE.match(name) and not _has_cargo_1_100_hash_children(Path(entry.path)):
        return True
    return False


def collect_filtered_build_crates(build_dir: Path, workspace_crates: set[str]) -> list[Path]:
    if not build_dir.is_dir():
        return []
    crates: list[Path] = []
    with os.scandir(build_dir) as it:
        for entry in it:
            if not entry.is_dir(follow_symlinks=False):
                continue
            if is_excluded_build_entry(entry, workspace_crates):
                continue
            crates.append(Path(entry.path))
    crates.sort(key=lambda p: p.name)
    return crates


def _cp_reflink_mode(src: Path, dst_parent: Path) -> str:
    return "always" if is_same_bcachefs(src, dst_parent) else "auto"


def copy_filtered_target(
    source_target: Path,
    dest_target: Path,
    *,
    source_repo_root: Path,
    profiles: Iterable[str] = DEFAULT_PROFILES,
    max_workers: int | None = None,
) -> dict[str, int]:
    """按白名单并行 reflink 拷贝干净的 Cargo target 缓存（排除 incremental / stravia* / 1.99.1 废弃目录）。"""
    cp_bin = find_coreutils_bin("cp")
    dest_target.mkdir(parents=True, exist_ok=True)
    reflink_mode = _cp_reflink_mode(source_target, dest_target)
    workspace_crates = load_workspace_crate_names(source_repo_root)

    tasks: list[tuple[list[Path], Path, bool]] = []
    stats = {"top_dirs": 0, "build_crates": 0}

    # 1. 保留 target/patch（保 mtime）与 Wasm 插件成品。
    for top_name in ("patch", "vendor-plugins", "vendor-plugins-all"):
        src = source_target / top_name
        if src.is_dir():
            tasks.append(([src], dest_target / top_name, False))
            stats["top_dirs"] += 1

    # 2. 按 crate 拆分并并行 reflink `<profile>/build/` 中的活跃第三方依赖；
    #    明确跳过 `incremental`、`deps`、`.fingerprint`、`bench-phase-a`、`e2e`、`stravia*` 与废弃 1.99.1 目录。
    worker_count = max_workers or min(8, max(2, os.cpu_count() or 4))
    for profile in profiles:
        src_build = source_target / profile / "build"
        crates = collect_filtered_build_crates(src_build, workspace_crates)
        if not crates:
            continue
        dst_build = dest_target / profile / "build"
        dst_build.mkdir(parents=True, exist_ok=True)
        stats["build_crates"] += len(crates)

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
        with ThreadPoolExecutor(max_workers=min(worker_count, len(tasks))) as pool:
            for _ in pool.map(_run_copy, tasks):
                pass
    elif tasks:
        _run_copy(tasks[0])

    return stats


def compute_task_inputs_sha256(repo_root: Path, task_name: str) -> str | None:
    """计算指定 Taskfile 任务输入集合的确定性 SHA-256 指纹。"""
    spec = CHECKSUM_SPECS.get(task_name)
    if not spec:
        return None
    matched: set[str] = set()
    root_str = str(repo_root)
    for pattern in spec["globs"]:  # type: ignore[index]
        full_pattern = os.path.join(root_str, pattern)
        for hit in glob.iglob(full_pattern, recursive=True):
            if os.path.isfile(hit):
                matched.add(os.path.relpath(hit, root_str))
    if not matched:
        return None

    digest = hashlib.sha256()
    for rel in sorted(matched):
        digest.update(rel.encode("utf-8"))
        digest.update(b"\0")
        with (repo_root / rel).open("rb") as fh:
            while chunk := fh.read(65536):
                digest.update(chunk)
        digest.update(b"\0")
    return digest.hexdigest()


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
        src_checksum = source_root / ".task/checksum" / task_name
        if not src_checksum.is_file() or not _target_artifact_present(staging_dir, task_name):
            continue
        fp = compute_task_inputs_sha256(source_root, task_name)
        if not fp:
            continue
        checksums_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src_checksum, checksums_dir / task_name)
        task_fingerprints[task_name] = fp

    manifest = {
        "schema_version": SCHEMA_VERSION,
        "created_at": datetime.now(timezone.utc).isoformat(),
        "source_root": str(source_root.resolve()),
        "profiles": list(profiles),
        "stats": stats,
        "task_input_fingerprints": task_fingerprints,
    }
    (meta_dir / "manifest.json").write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n")


def restore_matching_checksums_from_seed(staged_target: Path, dest_root: Path) -> list[str]:
    """仅当当前 worktree 的任务输入指纹与 Seed 完全一致时，恢复 `.task/checksum/*`。"""
    meta_dir = staged_target / META_DIR_NAME
    manifest_path = meta_dir / "manifest.json"
    restored: list[str] = []
    if manifest_path.is_file():
        try:
            manifest = json.loads(manifest_path.read_text())
        except Exception:
            manifest = {}
        fingerprints = manifest.get("task_input_fingerprints", {})
        checksums_dir = meta_dir / "checksums"
        if isinstance(fingerprints, dict) and checksums_dir.is_dir():
            for task_name, seed_fp in fingerprints.items():
                if task_name not in CHECKSUM_SPECS or not isinstance(seed_fp, str):
                    continue
                src_checksum = checksums_dir / task_name
                dst_checksum = dest_root / ".task/checksum" / task_name
                if not src_checksum.is_file() or os.path.lexists(dst_checksum):
                    continue
                if not _target_artifact_present(staged_target, task_name):
                    continue
                if compute_task_inputs_sha256(dest_root, task_name) == seed_fp:
                    dst_checksum.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(src_checksum, dst_checksum)
                    restored.append(task_name)
    if meta_dir.exists():
        shutil.rmtree(meta_dir, ignore_errors=True)
    return restored


def restore_matching_checksums_from_main(main_root: Path, dest_root: Path) -> list[str]:
    restored: list[str] = []
    dest_target = dest_root / "target"
    for task_name in CHECKSUM_SPECS:
        src_checksum = main_root / ".task/checksum" / task_name
        dst_checksum = dest_root / ".task/checksum" / task_name
        if not src_checksum.is_file() or os.path.lexists(dst_checksum):
            continue
        if not _target_artifact_present(dest_target, task_name):
            continue
        main_fp = compute_task_inputs_sha256(main_root, task_name)
        if main_fp and compute_task_inputs_sha256(dest_root, task_name) == main_fp:
            dst_checksum.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src_checksum, dst_checksum)
            restored.append(task_name)
    return restored


@contextmanager
def check_cargo_target_idle(source_target: Path, *, force: bool):
    """通过非阻塞 flock 检查 Cargo 构建锁，防止在构建进行中采样撕裂缓存。"""
    if force:
        yield
        return

    lock_candidates = (
        source_target / ".cargo-lock",
        source_target / "debug/.cargo-build-lock",
        source_target / "release/.cargo-build-lock",
    )
    opened = []
    try:
        for lock_path in lock_candidates:
            if not lock_path.is_file():
                continue
            mode = "r+b" if os.access(lock_path, os.W_OK) else "rb"
            fh = lock_path.open(mode)
            try:
                fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                fh.close()
                if exc.errno in (errno.EACCES, errno.EAGAIN):
                    raise SystemExit(
                        f"Target cache is busy (Cargo holds {lock_path}); "
                        "wait for active Cargo builds to finish or pass --force."
                    ) from None
                raise
            opened.append(fh)
        yield
    finally:
        for fh in opened:
            try:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
            finally:
                fh.close()


def resolve_current_ro_seed(seed_dir: Path) -> Path | None:
    link = seed_dir / CURRENT_SYMLINK_NAME
    if not link.is_symlink():
        return None
    try:
        resolved = link.resolve(strict=True)
    except FileNotFoundError:
        return None
    return resolved if resolved.is_dir() else None


def sweep_unreferenced_seed_entries(
    seed_dir: Path, keep_resolved: Path | None, bcachefs_bin: str
) -> list[str]:
    """清理 seed_dir 下除当前活跃 RO 快照与锁/软链外的残留 staging 与旧代 RO 快照（严格 1 代滚动 GC）。"""
    removed: list[str] = []
    protected_names = {CURRENT_SYMLINK_NAME, "refresh.lock", "switch.lock"}
    keep_name = keep_resolved.name if keep_resolved and keep_resolved.parent == seed_dir else None
    for entry in list(seed_dir.iterdir()):
        name = entry.name
        if name in protected_names or name == keep_name:
            continue
        if name.startswith((".staging.", ".current.ro.tmp.", "seed.")):
            delete_subvolume_or_tree(entry, bcachefs_bin)
            removed.append(name)
    return removed


def cmd_refresh_seed(args: argparse.Namespace) -> int:
    source_root = Path(args.source_root).resolve(strict=True)
    source_target = source_root / "target"
    if not source_target.is_dir():
        raise SystemExit(f"Source target directory does not exist: {source_target}")

    seed_dir = Path(args.seed_dir).expanduser()
    seed_dir.mkdir(parents=True, exist_ok=True)
    seed_dir = seed_dir.resolve(strict=True)

    # 绝不允许把只读快照放进工作树目录内（rm -rf 会遇到 EROFS）。
    if seed_dir == source_root or seed_dir.is_relative_to(source_root):
        raise SystemExit(
            f"Refusing to place read-only seed inside worktree ({seed_dir}); "
            "use a directory outside the repository such as ~/.local/state/stravia/golden/ce."
        )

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

        with check_cargo_target_idle(source_target, force=args.force):
            ts = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            pid = os.getpid()
            staging = seed_dir / f".staging.{pid}"
            new_ro_name = f"seed.{ts}.{pid}.ro"
            new_ro = seed_dir / new_ro_name
            tmp_link = seed_dir / f".current.ro.tmp.{pid}"
            published = False

            try:
                subprocess.run([bcachefs_bin, "subvolume", "create", str(staging)], check=True)
                stats = copy_filtered_target(
                    source_target,
                    staging,
                    source_repo_root=source_root,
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
                    if os.path.lexists(tmp_link):
                        tmp_link.unlink()
                    os.symlink(new_ro_name, tmp_link)
                    os.replace(tmp_link, seed_dir / CURRENT_SYMLINK_NAME)
                    published = True
                    if old_ro and old_ro != new_ro:
                        delete_subvolume_or_tree(old_ro, bcachefs_bin)
                    swept = sweep_unreferenced_seed_entries(seed_dir, new_ro, bcachefs_bin)
            finally:
                if os.path.lexists(tmp_link):
                    try:
                        tmp_link.unlink()
                    except FileNotFoundError:
                        pass
                delete_subvolume_or_tree(staging, bcachefs_bin)
                if not published:
                    delete_subvolume_or_tree(new_ro, bcachefs_bin)

    print(
        f"Published read-only seed: {seed_dir / CURRENT_SYMLINK_NAME} -> {new_ro_name} "
        f"(top_dirs={stats['top_dirs']}, third_party_crates={stats['build_crates']}, "
        f"gc_removed={len(swept)})"
    )
    return 0


def _atomic_publish(staged: Path, destination: Path) -> None:
    mv_bin = find_coreutils_bin("mv")
    subprocess.run(
        [
            mv_bin,
            "--no-clobber",
            "--no-target-directory",
            "--",
            str(staged),
            str(destination),
        ],
        check=True,
    )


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
        _atomic_publish(staged, destination)
        if staged in tracked:
            tracked.remove(staged)
        return "snapshot" if snapshotted else "reflink"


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
                        restore_matching_checksums_from_seed(staged, dest_root)
                        _atomic_publish(staged, destination)
                        tracked.remove(staged)
                        return "ro-seed-snapshot"
        finally:
            if lock_fh is not None:
                try:
                    fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)
                finally:
                    lock_fh.close()

    # 优先级 2：回退到主仓 target 的精简并发 crate 级 reflink（同样排除 incremental / stravia* / 1.99.1 废弃目录）。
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
        )
        _atomic_publish(staged, destination)
    restore_matching_checksums_from_main(main_root, dest_root)
    return "slim-reflink"


def cmd_init_worktree(args: argparse.Namespace) -> int:
    dest_root = Path(args.dest_root).resolve(strict=True)
    main_root = Path(args.main_root).resolve(strict=True) if args.main_root else None
    state_dir = Path(args.state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)
    seed_dir = Path(args.seed_dir).expanduser()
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
    seed_dir = Path(args.seed_dir).expanduser()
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


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Manage StraviaPlatform bcachefs read-only golden Cargo cache seeds."
    )
    sub = parser.add_subparsers(dest="command", required=True)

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
