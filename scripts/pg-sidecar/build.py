#!/usr/bin/env python3
"""Build a minimal, license-clean PostgreSQL 18 runtime for Stravia Desktop sidecar.

Supports 6 desktop targets:
  - linux-x86_64
  - linux-aarch64
  - macos-x86_64
  - macos-aarch64
  - windows-x86_64
  - windows-aarch64

Enforces strict exclusion of GPL / heavy / host-coupled dependencies
(ICU, readline, libxml, libxslt, LLVM, Python, Perl, Tcl, GSSAPI, PAM,
systemd, LDAP, libcurl, libnuma, liburing, NLS, OpenSSL), enables LZ4
compression (BSD-2-Clause, statically linked from SHA-256 verified upstream
source by default), and builds only the 5 whitelisted official contrib
extensions (pg_stat_statements, btree_gin, btree_gist, pg_trgm, pg_prewarm).
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import urllib.request
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Iterable, Iterator

DEFAULT_PG_VERSION = "18.7"
DEFAULT_PG_SHA256 = "441dfae4280cae3e0425e5f876f80559fb0731c140f1aae22b3e5a54d0411bfd"
PG_FTP_TEMPLATE = (
    "https://ftp.postgresql.org/pub/source/v{version}/postgresql-{version}.tar.bz2"
)

DEFAULT_LZ4_VERSION = "1.10.0"
DEFAULT_LZ4_SHA256 = "537512904744b35e232912055ccf8ec66d768639ff3abe5788d90d792ec5f48b"
LZ4_RELEASE_TEMPLATE = (
    "https://github.com/lz4/lz4/releases/download/v{version}/lz4-{version}.tar.gz"
)

ALLOWED_CONTRIB_EXTENSIONS: tuple[str, ...] = (
    "pg_stat_statements",
    "btree_gin",
    "btree_gist",
    "pg_trgm",
    "pg_prewarm",
)

LZ4_LIB_SOURCES: tuple[str, ...] = (
    "lz4.c",
    "lz4hc.c",
    "lz4frame.c",
    "lz4file.c",
    "xxhash.c",
)

LZ4_PUBLIC_HEADERS: tuple[str, ...] = (
    "lz4.h",
    "lz4hc.h",
    "lz4frame.h",
    "lz4file.h",
    "lz4frame_static.h",
)

SUPPORTED_TARGETS = (
    "linux-x86_64",
    "linux-aarch64",
    "macos-x86_64",
    "macos-aarch64",
    "windows-x86_64",
    "windows-aarch64",
)

MACOS_DEPLOYMENT_TARGET = "11.0"

# Mandatory disabled Meson feature flags (never allow GPL or unwanted host deps).
FORBIDDEN_FEATURE_OPTIONS: tuple[tuple[str, str], ...] = (
    ("icu", "disabled"),
    ("readline", "disabled"),
    ("libxml", "disabled"),
    ("libxslt", "disabled"),
    ("llvm", "disabled"),
    ("plpython", "disabled"),
    ("plperl", "disabled"),
    ("pltcl", "disabled"),
    ("gssapi", "disabled"),
    ("pam", "disabled"),
    ("systemd", "disabled"),
    ("ldap", "disabled"),
    ("bonjour", "disabled"),
    ("bsd_auth", "disabled"),
    ("selinux", "disabled"),
    ("libcurl", "disabled"),
    ("libnuma", "disabled"),
    ("liburing", "disabled"),
    ("nls", "disabled"),
    ("dtrace", "disabled"),
    ("docs", "disabled"),
    ("docs_pdf", "disabled"),
    ("tap_tests", "disabled"),
)

# Forbidden extra tokens that callers must never smuggle into Meson options.
FORBIDDEN_EXTRA_TOKENS = (
    "readline",
    "libedit",
    "icu",
    "libxml",
    "libxslt",
    "llvm",
    "plpython",
    "plperl",
    "pltcl",
    "gssapi",
    "pam",
    "systemd",
    "ldap",
    "libcurl",
    "libnuma",
    "liburing",
    "nls",
    "selinux",
    "with-readline",
    "with-icu",
    "with-llvm",
    "with-libxml",
    "with-pam",
    "with-systemd",
    "with-gssapi",
    "with-ldap",
)

WINDOWS_UTF8_MANIFEST = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="Stravia.PostgreSQL.Sidecar" version="{version}.0.0"/>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"""

