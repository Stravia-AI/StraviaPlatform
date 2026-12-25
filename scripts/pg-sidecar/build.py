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
import stat
import struct
import subprocess
import sys
import tarfile
import urllib.parse
import urllib.request
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Iterable, Iterator

DEFAULT_PG_VERSION = "18.7"
DEFAULT_PG_SHA256 = "441dfae4280cae3e0425e5f876f80559fb0731c140f1aae22b3e5a54d0411bfd"
PG_SOURCE_URL_TEMPLATES: tuple[str, ...] = (
    "https://ftp.postgresql.org/pub/source/v{version}/postgresql-{version}.tar.bz2",
    "https://mirrors.aliyun.com/postgresql/source/v{version}/postgresql-{version}.tar.bz2",
)
PG_FTP_TEMPLATE = PG_SOURCE_URL_TEMPLATES[0]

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
    "bonjour",
    "bsd_auth",
    "dtrace",
    "ssl",
    "uuid",
    "zstd",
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

VERSION_RE = re.compile(r"^\d+\.\d+(?:\.\d+)?$")


def validate_version(version: str, *, label: str = "version") -> str:
    """Validate that a version string is strictly numeric dotted semver/major.minor."""
    cleaned = version.strip()
    if not VERSION_RE.fullmatch(cleaned):
        raise ValueError(
            f"Invalid {label} {version!r}: expected strictly numeric dotted version (e.g. '18.7' or '1.10.0')."
        )
    return cleaned


def _validate_https_url(url: str) -> str:
    """Ensure a download URL uses strictly https:// with a non-empty host."""
    cleaned = url.strip()
    parsed = urllib.parse.urlparse(cleaned)
    if parsed.scheme.lower() != "https" or not parsed.netloc:
        raise ValueError(
            f"Refusing non-HTTPS or malformed download URL {url!r}: only https:// URLs are permitted."
        )
    return cleaned


def _validate_sha256_hex(digest: str, *, label: str = "SHA-256") -> str:
    """Validate and normalize a 64-character hexadecimal SHA-256 digest."""
    cleaned = digest.strip().lower()
    if len(cleaned) != 64 or not all(c in "0123456789abcdef" for c in cleaned):
        raise ValueError(
            f"Invalid {label} digest {digest!r}: expected exactly 64 hexadecimal characters."
        )
    return cleaned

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
    windows_cross_clang_cl: bool = False
    utf8_manifest_embedded_via_rc: bool = False


def find_native_zic() -> str | None:
    """Locate a native build-host `zic` binary required by PG 18 cross builds."""
    found = shutil.which("zic")
    if found:
        return found
    for candidate in ("/usr/sbin/zic", "/sbin/zic", "/usr/bin/zic"):
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    return None


def _find_first_tool(names: Iterable[str], search_dirs: Iterable[Path] = ()) -> str | None:
    for name in names:
        for directory in search_dirs:
            candidate = directory / name
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return str(candidate)
        found = shutil.which(name)
        if found:
            return found
    return None


def _find_glob_tool(pattern: str, search_dirs: Iterable[Path]) -> str | None:
    for directory in search_dirs:
        if not directory.is_dir():
            continue
        for candidate in sorted(directory.glob(pattern)):
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return str(candidate)
    return None


def _meson_quote(value: str) -> str:
    return "'" + value.replace("\\", "\\\\").replace("'", "\\'") + "'"


def _meson_str_list(values: Iterable[str]) -> str:
    return "[" + ", ".join(_meson_quote(v) for v in values) + "]"


