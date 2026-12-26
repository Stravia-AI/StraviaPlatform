#!/usr/bin/env python3
"""Prune a staged PostgreSQL 18 installation into a minimal relocatable runtime
and pack verifiable release archives (.tar.zst / .tar.xz / .tar.gz / .zip).

Preserves the exact bin/lib/share relative directory layout expected by
PostgreSQL's find_my_exec() / get_pkglib_path() / get_share_path() so the
resulting directory can be placed at any path (including Unicode/space paths).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import stat
import subprocess
import tarfile
import zipfile
from pathlib import Path
from typing import Sequence

CORE_BINARIES = (
    "postgres",
    "initdb",
    "pg_ctl",
    "pg_isready",
    "pg_dump",
    "pg_restore",
    "pg_checksums",
)

ALLOWED_CONTRIB_EXTENSIONS = (
    "pg_stat_statements",
    "btree_gin",
    "btree_gist",
    "pg_trgm",
    "pg_prewarm",
)

CORE_PKGLIB_MODULES = (
    "plpgsql",
    "dict_snowball",
    *ALLOWED_CONTRIB_EXTENSIONS,
)

CORE_EXTENSIONS = (
    "plpgsql",
    *ALLOWED_CONTRIB_EXTENSIONS,
)

DEFAULT_LZ4_VERSION = "1.10.0"

CORE_SHARE_FILES = (
    "postgres.bki",
    "system_constraints.sql",
    "system_functions.sql",
    "system_views.sql",
    "information_schema.sql",
    "snowball_create.sql",
    "sql_features.txt",
    "errcodes.txt",
    "pg_hba.conf.sample",
    "pg_ident.conf.sample",
    "postgresql.conf.sample",
)

CORE_SHARE_DIRS = (
    "timezone",
    "timezonesets",
    "tsearch_data",
)

EXCLUDED_TSEARCH_FILES = {
    "xsyn_sample.rules",
    "unaccent.rules",
    "synonym_sample.syn",
    "thesaurus_sample.ths",
}

MINIMAL_UTF8_ENCODING_MODULES = (
    "utf8_and_iso8859_1",
    "utf8_and_iso8859",
    "utf8_and_win",
    "utf8_and_gb18030",
    "utf8_and_gbk",
    "utf8_and_euc_cn",
)

WINDOWS_VCRUNTIME_DLLS = (
    "vcruntime140.dll",
    "vcruntime140_1.dll",
)

NOTICE_TEMPLATE = """Stravia Desktop Embedded PostgreSQL {pg_version} Runtime
THIRD-PARTY NOTICES & SPDX LICENSE SUMMARY
Target: {target}
Included official contrib extensions: {contrib_list}
SPDX-License-Identifier: {spdx_expression}
========================================================================

1. PostgreSQL {pg_version} (Core + Official contrib: {contrib_list})
   SPDX-License-Identifier: PostgreSQL
   License: PostgreSQL License (permissive BSD/MIT-style)
   Copyright (c) 1996-2026, The PostgreSQL Global Development Group
   Copyright (c) 1994, The Regents of the University of California

   Permission to use, copy, modify, and distribute this software and its
   documentation for any purpose, without fee, and without a written agreement
   is hereby granted, provided that the above copyright notice and this
   paragraph and the following two paragraphs appear in all copies.

   IN NO EVENT SHALL THE UNIVERSITY OF CALIFORNIA BE LIABLE TO ANY PARTY FOR
   DIRECT, INDIRECT, SPECIAL, INCIDENTAL, OR CONSEQUENTIAL DAMAGES, INCLUDING
   LOST PROFITS, ARISING OUT OF THE USE OF THIS SOFTWARE AND ITS DOCUMENTATION,
   EVEN IF THE UNIVERSITY OF CALIFORNIA HAS BEEN ADVISED OF THE POSSIBILITY OF
   SUCH DAMAGE.

   THE UNIVERSITY OF CALIFORNIA SPECIFICALLY DISCLAIMS ANY WARRANTIES,
   INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY
   AND FITNESS FOR A PARTICULAR PURPOSE. THE SOFTWARE PROVIDED HEREUNDER IS ON
   AN "AS IS" BASIS, AND THE UNIVERSITY OF CALIFORNIA HAS NO OBLIGATIONS TO
   PROVIDE MAINTENANCE, SUPPORT, UPDATES, ENHANCEMENTS, OR MODIFICATIONS.