WINDOWS_MANIFEST_EXECUTABLES = (
    "postgres.exe",
    "initdb.exe",
    "pg_ctl.exe",
    "pg_isready.exe",
    "pg_dump.exe",
    "pg_restore.exe",
    "pg_checksums.exe",
)


@dataclass(frozen=True)
class BuildPlan:
    target: str
    pg_version: str
    prefix: str
    meson_args: list[str]
    env_overrides: dict[str, str]
    requires_utf8_manifest: bool
    requires_vc_redist: bool
    lz4_mode: str
    lz4_version: str | None
    contrib_extensions: list[str]


def validate_extra_meson_args(extra_args: Iterable[str]) -> None:
    """Reject any extra Meson argument attempting to re-enable forbidden deps."""
    for raw in extra_args:
        lower = raw.strip().lower()
        for token in FORBIDDEN_EXTRA_TOKENS:
            if token in lower:
                raise ValueError(
                    f"Forbidden Meson/configure option detected ({raw!r}); "
                    f"re-enabling {token!r} violates Stravia PG 18 sidecar policy."
                )


def build_plan_for_target(
    *,
    target: str,
    pg_version: str,
    source_dir: Path,
    build_dir: Path,
    prefix: str = "/pg18",
    cross_file: Path | None = None,
    zlib_mode: str = "enabled",
    lz4_mode: str = "static",
    lz4_version: str = DEFAULT_LZ4_VERSION,
    lz4_prefix: Path | None = None,
    extra_meson_args: Iterable[str] = (),
) -> BuildPlan:
    if target not in SUPPORTED_TARGETS:
        raise ValueError(f"Unsupported target: {target!r}")
    if zlib_mode not in ("enabled", "disabled"):
        raise ValueError(f"Invalid zlib_mode: {zlib_mode!r}")
    if lz4_mode not in ("static", "system"):
        raise ValueError(f"Invalid lz4_mode: {lz4_mode!r}")

    extra_list = list(extra_meson_args)
    validate_extra_meson_args(extra_list)

    meson_args: list[str] = [
        "setup",
        str(build_dir),
        str(source_dir),
        f"--prefix={prefix}",
        "--libdir=lib",
        "--buildtype=release",
        "-Dcassert=false",
        "-Duuid=none",
        "-Dssl=none",
        f"-Dzlib={zlib_mode}",
        "-Dzstd=disabled",
        "-Dlz4=enabled",
    ]
    for opt_name, opt_val in FORBIDDEN_FEATURE_OPTIONS:
        meson_args.append(f"-D{opt_name}={opt_val}")

    env_overrides: dict[str, str] = {}
    requires_utf8_manifest = False
    requires_vc_redist = False

    if target.startswith("linux-"):
        meson_args.extend(["-Dstrip=true", "-Drpath=false"])
        env_overrides["CFLAGS"] = "-O2"
    elif target.startswith("macos-"):
        arch = "arm64" if target == "macos-aarch64" else "x86_64"
        meson_args.extend(["-Dstrip=true", "-Drpath=false"])
        env_overrides["MACOSX_DEPLOYMENT_TARGET"] = MACOS_DEPLOYMENT_TARGET
        arch_flags = f"-O2 -mmacosx-version-min={MACOS_DEPLOYMENT_TARGET} -arch {arch}"
        env_overrides["CFLAGS"] = arch_flags
        env_overrides["LDFLAGS"] = (
            f"-mmacosx-version-min={MACOS_DEPLOYMENT_TARGET} -arch {arch}"
        )
    elif target.startswith("windows-"):
        # Windows MSVC: Ninja backend + UTF-8 manifest post-step + app-local VCRuntime.
        meson_args.extend(["--backend=ninja", "-Drpath=false"])
        requires_utf8_manifest = True
        requires_vc_redist = True

    if lz4_prefix is not None:
        meson_args.extend(
            [
                f"--pkg-config-path={lz4_prefix / 'lib' / 'pkgconfig'}",
                f"--cmake-prefix-path={lz4_prefix}",
            ]
        )

    if cross_file is not None:
        meson_args.extend(["--cross-file", str(cross_file)])

    meson_args.extend(extra_list)

    return BuildPlan(
        target=target,
        pg_version=pg_version,
        prefix=prefix,
        meson_args=meson_args,
        env_overrides=env_overrides,
        requires_utf8_manifest=requires_utf8_manifest,
        requires_vc_redist=requires_vc_redist,
        lz4_mode=lz4_mode,
        lz4_version=lz4_version if lz4_mode == "static" else None,
        contrib_extensions=list(ALLOWED_CONTRIB_EXTENSIONS),
    )


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def parse_sha256_text(text: str) -> str:
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        token = line.split()[0]
        if len(token) == 64 and all(c in "0123456789abcdefABCDEF" for c in token):
            return token.lower()
    raise ValueError(f"Could not parse SHA-256 digest from: {text!r}")


