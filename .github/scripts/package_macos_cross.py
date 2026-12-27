#!/usr/bin/env python3
"""Assemble, ad-hoc codesign (with Hardened Runtime + entitlements), and package
a cross-compiled macOS Stravia Desktop binary on a Linux x64 host.

Produces the same release artifacts as native macOS Tauri bundling:
  - <basename>.dmg
  - <basename>.app.tar.gz
  - <basename>.app.tar.gz.sig (when updater signing is enabled)
"""

from __future__ import annotations

import argparse
from collections import deque
from collections.abc import Iterator
from concurrent.futures import Future, ThreadPoolExecutor
import hashlib
import json
import os
import plistlib
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import zlib
from pathlib import Path

REQUIRED_ENTITLEMENT = "com.apple.security.cs.allow-unsigned-executable-memory"
PG_TOOLS = ("postgres", "initdb", "pg_ctl")
ARCH_FILE_MARKERS = {
    "arm64": ("Mach-O 64-bit", "arm64"),
    "x86_64": ("Mach-O 64-bit", "x86_64"),
}

UDIF_SECTOR_SIZE = 512
UDIF_CHUNK_SECTORS = 2048  # 1 MiB per zlib chunk (matches hdiutil UDZO)
UDIF_CHUNK_BYTES = UDIF_SECTOR_SIZE * UDIF_CHUNK_SECTORS
UDIF_CHECKSUM_TYPE_CRC32 = 2
UDIF_CHECKSUM_SIZE_BITS = 32
UDIF_CHUNK_RAW = 0x00000001
UDIF_CHUNK_ZLIB = 0x80000005
UDIF_CHUNK_TERM = 0xFFFFFFFF
UDIF_ENTIRE_DEVICE_DESCRIPTOR = 0xFFFFFFFE
UDIF_FLAG_FLATTENED = 1
UDIF_IMAGE_VARIANT_DEVICE = 1
UDIF_KOLY_VERSION = 4
UDIF_KOLY_SIZE = 512
UDIF_MISH_VERSION = 1
UDIF_BUFFERS_NEEDED = UDIF_CHUNK_SECTORS + 8
UDIF_WHOLE_DISK_NAME = "whole disk (unknown partition : 0)"


def verify_macho_architecture(binary: Path, expected_arch: str) -> None:
    if expected_arch not in ARCH_FILE_MARKERS:
        raise SystemExit(f"Unsupported macOS architecture: {expected_arch}")
    output = subprocess.check_output(["file", "-b", str(binary)], text=True).strip()
    markers = ARCH_FILE_MARKERS[expected_arch]
    if not all(marker in output for marker in markers):
        raise SystemExit(
            f"Binary {binary} does not match expected Mach-O {expected_arch} format: {output}"
        )


def build_info_plist(
    *,
    product_name: str,
    executable_name: str,
    identifier: str,
    version: str,
    min_system_version: str = "11.0",
) -> bytes:
    payload = {
        "CFBundleDevelopmentRegion": "English",
        "CFBundleDisplayName": product_name,
        "CFBundleExecutable": executable_name,
        "CFBundleIconFile": "icon.icns",
        "CFBundleIdentifier": identifier,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": product_name,
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "CSResourcesFileMapped": True,
        "LSMinimumSystemVersion": min_system_version,
        "LSRequiresCarbon": False,
        "NSHighResolutionCapable": True,
    }
    return plistlib.dumps(payload, fmt=plistlib.FMT_XML, sort_keys=True)


def pg_macho_files(pg: Path) -> Iterator[Path]:
    # 动态库和扩展先于依赖它们的工具签名。
    for path in sorted((pg / "lib").rglob("*")):
        if path.suffix in (".dylib", ".so") and path.is_file():
            yield path
    yield from sorted((pg / "bin").iterdir())


