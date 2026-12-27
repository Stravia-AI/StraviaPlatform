#!/usr/bin/env python3
"""Unit tests for Stravia PostgreSQL 18 sidecar build, prune, and license gate scripts."""

from __future__ import annotations

import hashlib
import json
import os
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import build as pg_build
import check_native_licenses as license_gate
import prune_and_pack as packer


def make_synthetic_elf64(needed: list[str], rpath: str | None = None) -> bytes:
    """Construct a minimal valid little-endian ELF64 binary with .dynamic and .dynstr."""
    strtab = bytearray(b"\x00")
    entries: list[tuple[int, int]] = []

    def add_str(s: str) -> int:
        off = len(strtab)
        strtab.extend(s.encode("utf-8") + b"\x00")
        return off

    for dep in needed:
        entries.append((1, add_str(dep)))  # DT_NEEDED = 1
    if rpath is not None:
        entries.append((29, add_str(rpath)))  # DT_RUNPATH = 29
    entries.append((0, 0))  # DT_NULL

    dyn_bytes = b"".join(struct.pack("<qQ", tag, val) for tag, val in entries)

    ehdr_size = 64
    dyn_off = ehdr_size
    str_off = dyn_off + len(dyn_bytes)
    # Align section header table to 8 bytes.
    pad = (8 - (str_off + len(strtab)) % 8) % 8
    sh_off = str_off + len(strtab) + pad

    # 3 section headers: [0]=NULL, [1]=SHT_DYNAMIC (link=2), [2]=SHT_STRTAB
    sh0 = struct.pack("<IIQQQQIIQQ", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
    sh1 = struct.pack("<IIQQQQIIQQ", 0, 6, 0, 0, dyn_off, len(dyn_bytes), 2, 0, 8, 16)
    sh2 = struct.pack("<IIQQQQIIQQ", 0, 3, 0, 0, str_off, len(strtab), 0, 0, 1, 0)

    e_ident = b"\x7fELF" + bytes([2, 1, 1, 0]) + b"\x00" * 8
    ehdr = e_ident + struct.pack(
        "<HHIQQQIHHHHHH",
        3,  # ET_DYN
        62,  # EM_X86_64
        1,  # EV_CURRENT
        0,  # e_entry
        0,  # e_phoff
        sh_off,  # e_shoff
        0,  # e_flags
        ehdr_size,
        0,
        0,
        64,  # e_shentsize
        3,  # e_shnum
        0,  # e_shstrndx
    )
    return ehdr + dyn_bytes + bytes(strtab) + (b"\x00" * pad) + sh0 + sh1 + sh2


def make_synthetic_macho64(
    dylibs: list[str],
    minos: tuple[int, int, int] | None = (11, 0, 0),
    rpaths: list[str] = (),
    cputype: int = 0x0100000C,
    *,
    lazy_dylibs: list[str] = (),
    upward_dylibs: list[str] = (),
) -> bytes:
    """Construct a minimal valid little-endian Mach-O 64-bit binary."""
    cmds = bytearray()
    ncmds = 0

    def _add_dylib_cmd(cmd_id: int, dep: str) -> None:
        nonlocal ncmds
        raw = dep.encode("utf-8") + b"\x00"
        name_off = 24
        cmdsize = (name_off + len(raw) + 7) & ~7
        cmds.extend(struct.pack("<IIIIII", cmd_id, cmdsize, name_off, 0, 0, 0))
        cmds.extend(raw)
        cmds.extend(b"\x00" * (cmdsize - name_off - len(raw)))
        ncmds += 1

    for dep in dylibs:
        _add_dylib_cmd(0xC, dep)
    for dep in lazy_dylibs:
        _add_dylib_cmd(0x20, dep)  # LC_LAZY_LOAD_DYLIB
    for dep in upward_dylibs:
        _add_dylib_cmd(0x80000023, dep)  # LC_LOAD_UPWARD_DYLIB

    for rp in rpaths:
        raw = rp.encode("utf-8") + b"\x00"
        path_off = 12
        cmdsize = (path_off + len(raw) + 7) & ~7
        cmds.extend(struct.pack("<III", 0x8000001C, cmdsize, path_off))
        cmds.extend(raw)
        cmds.extend(b"\x00" * (cmdsize - path_off - len(raw)))
        ncmds += 1

    if minos is not None:
        packed_minos = (minos[0] << 16) | (minos[1] << 8) | minos[2]
        # LC_BUILD_VERSION (0x32), cmdsize=24, platform=1 (macOS)
        cmds.extend(struct.pack("<IIIIII", 0x32, 24, 1, packed_minos, packed_minos, 0))
        ncmds += 1

    hdr = struct.pack(
        "<IIIIIIII",
        0xFEEDFACF,  # MH_MAGIC_64
        cputype,
        0,
        2,  # MH_EXECUTE
        ncmds,
        len(cmds),
        0,
        0,
    )
    return hdr + bytes(cmds)


def make_synthetic_coff_obj(symbols: list[tuple[str, int, int, int]]) -> bytes:
    """Construct a minimal valid COFF .obj with given (name, section, sym_type, storage_class)."""
    strtab = bytearray(4)  # 4-byte size prefix
    sym_bytes = bytearray()
    for name, section, sym_type, storage_class in symbols:
        raw = name.encode("utf-8")
        if len(raw) <= 8:
            name_field = raw.ljust(8, b"\x00")
        else:
            off = len(strtab)
            strtab.extend(raw + b"\x00")
            name_field = struct.pack("<II", 0, off)
        sym_bytes.extend(
            name_field + struct.pack("<IhHBB", 0x10, section, sym_type, storage_class, 0)
        )
    struct.pack_into("<I", strtab, 0, len(strtab))
    symtab_off = 20
    hdr = struct.pack("<HHIIIHH", 0xAA64, 1, 0, symtab_off, len(symbols), 0, 0)
    return hdr + bytes(sym_bytes) + bytes(strtab)


def make_synthetic_ar_archive(members: list[tuple[str, bytes]]) -> bytes:
    """Wrap raw member payloads in a minimal Unix/MSVC ar archive."""
    out = bytearray(b"!<arch>\n")
    for name, payload in members:
        header = (
            name.encode("ascii").ljust(16, b" ")[:16]
            + b"0".ljust(12, b" ")
            + b"0".ljust(6, b" ")
            + b"0".ljust(6, b" ")
            + b"100644".ljust(8, b" ")
            + str(len(payload)).encode("ascii").ljust(10, b" ")
            + b"`\n"
        )
        out.extend(header)
        out.extend(payload)
        if len(payload) % 2 == 1:
            out.extend(b"\n")
    return bytes(out)


def make_synthetic_pe64(
    dlls: list[str],
    machine: int = 0x8664,
    *,
    delay_dlls: list[str] = (),
    manifest_xml: str | None = None,
) -> bytes:
    """Construct a minimal valid PE32+ binary with Import, optional Delay-Import, and optional .rsrc RT_MANIFEST."""
    dos = bytearray(0x80)
    dos[0:2] = b"MZ"
    struct.pack_into("<I", dos, 0x3C, 0x80)

    # Single section .rdata at RVA 0x1000, raw offset 0x200
    sec_rva = 0x1000
    sec_raw_off = 0x200

    # Build import descriptors + DLL name strings inside .rdata.
    desc_table_size = (len(dlls) + 1) * 20
    name_cursor = desc_table_size
    names_blob = bytearray()
    descs = bytearray()
    for dll in dlls:
        name_rva = sec_rva + name_cursor
        encoded = dll.encode("ascii") + b"\x00"
        names_blob.extend(encoded)
        name_cursor += len(encoded)
        descs.extend(struct.pack("<IIIII", 0, 0, 0, name_rva, 0))
    descs.extend(b"\x00" * 20)  # null terminator descriptor
    rdata = bytearray(descs) + names_blob

    # Optional Delay Import Directory (DataDirectory[13]).
    delay_rva = 0
    delay_size = 0
    if delay_dlls:
        while len(rdata) % 4 != 0:
            rdata.append(0)
        delay_rva = sec_rva + len(rdata)
        delay_desc_size = (len(delay_dlls) + 1) * 32
        delay_name_cursor = len(rdata) + delay_desc_size
        delay_names = bytearray()
        delay_descs = bytearray()
        for dll in delay_dlls:
            name_rva = sec_rva + delay_name_cursor
            encoded = dll.encode("ascii") + b"\x00"
            delay_names.extend(encoded)
            delay_name_cursor += len(encoded)
            # grAttrs=1 (RVA-based), rvaDLLName=name_rva
            delay_descs.extend(struct.pack("<IIIIIIII", 1, name_rva, 0, 0, 0, 0, 0, 0))
        delay_descs.extend(b"\x00" * 32)
        delay_size = len(delay_descs)
        rdata.extend(delay_descs)
        rdata.extend(delay_names)

    # Optional .rsrc section at RVA 0x8000 with RT_MANIFEST (Type 24 / ID 1 / Lang 0x0409).
    sections_meta: list[tuple[bytes, int, bytes]] = [(b".rdata\x00\x00", sec_rva, bytes(rdata))]
    rsrc_rva = 0
    rsrc_size = 0
    if manifest_xml is not None:
        rsrc_rva = 0x8000
        payload = manifest_xml.encode("utf-8")
        # Layout inside .rsrc:
        # 0x00: Level 1 dir (16B) + 1 entry (8B) -> Type=24, sub_off=0x18|0x80000000
        # 0x18: Level 2 dir (16B) + 1 entry (8B) -> ID=1, sub_off=0x30|0x80000000
        # 0x30: Level 3 dir (16B) + 1 entry (8B) -> Lang=0x0409, leaf_off=0x48
        # 0x48: IMAGE_RESOURCE_DATA_ENTRY (16B) -> DataRva=rsrc_rva+0x58, Size=len(payload)
        # 0x58: manifest XML bytes
        rsrc = bytearray()
        rsrc.extend(struct.pack("<IIHHHH", 0, 0, 0, 0, 0, 1))
        rsrc.extend(struct.pack("<II", 24, 0x80000000 | 0x18))
        rsrc.extend(struct.pack("<IIHHHH", 0, 0, 0, 0, 0, 1))
        rsrc.extend(struct.pack("<II", 1, 0x80000000 | 0x30))
        rsrc.extend(struct.pack("<IIHHHH", 0, 0, 0, 0, 0, 1))
        rsrc.extend(struct.pack("<II", 0x0409, 0x48))
        rsrc.extend(struct.pack("<IIII", rsrc_rva + 0x58, len(payload), 0, 0))
        rsrc.extend(payload)
        rsrc_size = len(rsrc)
        sections_meta.append((b".rsrc\x00\x00\x00", rsrc_rva, bytes(rsrc)))

    opt_hdr_size = 112 + 16 * 8  # PE32+ standard + 16 data directories
    opt = bytearray(opt_hdr_size)
    struct.pack_into("<H", opt, 0, 0x20B)  # PE32+
    struct.pack_into("<I", opt, 108, 16)  # NumberOfRvaAndSizes
    # DataDirectory[1] = Import Table (offset 112 + 8)
    struct.pack_into("<II", opt, 112 + 8, sec_rva, len(descs))
    if rsrc_rva:
        # DataDirectory[2] = Resource Table (offset 112 + 16)
        struct.pack_into("<II", opt, 112 + 16, rsrc_rva, rsrc_size)
    if delay_rva:
        # DataDirectory[13] = Delay Import Table (offset 112 + 13*8)
        struct.pack_into("<II", opt, 112 + 13 * 8, delay_rva, delay_size)

    pe_hdr = b"PE\x00\x00" + struct.pack(
        "<HHIIIHH",
        machine,
        len(sections_meta),
        0,
        0,
        0,
        opt_hdr_size,
        0x0022,
    )
    sec_hdrs = bytearray()
    bodies = bytearray()
    cur_raw_off = sec_raw_off
    for name, vaddr, body in sections_meta:
        sec_hdrs.extend(
            struct.pack(
                "<8sIIIIIIHHI",
                name,
                len(body),
                vaddr,
                len(body),
                cur_raw_off,
                0,
                0,
                0,
                0,
                0x40000040,
            )
        )
        bodies.extend(body)
        pad = (0x200 - (len(body) % 0x200)) % 0x200
        bodies.extend(b"\x00" * pad)
        cur_raw_off += len(body) + pad
    header_block = bytes(dos) + pe_hdr + bytes(opt) + bytes(sec_hdrs)
    assert len(header_block) <= sec_raw_off
    return header_block + b"\x00" * (sec_raw_off - len(header_block)) + bytes(bodies)


class BuildPlanTests(unittest.TestCase):
    def test_all_six_targets_enable_lz4_and_disable_forbidden_features(self) -> None:
        for target in pg_build.SUPPORTED_TARGETS:
            plan = pg_build.build_plan_for_target(
                target=target,
                pg_version="18.7",
                source_dir=Path("/src/postgresql-18.7"),
                build_dir=Path("/tmp/build"),
                lz4_prefix=Path(f"/tmp/lz4-{target}"),
            )
            for opt, val in pg_build.FORBIDDEN_FEATURE_OPTIONS:
                self.assertIn(f"-D{opt}={val}", plan.meson_args)
            self.assertIn("--libdir=lib", plan.meson_args)
            self.assertIn("-Dssl=none", plan.meson_args)
            self.assertIn("-Duuid=none", plan.meson_args)
            self.assertIn("-Dzstd=disabled", plan.meson_args)
            self.assertIn("-Dlz4=enabled", plan.meson_args)
            self.assertIn(
                f"--pkg-config-path=/tmp/lz4-{target}/lib/pkgconfig", plan.meson_args
            )
            self.assertIn(f"--cmake-prefix-path=/tmp/lz4-{target}", plan.meson_args)
            self.assertEqual(
                plan.contrib_extensions,
                [
                    "pg_stat_statements",
                    "btree_gin",
                    "btree_gist",
                    "pg_trgm",
                    "pg_prewarm",
                ],
            )
            if target.startswith("macos-"):
                self.assertEqual(plan.env_overrides["MACOSX_DEPLOYMENT_TARGET"], "11.0")
            if target.startswith("windows-"):
                self.assertTrue(plan.requires_utf8_manifest)
                self.assertTrue(plan.requires_vc_redist)

    def test_all_targets_pin_libdir_to_lib(self) -> None:
        """Prevent Debian/Ubuntu multiarch (lib/x86_64-linux-gnu) or RHEL lib64 drift."""
        for target in pg_build.SUPPORTED_TARGETS:
            plan = pg_build.build_plan_for_target(
                target=target,
                pg_version="18.7",
                source_dir=Path("/src/postgresql-18.7"),
                build_dir=Path("/tmp/build"),
            )
            self.assertIn("--libdir=lib", plan.meson_args)

    def test_rejects_forbidden_extra_meson_args(self) -> None:
        for bad in ("-Dreadline=enabled", "-Dicu=auto", "-Dllvm=enabled", "--with-pam"):
            with self.assertRaises(ValueError):
                pg_build.build_plan_for_target(
                    target="linux-x86_64",
                    pg_version="18.7",
                    source_dir=Path("/src"),
                    build_dir=Path("/tmp/b"),
                    extra_meson_args=[bad],
                )

    def test_contrib_meson_filter_keeps_only_whitelisted_five_and_restores(self) -> None:
        sample = (
            "contrib_mod_args = pg_mod_args\n"
            "subdir('amcheck')\n"
            "subdir('btree_gin')\n"
            "subdir('btree_gist')\n"
            "subdir('hstore')\n"
            "subdir('pg_prewarm')\n"
            "subdir('pg_stat_statements')\n"
            "subdir('pg_trgm')\n"
            "subdir('pgcrypto')\n"
            "subdir('xml2')\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            src_dir = Path(tmp)
            contrib_file = src_dir / "contrib" / "meson.build"
            contrib_file.parent.mkdir(parents=True)
            contrib_file.write_text(sample, encoding="utf-8")

            with pg_build.scoped_contrib_meson_filter(src_dir):
                filtered = contrib_file.read_text(encoding="utf-8")
                self.assertIn("contrib_mod_args = pg_mod_args", filtered)
                for ext in pg_build.ALLOWED_CONTRIB_EXTENSIONS:
                    self.assertIn(f"subdir('{ext}')", filtered)
                for banned in ("amcheck", "hstore", "pgcrypto", "xml2"):
                    self.assertNotIn(f"subdir('{banned}')", filtered)

            # Original contrib/meson.build must be restored cleanly after exiting context.
            self.assertEqual(contrib_file.read_text(encoding="utf-8"), sample)

        with self.assertRaises(ValueError):
            pg_build.filter_contrib_meson_text("subdir('pg_trgm')\n")

    def test_static_lz4_metadata_and_cross_file_parsing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            prefix = Path(tmp) / "lz4-prefix"
            pg_build.write_static_lz4_metadata(
                prefix=prefix, version="1.10.0", lib_filename="liblz4.a"
            )
            pc = (prefix / "lib" / "pkgconfig" / "liblz4.pc").read_text(encoding="utf-8")
            self.assertIn("Libs: ${libdir}/liblz4.a", pc)
            self.assertIn("Version: 1.10.0", pc)
            cmake = (prefix / "lib" / "cmake" / "lz4" / "lz4Config.cmake").read_text(
                encoding="utf-8"
            )
            self.assertIn("add_library(LZ4::lz4_shared STATIC IMPORTED)", cmake)
            self.assertIn("liblz4.a", cmake)

            cross = Path(tmp) / "aarch64.ini"
            cross.write_text(
                "[binaries]\n"
                "c = 'aarch64-linux-gnu-gcc'\n"
                "ar = 'aarch64-linux-gnu-ar'\n"
                "[host_machine]\n"
                "cpu = 'aarch64'\n",
                encoding="utf-8",
            )
            bins = pg_build.parse_cross_file_binaries(cross)
            self.assertEqual(bins["c"], "aarch64-linux-gnu-gcc")
            self.assertEqual(bins["ar"], "aarch64-linux-gnu-ar")

    def test_windows_utf8_manifest_contains_active_code_page(self) -> None:
        xml = pg_build.render_windows_utf8_manifest("18.7")
        self.assertIn("<activeCodePage", xml)
        self.assertIn("UTF-8</activeCodePage>", xml)
        self.assertIn("<longPathAware", xml)

    def test_macos_osxcross_cross_file_generation_and_plan(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            osxcross_dir = tmp_path / "osxcross" / "target"
            bin_dir = osxcross_dir / "bin"
            sdk_dir = osxcross_dir / "SDK" / "MacOSX15.5.sdk"
            bin_dir.mkdir(parents=True)
            sdk_dir.mkdir(parents=True)
            os.symlink(sdk_dir, osxcross_dir / "SDK" / "current")

            for tool in (
                "oa64-clang",
                "oa64-clang++",
                "o64-clang",
                "o64-clang++",
                "aarch64-apple-darwin-ar",
                "aarch64-apple-darwin24.5-ranlib",
                "aarch64-apple-darwin24.5-strip",
                "x86_64-apple-darwin-ar",
                "x86_64-apple-darwin24.5-ranlib",
                "x86_64-apple-darwin24.5-strip",
            ):
                p = bin_dir / tool
                p.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                p.chmod(0o755)

            for target, expected_cc, expected_cpu in (
                ("macos-aarch64", "oa64-clang", "aarch64"),
                ("macos-x86_64", "o64-clang", "x86_64"),
            ):
                work_dir = tmp_path / f"work-{target}"
                cross_file, resolved_sdk = pg_build.generate_macos_osxcross_files(
                    work_dir=work_dir,
                    target=target,
                    osxcross_target_dir=osxcross_dir,
                )
                self.assertEqual(resolved_sdk, sdk_dir.resolve())
                text = cross_file.read_text(encoding="utf-8")
                self.assertIn(expected_cc, text)
                self.assertIn("system = 'darwin'", text)
                self.assertIn(f"cpu_family = '{expected_cpu}'", text)
                self.assertIn("-mmacosx-version-min=11.0", text)
                self.assertIn("-Wl,-headerpad_max_install_names", text)
                self.assertTrue((work_dir / f"macos-pkgconfig-{target}" / "zlib.pc").is_file())
                bins = pg_build.parse_cross_file_binaries(cross_file)
                self.assertTrue(bins["c"].endswith(expected_cc))
                self.assertTrue(Path(bins["pkg-config"]).is_file())

                plan = pg_build.build_plan_for_target(
                    target=target,
                    pg_version="18.7",
                    source_dir=Path("/src/postgresql-18.7"),
                    build_dir=work_dir / "build",
                    cross_file=cross_file,
                    darwin_sysroot=resolved_sdk,
                    zic_bin="/usr/sbin/zic",
                )
                self.assertIn(f"-Ddarwin_sysroot={resolved_sdk}", plan.meson_args)
                self.assertIn("-DZIC=/usr/sbin/zic", plan.meson_args)
                self.assertIn("-Dstrip=false", plan.meson_args)
                self.assertNotIn("CFLAGS", plan.env_overrides)

    def test_windows_xwin_cross_file_generation_and_compat_patch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            xwin_dir = tmp_path / "xwin"
            splat = xwin_dir / "xwin"
            for rel in (
                "crt/include",
                "crt/lib/x86_64",
                "crt/lib/aarch64",
                "sdk/include/ucrt",
                "sdk/include/um",
                "sdk/include/shared",
                "sdk/lib/ucrt/x86_64",
                "sdk/lib/ucrt/aarch64",
                "sdk/lib/um/x86_64",
                "sdk/lib/um/aarch64",
            ):
                (splat / rel).mkdir(parents=True)
            # Simulate case-sensitive xwin SDK .Lib filename.
            (splat / "sdk/lib/um/x86_64/WS2_32.Lib").write_bytes(b"fake")
            (splat / "sdk/lib/um/aarch64/WS2_32.Lib").write_bytes(b"fake")

            fake_bin = tmp_path / "llvm-bin"
            fake_bin.mkdir()
            for tool in ("clang-cl", "lld-link", "llvm-lib", "llvm-rc"):
                p = fake_bin / tool
                p.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                p.chmod(0o755)

            with mock.patch.dict(os.environ, {"PATH": f"{fake_bin}:{os.environ.get('PATH', '')}"}):
                for target, triple, machine, cpu in (
                    ("windows-x86_64", "x86_64-pc-windows-msvc", "x64", "x86_64"),
                    ("windows-aarch64", "aarch64-pc-windows-msvc", "arm64", "aarch64"),
                ):
                    work_dir = tmp_path / f"work-{target}"
                    cross_file, tools_dir, manifest_file = pg_build.generate_windows_xwin_files(
                        work_dir=work_dir,
                        target=target,
                        pg_version="18.7",
                        xwin_dir=xwin_dir,
                    )
                    text = cross_file.read_text(encoding="utf-8")
                    self.assertIn("system = 'windows'", text)
                    self.assertIn(f"cpu_family = '{cpu}'", text)
                    self.assertIn(f"--target={triple}", text)
                    self.assertIn(f"/machine:{machine}", text)
                    self.assertIn("/MANIFEST:NO", text)
                    self.assertIn("/imsvc", text)
                    self.assertIn("/libpath:", text)
                    self.assertTrue((tools_dir / "clang-cl").is_file())
                    clang_cl_text = (tools_dir / "clang-cl").read_text(encoding="utf-8")
                    self.assertNotIn(str(tools_dir / "clang-cl"), clang_cl_text)
                    self.assertIn("-fuse-ld=lld", clang_cl_text)
                    self.assertTrue((tools_dir / "lld-link").is_file())
                    self.assertTrue((tools_dir / "rc").is_file())
                    self.assertTrue((tools_dir / "dumpbin").is_file())
                    self.assertTrue((tools_dir / "pkg-config").is_file())
                    self.assertTrue(
                        (work_dir / f"win-lib-aliases-{target}" / "ws2_32.lib").is_symlink()
                    )
                    self.assertIn("UTF-8", manifest_file.read_text(encoding="utf-8"))

                    plan = pg_build.build_plan_for_target(
                        target=target,
                        pg_version="18.7",
                        source_dir=Path("/src/postgresql-18.7"),
                        build_dir=work_dir / "build",
                        cross_file=cross_file,
                        zlib_mode="disabled",
                        zic_bin="/usr/sbin/zic",
                        windows_cross_clang_cl=True,
                    )
                    self.assertTrue(plan.windows_cross_clang_cl)
                    self.assertTrue(plan.utf8_manifest_embedded_via_rc)
                    self.assertIn("-DZIC=/usr/sbin/zic", plan.meson_args)

            # Verify scoped_windows_clang_cl_compat patches & cleanly restores all target files.
            src_dir = tmp_path / "pg-src"
            (src_dir / "src" / "port").mkdir(parents=True)
            (src_dir / "src" / "backend").mkdir(parents=True)
            (src_dir / "src" / "tools").mkdir(parents=True)
            (src_dir / "src" / "include" / "storage").mkdir(parents=True)
            orig_meson = (
                "if cc.get_id() == 'msvc'\nendif\n"
                "if cc.get_id() != 'msvc'\nendif\n"
                "os_deps += cc.find_library('ws2_32', required: true)\n"
                "secur32_dep = cc.find_library('secur32', required: true)\n"
                "#include <complex.h>\n#include <tgmath.h>\n"
                "  ldflags += '/NOEXP'\n"
                "  ldflags_mod += '/NOIMPLIB'\n"
                "if cc.links('''\n    #include <cpuid.h>\n''')\nendif\n"
            )
            orig_gendef = (
                '$f =~ s/^_//\n  unless ($arch eq "x86_64");\n'
                "usage() unless ($arch eq 'x86' || $arch eq 'x86_64');\n"
            )
            orig_slock = (
                "#if defined(_WIN64)\nstatic __forceinline void\nspin_delay(void)\n{\n\t_mm_pause();\n}\n"
            )
            orig_ch = (
                "#ifdef _MSC_VER\n#define EXPAND(args) args\n#define VA_ARGS_NARGS(...) \\\n"
            )
            (src_dir / "meson.build").write_text(orig_meson, encoding="utf-8")
            (src_dir / "src" / "tools" / "msvc_gendef.pl").write_text(orig_gendef, encoding="utf-8")
            (src_dir / "src" / "include" / "storage" / "s_lock.h").write_text(orig_slock, encoding="utf-8")
            (src_dir / "src" / "include" / "c.h").write_text(orig_ch, encoding="utf-8")

            with pg_build.scoped_windows_clang_cl_compat(src_dir, enabled=True):
                patched_meson = (src_dir / "meson.build").read_text()
                self.assertIn("cc.get_id() in ['msvc', 'clang-cl']", patched_meson)
                self.assertIn("dirs: postgres_lib_d", patched_meson)
                self.assertNotIn("#include <tgmath.h>", patched_meson)
                self.assertNotIn("'/NOEXP'", patched_meson)
                self.assertNotIn("'/NOIMPLIB'", patched_meson)
                self.assertIn("cc.get_id() != 'clang-cl' and cc.links", patched_meson)
                self.assertIn("aarch64", (src_dir / "src" / "tools" / "msvc_gendef.pl").read_text())
                self.assertIn("__yield();", (src_dir / "src" / "include" / "storage" / "s_lock.h").read_text())
                self.assertIn(
                    "#if defined(_MSC_VER) && !defined(__clang__)",
                    (src_dir / "src" / "include" / "c.h").read_text(),
                )

            self.assertEqual((src_dir / "meson.build").read_text(), orig_meson)
            self.assertEqual((src_dir / "src" / "tools" / "msvc_gendef.pl").read_text(), orig_gendef)
            self.assertEqual((src_dir / "src" / "include" / "storage" / "s_lock.h").read_text(), orig_slock)
            self.assertEqual((src_dir / "src" / "include" / "c.h").read_text(), orig_ch)

    def test_pure_python_dumpbin_extracts_coff_symbols_from_ar_archive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            obj = make_synthetic_coff_obj(
                [
                    ("MyFunc", 1, 0x20, 2),  # external function
                    ("VeryLongExportedGlobalVariableName", 2, 0x00, 2),  # external data in strtab
                    ("StaticHelper", 1, 0x20, 3),  # static -> excluded
                    ("ExternalUndef", 0, 0x20, 2),  # undef -> excluded
                ]
            )
            lib_path = Path(tmp) / "postgres_lib.lib"
            lib_path.write_bytes(make_synthetic_ar_archive([("/", b""), ("test.obj", obj)]))
            out = pg_build.format_dumpbin_symbols_for_files([lib_path])
            self.assertIn("notype () External     | MyFunc", out)
            self.assertIn("notype    External     | VeryLongExportedGlobalVariableName", out)
            self.assertNotIn("StaticHelper", out)
            self.assertNotIn("ExternalUndef", out)


class LicenseGateTests(unittest.TestCase):
    def test_clean_elf_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "lib").mkdir()
            (root / "lib" / "libpq.so.5").write_bytes(
                make_synthetic_elf64(["libc.so.6", "libm.so.6"], rpath="$ORIGIN")
            )
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_elf64(
                    ["libc.so.6", "libm.so.6", "libpthread.so.0", "libz.so.1"],
                    rpath="$ORIGIN/../lib",
                )
            )
            (root / "bin" / "pg_dump").write_bytes(
                make_synthetic_elf64(
                    ["libpq.so.5", "libz.so.1", "libc.so.6"],
                    rpath="$ORIGIN/../lib",
                )
            )
            inspected, violations = license_gate.scan_directory(root)
            self.assertEqual(len(inspected), 3)
            self.assertEqual(violations, [])

    def test_forbidden_elf_libraries_are_blocked(self) -> None:
        forbidden_cases = [
            "libreadline.so.8",
            "libiconv.so.2",
            "libgdbm.so.6",
            "libdb-5.3.so",
            "libsystemd.so.0",
            "libpam.so.0",
            "libkrb5.so.3",
            "libLLVM-18.so",
            "libpython3.12.so.1.0",
            "libicuuc.so.74",
            "libstdc++.so.6",
            "libxml2.so.2",
            "libssl.so.3",
            "liburing.so.2",
        ]
        for lib in forbidden_cases:
            with self.subTest(lib=lib), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "bin").mkdir()
                (root / "bin" / "postgres").write_bytes(
                    make_synthetic_elf64(["libc.so.6", lib], rpath="$ORIGIN/../lib")
                )
                _, violations = license_gate.scan_directory(root)
                self.assertTrue(
                    any(v.kind == "forbidden_dependency" for v in violations),
                    f"Expected forbidden_dependency violation for {lib}, got {violations}",
                )

    def test_elf_rpath_host_leak_is_blocked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_elf64(["libc.so.6"], rpath="/nix/store/abc-glibc/lib")
            )
            _, violations = license_gate.scan_directory(root)
            self.assertTrue(any(v.kind == "rpath_host_leak" for v in violations))

    def test_macho_clean_and_minos_violation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "lib").mkdir()
            (root / "lib" / "libpq.5.dylib").write_bytes(
                make_synthetic_macho64(["/usr/lib/libSystem.B.dylib"], minos=(11, 0, 0))
            )
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib", "/usr/lib/libz.1.dylib"],
                    minos=(11, 0, 0),
                )
            )
            _, violations = license_gate.scan_directory(root)
            self.assertEqual(violations, [])

            # Regression: macOS 15.0 deployment target + Homebrew intl leak.
            (root / "bin" / "bad").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib", "/opt/homebrew/lib/libintl.8.dylib"],
                    minos=(15, 0, 0),
                )
            )
            _, violations = license_gate.scan_directory(root)
            kinds = {v.kind for v in violations}
            self.assertIn("macos_deployment_target_too_high", kinds)
            self.assertIn("forbidden_dependency", kinds)

    def test_pe_clean_and_forbidden_dll(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "lib" / "postgresql").mkdir(parents=True)
            (root / "bin" / "libpq.dll").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll", "WS2_32.dll", "VCRUNTIME140.dll"])
            )
            (root / "bin" / "postgres.exe").write_bytes(
                make_synthetic_pe64(
                    ["KERNEL32.dll", "ADVAPI32.dll", "WS2_32.dll", "VCRUNTIME140.dll"],
                    manifest_xml=pg_build.render_windows_utf8_manifest("18.7"),
                )
            )
            # Windows PostgreSQL extension DLLs import symbols from postgres.exe.
            (root / "lib" / "postgresql" / "pg_stat_statements.dll").write_bytes(
                make_synthetic_pe64(["postgres.exe", "KERNEL32.dll", "VCRUNTIME140.dll"])
            )
            _, violations = license_gate.scan_directory(
                root,
                expected_pe_machine="amd64",
                require_windows_utf8_manifest=True,
            )
            self.assertEqual(violations, [])

            (root / "bin" / "bad.exe").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll", "libiconv-2.dll", "unknown_vendor.dll"])
            )
            _, violations = license_gate.scan_directory(
                root,
                expected_pe_machine="amd64",
                require_windows_utf8_manifest=True,
            )
            kinds = {v.kind for v in violations}
            self.assertIn("unallowlisted_bundled_binary", kinds)
            self.assertIn("forbidden_dependency", kinds)
            self.assertIn("unallowlisted_dependency", kinds)
            self.assertIn("missing_utf8_manifest", kinds)

    def test_macho_arch_gate_blocks_wrong_arch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib"],
                    minos=(11, 0, 0),
                    cputype=0x0100000C,  # arm64
                )
            )
            _, violations = license_gate.scan_directory(root, expected_macho_arch="arm64")
            self.assertEqual(violations, [])
            _, violations = license_gate.scan_directory(root, expected_macho_arch="x86_64")
            self.assertTrue(any(v.kind == "macho_arch_mismatch" for v in violations))

    def test_liblz4_allowlist_and_host_leak_rules(self) -> None:
        # 1. Linux ELF dynamic liblz4.so.1 is blocked by default (static LZ4 enforced),
        #    and permitted only when allow_dynamic_lz4=True.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_elf64(["libc.so.6", "liblz4.so.1"], rpath="$ORIGIN/../lib")
            )
            _, violations = license_gate.scan_directory(root)
            self.assertTrue(any(v.kind == "unallowlisted_dependency" for v in violations))

            _, violations = license_gate.scan_directory(root, allow_dynamic_lz4=True)
            self.assertEqual(violations, [])

        # 2. macOS Mach-O blocks bundled liblz4 by default, allows it with allow_dynamic_lz4=True,
        #    and always blocks Homebrew host leak.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "lib").mkdir()
            (root / "lib" / "liblz4.1.dylib").write_bytes(
                make_synthetic_macho64(["/usr/lib/libSystem.B.dylib"], minos=(11, 0, 0))
            )
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib", "@loader_path/../lib/liblz4.1.dylib"],
                    minos=(11, 0, 0),
                )
            )
            _, violations = license_gate.scan_directory(root)
            self.assertTrue(any(v.kind == "unallowlisted_bundled_library" for v in violations))

            _, violations = license_gate.scan_directory(root, allow_dynamic_lz4=True)
            self.assertEqual(violations, [])

            (root / "bin" / "pg_dump").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib", "/opt/homebrew/lib/liblz4.1.dylib"],
                    minos=(11, 0, 0),
                )
            )
            _, violations = license_gate.scan_directory(root, allow_dynamic_lz4=True)
            kinds = {v.kind for v in violations}
            self.assertIn("host_path_leak", kinds)
            self.assertIn("unallowlisted_dependency", kinds)

        # 3. Windows ARM64 blocks dynamic lz4.dll by default; with allow_dynamic_lz4=True
        #    allows bundled ARM64 lz4.dll while still blocking unbundled or x64 DLL.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres.exe").write_bytes(
                make_synthetic_pe64(
                    ["KERNEL32.dll", "VCRUNTIME140.dll", "lz4.dll"], machine=0xAA64
                )
            )
            # Without bundled lz4.dll -> blocked as unallowlisted_dependency.
            _, violations = license_gate.scan_directory(
                root, expected_pe_machine="arm64", allow_dynamic_lz4=True
            )
            self.assertTrue(any(v.kind == "unallowlisted_dependency" for v in violations))

            # Bundle ARM64 lz4.dll -> blocked by default, passes with allow_dynamic_lz4=True.
            (root / "bin" / "lz4.dll").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll", "VCRUNTIME140.dll"], machine=0xAA64)
            )
            _, violations = license_gate.scan_directory(root, expected_pe_machine="arm64")
            self.assertTrue(any(v.kind == "unallowlisted_bundled_binary" for v in violations))

            _, violations = license_gate.scan_directory(
                root, expected_pe_machine="arm64", allow_dynamic_lz4=True
            )
            self.assertEqual(violations, [])

            # Replace lz4.dll with x64 DLL -> blocked (enforces x64_libs == 0 on ARM64).
            (root / "bin" / "lz4.dll").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll", "VCRUNTIME140.dll"], machine=0x8664)
            )
            _, violations = license_gate.scan_directory(
                root, expected_pe_machine="arm64", allow_dynamic_lz4=True
            )
            self.assertTrue(any(v.kind == "pe_arch_mismatch" for v in violations))

    def test_whitelisted_contrib_passes_and_unwhitelisted_contrib_is_blocked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pkglib = root / "lib" / "postgresql"
            ext_dir = root / "share" / "postgresql" / "extension"
            pkglib.mkdir(parents=True)
            ext_dir.mkdir(parents=True)

            for mod in (*packer.CORE_PKGLIB_MODULES, "utf8_and_gb18030"):
                (pkglib / f"{mod}.so").write_bytes(
                    make_synthetic_elf64(["libc.so.6"], rpath="$ORIGIN/..")
                )
            for ext in packer.CORE_EXTENSIONS:
                (ext_dir / f"{ext}.control").write_text("default_version = '1.0'\n")

            _, violations = license_gate.scan_directory(root)
            self.assertEqual(violations, [])

            # Inject unwhitelisted contrib module & control -> both must be blocked.
            (pkglib / "hstore.so").write_bytes(
                make_synthetic_elf64(["libc.so.6"], rpath="$ORIGIN/..")
            )
            (ext_dir / "hstore.control").write_text("default_version = '1.8'\n")
            _, violations = license_gate.scan_directory(root)
            kinds = {v.kind for v in violations}
            self.assertIn("unallowlisted_contrib_module", kinds)
            self.assertIn("unallowlisted_contrib_extension", kinds)