def download_and_verify_source(
    *,
    version: str,
    work_dir: Path,
    expected_sha256: str | None = None,
) -> Path:
    work_dir.mkdir(parents=True, exist_ok=True)
    tarball = work_dir / f"postgresql-{version}.tar.bz2"
    sha_file = work_dir / f"postgresql-{version}.tar.bz2.sha256"
    url = PG_FTP_TEMPLATE.format(version=version)
    sha_url = f"{url}.sha256"

    if not tarball.is_file():
        print(f"Downloading {url} -> {tarball}", flush=True)
        curl = shutil.which("curl")
        if curl:
            subprocess.run(
                [
                    curl,
                    "-fSL",
                    "-C",
                    "-",
                    "--retry",
                    "5",
                    "--retry-all-errors",
                    url,
                    "-o",
                    str(tarball),
                ],
                check=True,
            )
        else:
            urllib.request.urlretrieve(url, tarball)

    if expected_sha256 is None:
        if not sha_file.is_file():
            print(f"Downloading {sha_url} -> {sha_file}", flush=True)
            curl = shutil.which("curl")
            if curl:
                subprocess.run(
                    [
                        curl,
                        "-fSL",
                        "--retry",
                        "5",
                        "--retry-all-errors",
                        sha_url,
                        "-o",
                        str(sha_file),
                    ],
                    check=True,
                )
            else:
                urllib.request.urlretrieve(sha_url, sha_file)
        expected_sha256 = parse_sha256_text(sha_file.read_text(encoding="utf-8"))

    actual = sha256_file(tarball)
    if actual != expected_sha256.lower():
        raise SystemExit(
            f"SHA-256 mismatch for {tarball}: expected {expected_sha256}, got {actual}"
        )
    print(f"Verified SHA-256 ({actual}) for {tarball.name}", flush=True)

    source_dir = work_dir / f"postgresql-{version}"
    if not source_dir.is_dir():
        print(f"Extracting {tarball} -> {work_dir}", flush=True)
        with tarfile.open(tarball, "r:bz2") as tf:
            tf.extractall(work_dir, filter="data")
    return source_dir


