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
import xml.etree.ElementTree as ET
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

ALLOWED_BIN_EXECUTABLES = frozenset(
    {
        "postgres",
        "initdb",
        "pg_ctl",
        "pg_isready",
        "pg_dump",
        "pg_restore",
        "pg_checksums",
        "psql",
    }
)

LINUX_SYSTEM_ALLOWLIST = frozenset(
    {
        "libc.so.6",
        "libm.so.6",
        "libpthread.so.0",
        "libdl.so.2",
        "librt.so.1",
        "libgcc_s.so.1",
        "libz.so.1",
        "ld-linux-x86-64.so.2",
        "ld-linux-aarch64.so.1",
    }
)

LINUX_DYNAMIC_LZ4_ALLOWLIST = frozenset({"liblz4.so.1"})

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
# Pure-Python ELF parser (ELF32/ELF64, LE/BE) — fail-closed on truncation
# ---------------------------------------------------------------------------
def parse_elf(data: bytes) -> tuple[list[str], list[str]]:
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise ValueError("Not an ELF binary")
    ei_class = data[4]  # 1=32-bit, 2=64-bit
    ei_data = data[5]  # 1=LE, 2=BE
    if ei_data not in (1, 2):
        raise ValueError(f"Unsupported ELF endianness {ei_data}")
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

    sh_struct_size = struct.calcsize(sh_fmt)
    if e_shnum == 0:
        raise ValueError("ELF binary has no section header table (e_shnum == 0)")
    if e_shentsize < sh_struct_size:
        raise ValueError(
            f"Invalid ELF section header entry size: {e_shentsize} < {sh_struct_size}"
        )
    if e_shoff + e_shnum * e_shentsize > len(data):
        raise ValueError("Truncated ELF section header table")

    SHT_DYNAMIC = 6
    DT_NULL = 0
    DT_NEEDED = 1
    DT_RPATH = 15
    DT_RUNPATH = 29

    sections = []
    for idx in range(e_shnum):
        off = e_shoff + idx * e_shentsize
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
            raise ValueError(
                f"Invalid ELF SHT_DYNAMIC sh_link {sh_link} >= {len(sections)}"
            )
        if sh_offset + sh_size > len(data):
            raise ValueError("Truncated ELF SHT_DYNAMIC section")
        strtab_sec = sections[sh_link]
        strtab_off = strtab_sec[4]
        strtab_size = strtab_sec[5]
        if strtab_off + strtab_size > len(data):
            raise ValueError("Truncated ELF dynamic string table")
        strtab = data[strtab_off : strtab_off + strtab_size]

        pos = sh_offset
        end = sh_offset + sh_size
        while pos + dyn_size <= end:
            d_tag, d_val = struct.unpack_from(dyn_fmt, data, pos)
            pos += dyn_size
            if d_tag == DT_NULL:
                break
            if d_tag in (DT_NEEDED, DT_RPATH, DT_RUNPATH):
                if d_val >= strtab_size:
                    raise ValueError(
                        f"Out-of-bounds ELF dynamic string offset {d_val} >= {strtab_size}"
                    )
                val = _cstr(strtab, d_val)
                if d_tag == DT_NEEDED:
                    needed.append(val)
                elif val:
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
# Pure-Python Mach-O parser (64-bit, 32-bit, Fat/Universal) — fail-closed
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
LC_LAZY_LOAD_DYLIB = 0x20
LC_LOAD_UPWARD_DYLIB = 0x80000023
LC_RPATH = 0x8000001C
LC_VERSION_MIN_MACOSX = 0x24
LC_BUILD_VERSION = 0x32

MACHO_DYLIB_LOAD_CMDS = frozenset(
    {
        LC_LOAD_DYLIB,
        LC_LOAD_WEAK_DYLIB,
        LC_REEXPORT_DYLIB,
        LC_LAZY_LOAD_DYLIB,
        LC_LOAD_UPWARD_DYLIB,
    }
)