def assemble_app_bundle(
    *,
    binary: Path,
    tauri_conf: Path,
    icon_icns: Path,
    staging_dir: Path,
    version: str,
    expected_arch: str,
    pg_sidecar_dir: Path | None = None,
    skip_pg_sidecar: bool = False,
) -> Path:
    config = json.loads(tauri_conf.read_text(encoding="utf-8"))
    product_name = config["productName"]
    identifier = config["identifier"]
    min_system = (
        config.get("bundle", {}).get("macOS", {}).get("minimumSystemVersion") or "11.0"
    )

    app_dir = staging_dir / f"{product_name}.app"
    contents = app_dir / "Contents"
    macos_dir = contents / "MacOS"
    resources_dir = contents / "Resources"
    macos_dir.mkdir(parents=True, exist_ok=True)
    resources_dir.mkdir(parents=True, exist_ok=True)

    exe_name = "stravia-desktop"
    dst_bin = macos_dir / exe_name
    shutil.copy2(binary, dst_bin)
    dst_bin.chmod(dst_bin.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    shutil.copy2(icon_icns, resources_dir / "icon.icns")
    if not skip_pg_sidecar:
        source = pg_sidecar_dir or tauri_conf.parent / "pg18"
        if source.is_symlink() or not source.is_dir():
            raise SystemExit(f"Missing pg18 directory or unexpected symlink: {source}")
        pg = resources_dir / "pg18"
        # 保留链接本身以便拒绝，绝不复制链接指向的外部内容。
        shutil.copytree(source, pg, symlinks=True)
        for path in pg.rglob("*"):
            if path.is_symlink():
                raise SystemExit(f"Unexpected pg18 symlink: {path}")
        for required in [pg / "lib/libpq.5.dylib", *(pg / "bin" / tool for tool in PG_TOOLS)]:
            if not required.is_file():
                raise SystemExit(f"Missing pg18 file: {required}")
        for path in pg_macho_files(pg):
            verify_macho_architecture(path, expected_arch)
    (contents / "Info.plist").write_bytes(
        build_info_plist(
            product_name=product_name,
            executable_name=exe_name,
            identifier=identifier,
            version=version,
            min_system_version=min_system,
        )
    )
    return app_dir


def sign_and_verify_app(app_dir: Path, entitlements: Path) -> None:
    rcodesign = shutil.which("rcodesign")
    if not rcodesign:
        raise SystemExit("rcodesign (apple-codesign) is required to sign macOS bundles on Linux")

    pg = app_dir / "Contents/Resources/pg18"
    sign = [rcodesign, "sign", "--code-signature-flags", "runtime"]
    if pg.is_dir():
        for path in pg_macho_files(pg):
            subprocess.run([*sign, str(path)], check=True)
    subprocess.run(
        [*sign, "--entitlements-xml-path", str(entitlements), str(app_dir)],
        check=True,
    )

    executable = app_dir / "Contents" / "MacOS" / "stravia-desktop"
    info = subprocess.check_output(
        [rcodesign, "print-signature-info", str(executable)],
        text=True,
    )
    if "RUNTIME" not in info and "0x10000" not in info:
        raise SystemExit(
            f"Signed macOS executable missing Hardened Runtime flag:\n{info}"
        )
    if REQUIRED_ENTITLEMENT not in info:
        raise SystemExit(
            f"Signed macOS executable missing required entitlement {REQUIRED_ENTITLEMENT}:\n{info}"
        )
    if pg.is_dir():
        info = subprocess.check_output(
            [rcodesign, "print-signature-info", str(pg / "bin/postgres")], text=True
        )
        if "RUNTIME" not in info and "0x10000" not in info:
            raise SystemExit("Signed postgres missing Hardened Runtime flag")
        if REQUIRED_ENTITLEMENT in info:
            raise SystemExit("Signed postgres inherited the desktop memory entitlement")


def create_updater_archive(
    app_dir: Path,
    output_tar_gz: Path,
    *,
    compresslevel: int = 6,
    skip_pg_sidecar: bool = False,
) -> None:
    output_tar_gz.parent.mkdir(parents=True, exist_ok=True)
    tar_bin = shutil.which("tar")
    pigz_bin = shutil.which("pigz")
    if tar_bin and pigz_bin:
        subprocess.run(
            [
                tar_bin,
                "-C",
                str(app_dir.parent),
                "-I",
                f"{pigz_bin} -{compresslevel}",
                "-cf",
                str(output_tar_gz),
                app_dir.name,
            ],
            check=True,
        )
    else:
        with tarfile.open(output_tar_gz, "w:gz", compresslevel=compresslevel) as archive:
            archive.add(app_dir, arcname=app_dir.name)
    # Verify archive integrity immediately.
    with tarfile.open(output_tar_gz, "r:gz") as archive:
        expected = [f"{app_dir.name}/Contents/MacOS/stravia-desktop"]
        if not skip_pg_sidecar:
            expected.extend(f"{app_dir.name}/Contents/Resources/pg18/bin/{tool}" for tool in PG_TOOLS)
        for entry in expected:
            try:
                member = archive.getmember(entry)
            except KeyError:
                raise SystemExit(f"Updater archive missing {entry}") from None
            if not member.isfile() or not member.mode & 0o111:
                raise SystemExit(f"Expected regular executable in updater archive: {entry}")


def sign_updater_archive(archive_path: Path, tauri_cli_version: str) -> Path:
    sig_path = archive_path.with_name(f"{archive_path.name}.sig")
    if not os.environ.get("TAURI_SIGNING_PRIVATE_KEY"):
        raise SystemExit("TAURI_SIGNING_PRIVATE_KEY is required to sign updater archive")
    subprocess.run(
        [
            "bunx",
            "--bun",
            f"@tauri-apps/cli@{tauri_cli_version}",
            "signer",
            "sign",
            str(archive_path),
        ],
        check=True,
    )
    if not sig_path.is_file() or not sig_path.read_text(encoding="utf-8").strip():
        raise SystemExit(f"Expected non-empty updater signature at {sig_path}")
    return sig_path


def _pack_udif_checksum(crc32_value: int) -> bytes:
    return struct.pack(
        ">III124s",
        UDIF_CHECKSUM_TYPE_CRC32,
        UDIF_CHECKSUM_SIZE_BITS,
        crc32_value & 0xFFFFFFFF,
        b"",
    )


def _compress_udzo_chunk(chunk: bytes, compression_level: int) -> tuple[int, bytes]:
    compressed = zlib.compress(chunk, level=compression_level)
    if len(compressed) < len(chunk):
        return UDIF_CHUNK_ZLIB, compressed
    return UDIF_CHUNK_RAW, chunk


def convert_raw_image_to_udzo_dmg(
    raw_image: Path,
    output_dmg: Path,
    *,
    compression_level: int = 6,
    max_workers: int | None = None,
) -> None:
    """Wrap a raw whole-disk image (e.g., genisoimage output) in a standard
    zlib-compressed Apple UDIF (UDZO) .dmg container."""
    raw_size = raw_image.stat().st_size
    if raw_size == 0:
        raise ValueError(f"Cannot build UDZO DMG from empty image: {raw_image}")

    workers = max_workers if max_workers is not None else min(8, os.cpu_count() or 1)
    workers = max(1, workers)

    output_dmg.parent.mkdir(parents=True, exist_ok=True)
    runs: list[tuple[int, int, int, int, int, int]] = []
    sector_cursor = 0
    data_offset = 0
    raw_crc = 0
    data_fork_crc = 0

    def _read_padded_chunks(src) -> Iterator[tuple[int, bytes]]:
        while True:
            chunk = src.read(UDIF_CHUNK_BYTES)
            if not chunk:
                break
            remainder = len(chunk) % UDIF_SECTOR_SIZE
            if remainder:
                chunk += b"\x00" * (UDIF_SECTOR_SIZE - remainder)
            yield len(chunk) // UDIF_SECTOR_SIZE, chunk

    with raw_image.open("rb") as src, output_dmg.open("wb") as dst:
        if workers == 1:
            for sector_count, chunk in _read_padded_chunks(src):
                raw_crc = zlib.crc32(chunk, raw_crc)
                chunk_type, payload = _compress_udzo_chunk(chunk, compression_level)
                dst.write(payload)
                data_fork_crc = zlib.crc32(payload, data_fork_crc)
                runs.append((chunk_type, 0, sector_cursor, sector_count, data_offset, len(payload)))
                sector_cursor += sector_count
                data_offset += len(payload)
        else:
            # Bound in-flight chunks to avoid buffering the entire ISO in RAM while saturating CPU cores.
            max_inflight = workers * 2
            inflight: deque[tuple[int, Future[tuple[int, bytes]]]] = deque()

            def _drain_one() -> None:
                nonlocal sector_cursor, data_offset, data_fork_crc
                sector_count, future = inflight.popleft()
                chunk_type, payload = future.result()
                dst.write(payload)
                data_fork_crc = zlib.crc32(payload, data_fork_crc)
                runs.append((chunk_type, 0, sector_cursor, sector_count, data_offset, len(payload)))
                sector_cursor += sector_count
                data_offset += len(payload)

            with ThreadPoolExecutor(max_workers=workers) as executor:
                for sector_count, chunk in _read_padded_chunks(src):
                    raw_crc = zlib.crc32(chunk, raw_crc)
                    inflight.append(
                        (sector_count, executor.submit(_compress_udzo_chunk, chunk, compression_level))
                    )
                    if len(inflight) >= max_inflight:
                        _drain_one()
                while inflight:
                    _drain_one()

        runs.append((UDIF_CHUNK_TERM, 0, sector_cursor, 0, data_offset, 0))

        total_sectors = sector_cursor
        data_fork_length = data_offset
        raw_crc &= 0xFFFFFFFF
        data_fork_crc &= 0xFFFFFFFF

        blkx_header = struct.pack(
            ">4sIQQQII24s",
            b"mish",
            UDIF_MISH_VERSION,
            0,
            total_sectors,
            0,
            UDIF_BUFFERS_NEEDED,
            UDIF_ENTIRE_DEVICE_DESCRIPTOR,
            b"",
        )
        blkx_bytes = b"".join(
            [
                blkx_header,
                _pack_udif_checksum(raw_crc),
                struct.pack(">I", len(runs)),
                *(struct.pack(">IIQQQQ", *run) for run in runs),
            ]
        )

        xml_plist = plistlib.dumps(
            {
                "resource-fork": {
                    "blkx": [
                        {
                            "Attributes": "0x0050",
                            "CFName": UDIF_WHOLE_DISK_NAME,
                            "Data": blkx_bytes,
                            "ID": "0",
                            "Name": UDIF_WHOLE_DISK_NAME,
                        }
                    ],
                    "plst": [],
                }
            },
            fmt=plistlib.FMT_XML,
            sort_keys=True,
        )
        xml_offset = data_fork_length
        dst.write(xml_plist)

        master_crc = zlib.crc32(struct.pack(">I", raw_crc)) & 0xFFFFFFFF
        segment_id = hashlib.sha256(
            struct.pack(">QQII", total_sectors, data_fork_length, raw_crc, data_fork_crc)
        ).digest()[:16]

        koly = b"".join(
            [
                struct.pack(
                    ">4sIIIQQQQQII16s",
                    b"koly",
                    UDIF_KOLY_VERSION,
                    UDIF_KOLY_SIZE,
                    UDIF_FLAG_FLATTENED,
                    0,
                    0,
                    data_fork_length,
                    0,
                    0,
                    1,
                    1,
                    segment_id,
                ),
                _pack_udif_checksum(data_fork_crc),
                struct.pack(">QQ120s", xml_offset, len(xml_plist), b""),
                _pack_udif_checksum(master_crc),
                struct.pack(">IQ12s", UDIF_IMAGE_VARIANT_DEVICE, total_sectors, b""),
            ]
        )
        if len(koly) != UDIF_KOLY_SIZE:
            raise AssertionError(f"Expected 512-byte koly trailer, got {len(koly)} bytes")
        dst.write(koly)


def create_dmg(app_dir: Path, output_dmg: Path, volume_name: str) -> None:
    genisoimage = shutil.which("genisoimage") or shutil.which("mkisofs")
    if not genisoimage:
        raise SystemExit("genisoimage (cdrkit) is required to build macOS .dmg images on Linux")

    output_dmg.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as dmg_stage:
        work = Path(dmg_stage)
        stage = work / "root"
        stage.mkdir()
        raw_iso = work / "raw.iso"
        shutil.copytree(app_dir, stage / app_dir.name, symlinks=True)
        os.symlink("/Applications", stage / "Applications")
        subprocess.run(
            [
                genisoimage,
                "-quiet",
                "-V",
                volume_name,
                "-D",
                "-R",
                "-apple",
                "-no-pad",
                "-o",
                str(raw_iso),
                str(stage),
            ],
            check=True,
        )
        convert_raw_image_to_udzo_dmg(raw_iso, output_dmg)
    if not output_dmg.is_file() or output_dmg.stat().st_size <= UDIF_KOLY_SIZE:
        raise SystemExit(f"Failed to create non-empty UDZO DMG: {output_dmg}")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Package and codesign cross-compiled macOS Stravia Desktop on Linux"
    )
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--arch", choices=["arm64", "x86_64"], required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument(
        "--tauri-conf",
        type=Path,
        default=Path("backend/apps/stravia-desktop/tauri.conf.json"),
    )
    parser.add_argument(
        "--entitlements",
        type=Path,
        default=Path("backend/apps/stravia-desktop/Entitlements.plist"),
    )
    parser.add_argument(
        "--icon",
        type=Path,
        default=Path("backend/apps/stravia-desktop/icons/icon.icns"),
    )
    parser.add_argument("--tauri-cli-version", default="2.13.0")
    parser.add_argument(
        "--skip-updater-sign",
        action="store_true",
        help="Skip Tauri updater .sig generation (for CI/local dry-run validation)",
    )
    pg = parser.add_mutually_exclusive_group()
    pg.add_argument("--pg-sidecar-dir", type=Path, help="Default: pg18 next to tauri.conf.json")
    pg.add_argument("--skip-pg-sidecar", action="store_true", help="CI smoke only; omit PostgreSQL")
    args = parser.parse_args(argv)
    if args.skip_pg_sidecar and not args.skip_updater_sign:
        parser.error("--skip-pg-sidecar requires --skip-updater-sign")
    return args


