#!/usr/bin/env python3
"""Native binary license & dependency gate for Stravia PostgreSQL 18 Sidecar.

Scans all ELF, Mach-O, and PE binaries/shared libraries in a staged sidecar
directory and enforces:
  1. Zero forbidden/GPL/heavy dependencies (readline, iconv, gdbm, db-5,
     systemd, pam, krb5, gssapi, llvm, python, perl, tcl, icu, stdc++,
     libxml, libxslt, libcurl, ldap, liburing, libnuma, selinux, ncurses, etc.).
  2. Strict per-platform allowlist (only OS baseline libraries, verified
     permissive liblz4 [BSD-2-Clause], and self-bundled app-local libs).
  3. Strict official contrib module allowlist (only pg_stat_statements,
     btree_gin, btree_gist, pg_trgm, pg_prewarm alongside core plpgsql /
     dict_snowball / utf8_and_*).
  4. No build-host absolute RPATH/RUNPATH or Mach-O install-name leaks.
  5. macOS Mach-O deployment target <= 11.0 (blocks macOS 15.0 regressions).
  6. Windows PE machine architecture consistency (enforces x64_libs == 0 on ARM64).

Includes built-in pure-Python binary parsers for ELF, Mach-O, and PE so the
gate works identically on Linux/macOS/Windows CI runners and in offline unit tests,
with optional cross-check via readelf/otool when available.
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import re
import struct
import subprocess
import shutil
import sys
from dataclasses import asdict, dataclass, field
from pathlib import Path

# Substring / regex deny patterns (case-insensitive against basename or full path).
FORBIDDEN_PATTERNS: tuple[tuple[str, str], ...] = (
    (r"readline|libhistory", "GPL-3.0 GNU Readline"),
    (r"(?:^|/|lib)iconv", "LGPL/GPL GNU libiconv"),
    (r"gdbm", "GPL-3.0 GNU dbm"),
    (r"(?:^|/|lib)db-5|libdb-\d", "AGPL-3.0 Berkeley DB"),
    (r"systemd", "Linux host-coupled libsystemd"),
    (r"(?:^|/|lib)pam(?:\.|-|$)", "Host-coupled PAM"),
    (r"krb5|gssapi|k5crypto|com_err", "Kerberos / GSSAPI"),
    (r"llvm|libclang", "Heavy LLVM JIT runtime"),
    (r"libpython|python\d", "Embedded Python runtime"),
    (r"libperl", "Embedded Perl runtime"),
    (r"libtcl", "Embedded Tcl runtime"),
    (r"(?:^|/|lib)icu(?:uc|i18n|data|io|tu)?", "Heavy ICU runtime (use PG 18 builtin C.UTF-8)"),
    (r"libstdc\+\+|libc\+\+\.", "C++ standard library runtime"),
    (r"libxml2|libxslt", "XML/XSLT library"),
    (r"libcurl", "libcurl / OAuth client library"),
    (r"libldap|liblber|libsasl", "LDAP / SASL"),
    (r"liburing", "Host-coupled liburing"),
    (r"libnuma", "Host-coupled libnuma"),
    (r"libselinux", "Host-coupled SELinux"),
    (r"libintl|libgettext", "GNU gettext/libintl"),
    (r"libedit|ncurses|libtinfo", "Interactive terminal editing library"),
)

OPENSSL_PATTERN = (r"libssl|libcrypto", "OpenSSL (disabled for local loopback/AF_UNIX sidecar)")

ALLOWED_CONTRIB_EXTENSIONS = frozenset(
    {
        "pg_stat_statements",
        "btree_gin",
        "btree_gist",
        "pg_trgm",
        "pg_prewarm",
    }
)

ALLOWED_PKGLIB_BASE_MODULES = frozenset({"plpgsql", "dict_snowball"}) | ALLOWED_CONTRIB_EXTENSIONS

ALLOWED_EXTENSION_CONTROLS = frozenset({"plpgsql"}) | ALLOWED_CONTRIB_EXTENSIONS

# Audited SPDX component license baseline for Stravia PG 18 sidecar.
SPDX_COMPONENT_LICENSES: dict[str, str] = {
    "postgresql": "PostgreSQL",
    "pg_stat_statements": "PostgreSQL",
    "btree_gin": "PostgreSQL",
    "btree_gist": "PostgreSQL",
    "pg_trgm": "PostgreSQL",
    "pg_prewarm": "PostgreSQL",
    "liblz4": "BSD-2-Clause",
    "zlib": "Zlib",
    "vcruntime": "LicenseRef-Microsoft-VC-Redist",
}

PE_MACHINE_NAMES: dict[int, str] = {
    0x8664: "amd64",
    0xAA64: "arm64",
    0x014C: "x86",
}

MACHO_CPUTYPE_NAMES: dict[int, str] = {
    0x0100000C: "arm64",
    0x01000007: "x86_64",
    0x00000007: "x86",
}

LINUX_SYSTEM_ALLOWLIST = frozenset(
    {
        "libc.so.6",
        "libm.so.6",
        "libpthread.so.0",
        "libdl.so.2",
        "librt.so.1",
        "libgcc_s.so.1",
        "libz.so.1",
        "liblz4.so.1",  # BSD-2-Clause (preferred static; permitted dynamic if non-leaking)
        "ld-linux-x86-64.so.2",
        "ld-linux-aarch64.so.1",
    }
)

MACOS_SYSTEM_ALLOWLIST = frozenset(
    {
        "/usr/lib/libsystem.b.dylib",
        "/usr/lib/libz.1.dylib",
    }
)

WINDOWS_SYSTEM_ALLOWLIST_GLOBS = (
    "kernel32.dll",
    "advapi32.dll",
    "ws2_32.dll",
    "secur32.dll",
    "shell32.dll",
    "user32.dll",
    "crypt32.dll",
    "bcrypt.dll",
    "netapi32.dll",
    "shfolder.dll",
    "ole32.dll",
    "rpcrt4.dll",
    "psapi.dll",
    "iphlpapi.dll",
    "ucrtbase.dll",
    "api-ms-win-*.dll",
    "ext-ms-win-*.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
)

FORBIDDEN_PATH_PREFIXES = (
    "/nix/store/",
    "/home/",
    "/Users/",
    "/tmp/",
    "/opt/homebrew/",
    "/usr/local/",
    "/build/",
)


@dataclass
class BinaryInspectResult:
    path: str
    fmt: str  # "elf" | "macho" | "pe"
    needed: list[str] = field(default_factory=list)
    rpaths: list[str] = field(default_factory=list)
    macos_minos: tuple[int, int, int] | None = None
    macho_arch: str | None = None
    pe_machine: str | None = None
    has_utf8_manifest: bool | None = None


@dataclass
class Violation:
    file: str
    kind: str
    detail: str


def _cstr(buf: bytes, offset: int) -> str:
    if offset < 0 or offset >= len(buf):
        return ""
    end = buf.find(b"\x00", offset)
    if end == -1:
        end = len(buf)
    return buf[offset:end].decode("utf-8", errors="replace")


# ---------------------------------------------------------------------------
# Pure-Python ELF parser (ELF32/ELF64, LE/BE)
# ---------------------------------------------------------------------------
def parse_elf(data: bytes) -> tuple[list[str], list[str]]:
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise ValueError("Not an ELF binary")
    ei_class = data[4]  # 1=32-bit, 2=64-bit
    ei_data = data[5]  # 1=LE, 2=BE
    endian = "<" if ei_data == 1 else ">"

    if ei_class == 2:
        e_shoff, = struct.unpack_from(f"{endian}Q", data, 40)
        e_shentsize, e_shnum = struct.unpack_from(f"{endian}HH", data, 58)
        sh_fmt = f"{endian}IIQQQQIIQQ"
        dyn_fmt = f"{endian}qQ"
        dyn_size = 16
    elif ei_class == 1:
        e_shoff, = struct.unpack_from(f"{endian}I", data, 32)
        e_shentsize, e_shnum = struct.unpack_from(f"{endian}HH", data, 46)
        sh_fmt = f"{endian}IIIIIIIIII"
        dyn_fmt = f"{endian}iI"
        dyn_size = 8
    else:
        raise ValueError(f"Unsupported ELF class {ei_class}")

    SHT_DYNAMIC = 6
    DT_NULL = 0
    DT_NEEDED = 1
    DT_RPATH = 15
    DT_RUNPATH = 29

    sections = []
    for idx in range(e_shnum):
        off = e_shoff + idx * e_shentsize
        if off + struct.calcsize(sh_fmt) > len(data):
            break
        fields = struct.unpack_from(sh_fmt, data, off)
        sections.append(fields)

    needed: list[str] = []
    rpaths: list[str] = []

    for sec in sections:
        sh_type = sec[1]
        if sh_type != SHT_DYNAMIC:
            continue
        sh_offset = sec[4]
        sh_size = sec[5]
        sh_link = sec[6]
        if sh_link >= len(sections):
            continue
        strtab_sec = sections[sh_link]
        strtab_off = strtab_sec[4]
        strtab_size = strtab_sec[5]
        strtab = data[strtab_off : strtab_off + strtab_size]

        pos = sh_offset
        end = min(sh_offset + sh_size, len(data))
        while pos + dyn_size <= end:
            d_tag, d_val = struct.unpack_from(dyn_fmt, data, pos)
            pos += dyn_size
            if d_tag == DT_NULL:
                break
            if d_tag == DT_NEEDED:
                needed.append(_cstr(strtab, d_val))
            elif d_tag in (DT_RPATH, DT_RUNPATH):
                val = _cstr(strtab, d_val)
                if val:
                    rpaths.extend(p for p in val.split(":") if p)
    return needed, rpaths


def inspect_elf(path: Path, data: bytes) -> BinaryInspectResult:
    needed, rpaths = parse_elf(data)
    # Cross-check with readelf when available (handles unusual stripped-section ELFs).
    if not needed and shutil.which("readelf"):
        proc = subprocess.run(
            ["readelf", "-d", str(path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0:
            for line in proc.stdout.splitlines():
                m_need = re.search(r"\(NEEDED\).*\[(.+?)\]", line)
                if m_need:
                    needed.append(m_need.group(1))
                m_rp = re.search(r"\((?:RUNPATH|RPATH)\).*\[(.+?)\]", line)
                if m_rp:
                    rpaths.extend(p for p in m_rp.group(1).split(":") if p)
    return BinaryInspectResult(path=str(path), fmt="elf", needed=needed, rpaths=rpaths)


# ---------------------------------------------------------------------------
# Pure-Python Mach-O parser (64-bit, 32-bit, Fat/Universal)
# ---------------------------------------------------------------------------
MH_MAGIC = 0xFEEDFACE
MH_CIGAM = 0xCEFAEDFE
MH_MAGIC_64 = 0xFEEDFACF
MH_CIGAM_64 = 0xCFFAEDFE
FAT_MAGIC = 0xCAFEBABE
FAT_CIGAM = 0xBEBAFECA

LC_LOAD_DYLIB = 0xC
LC_LOAD_WEAK_DYLIB = 0x80000018
LC_REEXPORT_DYLIB = 0x8000001F
LC_RPATH = 0x8000001C
LC_VERSION_MIN_MACOSX = 0x24
LC_BUILD_VERSION = 0x32


def _decode_macho_version(packed: int) -> tuple[int, int, int]:
    return ((packed >> 16) & 0xFFFF, (packed >> 8) & 0xFF, packed & 0xFF)


def _parse_macho_slice(
    data: bytes, offset: int
) -> tuple[list[str], list[str], tuple[int, int, int] | None, str | None]:
    magic_be, = struct.unpack_from(">I", data, offset)
    magic_le, = struct.unpack_from("<I", data, offset)

    if magic_le == MH_MAGIC_64:
        endian, hdr_size = "<", 32
    elif magic_be == MH_MAGIC_64:
        endian, hdr_size = ">", 32
    elif magic_le == MH_MAGIC:
        endian, hdr_size = "<", 28
    elif magic_be == MH_MAGIC:
        endian, hdr_size = ">", 28
    else:
        raise ValueError("Unsupported Mach-O slice magic")

    _, cputype, _, _, ncmds, sizeofcmds = struct.unpack_from(f"{endian}IIIIII", data, offset)
    arch = MACHO_CPUTYPE_NAMES.get(cputype, f"0x{cputype:08x}")
    pos = offset + hdr_size
    end = min(pos + sizeofcmds, len(data))

    needed: list[str] = []
    rpaths: list[str] = []
    minos: tuple[int, int, int] | None = None

    for _ in range(ncmds):
        if pos + 8 > end:
            break
        cmd, cmdsize = struct.unpack_from(f"{endian}II", data, pos)
        if cmdsize < 8 or pos + cmdsize > len(data):
            break
        if cmd in (LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB) and cmdsize >= 24:
            name_off, = struct.unpack_from(f"{endian}I", data, pos + 8)
            dep = _cstr(data[pos : pos + cmdsize], name_off)
            if dep:
                needed.append(dep)
        elif cmd == LC_RPATH and cmdsize >= 12:
            path_off, = struct.unpack_from(f"{endian}I", data, pos + 8)
            rp = _cstr(data[pos : pos + cmdsize], path_off)
            if rp:
                rpaths.append(rp)
        elif cmd == LC_BUILD_VERSION and cmdsize >= 24:
            platform, minos_raw = struct.unpack_from(f"{endian}II", data, pos + 8)
            if platform == 1:  # PLATFORM_MACOS
                ver = _decode_macho_version(minos_raw)
                if minos is None or ver > minos:
                    minos = ver
        elif cmd == LC_VERSION_MIN_MACOSX and cmdsize >= 16:
            minos_raw, = struct.unpack_from(f"{endian}I", data, pos + 8)
            ver = _decode_macho_version(minos_raw)
            if minos is None or ver > minos:
                minos = ver
        pos += cmdsize
    return needed, rpaths, minos, arch


def parse_macho_info(
    data: bytes,
) -> tuple[list[str], list[str], tuple[int, int, int] | None, str | None]:
    if len(data) < 32:
        raise ValueError("Truncated Mach-O")
    magic_be, = struct.unpack_from(">I", data, 0)
    if magic_be == FAT_MAGIC:
        nfat, = struct.unpack_from(">I", data, 4)
        all_needed: list[str] = []
        all_rpaths: list[str] = []
        arches: list[str] = []
        max_minos: tuple[int, int, int] | None = None
        for idx in range(nfat):
            arch_off = 8 + idx * 20
            _, _, slice_off, _, _ = struct.unpack_from(">IIIII", data, arch_off)
            n, r, m, a = _parse_macho_slice(data, slice_off)
            all_needed.extend(n)
            all_rpaths.extend(r)
            if a and a not in arches:
                arches.append(a)
            if m is not None and (max_minos is None or m > max_minos):
                max_minos = m
        arch_str = "+".join(arches) if arches else None
        return list(dict.fromkeys(all_needed)), list(dict.fromkeys(all_rpaths)), max_minos, arch_str
    return _parse_macho_slice(data, 0)


def parse_macho(data: bytes) -> tuple[list[str], list[str], tuple[int, int, int] | None]:
    needed, rpaths, minos, _ = parse_macho_info(data)
    return needed, rpaths, minos


# ---------------------------------------------------------------------------
# Pure-Python PE32/PE32+ Import Table & Machine parser
# ---------------------------------------------------------------------------
def parse_pe_info(data: bytes) -> tuple[list[str], str]:
    if len(data) < 64 or data[:2] != b"MZ":
        raise ValueError("Not a PE binary")
    pe_off, = struct.unpack_from("<I", data, 0x3C)
    if pe_off + 24 > len(data) or data[pe_off : pe_off + 4] != b"PE\x00\x00":
        raise ValueError("Invalid PE header")
    machine, num_sections, _, _, _, opt_hdr_size, _ = struct.unpack_from(
        "<HHIIIHH", data, pe_off + 4
    )
    machine_name = PE_MACHINE_NAMES.get(machine, f"0x{machine:04x}")
    opt_off = pe_off + 24
    if opt_off + opt_hdr_size > len(data):
        raise ValueError("Truncated PE optional header")
    magic, = struct.unpack_from("<H", data, opt_off)
    if magic == 0x20B:  # PE32+
        dd_off = opt_off + 112
    elif magic == 0x10B:  # PE32
        dd_off = opt_off + 96
    else:
        raise ValueError(f"Unsupported PE optional magic: {magic:#x}")

    if dd_off + 16 > len(data):
        return [], machine_name
    # DataDirectory[1] = Import Table
    import_rva, import_size = struct.unpack_from("<II", data, dd_off + 8)
    if import_rva == 0 or import_size == 0:
        return [], machine_name

    sec_off = opt_off + opt_hdr_size
    sections: list[tuple[int, int, int, int]] = []
    for idx in range(num_sections):
        off = sec_off + idx * 40
        if off + 40 > len(data):
            break
        vsize, vaddr, raw_size, raw_ptr = struct.unpack_from("<IIII", data, off + 8)
        sections.append((vaddr, max(vsize, raw_size), raw_ptr, raw_size))

    def rva_to_off(rva: int) -> int | None:
        for vaddr, span, raw_ptr, raw_size in sections:
            if vaddr <= rva < vaddr + span:
                delta = rva - vaddr
                if delta < raw_size:
                    return raw_ptr + delta
        return None

    desc_off = rva_to_off(import_rva)
    if desc_off is None:
        return [], machine_name

    dlls: list[str] = []
    pos = desc_off
    while pos + 20 <= len(data):
        orig_first, ts, fwd, name_rva, first_thunk = struct.unpack_from("<IIIII", data, pos)
        pos += 20
        if orig_first == 0 and ts == 0 and fwd == 0 and name_rva == 0 and first_thunk == 0:
            break
        if name_rva != 0:
            noff = rva_to_off(name_rva)
            if noff is not None:
                dll = _cstr(data, noff)
                if dll:
                    dlls.append(dll)
    return dlls, machine_name


def parse_pe(data: bytes) -> list[str]:
    dlls, _ = parse_pe_info(data)
    return dlls


def _pe_has_utf8_manifest(data: bytes) -> bool:
    return b"activeCodePage" in data and b"UTF-8" in data


def inspect_pe(path: Path, data: bytes) -> BinaryInspectResult:
    needed, pe_machine = parse_pe_info(data)
    # Cross-check PE DLL imports with llvm-objdump -p when available on Linux/macOS CI.
    objdump = shutil.which("llvm-objdump")
    if objdump:
        proc = subprocess.run(
            [objdump, "-p", str(path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0:
            seen_lower = {d.lower() for d in needed}
            for line in proc.stdout.splitlines():
                m_dll = re.search(r"DLL Name:\s*(\S+)", line)
                if m_dll:
                    dll = m_dll.group(1).strip()
                    if dll and dll.lower() not in seen_lower:
                        needed.append(dll)
                        seen_lower.add(dll.lower())
    has_manifest = _pe_has_utf8_manifest(data) if path.suffix.lower() == ".exe" else None
    return BinaryInspectResult(
        path=str(path),
        fmt="pe",
        needed=needed,
        pe_machine=pe_machine,
        has_utf8_manifest=has_manifest,
    )


def detect_binary_format(data: bytes) -> str | None:
    if len(data) >= 4 and data[:4] == b"\x7fELF":
        return "elf"
    if len(data) >= 4:
        be, = struct.unpack_from(">I", data, 0)
        le, = struct.unpack_from("<I", data, 0)
        if be in (MH_MAGIC, MH_MAGIC_64, FAT_MAGIC) or le in (MH_MAGIC, MH_MAGIC_64):
            # Disambiguate Java class files (also 0xCAFEBABE): FAT_MAGIC nfat_arch is small (< 32).
            if be == FAT_MAGIC and len(data) >= 8:
                nfat, = struct.unpack_from(">I", data, 4)
                if nfat == 0 or nfat > 32:
                    return None
            return "macho"
    if len(data) >= 64 and data[:2] == b"MZ":
        pe_off, = struct.unpack_from("<I", data, 0x3C)
        if pe_off + 4 <= len(data) and data[pe_off : pe_off + 4] == b"PE\x00\x00":
            return "pe"
    return None


def inspect_binary(path: Path) -> BinaryInspectResult | None:
    if not path.is_file() or path.is_symlink():
        return None
    data = path.read_bytes()
    fmt = detect_binary_format(data)
    if fmt is None:
        return None
    if fmt == "elf":
        return inspect_elf(path, data)
    if fmt == "macho":
        needed, rpaths, minos, arch = parse_macho_info(data)
        return BinaryInspectResult(
            path=str(path),
            fmt="macho",
            needed=needed,
            rpaths=rpaths,
            macos_minos=minos,
            macho_arch=arch,
        )
    if fmt == "pe":
        return inspect_pe(path, data)
    return None


def _matches_forbidden(dep: str, *, allow_openssl: bool) -> str | None:
    patterns = list(FORBIDDEN_PATTERNS)
    if not allow_openssl:
        patterns.append(OPENSSL_PATTERN)
    lower = dep.lower()
    base = Path(dep).name.lower()
    for regex, reason in patterns:
        if re.search(regex, base) or re.search(regex, lower):
            return reason
    return None


def _is_allowlisted(
    dep: str,
    fmt: str,
    bundled_names: set[str],
) -> bool:
    base = Path(dep).name.lower()
    if fmt == "elf":
        if base in bundled_names:
            return True
        return base in LINUX_SYSTEM_ALLOWLIST
    if fmt == "macho":
        lower = dep.lower()
        if lower in MACOS_SYSTEM_ALLOWLIST:
            return True
        if lower.startswith(("@loader_path/", "@rpath/", "@executable_path/")):
            return base in bundled_names
        return False
    if fmt == "pe":
        if base in bundled_names:
            return True
        return any(fnmatch.fnmatch(base, pat) for pat in WINDOWS_SYSTEM_ALLOWLIST_GLOBS)
    return False


def _is_allowed_pkglib_module(filename: str) -> bool:
    low = filename.lower()
    stem = low
    for ext in (".so", ".dylib", ".dll"):
        if stem.endswith(ext):
            stem = stem[: -len(ext)]
            break
    if stem in ALLOWED_PKGLIB_BASE_MODULES:
        return True
    if stem.startswith("utf8_and_"):
        return True
    return False


def scan_directory(
    root: Path,
    *,
    strict_allowlist: bool = True,
    allow_openssl: bool = False,
    max_macos_minos: tuple[int, int, int] = (11, 0, 0),
    allow_rpath_prefixes: tuple[str, ...] = (),
    expected_pe_machine: str | None = None,
    expected_macho_arch: str | None = None,
    require_windows_utf8_manifest: bool = False,
) -> tuple[list[BinaryInspectResult], list[Violation]]:
    root = root.resolve(strict=True)
    # Collect all bundled shared library / executable names inside root (e.g. libpq.dll, postgres.exe).
    bundled_names: set[str] = set()
    for cur_root, _, files in os.walk(root):
        for fname in files:
            low = fname.lower()
            if (
                ".so" in low
                or low.endswith(".dylib")
                or low.endswith(".dll")
                or low.endswith(".exe")
            ):
                bundled_names.add(low)

    inspected: list[BinaryInspectResult] = []
    violations: list[Violation] = []
    pe_machines_seen: set[str] = set()

    for cur_root, _, files in os.walk(root):
        cur_rel_dir = Path(cur_root).relative_to(root).as_posix()
        for fname in sorted(files):
            full = Path(cur_root) / fname
            rel = full.relative_to(root).as_posix()

            # Enforce whitelisted PostgreSQL extension controls when present.
            if (
                strict_allowlist
                and cur_rel_dir in ("share/postgresql/extension", "share/extension")
                and fname.endswith(".control")
            ):
                ext_name = fname[: -len(".control")]
                if ext_name not in ALLOWED_EXTENSION_CONTROLS:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="unallowlisted_contrib_extension",
                            detail=(
                                f"Extension {ext_name!r} is not in the whitelisted "
                                f"official contrib set: {sorted(ALLOWED_CONTRIB_EXTENSIONS)}"
                            ),
                        )
                    )

            res = inspect_binary(full)
            if res is None:
                continue
            res.path = rel
            inspected.append(res)

            # Enforce whitelisted server pkglib modules (blocks unapproved contrib modules).
            if strict_allowlist and cur_rel_dir == "lib/postgresql":
                if not _is_allowed_pkglib_module(fname):
                    violations.append(
                        Violation(
                            file=rel,
                            kind="unallowlisted_contrib_module",
                            detail=(
                                f"Module {fname!r} is not in the whitelisted core/contrib "
                                f"module set: {sorted(ALLOWED_PKGLIB_BASE_MODULES)}"
                            ),
                        )
                    )

            for dep in res.needed:
                reason = _matches_forbidden(dep, allow_openssl=allow_openssl)
                if reason is not None:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="forbidden_dependency",
                            detail=f"{dep} ({reason})",
                        )
                    )
                    continue

                if res.fmt == "macho":
                    for bad_prefix in FORBIDDEN_PATH_PREFIXES:
                        if dep.startswith(bad_prefix):
                            violations.append(
                                Violation(
                                    file=rel,
                                    kind="host_path_leak",
                                    detail=f"Mach-O LC_LOAD_DYLIB leaks host path: {dep}",
                                )
                            )

                if strict_allowlist and not _is_allowlisted(dep, res.fmt, bundled_names):
                    violations.append(
                        Violation(
                            file=rel,
                            kind="unallowlisted_dependency",
                            detail=f"{dep} is neither an OS baseline library nor bundled in sidecar",
                        )
                    )

            for rp in res.rpaths:
                if any(rp.startswith(ok) for ok in allow_rpath_prefixes):
                    continue
                for bad_prefix in FORBIDDEN_PATH_PREFIXES:
                    if rp.startswith(bad_prefix):
                        violations.append(
                            Violation(
                                file=rel,
                                kind="rpath_host_leak",
                                detail=f"RUNPATH/RPATH leaks build-host absolute path: {rp}",
                            )
                        )

            if res.fmt == "macho" and res.macos_minos is not None:
                if res.macos_minos > max_macos_minos:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="macos_deployment_target_too_high",
                            detail=(
                                f"Mach-O minos {'.'.join(map(str, res.macos_minos))} "
                                f"exceeds max allowed {'.'.join(map(str, max_macos_minos))}"
                            ),
                        )
                    )

            if res.fmt == "macho" and expected_macho_arch is not None:
                if res.macho_arch != expected_macho_arch:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="macho_arch_mismatch",
                            detail=(
                                f"Mach-O arch {res.macho_arch!r} does not match expected "
                                f"{expected_macho_arch!r}"
                            ),
                        )
                    )

            if res.fmt == "pe" and res.pe_machine is not None:
                pe_machines_seen.add(res.pe_machine)
                if expected_pe_machine is not None and res.pe_machine != expected_pe_machine:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="pe_arch_mismatch",
                            detail=(
                                f"PE machine {res.pe_machine!r} does not match expected "
                                f"{expected_pe_machine!r}"
                            ),
                        )
                    )
                if (
                    require_windows_utf8_manifest
                    and fname.lower().endswith(".exe")
                    and not res.has_utf8_manifest
                ):
                    violations.append(
                        Violation(
                            file=rel,
                            kind="missing_utf8_manifest",
                            detail="Windows executable is missing embedded UTF-8 activeCodePage manifest",
                        )
                    )

    if len(pe_machines_seen) > 1 and expected_pe_machine is None:
        violations.append(
            Violation(
                file=".",
                kind="pe_arch_mismatch",
                detail=(
                    f"Mixed Windows PE architectures detected in sidecar bundle: "
                    f"{sorted(pe_machines_seen)}"
                ),
            )
        )

    return inspected, violations


def parse_version_tuple(text: str) -> tuple[int, int, int]:
    parts = [int(p) for p in text.split(".")]
    while len(parts) < 3:
        parts.append(0)
    return (parts[0], parts[1], parts[2])


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Enforce native library license & dependency policy on PG 18 sidecar."
    )
    parser.add_argument("target_dir", type=Path, help="Pruned PG 18 runtime directory to scan.")
    parser.add_argument(
        "--no-strict-allowlist",
        action="store_true",
        help="Only check forbidden deny list and path leaks (skip allowlist enforcement).",
    )
    parser.add_argument(
        "--allow-openssl",
        action="store_true",
        help="Allow libssl/libcrypto dependencies (disabled by default).",
    )
    parser.add_argument(
        "--max-macos-minos",
        default="11.0",
        help="Maximum allowed macOS deployment target (default: 11.0).",
    )
    parser.add_argument(
        "--allow-rpath-prefix",
        action="append",
        default=[],
        help="Optional RPATH prefix exempted from host-leak check.",
    )
    parser.add_argument(
        "--expected-pe-machine",
        choices=["amd64", "arm64", "x86"],
        default=None,
        help="Require all Windows PE binaries to match the given machine architecture (e.g. arm64 enforces x64_libs == 0).",
    )
    parser.add_argument(
        "--expected-macho-arch",
        choices=["arm64", "x86_64"],
        default=None,
        help="Require all macOS Mach-O binaries to match the given CPU architecture.",
    )
    parser.add_argument(
        "--require-windows-utf8-manifest",
        action="store_true",
        help="Require every Windows .exe in the sidecar bundle to embed the UTF-8 activeCodePage manifest.",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON report.")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    inspected, violations = scan_directory(
        args.target_dir,
        strict_allowlist=not args.no_strict_allowlist,
        allow_openssl=args.allow_openssl,
        max_macos_minos=parse_version_tuple(args.max_macos_minos),
        allow_rpath_prefixes=tuple(args.allow_rpath_prefix),
        expected_pe_machine=args.expected_pe_machine,
        expected_macho_arch=args.expected_macho_arch,
        require_windows_utf8_manifest=args.require_windows_utf8_manifest,
    )

    unique_deps = sorted({dep for item in inspected for dep in item.needed})

    if args.json:
        payload = {
            "target_dir": str(args.target_dir),
            "binaries_scanned": len(inspected),
            "unique_dependencies": unique_deps,
            "allowed_contrib_extensions": sorted(ALLOWED_CONTRIB_EXTENSIONS),
            "spdx_component_licenses": SPDX_COMPONENT_LICENSES,
            "passed": len(violations) == 0,
            "violations": [asdict(v) for v in violations],
            "binaries": [asdict(b) for b in inspected],
        }
        print(json.dumps(payload, indent=2, ensure_ascii=False))
    else:
        print(
            f"Scanned {len(inspected)} native binaries under {args.target_dir} "
            f"({len(unique_deps)} unique dependencies): {', '.join(unique_deps)}"
        )
        if violations:
            print(f"FAILED: {len(violations)} license/dependency violation(s):", file=sys.stderr)
            for v in violations:
                print(f"  [{v.kind}] {v.file}: {v.detail}", file=sys.stderr)
        else:
            print("PASSED: 0 license/dependency violations.")

    if not inspected:
        print("ERROR: No native binaries found to scan.", file=sys.stderr)
        return 2
    return 0 if not violations else 1


if __name__ == "__main__":
    raise SystemExit(main())