def _decode_macho_version(packed: int) -> tuple[int, int, int]:
    return ((packed >> 16) & 0xFFFF, (packed >> 8) & 0xFF, packed & 0xFF)


def _parse_macho_slice(
    data: bytes, offset: int
) -> tuple[list[str], list[str], tuple[int, int, int] | None, str | None]:
    if offset < 0 or offset + 28 > len(data):
        raise ValueError("Truncated Mach-O slice header")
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

    if offset + hdr_size > len(data):
        raise ValueError("Truncated Mach-O header")

    _, cputype, _, _, ncmds, sizeofcmds = struct.unpack_from(f"{endian}IIIIII", data, offset)
    arch = MACHO_CPUTYPE_NAMES.get(cputype, f"0x{cputype:08x}")
    pos = offset + hdr_size
    end = pos + sizeofcmds
    if end > len(data):
        raise ValueError("Truncated Mach-O load command region")

    needed: list[str] = []
    rpaths: list[str] = []
    minos: tuple[int, int, int] | None = None

    for idx in range(ncmds):
        if pos + 8 > end:
            raise ValueError(
                f"Truncated Mach-O load command header at command {idx}/{ncmds}"
            )
        cmd, cmdsize = struct.unpack_from(f"{endian}II", data, pos)
        if cmdsize < 8 or pos + cmdsize > end:
            raise ValueError(
                f"Invalid Mach-O load command size {cmdsize} at command {idx}/{ncmds}"
            )
        if cmd in MACHO_DYLIB_LOAD_CMDS:
            if cmdsize < 24:
                raise ValueError(f"Truncated Mach-O dylib load command (size {cmdsize})")
            name_off, = struct.unpack_from(f"{endian}I", data, pos + 8)
            if name_off < 24 or name_off >= cmdsize:
                raise ValueError(
                    f"Out-of-bounds Mach-O dylib name offset {name_off} (cmdsize {cmdsize})"
                )
            dep = _cstr(data[pos : pos + cmdsize], name_off)
            if dep:
                needed.append(dep)
        elif cmd == LC_RPATH:
            if cmdsize < 12:
                raise ValueError(f"Truncated Mach-O LC_RPATH command (size {cmdsize})")
            path_off, = struct.unpack_from(f"{endian}I", data, pos + 8)
            if path_off < 12 or path_off >= cmdsize:
                raise ValueError(
                    f"Out-of-bounds Mach-O LC_RPATH offset {path_off} (cmdsize {cmdsize})"
                )
            rp = _cstr(data[pos : pos + cmdsize], path_off)
            if rp:
                rpaths.append(rp)
        elif cmd == LC_BUILD_VERSION:
            if cmdsize < 24:
                raise ValueError(f"Truncated Mach-O LC_BUILD_VERSION (size {cmdsize})")
            platform, minos_raw = struct.unpack_from(f"{endian}II", data, pos + 8)
            if platform == 1:  # PLATFORM_MACOS
                ver = _decode_macho_version(minos_raw)
                if minos is None or ver > minos:
                    minos = ver
        elif cmd == LC_VERSION_MIN_MACOSX:
            if cmdsize < 16:
                raise ValueError(
                    f"Truncated Mach-O LC_VERSION_MIN_MACOSX (size {cmdsize})"
                )
            minos_raw, = struct.unpack_from(f"{endian}I", data, pos + 8)
            ver = _decode_macho_version(minos_raw)
            if minos is None or ver > minos:
                minos = ver
        pos += cmdsize
    return needed, rpaths, minos, arch