class PruneAndPackTests(unittest.TestCase):
    def test_prune_keeps_whitelisted_contrib_and_drops_others(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp) / "stage"
            out = Path(tmp) / "out"
            (stage / "bin").mkdir(parents=True)
            (stage / "lib" / "postgresql").mkdir(parents=True)
            (stage / "share" / "postgresql" / "extension").mkdir(parents=True)
            for d in packer.CORE_SHARE_DIRS:
                (stage / "share" / "postgresql" / d).mkdir(parents=True)
            (stage / "include").mkdir()
            (stage / "share" / "doc").mkdir(parents=True)

            # Populate required files + extraneous files that must be pruned.
            for b in (*packer.CORE_BINARIES, "psql", "pgbench", "ecpg"):
                (stage / "bin" / b).write_bytes(make_synthetic_elf64(["libc.so.6"]))
            (stage / "lib" / "libpq.so.5.18").write_bytes(make_synthetic_elf64(["libc.so.6"]))
            (stage / "lib" / "libpq.a").write_bytes(b"static-archive")
            for m in (*packer.CORE_PKGLIB_MODULES, "utf8_and_gb18030", "hstore", "pgcrypto"):
                (stage / "lib" / "postgresql" / f"{m}.so").write_bytes(
                    make_synthetic_elf64(["libc.so.6"])
                )
            for f in packer.CORE_SHARE_FILES:
                (stage / "share" / "postgresql" / f).write_text("sql", encoding="utf-8")
            for ext in (*packer.CORE_EXTENSIONS, "hstore", "pgcrypto", "citext"):
                (stage / "share" / "postgresql" / "extension" / f"{ext}.control").write_text(
                    "ctrl", encoding="utf-8"
                )
                (stage / "share" / "postgresql" / "extension" / f"{ext}--1.0.sql").write_text(
                    "sql", encoding="utf-8"
                )
            (stage / "share" / "postgresql" / "timezone" / "UTC").write_bytes(b"TZif2")
            (stage / "share" / "postgresql" / "timezonesets" / "Default").write_text("UTC\n")
            (stage / "share" / "postgresql" / "tsearch_data" / "english.stop").write_text("the\n")
            (stage / "share" / "postgresql" / "tsearch_data" / "xsyn_sample.rules").write_text("x\n")
            (stage / "include" / "libpq-fe.h").write_text("header")

            manifest = packer.prune_installation(
                install_root=stage,
                out_dir=out,
                target="linux-x86_64",
                pg_version="18.7",
                relocate=False,
            )
            self.assertTrue((out / "bin" / "postgres").is_file())
            self.assertFalse((out / "bin" / "pgbench").exists())
            self.assertFalse((out / "bin" / "psql").exists())
            self.assertFalse((out / "include").exists())
            self.assertFalse((out / "lib" / "libpq.a").exists())
            self.assertTrue((out / "lib/libpq.so.5").is_file())
            self.assertFalse(any(path.is_symlink() for path in out.rglob("*")))

            # All 5 whitelisted contrib extensions + plpgsql must be preserved.
            for ext in packer.ALLOWED_CONTRIB_EXTENSIONS:
                self.assertTrue((out / "lib" / "postgresql" / f"{ext}.so").is_file())
                self.assertTrue(
                    (out / "share" / "postgresql" / "extension" / f"{ext}.control").is_file()
                )
                self.assertTrue(
                    (out / "share" / "postgresql" / "extension" / f"{ext}--1.0.sql").is_file()
                )

            # Unwhitelisted contrib extensions must be pruned.
            for dropped in ("hstore", "pgcrypto", "citext"):
                self.assertFalse((out / "lib" / "postgresql" / f"{dropped}.so").exists())
                self.assertFalse(
                    (out / "share" / "postgresql" / "extension" / f"{dropped}.control").exists()
                )
                self.assertFalse(
                    (out / "share" / "postgresql" / "extension" / f"{dropped}--1.0.sql").exists()
                )

            self.assertFalse(
                (out / "share" / "postgresql" / "tsearch_data" / "xsyn_sample.rules").exists()
            )
            notice_text = (out / "NOTICE").read_text(encoding="utf-8")
            self.assertIn("BSD-2-Clause", notice_text)
            self.assertIn("Yann Collet", notice_text)
            self.assertIn("pg_stat_statements", notice_text)
            loaded = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(loaded["pg_major"], 18)
            self.assertEqual(loaded["file_count"], manifest["file_count"])
            self.assertEqual(
                loaded["contrib_extensions"], list(packer.ALLOWED_CONTRIB_EXTENSIONS)
            )
            self.assertIn("BSD-2-Clause", loaded["spdx_licenses"])

            # Pruned output must pass the license & contrib gate cleanly.
            _, violations = license_gate.scan_directory(out)
            self.assertEqual(violations, [])

    def test_find_macos_tool_discovers_osxcross_prefixed_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            osxcross_target = Path(tmp) / "osxcross" / "target"
            bin_dir = osxcross_target / "bin"
            bin_dir.mkdir(parents=True)
            arm_tool = bin_dir / "aarch64-apple-darwin24.5-install_name_tool"
            x64_tool = bin_dir / "x86_64-apple-darwin24.5-install_name_tool"
            for p in (arm_tool, x64_tool):
                p.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                p.chmod(0o755)

            with mock.patch.dict(
                os.environ,
                {"PATH": "/nonexistent", "OSXCROSS_TARGET_DIR": str(osxcross_target)},
            ):
                self.assertEqual(
                    packer.find_macos_tool("install_name_tool", "macos-aarch64"),
                    str(arm_tool),
                )
                self.assertEqual(
                    packer.find_macos_tool("install_name_tool", "macos-x86_64"),
                    str(x64_tool),
                )

    def test_pg_source_candidate_urls_and_download_fallback(self) -> None:
        urls = pg_build.pg_source_candidate_urls(
            "18.7", base_url_override="https://mirror.example.com/pg"
        )
        self.assertEqual(
            urls[0],
            "https://mirror.example.com/pg/v18.7/postgresql-18.7.tar.bz2",
        )
        self.assertIn(
            "https://ftp.postgresql.org/pub/source/v18.7/postgresql-18.7.tar.bz2",
            urls,
        )
        self.assertIn(
            "https://mirrors.aliyun.com/postgresql/source/v18.7/postgresql-18.7.tar.bz2",
            urls,
        )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "postgresql-18.7.tar.bz2"
            seen: list[str] = []

            def fake_run(cmd: list[str], check: bool = False, **_kwargs) -> subprocess.CompletedProcess:
                url = cmd[-3]
                out = Path(cmd[-1])
                seen.append(url)
                if len(seen) == 1:
                    out.write_bytes(b"partial")
                    raise subprocess.CalledProcessError(28, cmd)
                out.write_bytes(b"full-archive-bytes")
                return subprocess.CompletedProcess(cmd, 0)

            with (
                mock.patch.object(pg_build.shutil, "which", return_value="/usr/bin/curl"),
                mock.patch.object(pg_build.subprocess, "run", side_effect=fake_run),
            ):
                used = pg_build._download_with_fallback(
                    ["https://slow.example/a", "https://fast.example/b"], dest
                )
            self.assertEqual(used, "https://fast.example/b")
            self.assertEqual(dest.read_bytes(), b"full-archive-bytes")
            self.assertFalse((Path(tmp) / "postgresql-18.7.tar.bz2.part").exists())

    def test_fetch_sources_only_verifies_cached_tarballs_without_extracting(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp)
            pg_tar = work_dir / "postgresql-18.7.tar.bz2"
            lz4_tar = work_dir / "lz4-1.10.0.tar.gz"
            pg_tar.write_bytes(b"dummy-pg")
            lz4_tar.write_bytes(b"dummy-lz4")
            pg_sha = pg_build.sha256_file(pg_tar)
            lz4_sha = pg_build.sha256_file(lz4_tar)

            rc = pg_build.main(
                [
                    "--target",
                    "linux-x86_64",
                    "--version",
                    "18.7",
                    "--sha256",
                    pg_sha,
                    "--lz4-version",
                    "1.10.0",
                    "--lz4-sha256",
                    lz4_sha,
                    "--work-dir",
                    str(work_dir),
                    "--fetch-sources-only",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertFalse((work_dir / "postgresql-18.7").exists())
            self.assertFalse((work_dir / "lz4-1.10.0").exists())

    def test_supply_chain_https_and_official_sha256_only(self) -> None:
        # Non-HTTPS URLs must be rejected immediately for overrides and direct downloads.
        for bad_url in (
            "http://mirrors.example.com/pg",
            "file:///etc/passwd",
            "ftp://ftp.postgresql.org/pub/source",
        ):
            with self.assertRaises(ValueError):
                pg_build.pg_source_candidate_urls("18.7", base_url_override=bad_url)
            with tempfile.TemporaryDirectory() as tmp, self.assertRaises(ValueError):
                pg_build._download_with_fallback([bad_url], Path(tmp) / "out.bin")

        # curl invocation must enforce --proto =https and --proto-redir =https.
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "file.bin"
            captured_cmds: list[list[str]] = []

            def fake_run(cmd: list[str], check: bool = False, **_kwargs) -> subprocess.CompletedProcess:
                captured_cmds.append(cmd)
                Path(cmd[-1]).write_bytes(b"ok")
                return subprocess.CompletedProcess(cmd, 0)

            with (
                mock.patch.object(pg_build.shutil, "which", return_value="/usr/bin/curl"),
                mock.patch.object(pg_build.subprocess, "run", side_effect=fake_run),
            ):
                pg_build._download_with_fallback(["https://example.com/file.bin"], dest)
            self.assertEqual(len(captured_cmds), 1)
            self.assertIn("--proto", captured_cmds[0])
            self.assertIn("=https", captured_cmds[0])
            self.assertIn("--proto-redir", captured_cmds[0])

        # urllib fallback must use urlopen with explicit timeout and reject HTTP downgrade redirects.
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "file.bin"

            class _FakeResp:
                def __init__(self, final_url: str, body: bytes) -> None:
                    self._final_url = final_url
                    self._body = body
                    self._pos = 0

                def geturl(self) -> str:
                    return self._final_url

                def read(self, n: int = -1) -> bytes:
                    if self._pos >= len(self._body):
                        return b""
                    chunk = self._body[self._pos :] if n < 0 else self._body[self._pos : self._pos + n]
                    self._pos += len(chunk)
                    return chunk

                def __enter__(self):
                    return self

                def __exit__(self, *_exc):
                    return False

            with (
                mock.patch.object(pg_build.shutil, "which", return_value=None),
                mock.patch.object(
                    pg_build.urllib.request,
                    "urlopen",
                    return_value=_FakeResp("http://downgraded.example/file.bin", b"bad"),
                ) as mock_open,
                self.assertRaises(ValueError),
            ):
                pg_build._download_with_fallback(
                    ["https://example.com/file.bin"], dest, connect_timeout_s=12
                )
            self.assertEqual(mock_open.call_args.kwargs.get("timeout"), 12)
            self.assertFalse(dest.exists())

        # download_and_verify_source(expected_sha256=None) must fetch .sha256 ONLY from official ftp.postgresql.org
        # (never mirrors.aliyun.com or PG_SOURCE_BASE_URL) and BEFORE downloading the tarball.
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp)
            tarball_bytes = b"synthetic-pg-tarball"
            digest = hashlib.sha256(tarball_bytes).hexdigest()
            download_calls: list[tuple[list[str], str]] = []

            def fake_download(urls, dest: Path, **_kwargs) -> str:
                url_list = list(urls)
                download_calls.append((url_list, dest.name))
                if dest.name.endswith(".sha256"):
                    dest.write_text(f"{digest}  postgresql-18.8.tar.bz2\n", encoding="utf-8")
                else:
                    dest.write_bytes(tarball_bytes)
                return url_list[0]

            with (
                mock.patch.dict(os.environ, {"PG_SOURCE_BASE_URL": "https://mirror.example/pg"}),
                mock.patch.object(pg_build, "_download_with_fallback", side_effect=fake_download),
            ):
                pg_build.download_and_verify_source(
                    version="18.8", work_dir=work_dir, expected_sha256=None, extract=False
                )

            self.assertEqual(len(download_calls), 2)
            # First call MUST be official .sha256 ONLY.
            self.assertEqual(
                download_calls[0][0],
                ["https://ftp.postgresql.org/pub/source/v18.8/postgresql-18.8.tar.bz2.sha256"],
            )
            # Second call may use mirrors for tarball acceleration.
            self.assertIn(
                "https://mirror.example/pg/v18.8/postgresql-18.8.tar.bz2",
                download_calls[1][0],
            )

    def test_version_validation_and_expanded_forbidden_extra_tokens(self) -> None:
        for bad_ver in ("", "18.7/../evil", "18.7<xml>", "18.7;id", "v18.7", "18"):
            with self.assertRaises(ValueError):
                pg_build.validate_version(bad_ver)
            with self.assertRaises(ValueError):
                packer.validate_version(bad_ver)
        self.assertEqual(pg_build.validate_version("18.7"), "18.7")
        self.assertEqual(pg_build.validate_version("1.10.0"), "1.10.0")

        for opt in (
            "-Dssl=openssl",
            "-Duuid=e2fs",
            "-Dzstd=enabled",
            "-Dbonjour=enabled",
            "-Dbsd_auth=enabled",
            "-Ddtrace=enabled",
        ):
            with self.assertRaises(ValueError, msg=f"Expected {opt} to be rejected"):
                pg_build.validate_extra_meson_args([opt])

    def test_rpath_allowlist_blocks_arbitrary_absolute_paths(self) -> None:
        for bad_rp in ("/pg18/lib", "/opt/osxcross/target/lib", "/root/stage/lib", "../lib"):
            with self.subTest(bad_rp=bad_rp), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / "bin").mkdir()
                (root / "bin" / "postgres").write_bytes(
                    make_synthetic_elf64(["libc.so.6"], rpath=bad_rp)
                )
                _, violations = license_gate.scan_directory(root)
                self.assertTrue(
                    any(v.kind == "rpath_host_leak" for v in violations),
                    f"Expected rpath_host_leak for {bad_rp!r}, got {violations}",
                )

    def test_bundled_allowlist_and_symlink_fail_closed(self) -> None:
        # Arbitrary bundled lib in lib/ must NOT self-bootstrap into bundled_names.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "lib").mkdir()
            (root / "lib" / "libunapproved.so.1").write_bytes(
                make_synthetic_elf64(["libc.so.6"], rpath="$ORIGIN")
            )
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_elf64(["libc.so.6", "libunapproved.so.1"], rpath="$ORIGIN/../lib")
            )
            _, violations = license_gate.scan_directory(root)
            kinds = {v.kind for v in violations}
            self.assertIn("unallowlisted_bundled_library", kinds)
            self.assertIn("unallowlisted_dependency", kinds)

        # Valid in-root allowlisted symlink passes; escaping or unapproved symlink is blocked.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "pkg"
            outside = Path(tmp) / "outside.so"
            outside.write_bytes(b"outside")
            (root / "lib" / "postgresql").mkdir(parents=True)
            (root / "lib" / "libpq.so.5.18").write_bytes(
                make_synthetic_elf64(["libc.so.6"], rpath="$ORIGIN")
            )
            os.symlink("libpq.so.5.18", root / "lib" / "libpq.so.5")
            (root / "lib" / "postgresql" / "plpgsql.so").write_bytes(
                make_synthetic_elf64(["libc.so.6"], rpath="$ORIGIN/..")
            )
            _, violations = license_gate.scan_directory(root)
            self.assertEqual(violations, [])

            # Inject escaping symlink and unapproved contrib symlink.
            os.symlink(str(outside), root / "lib" / "libz.so.1")
            os.symlink("plpgsql.so", root / "lib" / "postgresql" / "hstore.so")
            _, violations = license_gate.scan_directory(root)
            kinds = {v.kind for v in violations}
            self.assertIn("invalid_symlink", kinds)
            self.assertIn("unallowlisted_contrib_module", kinds)

    def test_macho_missing_minos_rpath_validation_and_extra_load_cmds(self) -> None:
        # Missing minos -> missing_macos_minos violation.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(["/usr/lib/libSystem.B.dylib"], minos=None)
            )
            _, violations = license_gate.scan_directory(root, expected_macho_arch="arm64")
            self.assertTrue(any(v.kind == "missing_macos_minos" for v in violations))

        # @rpath/ requires non-empty compliant LC_RPATH.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "lib").mkdir()
            (root / "lib" / "libpq.5.dylib").write_bytes(
                make_synthetic_macho64(["/usr/lib/libSystem.B.dylib"], minos=(11, 0, 0))
            )
            # Empty LC_RPATH -> blocked.
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib", "@rpath/libpq.5.dylib"],
                    minos=(11, 0, 0),
                    rpaths=[],
                )
            )
            _, violations = license_gate.scan_directory(root)
            self.assertTrue(any(v.kind == "unallowlisted_dependency" for v in violations))

            # Valid @loader_path/../lib LC_RPATH -> passes.
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib", "@rpath/libpq.5.dylib"],
                    minos=(11, 0, 0),
                    rpaths=["@loader_path/../lib"],
                )
            )
            _, violations = license_gate.scan_directory(root)
            self.assertEqual(violations, [])

            # Host-path LC_RPATH -> blocked.
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib", "@rpath/libpq.5.dylib"],
                    minos=(11, 0, 0),
                    rpaths=["/opt/osxcross/target/lib"],
                )
            )
            _, violations = license_gate.scan_directory(root)
            kinds = {v.kind for v in violations}
            self.assertIn("rpath_host_leak", kinds)
            self.assertIn("unallowlisted_dependency", kinds)

        # LC_LAZY_LOAD_DYLIB & LC_LOAD_UPWARD_DYLIB must be parsed and checked.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_macho64(
                    ["/usr/lib/libSystem.B.dylib"],
                    minos=(11, 0, 0),
                    lazy_dylibs=["/usr/lib/libreadline.8.dylib"],
                    upward_dylibs=["/usr/lib/libiconv.2.dylib"],
                )
            )
            _, violations = license_gate.scan_directory(root)
            details = " ".join(v.detail for v in violations if v.kind == "forbidden_dependency")
            self.assertIn("libreadline.8.dylib", details)
            self.assertIn("libiconv.2.dylib", details)

    def test_pe_rsrc_manifest_and_delay_import_fail_closed(self) -> None:
        # 1. Raw XML bytes appended outside .rsrc must NOT satisfy manifest verification.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres.exe").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll"])
                + pg_build.render_windows_utf8_manifest("18.7").encode("utf-8")
            )
            _, violations = license_gate.scan_directory(
                root, expected_pe_machine="amd64", require_windows_utf8_manifest=True
            )
            self.assertTrue(any(v.kind == "missing_utf8_manifest" for v in violations))

        # 2. RT_MANIFEST missing longPathAware=true must fail.
        partial_manifest = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
    </windowsSettings>
  </application>