def download_and_verify_lz4_source(
    *,
    version: str,
    work_dir: Path,
    expected_sha256: str,
) -> Path:
    """Download and SHA-256 verify official upstream LZ4 source tarball (BSD-2-Clause)."""
    if not expected_sha256 or len(expected_sha256.strip()) != 64:
        raise ValueError(
            f"A pinned 64-char SHA-256 digest is required for LZ4 {version!r}."
        )
    work_dir.mkdir(parents=True, exist_ok=True)
    tarball = work_dir / f"lz4-{version}.tar.gz"
    url = LZ4_RELEASE_TEMPLATE.format(version=version)

    if not tarball.is_file():
        print(f"Downloading {url} -> {tarball}", flush=True)
        curl = shutil.which("curl")
        if curl:
            subprocess.run(
                [
                    curl,
                    "-fSL",
                    "-C",
                    "-",
                    "--retry",
                    "5",
                    "--retry-all-errors",
                    url,
                    "-o",
                    str(tarball),
                ],
                check=True,
            )
        else:
            urllib.request.urlretrieve(url, tarball)

    actual = sha256_file(tarball)
    if actual != expected_sha256.lower():
        raise SystemExit(
            f"SHA-256 mismatch for {tarball}: expected {expected_sha256}, got {actual}"
        )
    print(f"Verified SHA-256 ({actual}) for {tarball.name}", flush=True)

    source_dir = work_dir / f"lz4-{version}"
    if not source_dir.is_dir():
        print(f"Extracting {tarball} -> {work_dir}", flush=True)
        with tarfile.open(tarball, "r:gz") as tf:
            tf.extractall(work_dir, filter="data")
    return source_dir


def parse_cross_file_binaries(cross_file: Path) -> dict[str, str]:
    """Extract simple key = 'value' entries from a Meson cross-file [binaries] section."""
    binaries: dict[str, str] = {}
    in_binaries = False
    for raw_line in cross_file.read_text(encoding="utf-8").splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            in_binaries = line[1:-1].strip().lower() == "binaries"
            continue
        if not in_binaries or "=" not in line:
            continue
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
            val = val[1:-1]
        if key and val:
            binaries[key] = val
    return binaries


def write_static_lz4_metadata(
    *,
    prefix: Path,
    version: str,
    lib_filename: str,
) -> None:
    """Emit pkg-config and CMake config files pointing directly at the static liblz4."""
    prefix_posix = prefix.resolve().as_posix()
    pc_dir = prefix / "lib" / "pkgconfig"
    pc_dir.mkdir(parents=True, exist_ok=True)
    # Link the exact static archive path so linkers never fall back to a host shared liblz4.
    (pc_dir / "liblz4.pc").write_text(
        f"""prefix={prefix_posix}
libdir=${{prefix}}/lib
includedir=${{prefix}}/include

Name: lz4
Description: extremely fast lossless compression algorithm library (static)
URL: https://www.lz4.org/
Version: {version}
Libs: ${{libdir}}/{lib_filename}
Cflags: -I${{includedir}}
""",
        encoding="utf-8",
    )

    # PostgreSQL meson.build falls back to CMake module LZ4::lz4_shared when pkg-config
    # is unavailable (notably on Windows MSVC). Expose our static archive under that
    # imported target name so MSVC x64 and ARM64 builds statically link native liblz4.
    cmake_dir = prefix / "lib" / "cmake" / "lz4"
    cmake_dir.mkdir(parents=True, exist_ok=True)
    (cmake_dir / "lz4Config.cmake").write_text(
        f"""if(NOT TARGET LZ4::lz4_shared)
  add_library(LZ4::lz4_shared STATIC IMPORTED)
  set_target_properties(LZ4::lz4_shared PROPERTIES
    IMPORTED_LOCATION "${{CMAKE_CURRENT_LIST_DIR}}/../../{lib_filename}"
    INTERFACE_INCLUDE_DIRECTORIES "${{CMAKE_CURRENT_LIST_DIR}}/../../../include"
  )
endif()
if(NOT TARGET LZ4::lz4_static)
  add_library(LZ4::lz4_static STATIC IMPORTED)
  set_target_properties(LZ4::lz4_static PROPERTIES
    IMPORTED_LOCATION "${{CMAKE_CURRENT_LIST_DIR}}/../../{lib_filename}"
    INTERFACE_INCLUDE_DIRECTORIES "${{CMAKE_CURRENT_LIST_DIR}}/../../../include"
  )
endif()
set(lz4_FOUND TRUE)
set(LZ4_FOUND TRUE)
""",
        encoding="utf-8",
    )
    (cmake_dir / "lz4ConfigVersion.cmake").write_text(
        f"""set(PACKAGE_VERSION "{version}")
set(PACKAGE_VERSION_COMPATIBLE TRUE)
set(PACKAGE_VERSION_EXACT TRUE)
""",
        encoding="utf-8",
    )