def parse_macho_info(
    data: bytes,
) -> tuple[list[str], list[str], tuple[int, int, int] | None, str | None]:
    if len(data) < 28:
        raise ValueError("Truncated Mach-O")
    magic_be, = struct.unpack_from(">I", data, 0)
    if magic_be == FAT_MAGIC:
        nfat, = struct.unpack_from(">I", data, 4)
        if nfat == 0 or 8 + nfat * 20 > len(data):
            raise ValueError(f"Truncated Mach-O fat header (nfat={nfat})")
        all_needed: list[str] = []
        all_rpaths: list[str] = []
        arches: list[str] = []
        max_minos: tuple[int, int, int] | None = None
        for idx in range(nfat):
            arch_off = 8 + idx * 20
            _, _, slice_off, slice_size, _ = struct.unpack_from(">IIIII", data, arch_off)
            if slice_off + slice_size > len(data):
                raise ValueError(f"Truncated Mach-O fat slice {idx}")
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
# Pure-Python PE32/PE32+ Import, Delay-Import, Resource & Machine parser
# ---------------------------------------------------------------------------
def _parse_pe_layout(
    data: bytes,
) -> tuple[str, int, int, int, list[tuple[int, int, int, int]]]:
    """Parse common PE headers and return (machine_name, image_base, dd_off, num_dd, sections)."""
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
    if opt_hdr_size < 2 or opt_off + opt_hdr_size > len(data):
        raise ValueError("Truncated PE optional header")
    magic, = struct.unpack_from("<H", data, opt_off)
    if magic == 0x20B:  # PE32+
        min_opt = 112
        dd_off = opt_off + 112
        image_base_fmt = "<Q"
        image_base_off = opt_off + 24
    elif magic == 0x10B:  # PE32
        min_opt = 96
        dd_off = opt_off + 96
        image_base_fmt = "<I"
        image_base_off = opt_off + 28
    else:
        raise ValueError(f"Unsupported PE optional magic: {magic:#x}")

    if opt_hdr_size < min_opt:
        raise ValueError(f"Truncated PE optional header: {opt_hdr_size} < {min_opt}")
    image_base, = struct.unpack_from(image_base_fmt, data, image_base_off)
    num_dd, = struct.unpack_from("<I", data, dd_off - 4)
    max_possible_dd = (opt_off + opt_hdr_size - dd_off) // 8
    if num_dd > max_possible_dd:
        raise ValueError(
            f"Truncated PE data directories: NumberOfRvaAndSizes={num_dd} exceeds optional header capacity {max_possible_dd}"
        )

    sec_off = opt_off + opt_hdr_size
    if sec_off + num_sections * 40 > len(data):
        raise ValueError("Truncated PE section header table")
    sections: list[tuple[int, int, int, int]] = []
    for idx in range(num_sections):
        off = sec_off + idx * 40
        vsize, vaddr, raw_size, raw_ptr = struct.unpack_from("<IIII", data, off + 8)
        sections.append((vaddr, max(vsize, raw_size), raw_ptr, raw_size))
    return machine_name, image_base, dd_off, num_dd, sections


def _pe_rva_to_off(sections: list[tuple[int, int, int, int]], rva: int) -> int | None:
    for vaddr, span, raw_ptr, raw_size in sections:
        if vaddr <= rva < vaddr + span:
            delta = rva - vaddr
            if delta < raw_size:
                return raw_ptr + delta
    return None