2. LZ4 Library ({lz4_version}, statically linked or app-local liblz4)
   SPDX-License-Identifier: BSD-2-Clause
   License: BSD 2-Clause License
   Copyright (c) 2011-2020, Yann Collet
   All rights reserved.

   Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions are met:

   * Redistributions of source code must retain the above copyright notice,
     this list of conditions and the following disclaimer.
   * Redistributions in binary form must reproduce the above copyright notice,
     this list of conditions and the following disclaimer in the documentation
     and/or other materials provided with the distribution.

   THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
   AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
   IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
   ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE
   LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
   CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
   SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
   INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
   CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
   ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE AND ITS DOCUMENTATION,
   EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

3. zlib (if bundled or linked)
   SPDX-License-Identifier: Zlib
   License: zlib License (permissive)
   Copyright (C) 1995-2024 Jean-loup Gailly and Mark Adler
{extra_notices}"""

WINDOWS_VCRUNTIME_NOTICE = """
4. Microsoft Visual C++ Runtime (App-Local Redistribution)
   SPDX-License-Identifier: LicenseRef-Microsoft-VC-Redist
   Redistributed under Microsoft Visual Studio / MSVC Redistributable Code
   license terms (app-local deployment of vcruntime140*.dll).
"""


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _copy_file_preserving_mode(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst, follow_symlinks=True)


def _detect_pkglib_rel(install_root: Path) -> Path:
    if (install_root / "lib" / "postgresql").is_dir():
        return Path("lib/postgresql")
    if (install_root / "lib").is_dir():
        return Path("lib")
    raise FileNotFoundError(f"Could not locate PostgreSQL lib directory under {install_root}")


def _detect_share_rel(install_root: Path) -> Path:
    if (install_root / "share" / "postgresql").is_dir():
        return Path("share/postgresql")
    if (install_root / "share").is_dir():
        return Path("share")
    raise FileNotFoundError(f"Could not locate PostgreSQL share directory under {install_root}")


def _module_suffix(target: str) -> str:
    if target.startswith("macos-"):
        return ".dylib"
    if target.startswith("windows-"):
        return ".dll"
    return ".so"


def _exe_suffix(target: str) -> str:
    return ".exe" if target.startswith("windows-") else ""


def _copy_libpq(install_root: Path, out_dir: Path, target: str) -> list[Path]:
    copied: list[Path] = []
    if target.startswith("linux-"):
        lib_dir = install_root / "lib"
        out_lib = out_dir / "lib"
        out_lib.mkdir(parents=True, exist_ok=True)
        real_candidates = sorted(
            p for p in lib_dir.glob("libpq.so.5.*") if p.is_file() and not p.is_symlink()
        )
        if not real_candidates:
            fallback = lib_dir / "libpq.so.5"
            if not fallback.is_file():
                raise FileNotFoundError(f"libpq.so.5 not found in {lib_dir}")
            dst = out_lib / "libpq.so.5"
            _copy_file_preserving_mode(fallback, dst)
            copied.append(dst)
        else:
            real_src = real_candidates[-1]
            real_dst = out_lib / real_src.name
            _copy_file_preserving_mode(real_src, real_dst)
            copied.append(real_dst)
            soname_link = out_lib / "libpq.so.5"
            if soname_link.exists() or soname_link.is_symlink():
                soname_link.unlink()
            os.symlink(real_src.name, soname_link)
            copied.append(soname_link)
    elif target.startswith("macos-"):
        lib_dir = install_root / "lib"
        out_lib = out_dir / "lib"
        out_lib.mkdir(parents=True, exist_ok=True)
        real_candidates = sorted(
            p for p in lib_dir.glob("libpq.5.*.dylib") if p.is_file() and not p.is_symlink()
        )
        if real_candidates:
            real_src = real_candidates[-1]
            real_dst = out_lib / "libpq.5.dylib"
            _copy_file_preserving_mode(real_src, real_dst)
            copied.append(real_dst)
        else:
            src = lib_dir / "libpq.5.dylib"
            if not src.is_file():
                raise FileNotFoundError(f"libpq.5.dylib not found in {lib_dir}")
            dst = out_lib / "libpq.5.dylib"
            _copy_file_preserving_mode(src, dst)
            copied.append(dst)
    elif target.startswith("windows-"):
        # On Windows, place libpq.dll alongside binaries in bin/ so DLL resolution
        # succeeds without PATH manipulation.
        candidates = [
            install_root / "bin" / "libpq.dll",
            install_root / "lib" / "libpq.dll",
        ]
        src = next((c for c in candidates if c.is_file()), None)
        if src is None:
            raise FileNotFoundError(f"libpq.dll not found under {install_root}")
        dst = out_dir / "bin" / "libpq.dll"
        _copy_file_preserving_mode(src, dst)
        copied.append(dst)
    return copied


def _copy_extra_runtime_libs(
    out_dir: Path,
    target: str,
    extra_libs: Sequence[Path],
    vc_redist_dir: Path | None,
) -> list[Path]:
    copied: list[Path] = []
    dest_dir = out_dir / ("bin" if target.startswith("windows-") else "lib")
    dest_dir.mkdir(parents=True, exist_ok=True)

    for lib_path in extra_libs:
        src = lib_path.resolve(strict=True)
        dst = dest_dir / lib_path.name
        _copy_file_preserving_mode(src, dst)
        copied.append(dst)

    if target.startswith("windows-") and vc_redist_dir is not None:
        found_any = False
        for dll_name in WINDOWS_VCRUNTIME_DLLS:
            # Case-insensitive lookup for Windows VC Redist directories.
            matched = next(
                (p for p in vc_redist_dir.iterdir() if p.is_file() and p.name.lower() == dll_name),
                None,
            )
            if matched is not None:
                dst = dest_dir / dll_name
                _copy_file_preserving_mode(matched, dst)
                copied.append(dst)
                found_any = True
        if not found_any:
            raise FileNotFoundError(
                f"No vcruntime140*.dll found under {vc_redist_dir}"
            )
    return copied


def relocate_linux_elfs(out_dir: Path, pkglib_rel: Path) -> None:
    """Rewrite RUNPATH on all ELF binaries and shared libraries to $ORIGIN-relative."""
    patchelf = shutil.which("patchelf")
    if not patchelf:
        raise SystemExit("patchelf is required to rewrite Linux ELF RUNPATH.")

    targets: list[tuple[Path, str]] = []
    for p in (out_dir / "bin").iterdir():
        if p.is_file() and not p.is_symlink():
            targets.append((p, "$ORIGIN/../lib"))
    lib_dir = out_dir / "lib"
    if lib_dir.is_dir():
        for p in lib_dir.iterdir():
            if p.is_file() and not p.is_symlink() and ".so" in p.name:
                targets.append((p, "$ORIGIN"))
    pkglib_dir = out_dir / pkglib_rel
    if pkglib_dir.is_dir() and pkglib_dir != lib_dir:
        for p in pkglib_dir.iterdir():
            if p.is_file() and not p.is_symlink() and p.suffix == ".so":
                targets.append((p, "$ORIGIN/.."))

    for path, rpath in targets:
        # Ensure writable before patchelf modifies dynamic section.
        mode = path.stat().st_mode
        if not (mode & stat.S_IWUSR):
            path.chmod(mode | stat.S_IWUSR)
        subprocess.run(
            [patchelf, "--force-rpath", "--set-rpath", rpath, str(path)],
            check=True,
        )


def _macos_tool_search_dirs() -> list[Path]:
    dirs: list[Path] = []
    env_dir = os.environ.get("OSXCROSS_TARGET_DIR")
    if env_dir:
        dirs.append(Path(env_dir) / "bin")
    dirs.append(Path("/opt/osxcross/target/bin"))
    for raw in os.environ.get("PATH", "").split(os.pathsep):
        if raw:
            dirs.append(Path(raw))
    seen: set[str] = set()
    unique: list[Path] = []
    for d in dirs:
        key = str(d)
        if key not in seen:
            seen.add(key)
            unique.append(d)
    return unique


def find_macos_tool(tool_name: str, target: str = "macos-aarch64") -> str | None:
    """Find a native macOS tool or its osxcross prefixed equivalent on Linux."""
    direct = shutil.which(tool_name)
    if direct:
        return direct
    arch_prefix = "aarch64-apple-darwin" if target == "macos-aarch64" else "x86_64-apple-darwin"
    search_dirs = _macos_tool_search_dirs()
    for pattern in (f"{arch_prefix}*-{tool_name}", f"*-apple-darwin*-{tool_name}"):
        for d in search_dirs:
            if not d.is_dir():
                continue
            for cand in sorted(d.glob(pattern)):
                if cand.is_file() and os.access(cand, os.X_OK):
                    return str(cand)
    return None


def _relocate_macho_path_is_bundled_ref(dep: str, bundled_dylibs: dict[str, str]) -> str | None:
    dep_name = Path(dep).name
    if dep_name in bundled_dylibs:
        return bundled_dylibs[dep_name]
    if "libpq" in dep_name and "libpq.5.dylib" in bundled_dylibs:
        return "libpq.5.dylib"
    if dep_name.startswith("liblz4") and dep_name.endswith(".dylib"):
        return next((n for n in bundled_dylibs if n.startswith("liblz4")), None)
    return None


def _list_macho_dylibs(macho_path: Path, otool_bin: str | None) -> list[str]:
    if otool_bin:
        name = Path(otool_bin).name.lower()
        if "objdump" in name:
            cmd = [otool_bin, "--macho", "--dylibs-used", str(macho_path)]
        else:
            cmd = [otool_bin, "-L", str(macho_path)]
        out = subprocess.check_output(cmd, text=True)
        deps: list[str] = []
        for line in out.splitlines()[1:]:
            stripped = line.strip()
            if not stripped:
                continue
            dep = stripped.split(" ", 1)[0]
            if dep:
                deps.append(dep)
        return deps

    # Pure-Python Mach-O fallback when neither otool nor llvm-objdump is installed.
    import sys as _sys

    script_dir = str(Path(__file__).resolve().parent)
    if script_dir not in _sys.path:
        _sys.path.insert(0, script_dir)
    import check_native_licenses as _gate

    needed, _, _ = _gate.parse_macho(macho_path.read_bytes())
    return needed


def _ensure_writable(path: Path) -> None:
    mode = path.stat().st_mode
    if not (mode & stat.S_IWUSR):
        path.chmod(mode | stat.S_IWUSR)


def _adhoc_sign_macho(path: Path, signer_kind: str, signer_bin: str) -> None:
    mode = path.stat().st_mode
    if signer_kind == "codesign":
        subprocess.run([signer_bin, "--force", "--sign", "-", str(path)], check=True)
    elif signer_kind == "rcodesign":
        tmp_signed = path.with_name(f".{path.name}.signed.tmp")
        try:
            subprocess.run([signer_bin, "sign", str(path), str(tmp_signed)], check=True)
            tmp_signed.chmod(mode)
            os.replace(tmp_signed, path)
        finally:
            if tmp_signed.exists():
                tmp_signed.unlink()


def relocate_macos_macho(
    out_dir: Path,
    pkglib_rel: Path | None = None,
    target: str = "macos-aarch64",
) -> None:
    """Rewrite Mach-O install names so bundled binaries/modules use @loader_path,
    and re-apply ad-hoc code signatures (codesign on macOS, rcodesign on Linux)."""
    install_name_tool = find_macos_tool("install_name_tool", target)
    otool = (
        find_macos_tool("otool", target)
        or shutil.which("llvm-otool")
        or shutil.which("llvm-objdump")
    )
    if not install_name_tool:
        raise SystemExit(
            "install_name_tool (native or osxcross *-apple-darwin*-install_name_tool) "
            "is required for macOS Mach-O relocation."
        )

    lib_dir = out_dir / "lib"
    bundled_dylibs: dict[str, str] = {}
    all_macho_paths: list[Path] = []
    if lib_dir.is_dir():
        for dylib in sorted(lib_dir.glob("*.dylib")):
            if not dylib.is_file() or dylib.is_symlink():
                continue
            _ensure_writable(dylib)
            subprocess.run(
                [install_name_tool, "-id", f"@rpath/{dylib.name}", str(dylib)],
                check=True,
            )
            bundled_dylibs[dylib.name] = dylib.name
            all_macho_paths.append(dylib)

    def _rewrite_deps(macho_path: Path, rel_lib_prefix: str) -> None:
        _ensure_writable(macho_path)
        for dep in _list_macho_dylibs(macho_path, otool):
            # Never rewrite a dylib's own LC_ID_DYLIB entry when otool -L lists it.
            if dep == f"@rpath/{macho_path.name}":
                continue
            target_name = _relocate_macho_path_is_bundled_ref(dep, bundled_dylibs)
            if target_name is not None and not dep.startswith("@loader_path/"):
                subprocess.run(
                    [
                        install_name_tool,
                        "-change",
                        dep,
                        f"{rel_lib_prefix}/{target_name}",
                        str(macho_path),
                    ],
                    check=True,
                )

    for p in sorted((out_dir / "bin").iterdir()):
        if p.is_file() and not p.is_symlink():
            _rewrite_deps(p, "@loader_path/../lib")
            all_macho_paths.append(p)

    if lib_dir.is_dir():
        for p in sorted(lib_dir.glob("*.dylib")):
            if p.is_file() and not p.is_symlink():
                _rewrite_deps(p, "@loader_path")

    if pkglib_rel is not None:
        pkglib_dir = out_dir / pkglib_rel
        if pkglib_dir.is_dir() and pkglib_dir != lib_dir:
            for p in sorted(pkglib_dir.iterdir()):
                if p.is_file() and not p.is_symlink() and p.suffix in (".dylib", ".so"):
                    _rewrite_deps(p, "@loader_path/..")
                    all_macho_paths.append(p)

    # Re-apply ad-hoc Mach-O signature after install_name_tool mutation (required on Apple Silicon).
    codesign = shutil.which("codesign")
    rcodesign = shutil.which("rcodesign")
    if codesign:
        for p in all_macho_paths:
            _adhoc_sign_macho(p, "codesign", codesign)
        print(f"Ad-hoc signed {len(all_macho_paths)} Mach-O files via codesign.", flush=True)
    elif rcodesign:
        for p in all_macho_paths:
            _adhoc_sign_macho(p, "rcodesign", rcodesign)
        print(f"Ad-hoc signed {len(all_macho_paths)} Mach-O files via rcodesign.", flush=True)
    elif target == "macos-aarch64":
        raise SystemExit(
            "Neither 'codesign' nor 'rcodesign' was found in PATH; Apple Silicon "
            "(macos-aarch64) requires valid ad-hoc Mach-O code signatures after "
            "install_name_tool relocation."
        )
    else:
        print(
            "WARNING: Neither codesign nor rcodesign found; Mach-O binaries are relocated without fresh ad-hoc signatures.",
            flush=True,
        )


VERSION_RE = re.compile(r"^\d+\.\d+(?:\.\d+)?$")


def validate_version(version: str, *, label: str = "version") -> str:
    cleaned = version.strip()
    if not VERSION_RE.fullmatch(cleaned):
        raise ValueError(
            f"Invalid {label} {version!r}: expected strictly numeric dotted version (e.g. '18.7' or '1.10.0')."
        )
    return cleaned


def prune_installation(
    *,
    install_root: Path,
    out_dir: Path,
    target: str,
    pg_version: str,
    lz4_version: str = DEFAULT_LZ4_VERSION,
    include_psql: bool = False,
    minimal_encodings: bool = False,
    extra_libs: Sequence[Path] = (),
    vc_redist_dir: Path | None = None,
    relocate: bool = True,
) -> dict:
    pg_version = validate_version(pg_version, label="pg_version")
    lz4_version = validate_version(lz4_version, label="lz4_version")
    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    exe_ext = _exe_suffix(target)
    mod_ext = _module_suffix(target)
    pkglib_rel = _detect_pkglib_rel(install_root)
    share_rel = _detect_share_rel(install_root)

    # 1. Core binaries.
    binaries = list(CORE_BINARIES)
    if include_psql:
        binaries.append("psql")
    for name in binaries:
        src = install_root / "bin" / f"{name}{exe_ext}"
        if not src.is_file():
            raise FileNotFoundError(f"Required PostgreSQL binary missing: {src}")
        _copy_file_preserving_mode(src, out_dir / "bin" / src.name)

    # 2. libpq and optional runtime libs (e.g. bundled libz or Windows VCRuntime).
    _copy_libpq(install_root, out_dir, target)
    _copy_extra_runtime_libs(out_dir, target, extra_libs, vc_redist_dir)

    # 3. Core server extension modules & UTF-8 encoding converters.
    src_pkglib = install_root / pkglib_rel
    dst_pkglib = out_dir / pkglib_rel
    dst_pkglib.mkdir(parents=True, exist_ok=True)

    for mod in CORE_PKGLIB_MODULES:
        src = src_pkglib / f"{mod}{mod_ext}"
        if not src.is_file():
            raise FileNotFoundError(f"Required PostgreSQL module missing: {src}")
        _copy_file_preserving_mode(src, dst_pkglib / src.name)

    if minimal_encodings:
        encoding_names = [f"{m}{mod_ext}" for m in MINIMAL_UTF8_ENCODING_MODULES]
        for fname in encoding_names:
            src = src_pkglib / fname
            if src.is_file():
                _copy_file_preserving_mode(src, dst_pkglib / src.name)
    else:
        for src in sorted(src_pkglib.glob(f"utf8_and_*{mod_ext}")):
            if src.is_file():
                _copy_file_preserving_mode(src, dst_pkglib / src.name)

    # 4. Share files (BKI, bootstrap SQL, extensions, timezone, tsearch_data).
    src_share = install_root / share_rel
    dst_share = out_dir / share_rel
    dst_share.mkdir(parents=True, exist_ok=True)

    for fname in CORE_SHARE_FILES:
        src = src_share / fname
        if not src.is_file():
            raise FileNotFoundError(f"Required PostgreSQL share file missing: {src}")
        _copy_file_preserving_mode(src, dst_share / fname)

    src_ext_dir = src_share / "extension"
    dst_ext_dir = dst_share / "extension"
    dst_ext_dir.mkdir(parents=True, exist_ok=True)
    for ext in CORE_EXTENSIONS:
        matched = list(src_ext_dir.glob(f"{ext}.control")) + list(
            src_ext_dir.glob(f"{ext}--*.sql")
        )
        if not matched:
            raise FileNotFoundError(f"Required extension files missing for {ext} in {src_ext_dir}")
        for src in sorted(matched):
            _copy_file_preserving_mode(src, dst_ext_dir / src.name)

    for dname in CORE_SHARE_DIRS:
        src_d = src_share / dname
        if not src_d.is_dir():
            raise FileNotFoundError(f"Required PostgreSQL share directory missing: {src_d}")
        dst_d = dst_share / dname
        for root, _, files in os.walk(src_d):
            rel_root = Path(root).relative_to(src_d)
            for fname in sorted(files):
                if dname == "tsearch_data" and fname in EXCLUDED_TSEARCH_FILES:
                    continue
                _copy_file_preserving_mode(Path(root) / fname, dst_d / rel_root / fname)

    # 5. Relocate shared library search paths.
    if relocate:
        if target.startswith("linux-"):
            relocate_linux_elfs(out_dir, pkglib_rel)
        elif target.startswith("macos-"):
            relocate_macos_macho(out_dir, pkglib_rel, target=target)

    # 6. Write NOTICE & manifest.json.
    spdx_licenses = ["PostgreSQL", "BSD-2-Clause", "Zlib"]
    if target.startswith("windows-"):
        spdx_licenses.append("LicenseRef-Microsoft-VC-Redist")
    extra_notice = WINDOWS_VCRUNTIME_NOTICE if target.startswith("windows-") else ""
    notice_path = out_dir / "NOTICE"
    notice_path.write_text(
        NOTICE_TEMPLATE.format(
            pg_version=pg_version,
            lz4_version=lz4_version,
            target=target,
            contrib_list=", ".join(ALLOWED_CONTRIB_EXTENSIONS),
            spdx_expression=" AND ".join(spdx_licenses),
            extra_notices=extra_notice,
        ),
        encoding="utf-8",
    )

    files_manifest: list[dict] = []
    total_bytes = 0
    for root, _, files in os.walk(out_dir):
        for fname in sorted(files):
            full = Path(root) / fname
            rel = full.relative_to(out_dir).as_posix()
            if rel == "manifest.json":
                continue
            if full.is_symlink():
                files_manifest.append(
                    {
                        "path": rel,
                        "symlink_to": os.readlink(full),
                        "size": 0,
                    }
                )
            else:
                size = full.stat().st_size
                total_bytes += size
                files_manifest.append(
                    {
                        "path": rel,
                        "size": size,
                        "sha256": sha256_file(full),
                    }
                )

    files_manifest.sort(key=lambda item: item["path"])
    manifest = {
        "schema_version": 1,
        "pg_version": pg_version,
        "pg_major": int(pg_version.split(".")[0]),
        "lz4_version": lz4_version,
        "target": target,
        "pkglib_rel": pkglib_rel.as_posix(),
        "share_rel": share_rel.as_posix(),
        "contrib_extensions": list(ALLOWED_CONTRIB_EXTENSIONS),
        "spdx_licenses": spdx_licenses,
        "file_count": len(files_manifest),
        "total_bytes": total_bytes,
        "files": files_manifest,
    }
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    return manifest


def pack_archive(source_dir: Path, output_path: Path, fmt: str) -> Path:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    if fmt == "tar.zst":
        zstd_bin = shutil.which("zstd")
        tar_bin = shutil.which("tar")
        if not zstd_bin or not tar_bin:
            raise SystemExit("Both 'tar' and 'zstd' are required to pack .tar.zst")
        subprocess.run(
            [
                tar_bin,
                "--sort=name",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                "-C",
                str(source_dir.parent),
                "-I",
                f"{shlex.quote(zstd_bin)} -15 -T0",
                "-cf",
                str(output_path),
                source_dir.name,
            ],
            check=True,
        )
    elif fmt == "tar.xz":
        xz_bin = shutil.which("xz")
        tar_bin = shutil.which("tar")
        if not xz_bin or not tar_bin:
            raise SystemExit("Both 'tar' and 'xz' are required to pack .tar.xz")
        subprocess.run(
            [
                tar_bin,
                "--sort=name",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                "-C",
                str(source_dir.parent),
                "-I",
                f"{shlex.quote(xz_bin)} -3 -T0",
                "-cf",
                str(output_path),
                source_dir.name,
            ],
            check=True,
        )
    elif fmt == "tar.gz":
        with tarfile.open(output_path, "w:gz", compresslevel=6) as tf:
            tf.add(source_dir, arcname=source_dir.name)
    elif fmt == "zip":
        with zipfile.ZipFile(output_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
            for root, _, files in os.walk(source_dir):
                for fname in sorted(files):
                    full = Path(root) / fname
                    arc = full.relative_to(source_dir.parent).as_posix()
                    zf.write(full, arcname=arc)
    else:
        raise ValueError(f"Unsupported archive format: {fmt!r}")

    digest = sha256_file(output_path)
    sha_path = output_path.with_name(f"{output_path.name}.sha256")
    sha_path.write_text(f"{digest}  {output_path.name}\n", encoding="utf-8")
    return output_path


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Prune a PostgreSQL 18 install tree into a minimal relocatable runtime."
    )
    parser.add_argument("--install-root", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--pg-version", required=True)
    parser.add_argument("--lz4-version", default=DEFAULT_LZ4_VERSION)
    parser.add_argument("--include-psql", action="store_true")
    parser.add_argument("--minimal-encodings", action="store_true")
    parser.add_argument(
        "--bundle-lib",
        type=Path,
        action="append",
        default=[],
        help="Additional runtime shared library to bundle into lib/ (or bin/ on Windows), e.g. libz.so.1 or zlib1.dll.",
    )
    parser.add_argument(
        "--vc-redist-dir",
        type=Path,
        default=None,
        help="Directory containing Windows vcruntime140*.dll for app-local redistribution.",
    )
    parser.add_argument("--no-relocate", action="store_true")
    parser.add_argument(
        "--pack",
        action="append",
        choices=["tar.zst", "tar.xz", "tar.gz", "zip"],
        default=[],
        help="Archive format(s) to generate alongside the pruned directory.",
    )
    parser.add_argument("--archive-dir", type=Path, default=None)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    manifest = prune_installation(
        install_root=args.install_root.resolve(strict=True),
        out_dir=args.output_dir.resolve(),
        target=args.target,
        pg_version=args.pg_version,
        lz4_version=args.lz4_version,
        include_psql=args.include_psql,
        minimal_encodings=args.minimal_encodings,
        extra_libs=args.bundle_lib,
        vc_redist_dir=args.vc_redist_dir,
        relocate=not args.no_relocate,
    )
    print(
        f"Pruned PostgreSQL {args.pg_version} ({args.target}): "
        f"{manifest['file_count']} entries, "
        f"{manifest['total_bytes'] / (1024 * 1024):.2f} MiB unpacked",
        flush=True,
    )

    if args.pack:
        archive_dir = (args.archive_dir or args.output_dir.resolve().parent).resolve()
        stem = f"stravia-pg-{args.pg_version}-{args.target}"
        for fmt in args.pack:
            out_archive = archive_dir / f"{stem}.{fmt}"
            pack_archive(args.output_dir.resolve(), out_archive, fmt)
            size_mib = out_archive.stat().st_size / (1024 * 1024)
            print(f"Packed {out_archive.name}: {size_mib:.2f} MiB", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
