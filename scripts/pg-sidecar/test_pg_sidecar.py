#!/usr/bin/env python3
"""Unit tests for Stravia PostgreSQL 18 sidecar build, prune, and license gate scripts."""

from __future__ import annotations

import json
import struct
import sys
import tempfile
import unittest
from pathlib import Path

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
    minos: tuple[int, int, int] = (11, 0, 0),
    rpaths: list[str] = (),
) -> bytes:
    """Construct a minimal valid little-endian Mach-O 64-bit binary."""
    cmds = bytearray()
    ncmds = 0

    for dep in dylibs:
        raw = dep.encode("utf-8") + b"\x00"
        name_off = 24
        cmdsize = (name_off + len(raw) + 7) & ~7
        cmds.extend(struct.pack("<IIIIII", 0xC, cmdsize, name_off, 0, 0, 0))
        cmds.extend(raw)
        cmds.extend(b"\x00" * (cmdsize - name_off - len(raw)))
        ncmds += 1

    for rp in rpaths:
        raw = rp.encode("utf-8") + b"\x00"
        path_off = 12
        cmdsize = (path_off + len(raw) + 7) & ~7
        cmds.extend(struct.pack("<III", 0x8000001C, cmdsize, path_off))
        cmds.extend(raw)
        cmds.extend(b"\x00" * (cmdsize - path_off - len(raw)))
        ncmds += 1

    packed_minos = (minos[0] << 16) | (minos[1] << 8) | minos[2]
    # LC_BUILD_VERSION (0x32), cmdsize=24, platform=1 (macOS)
    cmds.extend(struct.pack("<IIIIII", 0x32, 24, 1, packed_minos, packed_minos, 0))
    ncmds += 1

    hdr = struct.pack(
        "<IIIIIIII",
        0xFEEDFACF,  # MH_MAGIC_64
        0x0100000C,  # CPU_TYPE_ARM64
        0,
        2,  # MH_EXECUTE
        ncmds,
        len(cmds),
        0,
        0,
    )
    return hdr + bytes(cmds)


def make_synthetic_pe64(dlls: list[str]) -> bytes:
    """Construct a minimal valid PE32+ binary with an Import Directory table."""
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
    rdata = bytes(descs) + bytes(names_blob)

    opt_hdr_size = 112 + 16 * 8  # PE32+ standard + 16 data directories
    opt = bytearray(opt_hdr_size)
    struct.pack_into("<H", opt, 0, 0x20B)  # PE32+
    struct.pack_into("<I", opt, 108, 16)  # NumberOfRvaAndSizes
    # DataDirectory[1] = Import Table (offset 112 + 8)
    struct.pack_into("<II", opt, 112 + 8, sec_rva, len(descs))

    pe_hdr = b"PE\x00\x00" + struct.pack(
        "<HHIIIHH",
        0x8664,  # AMD64
        1,  # NumberOfSections
        0,
        0,
        0,
        opt_hdr_size,
        0x0022,
    )
    sec_hdr = struct.pack(
        "<8sIIIIIIHHI",
        b".rdata\x00\x00",
        len(rdata),
        sec_rva,
        len(rdata),
        sec_raw_off,
        0,
        0,
        0,
        0,
        0x40000040,
    )
    header_block = bytes(dos) + pe_hdr + bytes(opt) + sec_hdr
    assert len(header_block) <= sec_raw_off
    return header_block + b"\x00" * (sec_raw_off - len(header_block)) + rdata


class BuildPlanTests(unittest.TestCase):
    def test_all_six_targets_disable_forbidden_features(self) -> None:
        for target in pg_build.SUPPORTED_TARGETS:
            plan = pg_build.build_plan_for_target(
                target=target,
                pg_version="18.7",
                source_dir=Path("/src/postgresql-18.7"),
                build_dir=Path("/tmp/build"),
            )
            for opt, val in pg_build.FORBIDDEN_FEATURE_OPTIONS:
                self.assertIn(f"-D{opt}={val}", plan.meson_args)
            self.assertIn("-Dssl=none", plan.meson_args)
            self.assertIn("-Duuid=none", plan.meson_args)
            if target.startswith("macos-"):
                self.assertEqual(plan.env_overrides["MACOSX_DEPLOYMENT_TARGET"], "11.0")
            if target.startswith("windows-"):
                self.assertTrue(plan.requires_utf8_manifest)
                self.assertTrue(plan.requires_vc_redist)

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

    def test_windows_utf8_manifest_contains_active_code_page(self) -> None:
        xml = pg_build.render_windows_utf8_manifest("18.7")
        self.assertIn("<activeCodePage", xml)
        self.assertIn("UTF-8</activeCodePage>", xml)
        self.assertIn("<longPathAware", xml)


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
            (root / "bin" / "libpq.dll").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll", "WS2_32.dll", "VCRUNTIME140.dll"])
            )
            (root / "bin" / "postgres.exe").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll", "ADVAPI32.dll", "WS2_32.dll", "VCRUNTIME140.dll"])
            )
            _, violations = license_gate.scan_directory(root)
            self.assertEqual(violations, [])

            (root / "bin" / "bad.exe").write_bytes(
                make_synthetic_pe64(["KERNEL32.dll", "libiconv-2.dll", "unknown_vendor.dll"])
            )
            _, violations = license_gate.scan_directory(root)
            kinds = {v.kind for v in violations}
            self.assertIn("forbidden_dependency", kinds)
            self.assertIn("unallowlisted_dependency", kinds)


class PruneAndPackTests(unittest.TestCase):
    def test_prune_keeps_only_minimal_runtime_and_writes_manifest(self) -> None:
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
            for m in (*packer.CORE_PKGLIB_MODULES, "utf8_and_gb18030", "hstore"):
                (stage / "lib" / "postgresql" / f"{m}.so").write_bytes(
                    make_synthetic_elf64(["libc.so.6"])
                )
            for f in packer.CORE_SHARE_FILES:
                (stage / "share" / "postgresql" / f).write_text("sql", encoding="utf-8")
            for ext in ("plpgsql", "pg_trgm", "hstore"):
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
            self.assertFalse((out / "lib" / "postgresql" / "hstore.so").exists())
            self.assertTrue((out / "lib" / "postgresql" / "pg_trgm.so").is_file())
            self.assertFalse(
                (out / "share" / "postgresql" / "tsearch_data" / "xsyn_sample.rules").exists()
            )
            self.assertTrue((out / "NOTICE").is_file())
            loaded = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(loaded["pg_major"], 18)
            self.assertEqual(loaded["file_count"], manifest["file_count"])


if __name__ == "__main__":
    unittest.main()