def build_static_lz4(
    *,
    lz4_source_dir: Path,
    prefix: Path,
    target: str,
    version: str,
    cross_file: Path | None = None,
) -> Path:
    """Compile official LZ4 C sources into a relocatable static library for target."""
    src_lib_dir = lz4_source_dir / "lib"
    if not (src_lib_dir / "lz4.c").is_file():
        raise FileNotFoundError(f"LZ4 library sources not found under {src_lib_dir}")

    if prefix.exists():
        shutil.rmtree(prefix)
    inc_dir = prefix / "include"
    lib_dir = prefix / "lib"
    obj_dir = prefix / "obj"
    inc_dir.mkdir(parents=True, exist_ok=True)
    lib_dir.mkdir(parents=True, exist_ok=True)
    obj_dir.mkdir(parents=True, exist_ok=True)

    sources = [
        src_lib_dir / name for name in LZ4_LIB_SOURCES if (src_lib_dir / name).is_file()
    ]
    if not sources:
        raise FileNotFoundError(f"No LZ4 C sources found in {src_lib_dir}")

    env = os.environ.copy()
    if target.startswith("windows-"):
        cl_bin = shutil.which("cl.exe") or shutil.which("cl")
        lib_bin = shutil.which("lib.exe") or shutil.which("lib")
        if not cl_bin or not lib_bin:
            raise SystemExit(
                "MSVC cl.exe and lib.exe must be in PATH to build static liblz4 on Windows."
            )
        objs: list[Path] = []
        for src in sources:
            obj = obj_dir / f"{src.stem}.obj"
            cmd = [
                cl_bin,
                "/nologo",
                "/c",
                "/O2",
                "/MD",
                "/DXXH_NAMESPACE=LZ4_",
                f"/I{src_lib_dir}",
                str(src),
                f"/Fo{obj}",
            ]
            print("+", " ".join(shlex.quote(c) for c in cmd), flush=True)
            subprocess.run(cmd, env=env, check=True)
            objs.append(obj)
        lib_filename = "liblz4.lib"
        archive_path = lib_dir / lib_filename
        cmd = [lib_bin, "/nologo", f"/OUT:{archive_path}", *(str(o) for o in objs)]
        print("+", " ".join(shlex.quote(c) for c in cmd), flush=True)
        subprocess.run(cmd, env=env, check=True)
    else:
        cross_bins = parse_cross_file_binaries(cross_file) if cross_file else {}
        cc_bin = (
            cross_bins.get("c")
            or env.get("CC")
            or (shutil.which("clang") if target.startswith("macos-") else None)
            or shutil.which("cc")
            or shutil.which("gcc")
            or shutil.which("clang")
        )
        ar_bin = cross_bins.get("ar") or env.get("AR") or shutil.which("ar")
        if not cc_bin or not ar_bin:
            raise SystemExit(
                "A C compiler and 'ar' must be available to build static liblz4."
            )
        cflags = ["-O2", "-fPIC", "-DXXH_NAMESPACE=LZ4_", f"-I{src_lib_dir}"]
        if target.startswith("macos-"):
            arch = "arm64" if target == "macos-aarch64" else "x86_64"
            env["MACOSX_DEPLOYMENT_TARGET"] = MACOS_DEPLOYMENT_TARGET
            cflags.extend(
                [f"-mmacosx-version-min={MACOS_DEPLOYMENT_TARGET}", "-arch", arch]
            )
        objs = []
        for src in sources:
            obj = obj_dir / f"{src.stem}.o"
            cmd = [cc_bin, *cflags, "-c", str(src), "-o", str(obj)]
            print("+", " ".join(shlex.quote(c) for c in cmd), flush=True)
            subprocess.run(cmd, env=env, check=True)
            objs.append(obj)
        lib_filename = "liblz4.a"
        archive_path = lib_dir / lib_filename
        cmd = [ar_bin, "rcs", str(archive_path), *(str(o) for o in objs)]
        print("+", " ".join(shlex.quote(c) for c in cmd), flush=True)
        subprocess.run(cmd, env=env, check=True)

    shutil.rmtree(obj_dir)

    for hdr in LZ4_PUBLIC_HEADERS:
        src_hdr = src_lib_dir / hdr
        if src_hdr.is_file():
            shutil.copy2(src_hdr, inc_dir / hdr)
    license_src = src_lib_dir / "LICENSE"
    if license_src.is_file():
        lic_dir = prefix / "share" / "licenses" / "lz4"
        lic_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(license_src, lic_dir / "LICENSE")

    write_static_lz4_metadata(
        prefix=prefix,
        version=version,
        lib_filename=lib_filename,
    )
    print(f"Built static LZ4 {version} ({target}) at: {archive_path}", flush=True)
    return prefix