def main(argv: list[str] | None = None) -> None:
    args = parse_args(argv)
    binary = args.binary.resolve(strict=True)
    verify_macho_architecture(binary, args.arch)

    suffix = "darwin-aarch64" if args.arch == "arm64" else "darwin-x86_64"
    basename = f"stravia-desktop-v{args.version}-{suffix}"
    args.output_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp)
        app_dir = assemble_app_bundle(
            binary=binary,
            tauri_conf=args.tauri_conf,
            icon_icns=args.icon,
            staging_dir=stage,
            version=args.version,
            expected_arch=args.arch,
            pg_sidecar_dir=args.pg_sidecar_dir,
            skip_pg_sidecar=args.skip_pg_sidecar,
        )
        sign_and_verify_app(app_dir, args.entitlements)

        archive_path = args.output_dir / f"{basename}.app.tar.gz"
        create_updater_archive(app_dir, archive_path, skip_pg_sidecar=args.skip_pg_sidecar)
        if not args.skip_updater_sign:
            sign_updater_archive(archive_path, args.tauri_cli_version)

        dmg_path = args.output_dir / f"{basename}.dmg"
        create_dmg(app_dir, dmg_path, volume_name=app_dir.stem)

    print(f"Packaged macOS {suffix} release assets in {args.output_dir}")


if __name__ == "__main__":
    main()