</assembly>"""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres.exe").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll"], manifest_xml=partial_manifest)
            )
            _, violations = license_gate.scan_directory(
                root, expected_pe_machine="amd64", require_windows_utf8_manifest=True
            )
            self.assertTrue(any(v.kind == "missing_utf8_manifest" for v in violations))

        # 3. Delay Import Table (DataDirectory[13]) forbidden DLL must be caught.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres.exe").write_bytes(
                make_synthetic_pe64(
                    ["KERNEL32.dll"],
                    delay_dlls=["libreadline8.dll"],
                    manifest_xml=pg_build.render_windows_utf8_manifest("18.7"),
                )
            )
            _, violations = license_gate.scan_directory(
                root, expected_pe_machine="amd64", require_windows_utf8_manifest=True
            )
            self.assertTrue(
                any(
                    v.kind == "forbidden_dependency" and "libreadline8.dll" in v.detail
                    for v in violations
                )
            )

    def test_binary_format_mismatch_and_truncated_parsers_fail_closed(self) -> None:
        # Format mismatch: ELF scanned with Windows PE / macOS expectations must fail-closed.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_elf64(["libc.so.6"], rpath="$ORIGIN/../lib")
            )
            _, v_pe = license_gate.scan_directory(
                root, expected_pe_machine="amd64", require_windows_utf8_manifest=True
            )
            self.assertTrue(any(v.kind == "binary_format_mismatch" for v in v_pe))
            self.assertTrue(any(v.kind == "missing_windows_executables" for v in v_pe))

            _, v_mac = license_gate.scan_directory(root, expected_macho_arch="arm64")
            self.assertTrue(any(v.kind == "binary_format_mismatch" for v in v_mac))

        # Truncated ELF, truncated Mach-O, and unmapped PE import_rva must raise ValueError / binary_parse_error.
        trunc_elf = make_synthetic_elf64(["libc.so.6"])[:-16]
        with self.assertRaises(ValueError):
            license_gate.parse_elf(trunc_elf)

        trunc_macho = make_synthetic_macho64(["/usr/lib/libSystem.B.dylib"])[:-8]
        with self.assertRaises(ValueError):
            license_gate.parse_macho_info(trunc_macho)

        bad_pe = bytearray(make_synthetic_pe64(["KERNEL32.dll"]))
        # Corrupt DataDirectory[1].VirtualAddress to unmapped RVA 0x999900.
        struct.pack_into("<I", bad_pe, 0x80 + 24 + 112 + 8, 0x999900)
        with self.assertRaises(ValueError):
            license_gate.parse_pe_info(bytes(bad_pe))

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "bin" / "postgres").write_bytes(trunc_elf)
            _, violations = license_gate.scan_directory(root)
            self.assertTrue(any(v.kind == "binary_parse_error" for v in violations))

    def test_macos_aarch64_missing_codesign_fails_and_json_out(self) -> None:
        # Missing codesign & rcodesign must fail-closed on macos-aarch64.
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            (out_dir / "bin").mkdir()
            (out_dir / "lib").mkdir()
            with (
                mock.patch.object(packer, "find_macos_tool", return_value="/usr/bin/install_name_tool"),
                mock.patch.object(packer.shutil, "which", return_value=None),
                self.assertRaises(SystemExit),
            ):
                packer.relocate_macos_macho(out_dir, None, target="macos-aarch64")

        # --json-out writes full JSON report while keeping non-zero exit & report on failure.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "runtime"
            (root / "bin").mkdir(parents=True)
            (root / "bin" / "postgres").write_bytes(
                make_synthetic_elf64(["libc.so.6", "libreadline.so.8"], rpath="$ORIGIN/../lib")
            )
            json_out = Path(tmp) / "reports" / "license.json"
            rc = license_gate.main([str(root), "--json-out", str(json_out)])
            self.assertEqual(rc, 1)
            self.assertTrue(json_out.is_file())
            report = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertFalse(report["passed"])
            self.assertTrue(
                any(v["kind"] == "forbidden_dependency" for v in report["violations"])
            )


if __name__ == "__main__":
    unittest.main()