_CONTRIB_SUBDIR_RE = re.compile(r"^\s*subdir\(\s*['\"]([^'\"]+)['\"]\s*\)\s*$")


def filter_contrib_meson_text(
    original_text: str,
    allowed_contribs: Iterable[str] = ALLOWED_CONTRIB_EXTENSIONS,
) -> str:
    """Keep only whitelisted contrib subdir() entries in PostgreSQL's contrib/meson.build."""
    allowed = tuple(allowed_contribs)
    allowed_set = set(allowed)
    found: set[str] = set()
    kept_lines: list[str] = []

    for line in original_text.splitlines(keepends=True):
        m = _CONTRIB_SUBDIR_RE.match(line.strip())
        if m:
            name = m.group(1)
            if name in allowed_set:
                found.add(name)
                kept_lines.append(line)
            continue
        kept_lines.append(line)

    missing = [name for name in allowed if name not in found]
    if missing:
        raise ValueError(
            f"Whitelisted contrib extension(s) missing from contrib/meson.build: {missing}"
        )
    return "".join(kept_lines)


@contextlib.contextmanager
def scoped_contrib_meson_filter(
    source_dir: Path,
    allowed_contribs: Iterable[str] = ALLOWED_CONTRIB_EXTENSIONS,
) -> Iterator[None]:
    """Temporarily restrict contrib/meson.build to whitelisted extensions and restore afterwards."""
    contrib_meson = source_dir / "contrib" / "meson.build"
    if not contrib_meson.is_file():
        raise FileNotFoundError(f"Expected PostgreSQL contrib/meson.build at {contrib_meson}")
    original = contrib_meson.read_text(encoding="utf-8")
    filtered = filter_contrib_meson_text(original, allowed_contribs)
    contrib_meson.write_text(filtered, encoding="utf-8")
    try:
        yield
    finally:
        contrib_meson.write_text(original, encoding="utf-8")


def render_windows_utf8_manifest(pg_version: str) -> str:
    parts = pg_version.split(".")
    major_minor = f"{parts[0]}.{parts[1] if len(parts) > 1 else '0'}"
    return WINDOWS_UTF8_MANIFEST.format(version=major_minor)