def parse_pe_info(data: bytes) -> tuple[list[str], str]:
    machine_name, image_base, dd_off, num_dd, sections = _parse_pe_layout(data)
    dlls: list[str] = []
    seen_lower: set[str] = set()

    def _record_dll(dll: str) -> None:
        if dll and dll.lower() not in seen_lower:
            dlls.append(dll)
            seen_lower.add(dll.lower())

    # DataDirectory[1] = Import Table
    if num_dd > 1:
        import_rva, import_size = struct.unpack_from("<II", data, dd_off + 1 * 8)
        if import_rva != 0 and import_size != 0:
            desc_off = _pe_rva_to_off(sections, import_rva)
            if desc_off is None:
                raise ValueError(f"Unmapped PE Import Table RVA 0x{import_rva:x}")
            pos = desc_off
            terminated = False
            while pos + 20 <= len(data):
                orig_first, ts, fwd, name_rva, first_thunk = struct.unpack_from(
                    "<IIIII", data, pos
                )
                pos += 20
                if (
                    orig_first == 0
                    and ts == 0
                    and fwd == 0
                    and name_rva == 0
                    and first_thunk == 0
                ):
                    terminated = True
                    break
                if name_rva != 0:
                    noff = _pe_rva_to_off(sections, name_rva)
                    if noff is None:
                        raise ValueError(
                            f"Unmapped PE Import DLL name RVA 0x{name_rva:x}"
                        )
                    _record_dll(_cstr(data, noff))
            if not terminated:
                raise ValueError("Truncated/unterminated PE Import Table")

    # DataDirectory[13] = Delay Import Descriptor Table
    if num_dd > 13:
        delay_rva, delay_size = struct.unpack_from("<II", data, dd_off + 13 * 8)
        if delay_rva != 0 and delay_size != 0:
            desc_off = _pe_rva_to_off(sections, delay_rva)
            if desc_off is None:
                raise ValueError(f"Unmapped PE Delay Import Table RVA 0x{delay_rva:x}")
            pos = desc_off
            terminated = False
            while pos + 32 <= len(data):
                fields = struct.unpack_from("<IIIIIIII", data, pos)
                pos += 32
                if all(f == 0 for f in fields):
                    terminated = True
                    break
                gr_attrs, rva_dll_name = fields[0], fields[1]
                if rva_dll_name != 0:
                    name_rva = (
                        rva_dll_name
                        if (gr_attrs & 1)
                        else rva_dll_name - image_base
                    )
                    if name_rva < 0:
                        raise ValueError(
                            f"Invalid PE Delay Import DLL name address 0x{rva_dll_name:x}"
                        )
                    noff = _pe_rva_to_off(sections, name_rva)
                    if noff is None:
                        raise ValueError(
                            f"Unmapped PE Delay Import DLL name RVA 0x{name_rva:x}"
                        )
                    _record_dll(_cstr(data, noff))
            if not terminated:
                raise ValueError("Truncated/unterminated PE Delay Import Table")

    return dlls, machine_name


def parse_pe(data: bytes) -> list[str]:
    dlls, _ = parse_pe_info(data)
    return dlls


def _extract_pe_rt_manifests(data: bytes) -> list[bytes]:
    """Extract RT_MANIFEST (Type=24, ID=1) XML payloads from PE .rsrc Resource Table."""
    _, _, dd_off, num_dd, sections = _parse_pe_layout(data)
    if num_dd <= 2:
        return []
    rsrc_rva, rsrc_size = struct.unpack_from("<II", data, dd_off + 2 * 8)
    if rsrc_rva == 0 or rsrc_size == 0:
        return []
    rsrc_base = _pe_rva_to_off(sections, rsrc_rva)
    if rsrc_base is None:
        raise ValueError(f"Unmapped PE Resource Table RVA 0x{rsrc_rva:x}")

    def _read_dir_entries(rel_off: int) -> list[tuple[int, int]]:
        off = rsrc_base + rel_off
        if off < rsrc_base or off + 16 > len(data):
            raise ValueError("Truncated PE IMAGE_RESOURCE_DIRECTORY")
        _, _, _, _, n_named, n_id = struct.unpack_from("<IIHHHH", data, off)
        total = n_named + n_id
        entries_off = off + 16
        if entries_off + total * 8 > len(data):
            raise ValueError("Truncated PE IMAGE_RESOURCE_DIRECTORY entries")
        entries: list[tuple[int, int]] = []
        for idx in range(total):
            name_or_id, data_off = struct.unpack_from(
                "<II", data, entries_off + idx * 8
            )
            entries.append((name_or_id, data_off))
        return entries

    RT_MANIFEST = 24
    MANIFEST_ID = 1
    manifests: list[bytes] = []

    for type_id, type_off in _read_dir_entries(0):
        # High bit set in name_or_id indicates string name rather than integer ID.
        if (type_id & 0x80000000) or type_id != RT_MANIFEST:
            continue
        if not (type_off & 0x80000000):
            continue
        for res_id, res_off in _read_dir_entries(type_off & 0x7FFFFFFF):
            if (res_id & 0x80000000) or res_id != MANIFEST_ID:
                continue
            if not (res_off & 0x80000000):
                continue
            for _, leaf_off in _read_dir_entries(res_off & 0x7FFFFFFF):
                if leaf_off & 0x80000000:
                    continue
                data_entry_off = rsrc_base + leaf_off
                if data_entry_off + 16 > len(data):
                    raise ValueError("Truncated PE IMAGE_RESOURCE_DATA_ENTRY")
                data_rva, data_size, _, _ = struct.unpack_from(
                    "<IIII", data, data_entry_off
                )
                payload_off = _pe_rva_to_off(sections, data_rva)
                if payload_off is None or payload_off + data_size > len(data):
                    raise ValueError(
                        f"Unmapped or truncated PE RT_MANIFEST payload RVA 0x{data_rva:x}"
                    )
                manifests.append(data[payload_off : payload_off + data_size])
    return manifests