def _write_executable_script(path: Path, content: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(0o755)
    return path


def find_osxcross_tools(osxcross_target_dir: Path, target: str) -> dict[str, str]:
    """Locate osxcross compilers, binutils, and MacOSX SDK under /opt/osxcross/target."""
    if target == "macos-aarch64":
        cc_name, cxx_name, triple_prefix = "oa64-clang", "oa64-clang++", "aarch64-apple-darwin"
    elif target == "macos-x86_64":
        cc_name, cxx_name, triple_prefix = "o64-clang", "o64-clang++", "x86_64-apple-darwin"
    else:
        raise ValueError(f"osxcross is only valid for macOS targets, got {target!r}")

    bin_dir = osxcross_target_dir / "bin"
    search_dirs = [bin_dir]

    cc = _find_first_tool([cc_name], search_dirs)
    cxx = _find_first_tool([cxx_name], search_dirs)
    ar = _find_first_tool([f"{triple_prefix}-ar"], search_dirs) or _find_glob_tool(
        f"{triple_prefix}*-ar", search_dirs
    )
    ranlib = _find_first_tool([f"{triple_prefix}-ranlib"], search_dirs) or _find_glob_tool(
        f"{triple_prefix}*-ranlib", search_dirs
    )
    strip = _find_first_tool([f"{triple_prefix}-strip"], search_dirs) or _find_glob_tool(
        f"{triple_prefix}*-strip", search_dirs
    )

    sdk_root = osxcross_target_dir / "SDK"
    sdk_current = sdk_root / "current"
    if sdk_current.is_dir():
        sdk_dir = sdk_current.resolve()
    else:
        sdk_candidates = sorted(
            p for p in sdk_root.glob("MacOSX*.sdk") if p.is_dir()
        ) if sdk_root.is_dir() else []
        sdk_dir = sdk_candidates[-1].resolve() if sdk_candidates else None

    missing = [
        name
        for name, val in (
            (cc_name, cc),
            (f"{triple_prefix}-ar", ar),
            ("MacOSX*.sdk", str(sdk_dir) if sdk_dir else None),
        )
        if not val
    ]
    if missing:
        raise FileNotFoundError(
            f"Incomplete osxcross installation under {osxcross_target_dir}: missing {', '.join(missing)}"
        )

    result = {
        "c": cc,
        "ar": ar,
        "sdk_dir": str(sdk_dir),
    }
    if cxx:
        result["cpp"] = cxx
    if ranlib:
        result["ranlib"] = ranlib
    if strip:
        result["strip"] = strip
    return result


def generate_macos_osxcross_files(
    *,
    work_dir: Path,
    target: str,
    osxcross_target_dir: Path,
) -> tuple[Path, Path]:
    """Generate an isolated pkg-config wrapper, SDK zlib.pc, and Meson cross-file for osxcross."""
    tools = find_osxcross_tools(osxcross_target_dir, target)
    sdk_dir = Path(tools["sdk_dir"])
    cpu_family = "aarch64" if target == "macos-aarch64" else "x86_64"

    pc_dir = work_dir / f"macos-pkgconfig-{target}"
    pc_dir.mkdir(parents=True, exist_ok=True)
    # macOS SDK ships system zlib (/usr/lib/libz.1.dylib via libz.tbd) without a .pc file.
    # Exposing a minimal zlib.pc inside an isolated PKG_CONFIG_LIBDIR prevents Linux host
    # /usr/lib/x86_64-linux-gnu/pkgconfig contamination while linking SDK libz cleanly.
    (pc_dir / "zlib.pc").write_text(
        """Name: zlib
Description: macOS SDK system zlib
Version: 1.2.12
Libs: -lz
Cflags:
""",
        encoding="utf-8",
    )

    real_pkg_config = shutil.which("pkg-config") or "pkg-config"
    pc_wrapper = _write_executable_script(
        work_dir / f"macos-tools-{target}" / "pkg-config",
        f"""#!/bin/sh
export PKG_CONFIG_LIBDIR={shlex.quote(str(pc_dir.resolve()))}
unset PKG_CONFIG_SYSROOT_DIR
exec {shlex.quote(real_pkg_config)} "$@"
""",
    )

    c_args = [
        "-O2",
        f"-mmacosx-version-min={MACOS_DEPLOYMENT_TARGET}",
        "-isysroot",
        str(sdk_dir),
    ]
    c_link_args = [
        f"-mmacosx-version-min={MACOS_DEPLOYMENT_TARGET}",
        "-isysroot",
        str(sdk_dir),
        "-Wl,-headerpad_max_install_names",
    ]

    lines = [
        "[binaries]",
        f"c = {_meson_quote(tools['c'])}",
    ]
    if "cpp" in tools:
        lines.append(f"cpp = {_meson_quote(tools['cpp'])}")
    lines.append(f"ar = {_meson_quote(tools['ar'])}")
    if "ranlib" in tools:
        lines.append(f"ranlib = {_meson_quote(tools['ranlib'])}")
    if "strip" in tools:
        lines.append(f"strip = {_meson_quote(tools['strip'])}")
    lines.extend(
        [
            f"pkg-config = {_meson_quote(str(pc_wrapper.resolve()))}",
            "",
            "[built-in options]",
            f"c_args = {_meson_str_list(c_args)}",
            f"c_link_args = {_meson_str_list(c_link_args)}",
            "",
            "[host_machine]",
            "system = 'darwin'",
            f"cpu_family = {_meson_quote(cpu_family)}",
            f"cpu = {_meson_quote(cpu_family)}",
            "endian = 'little'",
            "",
        ]
    )

    cross_file = work_dir / f"{target}-osxcross.ini"
    cross_file.parent.mkdir(parents=True, exist_ok=True)
    cross_file.write_text("\n".join(lines), encoding="utf-8")
    return cross_file, sdk_dir


def resolve_xwin_root(xwin_dir: Path) -> Path:
    """Resolve the CRT/SDK root inside a cargo-xwin or xwin splat cache directory."""
    candidates = (
        xwin_dir / "splat",
        xwin_dir / "xwin" / "splat",
        xwin_dir / "xwin",
        xwin_dir,
    )
    for cand in candidates:
        if (cand / "crt" / "include").is_dir() and (cand / "sdk" / "include").is_dir():
            return cand.resolve()
    raise FileNotFoundError(
        f"Could not find xwin CRT/SDK directories (crt/include & sdk/include) under {xwin_dir}"
    )


def _xwin_arch_subdir(parent: Path, target: str) -> Path:
    candidates = (
        ("x86_64", "x64") if target == "windows-x86_64" else ("aarch64", "arm64")
    )
    for name in candidates:
        p = parent / name
        if p.is_dir():
            return p.resolve()
    raise FileNotFoundError(
        f"Could not find xwin architecture library dir ({', '.join(candidates)}) under {parent}"
    )


def get_xwin_include_and_lib_dirs(
    xwin_root: Path, target: str
) -> tuple[list[Path], list[Path]]:
    """Return ordered MSVC CRT/SDK include and lib directories for target."""
    include_dirs = [
        (xwin_root / "crt" / "include").resolve(),
        (xwin_root / "sdk" / "include" / "ucrt").resolve(),
        (xwin_root / "sdk" / "include" / "um").resolve(),
        (xwin_root / "sdk" / "include" / "shared").resolve(),
    ]
    for inc in include_dirs:
        if not inc.is_dir():
            raise FileNotFoundError(f"Expected xwin include directory missing: {inc}")

    lib_dirs = [
        _xwin_arch_subdir(xwin_root / "crt" / "lib", target),
        _xwin_arch_subdir(xwin_root / "sdk" / "lib" / "ucrt", target),
        _xwin_arch_subdir(xwin_root / "sdk" / "lib" / "um", target),
    ]
    return include_dirs, lib_dirs


def find_windows_cross_tools(tools_dir: Path) -> dict[str, str]:
    """Locate clang-cl, lld-link, llvm-lib, and llvm-rc on Linux for Windows cross builds."""
    clang_cl = _find_first_tool(("clang-cl", "clang-cl-20", "clang-cl-19", "clang-cl-18"))
    if clang_cl and Path(clang_cl).resolve().parent == tools_dir.resolve():
        # Never pick up a previously generated wrapper inside tools_dir.
        clang_cl = None
    if not clang_cl:
        real_clang = _find_first_tool(("clang", "clang-20", "clang-19", "clang-18"))
        if real_clang:
            # Place the real clang-cl driver symlink in a separate subdir so our
            # tools_dir/clang-cl wrapper never resolves back to itself.
            real_dir = tools_dir / "real-bin"
            real_dir.mkdir(parents=True, exist_ok=True)
            symlink_path = real_dir / "clang-cl"
            if symlink_path.exists() or symlink_path.is_symlink():
                symlink_path.unlink()
            os.symlink(real_clang, symlink_path)
            clang_cl = str(symlink_path)

    lld_link = _find_first_tool(("lld-link", "lld-link-20", "lld-link-19", "lld-link-18"))
    llvm_lib = _find_first_tool(("llvm-lib", "llvm-lib-20", "llvm-lib-19", "llvm-lib-18"))
    llvm_rc = _find_first_tool(("llvm-rc", "llvm-rc-20", "llvm-rc-19", "llvm-rc-18"))

    missing = [
        name
        for name, val in (
            ("clang-cl", clang_cl),
            ("lld-link", lld_link),
            ("llvm-lib", llvm_lib),
            ("llvm-rc", llvm_rc),
        )
        if not val
    ]
    if missing:
        raise FileNotFoundError(
            f"Missing LLVM Windows cross-compilation tools: {', '.join(missing)}"
        )
    return {
        "clang_cl": clang_cl,
        "lld_link": lld_link,
        "llvm_lib": llvm_lib,
        "llvm_rc": llvm_rc,
    }


def extract_coff_symbols_for_dumpbin(data: bytes) -> list[tuple[int, int, int, bool, str]]:
    """Parse a COFF .obj (standard or BigObj) and return external defined symbols.

    Returns tuples of (sym_index, value, section_number, is_function, name).
    """
    if len(data) < 20:
        return []

    sig1, sig2 = struct.unpack_from("<HH", data, 0)
    if sig1 == 0 and sig2 == 0xFFFF:
        # Anonymous / BigObj COFF header (56 bytes); UUID for BigObj starts at offset 12.
        if len(data) < 56:
            return []
        version, _machine = struct.unpack_from("<HH", data, 4)
        if version < 2:
            return []
        symtab_off, num_syms = struct.unpack_from("<II", data, 48)
        sym_size = 20
        bigobj = True
    else:
        _machine, _nsects, _ts, symtab_off, num_syms, _opt_sz, _chars = struct.unpack_from(
            "<HHIIIHH", data, 0
        )
        sym_size = 18
        bigobj = False

    if symtab_off == 0 or num_syms == 0:
        return []
    strtab_off = symtab_off + num_syms * sym_size
    if strtab_off > len(data):
        return []
    strtab = data[strtab_off:]

    def read_sym_name(raw_name: bytes) -> str:
        zeroes, str_off = struct.unpack_from("<II", raw_name, 0)
        if zeroes == 0:
            if str_off >= len(strtab):
                return ""
            end = strtab.find(b"\x00", str_off)
            if end == -1:
                end = len(strtab)
            return strtab[str_off:end].decode("utf-8", errors="replace")
        return raw_name.split(b"\x00", 1)[0].decode("utf-8", errors="replace")

    results: list[tuple[int, int, int, bool, str]] = []
    idx = 0
    while idx < num_syms:
        off = symtab_off + idx * sym_size
        if off + sym_size > len(data):
            break
        raw_name = data[off : off + 8]
        if bigobj:
            value, sec_num, sym_type, storage_class, num_aux = struct.unpack_from(
                "<IiHBB", data, off + 8
            )
        else:
            value, sec_num, sym_type, storage_class, num_aux = struct.unpack_from(
                "<IhHBB", data, off + 8
            )

        # IMAGE_SYM_CLASS_EXTERNAL == 2; sec_num > 0 means defined in a real COFF section.
        if storage_class == 2 and sec_num > 0:
            name = read_sym_name(raw_name)
            if name:
                # COFF derived type DT_FCN == 2 in upper nibble of low byte (0x20).
                is_func = ((sym_type >> 4) & 0x3) == 2
                results.append((idx, value, sec_num, is_func, name))
        idx += 1 + num_aux
    return results


def iter_coff_objects_from_file(path: Path) -> Iterator[bytes]:
    """Yield raw COFF .obj byte blobs from either a .obj file or an ar/.lib archive."""
    data = path.read_bytes()
    if data.startswith(b"!<arch>\n"):
        pos = 8
        total = len(data)
        while pos + 60 <= total:
            hdr = data[pos : pos + 60]
            pos += 60
            name_field = hdr[:16].decode("ascii", errors="replace").strip()
            size_str = hdr[48:58].decode("ascii", errors="replace").strip()
            try:
                member_size = int(size_str)
            except ValueError:
                break
            member = data[pos : pos + member_size]
            pos += member_size
            if pos % 2 == 1:
                pos += 1
            # Skip archive symbol tables ('/', '/SYM64/', '//').
            if name_field in ("/", "//", "/SYM64/"):
                continue
            yield member
    else:
        yield data


def format_dumpbin_symbols_for_files(paths: Iterable[Path]) -> str:
    """Emit MSVC `dumpbin /nologo /symbols` compatible output for PostgreSQL's msvc_gendef.pl."""
    out_lines: list[str] = ["COFF SYMBOL TABLE\n"]
    for path in paths:
        for obj_blob in iter_coff_objects_from_file(path):
            for idx, value, sec_num, is_func, name in extract_coff_symbols_for_dumpbin(
                obj_blob
            ):
                sym_type = "notype ()" if is_func else "notype   "
                out_lines.append(
                    f"{idx:03X} {value:08X} SECT{sec_num:X}  {sym_type} External     | {name}\n"
                )
    return "".join(out_lines)


def _render_windows_rc_wrapper(
    *,
    clang_cl: str,
    llvm_rc: str,
    target_triple: str,
    include_dirs: list[Path],
    manifest_file: Path,
) -> str:
    inc_json = json.dumps([str(p) for p in include_dirs])
    return f"""#!/usr/bin/env python3
import os
import subprocess
import sys
import tempfile
from pathlib import Path

CLANG_CL = {clang_cl!r}
LLVM_RC = {llvm_rc!r}
TARGET_TRIPLE = {target_triple!r}
XWIN_INCLUDES = {inc_json}
UTF8_MANIFEST = {str(manifest_file.resolve())!r}


def main(argv: list[str]) -> int:
    if not argv or any(a in ("/?", "-?", "-h", "--help", "--version", "-v") for a in argv):
        proc = subprocess.run([LLVM_RC, "/?"], check=False)
        return 0 if proc.returncode in (0, 1) else proc.returncode

    includes: list[str] = []
    defines: list[str] = []
    out_file: str | None = None
    in_file: str | None = None
    i = 0
    while i < len(argv):
        arg = argv[i]
        low = arg.lower()
        if low in ("/nologo", "-nologo"):
            i += 1
        elif low in ("/fo", "-fo") and i + 1 < len(argv):
            out_file = argv[i + 1]
            i += 2
        elif low.startswith(("/fo", "-fo")) and len(arg) > 3:
            out_file = arg[3:]
            i += 1
        elif low in ("/i", "-i") and i + 1 < len(argv):
            includes.append(argv[i + 1])
            i += 2
        elif low.startswith(("/i", "-i")) and len(arg) > 2:
            includes.append(arg[2:])
            i += 1
        elif low in ("/d", "-d") and i + 1 < len(argv):
            defines.append(argv[i + 1])
            i += 2
        elif low.startswith(("/d", "-d")) and len(arg) > 2:
            defines.append(arg[2:])
            i += 1
        elif low in ("/c", "-c", "/l", "-l") and i + 1 < len(argv):
            i += 2
        elif Path(arg).exists():
            in_file = arg
            i += 1
        elif arg.startswith(("/", "-")):
            # Ignore other harmless rc.exe flags (e.g. /r, /v, /c65001).
            i += 1
        else:
            in_file = arg
            i += 1

    if not in_file:
        print("rc wrapper: missing input .rc file", file=sys.stderr)
        return 2
    in_path = Path(in_file).resolve()
    if out_file is None:
        out_file = str(in_path.with_suffix(".res"))

    raw_rc = in_path.read_text(encoding="utf-8", errors="replace")
    is_exe_ver_rc = "VS_VERSION_INFO" in raw_rc and "VFT_APP" in raw_rc and "VFT_DLL" not in raw_rc

    pp_cmd = [
        CLANG_CL,
        f"--target={{TARGET_TRIPLE}}",
        "/nologo",
        "/TC",
        "/E",
        "/EP",
        "/DRC_INVOKED",
    ]
    for d in includes:
        pp_cmd.extend(["/I", d])
    for d in XWIN_INCLUDES:
        pp_cmd.extend(["/imsvc", d])
    for df in defines:
        pp_cmd.append(f"/D{{df}}")
    pp_cmd.append(str(in_path))

    pp_proc = subprocess.run(pp_cmd, capture_output=True, text=True, check=False)
    if pp_proc.returncode != 0:
        sys.stderr.write(pp_proc.stderr)
        return pp_proc.returncode

    pp_text = pp_proc.stdout
    if is_exe_ver_rc and UTF8_MANIFEST and Path(UTF8_MANIFEST).is_file():
        manifest_posix = Path(UTF8_MANIFEST).resolve().as_posix()
        pp_text += f'\\n1 24 "{{manifest_posix}}"\\n'

    with tempfile.NamedTemporaryFile("w", suffix=".rc", delete=False, encoding="utf-8") as tf:
        tf.write(pp_text)
        pp_path = Path(tf.name)

    try:
        rc_cmd = [LLVM_RC, "/NOLOGO", "/I", str(in_path.parent)]
        for d in includes:
            rc_cmd.extend(["/I", d])
        for d in XWIN_INCLUDES:
            rc_cmd.extend(["/I", d])
        rc_cmd.extend(["/FO", out_file, str(pp_path)])
        rc_proc = subprocess.run(rc_cmd, check=False)
        return rc_proc.returncode
    finally:
        if pp_path.exists():
            pp_path.unlink()


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
"""


def _render_windows_dumpbin_wrapper() -> str:
    # Standalone script importing build.py's pure-Python COFF/ar symbol extractor.
    build_py_dir = str(Path(__file__).resolve().parent)
    return f"""#!/usr/bin/env python3
import sys
from pathlib import Path

sys.path.insert(0, {build_py_dir!r})
from build import format_dumpbin_symbols_for_files


def main(argv: list[str]) -> int:
    out_file: Path | None = None
    inputs: list[Path] = []
    for arg in argv:
        low = arg.lower()
        if low.startswith("/out:") or low.startswith("-out:"):
            out_file = Path(arg.split(":", 1)[1])
        elif Path(arg).exists():
            inputs.append(Path(arg))
        elif arg.startswith(("/", "-")):
            continue
        else:
            inputs.append(Path(arg))
    text = format_dumpbin_symbols_for_files(inputs)
    if out_file is not None:
        out_file.parent.mkdir(parents=True, exist_ok=True)
        out_file.write_text(text, encoding="utf-8")
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
"""


def _write_case_normalized_lib_dir(
    work_dir: Path, target: str, lib_dirs: list[Path]
) -> Path:
    """Create lowercase .lib symlinks for xwin libraries so case-sensitive Linux
    Meson `cc.find_library('ws2_32')` finds `WS2_32.Lib` / `ws2_32.lib`."""
    alias_dir = (work_dir / f"win-lib-aliases-{target}").resolve()
    alias_dir.mkdir(parents=True, exist_ok=True)
    for src_dir in lib_dirs:
        if not src_dir.is_dir():
            continue
        for entry in sorted(src_dir.iterdir()):
            if not entry.is_file() and not entry.is_symlink():
                continue
            low_name = entry.name.lower()
            if not low_name.endswith(".lib"):
                continue
            link_path = alias_dir / low_name
            if link_path.exists() or link_path.is_symlink():
                continue
            link_path.symlink_to(entry)
    return alias_dir


def generate_windows_xwin_files(
    *,
    work_dir: Path,
    target: str,
    pg_version: str,
    xwin_dir: Path,
) -> tuple[Path, Path, Path]:
    """Generate Meson cross-file and helper shims (rc, dumpbin, pkg-config) for clang-cl + xwin.

    Returns (cross_file, tools_dir, manifest_file).
    """
    if target == "windows-x86_64":
        cpu_family, triple, machine = "x86_64", "x86_64-pc-windows-msvc", "x64"
    elif target == "windows-aarch64":
        cpu_family, triple, machine = "aarch64", "aarch64-pc-windows-msvc", "arm64"
    else:
        raise ValueError(f"xwin cross build is only valid for Windows targets, got {target!r}")

    xwin_root = resolve_xwin_root(xwin_dir)
    include_dirs, lib_dirs = get_xwin_include_and_lib_dirs(xwin_root, target)
    alias_lib_dir = _write_case_normalized_lib_dir(work_dir, target, lib_dirs)
    all_lib_dirs = [*lib_dirs, alias_lib_dir]
    tools_dir = (work_dir / f"win-tools-{target}").resolve()
    tools_dir.mkdir(parents=True, exist_ok=True)
    tools = find_windows_cross_tools(tools_dir)

    manifest_file = (work_dir / f"pg18-utf8-{target}.manifest").resolve()
    manifest_file.write_text(render_windows_utf8_manifest(pg_version), encoding="utf-8")

    rc_wrapper = _write_executable_script(
        tools_dir / "rc",
        _render_windows_rc_wrapper(
            clang_cl=tools["clang_cl"],
            llvm_rc=tools["llvm_rc"],
            target_triple=triple,
            include_dirs=include_dirs,
            manifest_file=manifest_file,
        ),
    )
    _write_executable_script(tools_dir / "dumpbin", _render_windows_dumpbin_wrapper())

    # Wrap clang-cl using the exact basename `clang-cl` (Meson's compiler detector
    # inspects the executable name to distinguish `clang-cl` from GNU `clang`), so:
    # 1. Bare invocations (e.g. Ninja's `clang-cl /showIncludes /nologo /c incdetect.c`,
    #    which omits cross-file c_args) still receive `--target=<triple>` and xwin
    #    `/imsvc` system include paths.
    # 2. Meson's `cc.links()` / `cc.has_function()` probes invoke `clang-cl` to
    #    both compile and link in one shot, and `clang-cl` defaults to `link.exe`
    #    unless `-fuse-ld=<lld-link>` is explicitly passed! Passing `-fuse-ld=...`
    #    here (harmlessly ignored during `/c` compile-only invocations with
    #    `-Wno-unused-command-line-argument`) makes every `cc.links()` probe
    #    (such as `__cpuid`, `strnlen`, `inet_pton`, etc.) succeed accurately.
    imsvc_flags = " ".join(f"/imsvc {shlex.quote(str(inc))}" for inc in include_dirs)
    clang_cl_wrapper_path = tools_dir / "clang-cl"
    if clang_cl_wrapper_path.is_symlink():
        clang_cl_wrapper_path.unlink()
    clang_cl_wrapper = _write_executable_script(
        clang_cl_wrapper_path,
        f"""#!/bin/sh
exec {shlex.quote(tools['clang_cl'])} --target={shlex.quote(triple)} -fuse-ld=lld -Wno-unused-command-line-argument {imsvc_flags} "$@"
""",
    )

    # Wrap lld-link to drop MSVC link.exe-only `/NOEXP` and `/NOIMPLIB` switches
    # that PostgreSQL adds under `cc.get_id() in ['msvc', 'clang-cl']` (lld-link
    # 18 does not recognize `/NOEXP` and treats it as an input filename).
    # Keep the exact basename `lld-link` so Meson recognizes it as `lld-link`
    # and `-fuse-ld=lld` in PATH picks up this wrapper if needed.
    lld_link_wrapper = _write_executable_script(
        tools_dir / "lld-link",
        f"""#!/usr/bin/env python3
import os, sys
filtered = [
    a for a in sys.argv[1:]
    if a.lower() not in ("/noexp", "-noexp", "/noimplib", "-noimplib")
]
os.execv({tools['lld_link']!r}, [{tools['lld_link']!r}, *filtered])
""",
    )

    empty_pc_dir = (work_dir / f"win-pkgconfig-{target}").resolve()
    empty_pc_dir.mkdir(parents=True, exist_ok=True)
    real_pkg_config = shutil.which("pkg-config") or "pkg-config"
    pc_wrapper = _write_executable_script(
        tools_dir / "pkg-config",
        f"""#!/bin/sh
export PKG_CONFIG_LIBDIR={shlex.quote(str(empty_pc_dir))}
unset PKG_CONFIG_SYSROOT_DIR
exec {shlex.quote(real_pkg_config)} "$@"
""",
    )

    c_args = [f"--target={triple}", "/MD"]
    for inc in include_dirs:
        c_args.extend(["/imsvc", str(inc)])

    c_link_args = [f"/machine:{machine}", "/MANIFEST:NO"]
    for lib in all_lib_dirs:
        c_link_args.append(f"/libpath:{lib}")
    # Windows system import libraries commonly implicitly linked by MSVC or PG win32 code.
    c_link_args.extend(["advapi32.lib", "shell32.lib", "user32.lib"])

    # Use os.path.abspath (not Path.resolve) for clang-cl so a symlink named
    # `clang-cl -> /usr/lib/llvm-18/bin/clang` keeps its `clang-cl` argv[0]
    # and does NOT silently collapse to `clang`.
    clang_cl_abs = os.path.abspath(str(clang_cl_wrapper))
    lld_link_abs = os.path.abspath(str(lld_link_wrapper))
    lines = [
        "[binaries]",
        f"c = {_meson_quote(clang_cl_abs)}",
        f"cpp = {_meson_quote(clang_cl_abs)}",
        f"ar = {_meson_quote(tools['llvm_lib'])}",
        f"c_ld = {_meson_quote(lld_link_abs)}",
        f"cpp_ld = {_meson_quote(lld_link_abs)}",
        f"rc = {_meson_quote(str(rc_wrapper.resolve()))}",
        f"windres = {_meson_quote(str(rc_wrapper.resolve()))}",
        f"pkg-config = {_meson_quote(str(pc_wrapper.resolve()))}",
        "",
        "[built-in options]",
        f"c_args = {_meson_str_list(c_args)}",
        f"c_link_args = {_meson_str_list(c_link_args)}",
        "",
        "[host_machine]",
        "system = 'windows'",
        f"cpu_family = {_meson_quote(cpu_family)}",
        f"cpu = {_meson_quote(cpu_family)}",
        "endian = 'little'",
        "",
    ]

    cross_file = work_dir / f"{target}-xwin.ini"
    cross_file.parent.mkdir(parents=True, exist_ok=True)
    cross_file.write_text("\n".join(lines), encoding="utf-8")
    return cross_file, tools_dir, manifest_file


def patch_windows_clang_cl_text(rel_path: str, original_text: str) -> str:
    """Apply minimal PG 18 compatibility fixes for clang-cl & Windows ARM64 MSVC builds."""
    text = original_text
    if rel_path in (
        "meson.build",
        "src/backend/meson.build",
        "src/bin/pgevent/meson.build",
    ):
        text = text.replace(
            "cc.get_id() == 'msvc'", "cc.get_id() in ['msvc', 'clang-cl']"
        )
        text = text.replace(
            "cc.get_id() != 'msvc'", "cc.get_id() not in ['msvc', 'clang-cl']"
        )
        if rel_path == "meson.build":
            # On Linux cross-compiling with clang-cl + xwin, Meson's
            # VisualStudioLikeCompiler.find_library() ignores /libpath: in
            # c_link_args unless `dirs: postgres_lib_d` is supplied.
            text = text.replace(
                "os_deps += cc.find_library('ws2_32', required: true)",
                "os_deps += cc.find_library('ws2_32', dirs: postgres_lib_d, required: true)",
            )
            text = text.replace(
                "secur32_dep = cc.find_library('secur32', required: true)",
                "secur32_dep = cc.find_library('secur32', dirs: postgres_lib_d, required: true)",
            )
            # Clang 18's resource-dir <tgmath.h> uses GNU `_Complex`, which conflicts with
            # MSVC UCRT's struct-based `_Dcomplex` in <complex.h>. PostgreSQL itself never
            # includes <tgmath.h> or <complex.h> anywhere in src/ or contrib/.
            text = text.replace(
                "#include <complex.h>\n#include <tgmath.h>\n",
                "/* clang-cl + MSVC UCRT: skip <complex.h>/<tgmath.h> in C99 probe */\n",
            )
            # lld-link 18 does not recognize MSVC link.exe's `/NOEXP` or `/NOIMPLIB`
            # (treating `/NOEXP` as an input filename).
            text = text.replace("  ldflags += '/NOEXP'\n", "  # lld-link compat: omit /NOEXP\n")
            text = text.replace("  ldflags_mod += '/NOIMPLIB'\n", "  # lld-link compat: omit /NOIMPLIB\n")
            # clang-cl ships both GCC-style <cpuid.h> (macro __cpuid with 5 args) and
            # MSVC-style <intrin.h> (void __cpuid(int[4], int)). PostgreSQL's
            # pg_bitutils.h unconditionally includes <intrin.h> when _MSC_VER is set,
            # so force clang-cl onto the MSVC <intrin.h> __cpuid/__cpuidex path.
            text = text.replace(
                "if cc.links('''\n    #include <cpuid.h>",
                "if cc.get_id() != 'clang-cl' and cc.links('''\n    #include <cpuid.h>",
            )
    elif rel_path == "src/port/meson.build":
        text = text.replace(
            "cc.get_id() == 'msvc'", "cc.get_id() in ['msvc', 'clang-cl']"
        )
        text = text.replace(
            "(cc.get_id() != 'msvc' or cc.version().version_compare('<14.0'))",
            "(cc.get_id() not in ['msvc', 'clang-cl'] or (cc.get_id() == 'msvc' and cc.version().version_compare('<14.0')))",
        )
    elif rel_path == "src/tools/msvc_gendef.pl":
        text = text.replace(
            'unless ($arch eq "x86_64");',
            'unless ($arch eq "x86_64" || $arch eq "aarch64");',
        )
        text = text.replace(
            "unless ($arch eq 'x86' || $arch eq 'x86_64');",
            "unless ($arch eq 'x86' || $arch eq 'x86_64' || $arch eq 'aarch64');",
        )
    elif rel_path == "src/include/storage/s_lock.h":
        old_block = """#if defined(_WIN64)
static __forceinline void
spin_delay(void)
{
\t_mm_pause();
}"""
        new_block = """#if defined(_M_ARM64)
static __forceinline void
spin_delay(void)
{
\t__yield();
}
#elif defined(_WIN64)
static __forceinline void
spin_delay(void)
{
\t_mm_pause();
}"""
        if old_block in text:
            text = text.replace(old_block, new_block, 1)
    elif rel_path == "src/include/c.h":
        # clang-cl defines _MSC_VER while using a C99-conforming preprocessor;
        # MSVC's legacy non-conforming EXPAND((...)) workaround breaks VA_ARGS_NARGS.
        text = text.replace(
            "#ifdef _MSC_VER\n#define EXPAND(args) args\n#define VA_ARGS_NARGS(...) \\",
            "#if defined(_MSC_VER) && !defined(__clang__)\n#define EXPAND(args) args\n#define VA_ARGS_NARGS(...) \\",
            1,
        )
    return text


WINDOWS_CLANG_CL_COMPAT_FILES: tuple[str, ...] = (
    "meson.build",
    "src/port/meson.build",
    "src/backend/meson.build",
    "src/bin/pgevent/meson.build",
    "src/tools/msvc_gendef.pl",
    "src/include/storage/s_lock.h",
    "src/include/c.h",
)


@contextlib.contextmanager
def scoped_windows_clang_cl_compat(source_dir: Path, enabled: bool) -> Iterator[None]:
    """Temporarily patch PG 18 Meson/MSVC files for clang-cl & Win ARM64 cross builds."""
    if not enabled:
        yield
        return
    backups: list[tuple[Path, str]] = []
    try:
        for rel in WINDOWS_CLANG_CL_COMPAT_FILES:
            p = source_dir / rel
            if not p.is_file():
                continue
            orig = p.read_text(encoding="utf-8")
            patched = patch_windows_clang_cl_text(rel, orig)
            if patched != orig:
                backups.append((p, orig))
                p.write_text(patched, encoding="utf-8")
        yield
    finally:
        for p, orig in backups:
            p.write_text(orig, encoding="utf-8")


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
    darwin_sysroot: Path | None = None,
    zic_bin: str | None = None,
    windows_cross_clang_cl: bool = False,
    extra_lib_dirs: Iterable[Path] = (),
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
    utf8_manifest_embedded_via_rc = False

    if target.startswith("linux-"):
        meson_args.extend(["-Dstrip=true", "-Drpath=false"])
        if cross_file is None:
            env_overrides["CFLAGS"] = "-O2"
    elif target.startswith("macos-"):
        arch = "arm64" if target == "macos-aarch64" else "x86_64"
        # Avoid stripping exported postgres symbols needed by MH_BUNDLE extension loading.
        meson_args.extend(["-Dstrip=false" if cross_file is not None else "-Dstrip=true", "-Drpath=false"])
        env_overrides["MACOSX_DEPLOYMENT_TARGET"] = MACOS_DEPLOYMENT_TARGET
        if darwin_sysroot is not None:
            meson_args.append(f"-Ddarwin_sysroot={darwin_sysroot}")
        if cross_file is None:
            arch_flags = f"-O2 -mmacosx-version-min={MACOS_DEPLOYMENT_TARGET} -arch {arch}"
            env_overrides["CFLAGS"] = arch_flags
            env_overrides["LDFLAGS"] = (
                f"-mmacosx-version-min={MACOS_DEPLOYMENT_TARGET} -arch {arch} "
                "-Wl,-headerpad_max_install_names"
            )
    elif target.startswith("windows-"):
        # Windows MSVC / clang-cl: Ninja backend + UTF-8 manifest + app-local VCRuntime.
        meson_args.extend(["--backend=ninja", "-Drpath=false"])
        requires_utf8_manifest = True
        requires_vc_redist = True
        utf8_manifest_embedded_via_rc = windows_cross_clang_cl

    if lz4_prefix is not None:
        meson_args.extend(
            [
                f"--pkg-config-path={lz4_prefix / 'lib' / 'pkgconfig'}",
                f"--cmake-prefix-path={lz4_prefix}",
            ]
        )

    if cross_file is not None:
        meson_args.extend(["--cross-file", str(cross_file)])
        if zic_bin and not any(a.startswith("-DZIC=") for a in extra_list):
            meson_args.append(f"-DZIC={zic_bin}")

    lib_dir_list = [str(p) for p in extra_lib_dirs if p]
    if lib_dir_list:
        meson_args.append(f"-Dextra_lib_dirs={','.join(lib_dir_list)}")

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
        windows_cross_clang_cl=windows_cross_clang_cl,
        utf8_manifest_embedded_via_rc=utf8_manifest_embedded_via_rc,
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


def pg_official_sha256_url(version: str) -> str:
    """Return the authoritative official HTTPS URL for PostgreSQL's .sha256 file.

    Third-party mirrors (e.g. mirrors.aliyun.com or PG_SOURCE_BASE_URL) are NEVER
    trusted to supply the expected digest; mirrors only accelerate tarball fetches
    verified against either a pinned --sha256 or this official upstream digest.
    """
    ver = validate_version(version, label="pg_version")
    return _validate_https_url(PG_FTP_TEMPLATE.format(version=ver) + ".sha256")


def pg_source_candidate_urls(
    version: str,
    *,
    base_url_override: str | None = None,
) -> list[str]:
    """Return ordered HTTPS download URLs for the PostgreSQL source tarball.

    Every downloaded tarball is strictly verified against the pinned/official
    SHA-256 digest, so mirrors are purely a transport acceleration/fallback.
    """
    ver = validate_version(version, label="pg_version")
    urls: list[str] = []
    override = (
        base_url_override
        if base_url_override is not None
        else os.environ.get("PG_SOURCE_BASE_URL", "")
    ).strip()
    if override:
        base = _validate_https_url(override).rstrip("/")
        urls.append(_validate_https_url(f"{base}/v{ver}/postgresql-{ver}.tar.bz2"))
    for template in PG_SOURCE_URL_TEMPLATES:
        candidate = _validate_https_url(template.format(version=ver))
        if candidate not in urls:
            urls.append(candidate)
    return urls


def _download_with_fallback(
    urls: Iterable[str],
    dest: Path,
    *,
    min_speed_bps: int = 16384,
    speed_time_s: int = 15,
    connect_timeout_s: int = 15,
    retries: int = 2,
) -> str:
    """Download a file from the first healthy HTTPS candidate URL into `dest` atomically."""
    raw_urls = [u for u in urls if u]
    if not raw_urls:
        raise ValueError("At least one download URL is required.")
    # Validate all candidate URLs up front before issuing any network request.
    url_list = [_validate_https_url(u) for u in raw_urls]
    dest.parent.mkdir(parents=True, exist_ok=True)
    part = dest.with_name(dest.name + ".part")
    curl = shutil.which("curl")
    last_err: Exception | None = None

    for idx, url in enumerate(url_list, start=1):
        if part.exists():
            part.unlink()
        print(
            f"Downloading [{idx}/{len(url_list)}] {url} -> {dest}",
            flush=True,
        )
        try:
            if curl:
                cmd = [
                    curl,
                    "-fsSL",
                    "--proto",
                    "=https",
                    "--proto-redir",
                    "=https",
                    "--no-progress-meter",
                    "--connect-timeout",
                    str(connect_timeout_s),
                    "--retry",
                    str(retries),
                    "--retry-all-errors",
                ]
                if min_speed_bps > 0 and speed_time_s > 0:
                    cmd.extend(
                        [
                            "--speed-limit",
                            str(min_speed_bps),
                            "--speed-time",
                            str(speed_time_s),
                        ]
                    )
                cmd.extend([url, "-o", str(part)])
                subprocess.run(cmd, check=True)
            else:
                with urllib.request.urlopen(url, timeout=connect_timeout_s) as resp:
                    final_url = resp.geturl()
                    if final_url:
                        _validate_https_url(final_url)
                    with part.open("wb") as out_f:
                        shutil.copyfileobj(resp, out_f, length=1024 * 64)
            part.replace(dest)
            return url
        except Exception as exc:
            last_err = exc
            if part.exists():
                part.unlink()
            print(
                f"Download failed from {url}: {exc}",
                file=sys.stderr,
                flush=True,
            )

    assert last_err is not None
    raise last_err


def download_and_verify_source(
    *,
    version: str,
    work_dir: Path,
    expected_sha256: str | None = None,
    extract: bool = True,
) -> Path:
    ver = validate_version(version, label="pg_version")
    work_dir.mkdir(parents=True, exist_ok=True)
    tarball = work_dir / f"postgresql-{ver}.tar.bz2"
    sha_file = work_dir / f"postgresql-{ver}.tar.bz2.sha256"

    # Resolve the authoritative SHA-256 digest BEFORE trusting any mirror tarball.
    if expected_sha256 is None:
        if not sha_file.is_file():
            _download_with_fallback(
                [pg_official_sha256_url(ver)],
                sha_file,
                min_speed_bps=0,
            )
        expected_sha256 = parse_sha256_text(sha_file.read_text(encoding="utf-8"))
    expected_digest = _validate_sha256_hex(expected_sha256, label="PostgreSQL SHA-256")

    if not tarball.is_file():
        _download_with_fallback(
            pg_source_candidate_urls(ver),
            tarball,
        )

    actual = sha256_file(tarball)
    if actual != expected_digest:
        raise SystemExit(
            f"SHA-256 mismatch for {tarball}: expected {expected_digest}, got {actual}"
        )
    print(f"Verified SHA-256 ({actual}) for {tarball.name}", flush=True)

    source_dir = work_dir / f"postgresql-{ver}"
    if extract and not source_dir.is_dir():
        print(f"Extracting {tarball} -> {work_dir}", flush=True)
        with tarfile.open(tarball, "r:bz2") as tf:
            tf.extractall(work_dir, filter="data")
    return source_dir


def download_and_verify_lz4_source(
    *,
    version: str,
    work_dir: Path,
    expected_sha256: str,
    extract: bool = True,
) -> Path:
    """Download and SHA-256 verify official upstream LZ4 source tarball (BSD-2-Clause)."""
    ver = validate_version(version, label="lz4_version")
    expected_digest = _validate_sha256_hex(expected_sha256, label="LZ4 SHA-256")
    work_dir.mkdir(parents=True, exist_ok=True)
    tarball = work_dir / f"lz4-{ver}.tar.gz"
    url = _validate_https_url(LZ4_RELEASE_TEMPLATE.format(version=ver))

    if not tarball.is_file():
        _download_with_fallback(
            [url],
            tarball,
            retries=4,
        )

    actual = sha256_file(tarball)
    if actual != expected_digest:
        raise SystemExit(
            f"SHA-256 mismatch for {tarball}: expected {expected_digest}, got {actual}"
        )
    print(f"Verified SHA-256 ({actual}) for {tarball.name}", flush=True)

    source_dir = work_dir / f"lz4-{ver}"
    if extract and not source_dir.is_dir():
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
    xwin_dir: Path | None = None,
    darwin_sysroot: Path | None = None,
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
    cross_bins = parse_cross_file_binaries(cross_file) if cross_file else {}
    if target.startswith("windows-"):
        if xwin_dir is not None or cross_file is not None:
            cl_bin = cross_bins.get("c") or _find_first_tool(
                ("clang-cl", "clang-cl-20", "clang-cl-19", "clang-cl-18")
            )
            lib_bin = cross_bins.get("ar") or _find_first_tool(
                ("llvm-lib", "llvm-lib-20", "llvm-lib-19", "llvm-lib-18")
            )
            if not cl_bin or not lib_bin:
                raise SystemExit(
                    "clang-cl and llvm-lib must be available to cross-compile static liblz4 for Windows."
                )
            triple = (
                "x86_64-pc-windows-msvc"
                if target == "windows-x86_64"
                else "aarch64-pc-windows-msvc"
            )
            extra_cl_flags: list[str] = [f"--target={triple}"]
            if xwin_dir is not None:
                xwin_root = resolve_xwin_root(xwin_dir)
                include_dirs, _ = get_xwin_include_and_lib_dirs(xwin_root, target)
                for inc in include_dirs:
                    extra_cl_flags.extend(["/imsvc", str(inc)])
        else:
            cl_bin = shutil.which("cl.exe") or shutil.which("cl")
            lib_bin = shutil.which("lib.exe") or shutil.which("lib")
            if not cl_bin or not lib_bin:
                raise SystemExit(
                    "MSVC cl.exe and lib.exe must be in PATH to build static liblz4 on Windows."
                )
            extra_cl_flags = []

        objs: list[Path] = []
        for src in sources:
            obj = obj_dir / f"{src.stem}.obj"
            cmd = [
                cl_bin,
                *extra_cl_flags,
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
            cflags.append(f"-mmacosx-version-min={MACOS_DEPLOYMENT_TARGET}")
            if darwin_sysroot is not None:
                cflags.extend(["-isysroot", str(darwin_sysroot)])
            if cross_file is None:
                cflags.extend(["-arch", arch])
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
    ver = validate_version(pg_version, label="pg_version")
    parts = ver.split(".")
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
    extra_path_dirs: Iterable[Path] = (),
    extra_env: dict[str, str] | None = None,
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
    if extra_env:
        env.update(extra_env)
    path_prefix = [str(p) for p in extra_path_dirs if p]
    if path_prefix:
        env["PATH"] = os.pathsep.join([*path_prefix, env.get("PATH", "")])

    with scoped_contrib_meson_filter(source_dir, plan.contrib_extensions), scoped_windows_clang_cl_compat(
        source_dir, enabled=plan.windows_cross_clang_cl
    ):
        setup_cmd = [meson_bin, *plan.meson_args]
        print("+", " ".join(shlex.quote(c) for c in setup_cmd), flush=True)
        proc = subprocess.run(setup_cmd, env=env, check=False)
        if proc.returncode != 0:
            meson_log = build_dir / "meson-logs" / "meson-log.txt"
            if meson_log.is_file():
                lines = meson_log.read_text(encoding="utf-8", errors="replace").splitlines()
                print("=== tail of meson-log.txt ===", flush=True)
                print("\n".join(lines[-80:]), flush=True)
            raise subprocess.CalledProcessError(proc.returncode, setup_cmd)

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
        if plan.utf8_manifest_embedded_via_rc:
            print(
                "UTF-8 + longPathAware manifest embedded via rc resource compilation for Windows executables.",
                flush=True,
            )
        else:
            patched = embed_windows_utf8_manifests(installed_root, plan.pg_version)
            print(
                f"Embedded UTF-8 manifest into {len(patched)} Windows executables.",
                flush=True,
            )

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
    parser.add_argument(
        "--osxcross-dir",
        type=Path,
        default=None,
        help="Path to osxcross target directory (e.g. /opt/osxcross/target) for Linux->macOS cross builds.",
    )
    parser.add_argument(
        "--xwin-dir",
        type=Path,
        default=None,
        help="Path to xwin MSVC CRT/SDK cache directory (e.g. /usr/local/xwin) for Linux->Windows clang-cl cross builds.",
    )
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
    parser.add_argument(
        "--fetch-sources-only",
        action="store_true",
        help="Download and SHA-256 verify PostgreSQL (and static LZ4) tarballs into --work-dir without extracting or building.",
    )
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--print-plan-json", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    args.version = validate_version(args.version, label="pg_version")
    args.lz4_version = validate_version(args.lz4_version, label="lz4_version")
    work_dir = args.work_dir.resolve()

    if args.fetch_sources_only:
        expected_sha = args.sha256
        if expected_sha is None and args.version == DEFAULT_PG_VERSION:
            expected_sha = DEFAULT_PG_SHA256
        download_and_verify_source(
            version=args.version,
            work_dir=work_dir,
            expected_sha256=expected_sha,
            extract=False,
        )
        if args.lz4_mode == "static":
            lz4_sha = args.lz4_sha256
            if lz4_sha is None and args.lz4_version == DEFAULT_LZ4_VERSION:
                lz4_sha = DEFAULT_LZ4_SHA256
            if lz4_sha is None:
                raise SystemExit(
                    f"--lz4-sha256 is required when specifying custom --lz4-version {args.lz4_version!r}."
                )
            download_and_verify_lz4_source(
                version=args.lz4_version,
                work_dir=work_dir,
                expected_sha256=lz4_sha,
                extract=False,
            )
        return 0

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

    cross_file = args.cross_file
    darwin_sysroot: Path | None = None
    extra_path_dirs: list[Path] = []
    windows_cross_clang_cl = False

    if args.osxcross_dir is not None:
        if not args.target.startswith("macos-"):
            raise SystemExit("--osxcross-dir can only be used with macos-* targets.")
        osxcross_dir = args.osxcross_dir.resolve(strict=True)
        extra_path_dirs.append(osxcross_dir / "bin")
        generated_cross, darwin_sysroot = generate_macos_osxcross_files(
            work_dir=work_dir,
            target=args.target,
            osxcross_target_dir=osxcross_dir,
        )
        if cross_file is None:
            cross_file = generated_cross

    extra_env: dict[str, str] = {}
    extra_lib_dirs: list[Path] = []
    if args.xwin_dir is not None:
        if not args.target.startswith("windows-"):
            raise SystemExit("--xwin-dir can only be used with windows-* targets.")
        xwin_dir = args.xwin_dir.resolve(strict=True)
        generated_cross, win_tools_dir, _ = generate_windows_xwin_files(
            work_dir=work_dir,
            target=args.target,
            pg_version=args.version,
            xwin_dir=xwin_dir,
        )
        extra_path_dirs.append(win_tools_dir)
        xwin_root = resolve_xwin_root(xwin_dir)
        xwin_inc, xwin_lib = get_xwin_include_and_lib_dirs(xwin_root, args.target)
        alias_lib_dir = (work_dir / f"win-lib-aliases-{args.target}").resolve()
        extra_lib_dirs.extend([alias_lib_dir, *xwin_lib])
        # Expose xwin lib/include paths via LIB / INCLUDE / LIBRARY_PATH so
        # Meson's VisualStudioLikeCompiler.find_library() discovers ws2_32/secur32 on Linux.
        extra_env["LIB"] = os.pathsep.join(str(p) for p in extra_lib_dirs)
        extra_env["INCLUDE"] = os.pathsep.join(str(p) for p in xwin_inc)
        extra_env["LIBRARY_PATH"] = os.pathsep.join(str(p) for p in extra_lib_dirs)
        windows_cross_clang_cl = True
        if cross_file is None:
            cross_file = generated_cross

    zic_bin = find_native_zic() if cross_file is not None else None

    plan = build_plan_for_target(
        target=args.target,
        pg_version=args.version,
        source_dir=source_dir,
        build_dir=build_dir,
        prefix=args.prefix,
        cross_file=cross_file,
        zlib_mode=args.zlib,
        lz4_mode=args.lz4_mode,
        lz4_version=args.lz4_version,
        lz4_prefix=lz4_prefix,
        darwin_sysroot=darwin_sysroot,
        zic_bin=zic_bin,
        windows_cross_clang_cl=windows_cross_clang_cl,
        extra_lib_dirs=extra_lib_dirs,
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
            cross_file=cross_file,
            xwin_dir=args.xwin_dir,
            darwin_sysroot=darwin_sysroot,
        )

    installed_root = run_build(
        plan,
        source_dir=source_dir,
        build_dir=build_dir,
        stage_dir=stage_dir,
        jobs=args.jobs,
        embed_utf8_manifest=not args.skip_utf8_manifest,
        extra_path_dirs=extra_path_dirs,
        extra_env=extra_env,
    )
    print(f"PostgreSQL {args.version} staged at: {installed_root}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