def embed_windows_utf8_manifests(
    install_root: Path,
    pg_version: str,
    *,
    mt_exe: str | None = None,
) -> list[Path]:
    """Embed UTF-8 activeCodePage + longPathAware manifest into Windows PG binaries."""
    mt_path = mt_exe or shutil.which("mt.exe") or shutil.which("mt")
    if not mt_path:
        raise SystemExit(
            "mt.exe (Windows SDK Manifest Tool) is required to embed UTF-8 manifests."
        )
    manifest_file = install_root / "pg18-utf8.manifest"
    manifest_file.write_text(render_windows_utf8_manifest(pg_version), encoding="utf-8")
    bin_dir = install_root / "bin"
    patched: list[Path] = []
    try:
        for exe_name in WINDOWS_MANIFEST_EXECUTABLES:
            exe_path = bin_dir / exe_name
            if not exe_path.is_file():
                continue
            subprocess.run(
                [
                    mt_path,
                    "-nologo",
                    "-manifest",
                    str(manifest_file),
                    f"-outputresource:{exe_path};#1",
                ],
                check=True,
            )
            patched.append(exe_path)
    finally:
        if manifest_file.exists():
            manifest_file.unlink()
    return patched


def run_build(
    plan: BuildPlan,
    *,
    source_dir: Path,
    build_dir: Path,
    stage_dir: Path,
    jobs: int | None = None,
    embed_utf8_manifest: bool = True,
) -> Path:
    meson_bin = shutil.which("meson")
    ninja_bin = shutil.which("ninja")
    if not meson_bin or not ninja_bin:
        raise SystemExit(
            "Both 'meson' and 'ninja' must be available in PATH to execute the build."
        )

    if build_dir.exists():
        shutil.rmtree(build_dir)
    if stage_dir.exists():
        shutil.rmtree(stage_dir)

    env = os.environ.copy()
    env.update(plan.env_overrides)

    with scoped_contrib_meson_filter(source_dir, plan.contrib_extensions):
        setup_cmd = [meson_bin, *plan.meson_args]
        print("+", " ".join(shlex.quote(c) for c in setup_cmd), flush=True)
        subprocess.run(setup_cmd, env=env, check=True)

        compile_cmd = [ninja_bin, "-C", str(build_dir)]
        if jobs and jobs > 0:
            compile_cmd.append(f"-j{jobs}")
        print("+", " ".join(shlex.quote(c) for c in compile_cmd), flush=True)
        subprocess.run(compile_cmd, env=env, check=True)

        install_env = env.copy()
        install_env["DESTDIR"] = str(stage_dir.resolve())
        install_cmd = [ninja_bin, "-C", str(build_dir), "install"]
        print("+", " ".join(shlex.quote(c) for c in install_cmd), flush=True)
        subprocess.run(install_cmd, env=install_env, check=True)

    prefix_rel = plan.prefix.lstrip("/\\")
    installed_root = stage_dir / prefix_rel
    if not installed_root.is_dir():
        raise SystemExit(f"Expected installed prefix at {installed_root}, not found.")

    if plan.requires_utf8_manifest and embed_utf8_manifest:
        patched = embed_windows_utf8_manifests(installed_root, plan.pg_version)
        print(f"Embedded UTF-8 manifest into {len(patched)} Windows executables.", flush=True)

    return installed_root


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Build a minimal, license-clean PostgreSQL 18 desktop sidecar."
    )
    parser.add_argument("--target", choices=SUPPORTED_TARGETS, required=True)
    parser.add_argument("--version", default=DEFAULT_PG_VERSION)
    parser.add_argument(
        "--sha256",
        default=None,
        help="Expected tarball SHA-256 (defaults to pinned SHA-256 for default version, or fetches official .sha256).",
    )
    parser.add_argument("--work-dir", type=Path, required=True)
    parser.add_argument(
        "--source-dir",
        type=Path,
        default=None,
        help="Existing extracted PostgreSQL source directory (skips download).",
    )
    parser.add_argument("--stage-dir", type=Path, default=None)
    parser.add_argument("--prefix", default="/pg18")
    parser.add_argument("--cross-file", type=Path, default=None)
    parser.add_argument("--zlib", choices=["enabled", "disabled"], default="enabled")
    parser.add_argument(
        "--lz4-mode",
        choices=["static", "system"],
        default="static",
        help="How to supply liblz4 (BSD-2-Clause): 'static' builds static liblz4 from verified source (default); 'system' uses host/cross pkg-config.",
    )
    parser.add_argument("--lz4-version", default=DEFAULT_LZ4_VERSION)
    parser.add_argument(
        "--lz4-sha256",
        default=None,
        help="Expected SHA-256 of lz4-<version>.tar.gz (defaults to pinned SHA-256 for default LZ4 version).",
    )
    parser.add_argument(
        "--lz4-source-dir",
        type=Path,
        default=None,
        help="Existing extracted LZ4 source directory (skips LZ4 tarball download).",
    )
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument(
        "--extra-meson-arg",
        action="append",
        default=[],
        help="Additional safe Meson argument (forbidden GPL/host-dep flags are rejected).",
    )
    parser.add_argument(
        "--skip-utf8-manifest",
        action="store_true",
        help="Skip mt.exe UTF-8 manifest embedding on Windows (for dry/test setups).",
    )
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--print-plan-json", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    work_dir = args.work_dir.resolve()
    build_dir = work_dir / f"build-{args.target}"
    stage_dir = (args.stage_dir or (work_dir / f"stage-{args.target}")).resolve()
    source_dir = (
        args.source_dir.resolve()
        if args.source_dir is not None
        else work_dir / f"postgresql-{args.version}"
    )
    lz4_prefix = (
        work_dir / f"lz4-prefix-{args.target}" if args.lz4_mode == "static" else None
    )

    plan = build_plan_for_target(
        target=args.target,
        pg_version=args.version,
        source_dir=source_dir,
        build_dir=build_dir,
        prefix=args.prefix,
        cross_file=args.cross_file,
        zlib_mode=args.zlib,
        lz4_mode=args.lz4_mode,
        lz4_version=args.lz4_version,
        lz4_prefix=lz4_prefix,
        extra_meson_args=args.extra_meson_arg,
    )

    if args.print_plan_json or args.dry_run:
        print(json.dumps(asdict(plan), indent=2, ensure_ascii=False))
        return 0

    if args.source_dir is None:
        expected_sha = args.sha256
        if expected_sha is None and args.version == DEFAULT_PG_VERSION:
            expected_sha = DEFAULT_PG_SHA256
        source_dir = download_and_verify_source(
            version=args.version,
            work_dir=work_dir,
            expected_sha256=expected_sha,
        )

    if args.lz4_mode == "static":
        assert lz4_prefix is not None
        if args.lz4_source_dir is not None:
            lz4_source_dir = args.lz4_source_dir.resolve(strict=True)
        else:
            lz4_sha = args.lz4_sha256
            if lz4_sha is None and args.lz4_version == DEFAULT_LZ4_VERSION:
                lz4_sha = DEFAULT_LZ4_SHA256
            if lz4_sha is None:
                raise SystemExit(
                    f"--lz4-sha256 is required when specifying custom --lz4-version {args.lz4_version!r}."
                )
            lz4_source_dir = download_and_verify_lz4_source(
                version=args.lz4_version,
                work_dir=work_dir,
                expected_sha256=lz4_sha,
            )
        build_static_lz4(
            lz4_source_dir=lz4_source_dir,
            prefix=lz4_prefix,
            target=args.target,
            version=args.lz4_version,
            cross_file=args.cross_file,
        )

    installed_root = run_build(
        plan,
        source_dir=source_dir,
        build_dir=build_dir,
        stage_dir=stage_dir,
        jobs=args.jobs,
        embed_utf8_manifest=not args.skip_utf8_manifest,
    )
    print(f"PostgreSQL {args.version} staged at: {installed_root}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