def _pe_has_utf8_manifest(data: bytes) -> bool:
    """Verify PE .rsrc RT_MANIFEST (Type 24 / ID 1) XML declares UTF-8 activeCodePage and longPathAware=true."""
    try:
        manifests = _extract_pe_rt_manifests(data)
    except ValueError:
        return False
    for raw in manifests:
        try:
            text = raw.decode("utf-8-sig")
            xml_root = ET.fromstring(text)
        except (UnicodeDecodeError, ET.ParseError):
            continue
        has_utf8_cp = False
        has_long_path = False
        for elem in xml_root.iter():
            tag = elem.tag
            val = (elem.text or "").strip()
            if (
                tag == "{http://schemas.microsoft.com/SMI/2019/WindowsSettings}activeCodePage"
                and val.upper() == "UTF-8"
            ):
                has_utf8_cp = True
            elif (
                tag == "{http://schemas.microsoft.com/SMI/2016/WindowsSettings}longPathAware"
                and val.lower() == "true"
            ):
                has_long_path = True
        if has_utf8_cp and has_long_path:
            return True
    return False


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


def _is_valid_rpath(
    rp: str,
    fmt: str,
    allow_rpath_prefixes: tuple[str, ...] = (),
) -> bool:
    """Enforce a strict relative-path allowlist for ELF RUNPATH/RPATH and Mach-O LC_RPATH."""
    if not rp:
        return False
    if any(rp.startswith(ok) for ok in allow_rpath_prefixes):
        return True
    if fmt == "elf":
        return rp in ("$ORIGIN", "${ORIGIN}") or rp.startswith(
            ("$ORIGIN/", "${ORIGIN}/")
        )
    if fmt == "macho":
        return rp in ("@loader_path", "@executable_path") or rp.startswith(
            ("@loader_path/", "@executable_path/")
        )
    return False


def _is_allowed_bundled_runtime_lib(
    filename: str,
    *,
    allow_dynamic_lz4: bool = False,
) -> bool:
    """Return True if filename is an explicitly approved app-local runtime library."""
    low = filename.lower()
    if low in (
        "libpq.so.5",
        "libpq.5.dylib",
        "libpq.dll",
        "libz.so.1",
        "libz.1.dylib",
        "zlib1.dll",
        "vcruntime140.dll",
        "vcruntime140_1.dll",
    ):
        return True
    if re.fullmatch(r"libpq\.so\.5(?:\.\d+)+", low):
        return True
    if re.fullmatch(r"libpq\.5(?:\.\d+)+\.dylib", low):
        return True
    if re.fullmatch(r"libz\.so\.1(?:\.\d+)+", low):
        return True
    if allow_dynamic_lz4:
        if low in ("liblz4.so.1", "liblz4.1.dylib", "liblz4.dylib", "lz4.dll", "liblz4.dll"):
            return True
        if re.fullmatch(r"liblz4\.so\.1(?:\.\d+)+", low):
            return True
        if re.fullmatch(r"liblz4\.\d+(?:\.\d+)*\.dylib", low):
            return True
    return False


