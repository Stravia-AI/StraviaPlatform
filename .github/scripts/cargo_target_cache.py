#!/usr/bin/env python3
"""Prune Cargo target/<profile> directories before saving CI artifact caches.

Keeps compiled third-party dependencies, proc-macros, build scripts, and build
script outputs (`deps/`, `build/`, `.fingerprint/`) while stripping volatile
workspace crate artifacts, top-level binaries, debug symbol bundles, and stale
duplicate crate hashes. This fills sccache's structural blind spots (proc-macro,
build.rs binaries, build.rs OUT_DIR execution) without bloating archives or
leaking stale embedded workspace assets across commits.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import sys
from collections import defaultdict
from pathlib import Path

KEEP_TOP_LEVEL_DIRS = {"deps", "build", ".fingerprint"}
HASHED_ENTRY_RE = re.compile(r"^(?P<crate>.+)-(?P<hash>[0-9a-f]{16})$")


def _rm_path(path: Path) -> int:
    """Remove a file, symlink, or directory tree and return removed entry count."""
    if not path.exists() and not path.is_symlink():
        return 0
    if path.is_symlink() or path.is_file():
        path.unlink(missing_ok=True)
        return 1
    shutil.rmtree(path, ignore_errors=True)
    return 1


def _is_workspace_artifact(name: str, prefixes: tuple[str, ...]) -> bool:
    stem = name
    if stem.startswith("lib") and len(stem) > 3:
        stem_no_lib = stem[3:]
    else:
        stem_no_lib = stem
    for candidate in (stem, stem_no_lib):
        for prefix in prefixes:
            dash = f"{prefix}-"
            under = f"{prefix}_"
            if (
                candidate == prefix
                or candidate.startswith(dash)
                or candidate.startswith(under)
            ):
                return True
    return False


def _entry_latest_mtime(path: Path) -> float:
    try:
        latest = path.stat().st_mtime
    except OSError:
        return 0.0
    if path.is_dir():
        try:
            for child in path.iterdir():
                try:
                    mtime = child.stat().st_mtime
                except OSError:
                    continue
                if mtime > latest:
                    latest = mtime
        except OSError:
            pass
    return latest


def _dir_size_bytes(root: Path) -> int:
    total = 0
    if not root.exists():
        return 0
    for dirpath, _, filenames in os.walk(root):
        for fname in filenames:
            fpath = Path(dirpath) / fname
            try:
                if not fpath.is_symlink():
                    total += fpath.stat().st_size
            except OSError:
                continue
    return total


def prune_profile_dir(
    profile_dir: Path,
    *,
    workspace_prefixes: tuple[str, ...],
    keep_hashes: int,
) -> dict[str, int]:
    """Prune one Cargo profile directory (e.g. target/debug or target/e2e)."""
    stats = {
        "top_level_removed": 0,
        "workspace_removed": 0,
        "debug_removed": 0,
        "stale_hash_removed": 0,
    }
    if not profile_dir.is_dir():
        return stats

    # 1. Remove everything outside deps/, build/, .fingerprint/ (top-level binaries,
    #    incremental/, examples/, doc/, .cargo-lock, etc.).
    for entry in list(profile_dir.iterdir()):
        if entry.name not in KEEP_TOP_LEVEL_DIRS:
            stats["top_level_removed"] += _rm_path(entry)

    # 2. Remove workspace crate artifacts and symbol bundles from deps/, build/, .fingerprint/.
    for subdir_name in KEEP_TOP_LEVEL_DIRS:
        subdir = profile_dir / subdir_name
        if not subdir.is_dir():
            continue
        for entry in list(subdir.iterdir()):
            if entry.name.endswith((".pdb", ".dSYM", ".dwp")):
                stats["debug_removed"] += _rm_path(entry)
                continue
            if _is_workspace_artifact(entry.name, workspace_prefixes):
                stats["workspace_removed"] += _rm_path(entry)

    # 3. Bound duplicate crate hashes using .fingerprint/<crate>-<16hex> as the index.
    fp_dir = profile_dir / ".fingerprint"
    deps_dir = profile_dir / "deps"
    build_dir = profile_dir / "build"
    if keep_hashes > 0 and fp_dir.is_dir():
        grouped: dict[str, list[tuple[float, str, Path]]] = defaultdict(list)
        for entry in fp_dir.iterdir():
            match = HASHED_ENTRY_RE.match(entry.name)
            if not match:
                continue
            crate = match.group("crate")
            digest = match.group("hash")
            grouped[crate].append((_entry_latest_mtime(entry), digest, entry))

        stale_pairs: list[tuple[str, str]] = []
        for crate, items in grouped.items():
            if len(items) <= keep_hashes:
                continue
            items.sort(key=lambda item: (item[0], item[1]), reverse=True)
            for _, digest, fp_entry in items[keep_hashes:]:
                stats["stale_hash_removed"] += _rm_path(fp_entry)
                stale_pairs.append((crate, digest))

        if stale_pairs:
            stale_build_names = {f"{crate}-{digest}" for crate, digest in stale_pairs}
            stale_dep_prefixes = tuple(
                prefix
                for crate, digest in stale_pairs
                for under in (crate.replace("-", "_"),)
                for prefix in (f"{under}-{digest}", f"lib{under}-{digest}")
            )
            if build_dir.is_dir():
                for entry in list(build_dir.iterdir()):
                    if entry.name in stale_build_names:
                        stats["stale_hash_removed"] += _rm_path(entry)
            if deps_dir.is_dir():
                for entry in list(deps_dir.iterdir()):
                    if entry.name.startswith(stale_dep_prefixes):
                        stats["stale_hash_removed"] += _rm_path(entry)

    return stats


def _write_github_output(output_path: str | None, values: dict[str, str]) -> None:
    if not output_path:
        return
    with Path(output_path).open("a", encoding="utf-8") as fh:
        for key, value in values.items():
            fh.write(f"{key}={value}\n")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Prune Cargo target profile directories for CI caching."
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)
    prune_cmd = sub.add_parser("prune", help="Prune profile dirs and decide whether to save cache.")
    prune_cmd.add_argument(
        "--profile-dir",
        action="append",
        required=True,
        help="Cargo profile directory to prune (repeatable, e.g. target/debug).",
    )
    prune_cmd.add_argument(
        "--workspace-prefix",
        action="append",
        default=None,
        help="Crate name prefix to strip as volatile workspace artifact (default: stravia).",
    )
    prune_cmd.add_argument(
        "--keep-hashes",
        type=int,
        default=2,
        help="Max distinct hashes retained per third-party crate (default: 2).",
    )
    prune_cmd.add_argument(
        "--max-size-mb",
        type=int,
        default=2500,
        help="Maximum allowed pruned cache size in MiB before skipping save (default: 2500).",
    )
    prune_cmd.add_argument(
        "--cache-hit",
        default=os.environ.get("TARGET_CACHE_HIT", "false"),
        help="Primary actions/cache hit flag ('true' skips pruning/save).",
    )
    prune_cmd.add_argument(
        "--github-output",
        default=os.environ.get("GITHUB_OUTPUT", ""),
        help="Path to GITHUB_OUTPUT file.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.subcommand != "prune":
        return 2

    if str(args.cache_hit).strip().lower() == "true":
        print("cargo target cache decision: should_save=false (primary key hit)")
        _write_github_output(args.github_output, {"should_save": "false", "size_mb": "0"})
        return 0

    prefixes = tuple(args.workspace_prefix or ["stravia"])
    totals = defaultdict(int)
    total_bytes = 0
    for raw_dir in args.profile_dir:
        pdir = Path(raw_dir)
        stats = prune_profile_dir(
            pdir,
            workspace_prefixes=prefixes,
            keep_hashes=args.keep_hashes,
        )
        for k, v in stats.items():
            totals[k] += v
        total_bytes += _dir_size_bytes(pdir)

    size_mb = total_bytes // (1024 * 1024)
    if total_bytes == 0:
        should_save = "false"
        reason = "no cacheable target artifacts found"
    elif size_mb > args.max_size_mb:
        should_save = "false"
        reason = f"pruned size {size_mb} MiB exceeds limit {args.max_size_mb} MiB"
    else:
        should_save = "true"
        reason = (
            f"pruned size {size_mb} MiB <= {args.max_size_mb} MiB "
            f"(removed top={totals['top_level_removed']}, "
            f"workspace={totals['workspace_removed']}, "
            f"debug={totals['debug_removed']}, "
            f"stale_hash={totals['stale_hash_removed']})"
        )

    print(f"cargo target cache decision: should_save={should_save} ({reason})")
    _write_github_output(
        args.github_output,
        {"should_save": should_save, "size_mb": str(size_mb)},
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