def _is_allowed_bin_entry(
    filename: str,
    *,
    allow_dynamic_lz4: bool = False,
) -> bool:
    low = filename.lower()
    stem = low[:-4] if low.endswith(".exe") else low
    if stem in ALLOWED_BIN_EXECUTABLES:
        return True
    return _is_allowed_bundled_runtime_lib(low, allow_dynamic_lz4=allow_dynamic_lz4)


def _is_allowed_lib_entry(
    filename: str,
    *,
    allow_dynamic_lz4: bool = False,
) -> bool:
    return _is_allowed_bundled_runtime_lib(
        filename, allow_dynamic_lz4=allow_dynamic_lz4
    ) or _is_allowed_pkglib_module(filename)


def _is_allowlisted(
    dep: str,
    fmt: str,
    bundled_names: set[str],
    *,
    allow_dynamic_lz4: bool = False,
    rpaths: list[str] = (),
    allow_rpath_prefixes: tuple[str, ...] = (),
) -> bool:
    base = Path(dep).name.lower()
    if fmt == "elf":
        if base in bundled_names:
            return True
        if base in LINUX_SYSTEM_ALLOWLIST:
            return True
        if allow_dynamic_lz4 and base in LINUX_DYNAMIC_LZ4_ALLOWLIST:
            return True
        return False
    if fmt == "macho":
        lower = dep.lower()
        if lower in MACOS_SYSTEM_ALLOWLIST:
            return True
        if lower.startswith(("@loader_path/", "@executable_path/")):
            return base in bundled_names
        if lower.startswith("@rpath/"):
            # Require at least one valid LC_RPATH entry so @rpath cannot resolve to host paths.
            if not rpaths or not all(
                _is_valid_rpath(rp, "macho", allow_rpath_prefixes) for rp in rpaths
            ):
                return False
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
    allow_dynamic_lz4: bool = False,
    max_macos_minos: tuple[int, int, int] = (11, 0, 0),
    allow_rpath_prefixes: tuple[str, ...] = (),
    expected_pe_machine: str | None = None,
    expected_macho_arch: str | None = None,
    require_windows_utf8_manifest: bool = False,
) -> tuple[list[BinaryInspectResult], list[Violation]]:
    root = root.resolve(strict=True)
    # Collect ONLY allowlisted bundled library/executable names (never self-bootstrap arbitrary libs).
    bundled_names: set[str] = set()
    for cur_root, _, files in os.walk(root):
        cur_rel_dir = Path(cur_root).relative_to(root).as_posix()
        for fname in files:
            low = fname.lower()
            if cur_rel_dir == "bin":
                if not strict_allowlist or _is_allowed_bin_entry(
                    low, allow_dynamic_lz4=allow_dynamic_lz4
                ):
                    if low.endswith((".dll", ".exe", ".dylib")) or ".so" in low:
                        bundled_names.add(low)
            elif cur_rel_dir == "lib":
                if not strict_allowlist or _is_allowed_lib_entry(
                    low, allow_dynamic_lz4=allow_dynamic_lz4
                ):
                    if low.endswith((".dll", ".dylib")) or ".so" in low:
                        bundled_names.add(low)
            elif cur_rel_dir == "lib/postgresql":
                if not strict_allowlist or _is_allowed_pkglib_module(low):
                    if low.endswith((".dll", ".dylib")) or ".so" in low:
                        bundled_names.add(low)
            elif not strict_allowlist:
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
    pe_exe_count = 0

    for cur_root, _, files in os.walk(root):
        cur_rel_dir = Path(cur_root).relative_to(root).as_posix()
        for fname in sorted(files):
            full = Path(cur_root) / fname
            rel = full.relative_to(root).as_posix()

            # Validate symlinks before skipping them (block root escape & forbidden/unapproved targets).
            if full.is_symlink():
                raw_target = os.readlink(full)
                resolved = full.resolve(strict=False)
                if not resolved.exists() or not resolved.is_relative_to(root):
                    violations.append(
                        Violation(
                            file=rel,
                            kind="invalid_symlink",
                            detail=(
                                f"Symlink target {raw_target!r} is dangling or escapes package root"
                            ),
                        )
                    )
                    continue
                target_reason = _matches_forbidden(
                    resolved.name, allow_openssl=allow_openssl
                )
                if target_reason is not None:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="forbidden_dependency",
                            detail=f"Symlink points to forbidden library {resolved.name} ({target_reason})",
                        )
                    )
                    continue
                if strict_allowlist:
                    if cur_rel_dir == "lib/postgresql" and (
                        not _is_allowed_pkglib_module(fname)
                        or not _is_allowed_pkglib_module(resolved.name)
                    ):
                        violations.append(
                            Violation(
                                file=rel,
                                kind="unallowlisted_contrib_module",
                                detail=f"Symlink {fname!r} -> {resolved.name!r} is not an allowlisted pkglib module",
                            )
                        )
                    elif cur_rel_dir == "lib" and (
                        not _is_allowed_lib_entry(
                            fname, allow_dynamic_lz4=allow_dynamic_lz4
                        )
                        or not _is_allowed_lib_entry(
                            resolved.name, allow_dynamic_lz4=allow_dynamic_lz4
                        )
                    ):
                        violations.append(
                            Violation(
                                file=rel,
                                kind="unallowlisted_bundled_library",
                                detail=f"Symlink {fname!r} -> {resolved.name!r} is not an allowlisted runtime library",
                            )
                        )
                    elif cur_rel_dir == "bin" and (
                        not _is_allowed_bin_entry(
                            fname, allow_dynamic_lz4=allow_dynamic_lz4
                        )
                        or not _is_allowed_bin_entry(
                            resolved.name, allow_dynamic_lz4=allow_dynamic_lz4
                        )
                    ):
                        violations.append(
                            Violation(
                                file=rel,
                                kind="unallowlisted_bundled_binary",
                                detail=f"Symlink {fname!r} -> {resolved.name!r} is not an allowlisted binary",
                            )
                        )
                continue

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

            try:
                res = inspect_binary(full)
            except ValueError as exc:
                violations.append(
                    Violation(
                        file=rel,
                        kind="binary_parse_error",
                        detail=f"Failed to parse native binary fail-closed: {exc}",
                    )
                )
                continue
            if res is None:
                continue
            res.path = rel
            inspected.append(res)

            # Enforce directory-scoped allowlist for bundled native binaries/libraries.
            if strict_allowlist:
                if cur_rel_dir == "lib/postgresql":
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
                elif cur_rel_dir == "lib":
                    if not _is_allowed_lib_entry(
                        fname, allow_dynamic_lz4=allow_dynamic_lz4
                    ):
                        violations.append(
                            Violation(
                                file=rel,
                                kind="unallowlisted_bundled_library",
                                detail=(
                                    f"Bundled library {fname!r} in lib/ is not in the approved runtime library allowlist"
                                ),
                            )
                        )
                elif cur_rel_dir == "bin":
                    if not _is_allowed_bin_entry(
                        fname, allow_dynamic_lz4=allow_dynamic_lz4
                    ):
                        violations.append(
                            Violation(
                                file=rel,
                                kind="unallowlisted_bundled_binary",
                                detail=(
                                    f"Bundled binary {fname!r} in bin/ is not in the approved executable/runtime allowlist"
                                ),
                            )
                        )
                else:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="unallowlisted_bundled_binary",
                            detail=(
                                f"Native binary found in unexpected directory {cur_rel_dir!r}"
                            ),
                        )
                    )

            # Fail-closed when target format expectations do not match the binary format.
            if expected_macho_arch is not None and res.fmt != "macho":
                violations.append(
                    Violation(
                        file=rel,
                        kind="binary_format_mismatch",
                        detail=(
                            f"Expected Mach-O binary (--expected-macho-arch={expected_macho_arch}), found {res.fmt}"
                        ),
                    )
                )
            if (
                expected_pe_machine is not None or require_windows_utf8_manifest
            ) and res.fmt != "pe":
                violations.append(
                    Violation(
                        file=rel,
                        kind="binary_format_mismatch",
                        detail=f"Expected Windows PE binary, found {res.fmt}",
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
                    if (
                        dep.startswith("/")
                        and dep.lower() not in MACOS_SYSTEM_ALLOWLIST
                    ) or any(dep.startswith(p) for p in FORBIDDEN_PATH_PREFIXES):
                        violations.append(
                            Violation(
                                file=rel,
                                kind="host_path_leak",
                                detail=f"Mach-O LC_LOAD_DYLIB leaks non-system absolute path: {dep}",
                            )
                        )

                if strict_allowlist and not _is_allowlisted(
                    dep,
                    res.fmt,
                    bundled_names,
                    allow_dynamic_lz4=allow_dynamic_lz4,
                    rpaths=res.rpaths,
                    allow_rpath_prefixes=allow_rpath_prefixes,
                ):
                    violations.append(
                        Violation(
                            file=rel,
                            kind="unallowlisted_dependency",
                            detail=f"{dep} is neither an OS baseline library nor an approved bundled library",
                        )
                    )

            for rp in res.rpaths:
                if not _is_valid_rpath(rp, res.fmt, allow_rpath_prefixes):
                    violations.append(
                        Violation(
                            file=rel,
                            kind="rpath_host_leak",
                            detail=(
                                f"RUNPATH/RPATH {rp!r} is not an approved relative path "
                                f"($ORIGIN/... or @loader_path/...)"
                            ),
                        )
                    )

            if res.fmt == "macho":
                if res.macos_minos is None:
                    violations.append(
                        Violation(
                            file=rel,
                            kind="missing_macos_minos",
                            detail=(
                                "Mach-O binary is missing macOS deployment target "
                                "(LC_BUILD_VERSION / LC_VERSION_MIN_MACOSX)"
                            ),
                        )
                    )
                elif res.macos_minos > max_macos_minos:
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

                if expected_macho_arch is not None and res.macho_arch != expected_macho_arch:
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
                if fname.lower().endswith(".exe"):
                    pe_exe_count += 1
                    if require_windows_utf8_manifest and not res.has_utf8_manifest:
                        violations.append(
                            Violation(
                                file=rel,
                                kind="missing_utf8_manifest",
                                detail=(
                                    "Windows executable is missing valid RT_MANIFEST "
                                    "(Type 24 / ID 1) with UTF-8 activeCodePage and longPathAware=true"
                                ),
                            )
                        )

    if require_windows_utf8_manifest and pe_exe_count == 0:
        violations.append(
            Violation(
                file=".",
                kind="missing_windows_executables",
                detail="No Windows .exe binaries were found to verify UTF-8 manifest",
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
        "--allow-dynamic-lz4",
        action="store_true",
        help="Allow dynamic liblz4 runtime dependency (disabled by default; static LZ4 enforced).",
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
    parser.add_argument("--json", action="store_true", help="Emit JSON report to stdout.")
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Write JSON report to this file path while also printing terminal summary/violations.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    inspected, violations = scan_directory(
        args.target_dir,
        strict_allowlist=not args.no_strict_allowlist,
        allow_openssl=args.allow_openssl,
        allow_dynamic_lz4=args.allow_dynamic_lz4,
        max_macos_minos=parse_version_tuple(args.max_macos_minos),
        allow_rpath_prefixes=tuple(args.allow_rpath_prefix),
        expected_pe_machine=args.expected_pe_machine,
        expected_macho_arch=args.expected_macho_arch,
        require_windows_utf8_manifest=args.require_windows_utf8_manifest,
    )

    unique_deps = sorted({dep for item in inspected for dep in item.needed})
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

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(payload, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )

    if args.json:
        print(json.dumps(payload, indent=2, ensure_ascii=False))
        if violations:
            print(
                f"FAILED: {len(violations)} license/dependency violation(s):",
                file=sys.stderr,
            )
            for v in violations:
                print(f"  [{v.kind}] {v.file}: {v.detail}", file=sys.stderr)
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
