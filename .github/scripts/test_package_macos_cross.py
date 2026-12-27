import importlib.util
import json
import os
import plistlib
import struct
import tarfile
import tempfile
import unittest
import zlib
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "package_macos_cross", Path(__file__).with_name("package_macos_cross.py")
)
packager = importlib.util.module_from_spec(spec)
spec.loader.exec_module(packager)


class PackageMacosCrossTests(unittest.TestCase):
    def test_verify_macho_architecture_accepts_expected_and_rejects_elf(self) -> None:
        with patch.object(
            packager.subprocess,
            "check_output",
            return_value="Mach-O 64-bit arm64 executable, flags:<NOUNDEFS|DYLDLINK|TWOLEVEL|PIE>\n",
        ):
            packager.verify_macho_architecture(Path("fake"), "arm64")

        with patch.object(
            packager.subprocess,
            "check_output",
            return_value="ELF 64-bit LSB pie executable, x86-64\n",
        ):
            with self.assertRaises(SystemExit):
                packager.verify_macho_architecture(Path("fake"), "x86_64")

    def make_pg(self, pg: Path) -> None:
        (pg / "bin").mkdir(parents=True)
        for tool in ("postgres", "initdb", "pg_ctl"):
            (pg / "bin" / tool).write_bytes(b"fake-macho")
            (pg / "bin" / tool).chmod(0o755)
        (pg / "lib/postgresql").mkdir(parents=True)
        (pg / "lib/libpq.5.dylib").write_bytes(b"libpq")
        (pg / "lib/postgresql/plpgsql.dylib").write_bytes(b"plpgsql")

    def test_sidecar_required_except_for_explicit_ci_smoke(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "desktop"
            binary.write_bytes(b"desktop")
            conf = root / "tauri.conf.json"
            conf.write_text(json.dumps({"productName": "Stravia", "identifier": "cn.stravia"}))
            args = ["--binary", str(binary), "--icon", str(binary), "--tauri-conf", str(conf),
                    "--arch", "arm64", "--version", "1.0.0", "--output-dir", str(root),
                    "--skip-updater-sign"]
            with (
                patch.object(packager, "verify_macho_architecture"),
                patch.object(packager, "sign_and_verify_app"),
                patch.object(packager, "create_dmg"),
            ):
                with self.assertRaisesRegex(SystemExit, "pg18"):
                    packager.main(args)
                packager.main([*args, "--skip-pg-sidecar"])
                with tarfile.open(next(root.glob("*.app.tar.gz"))) as archive:
                    self.assertFalse(any("/pg18" in name for name in archive.getnames()))
                pg = root / "custom"
                self.make_pg(pg)
                (pg / "alias").symlink_to(pg / "lib")
                with self.assertRaisesRegex(SystemExit, "symlink"):
                    packager.main([*args, "--pg-sidecar-dir", str(pg)])

    def test_sidecar_signed_inside_out_without_desktop_entitlements(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            app = Path(tmp) / "Stravia.app"
            pg = app / "Contents/Resources/pg18"
            self.make_pg(pg)
            main_info = f"RUNTIME {packager.REQUIRED_ENTITLEMENT}"
            with (
                patch.object(packager.shutil, "which", return_value="rcodesign"),
                patch.object(packager.subprocess, "run") as sign,
                patch.object(packager.subprocess, "check_output") as info,
            ):
                info.side_effect = [main_info, "RUNTIME"]
                packager.sign_and_verify_app(app, Path("entitlements"))
                commands = [call.args[0] for call in sign.call_args_list]
                expected = sorted((pg / "lib").rglob("*.dylib")) + sorted((pg / "bin").iterdir())
                self.assertEqual([Path(cmd[-1]) for cmd in commands], [*expected, app])
                for cmd in commands[:-1]:
                    self.assertEqual(cmd[1:-1], ["sign", "--code-signature-flags", "runtime"])
                self.assertIn("--entitlements-xml-path", commands[-1])
                self.assertEqual(info.call_args.args[0][-1], str(pg / "bin/postgres"))
                for invalid in ("unsigned", main_info):
                    info.side_effect = [main_info, invalid]
                    with self.assertRaisesRegex(SystemExit, "postgres"):
                        packager.sign_and_verify_app(app, Path("entitlements"))

    def test_assemble_app_bundle_and_archive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "stravia-desktop"
            binary.write_bytes(b"fake-macho")
            icon = root / "icon.icns"
            icon.write_bytes(b"icns")
            conf = root / "tauri.conf.json"
            conf.write_text(
                json.dumps(
                    {
                        "productName": "Stravia",
                        "identifier": "cn.stravia.agent-infra",
                        "bundle": {"macOS": {"minimumSystemVersion": "12.0"}},
                    }
                ),
                encoding="utf-8",
            )

            self.make_pg(root / "pg18")
            with patch.object(packager, "verify_macho_architecture") as verify:
                app_dir = packager.assemble_app_bundle(
                    binary=binary,
                    tauri_conf=conf,
                    icon_icns=icon,
                    staging_dir=root / "stage",
                    version="0.7.4",
                    expected_arch="arm64",
                )
                checked = {(c.args[0].name, c.args[1]) for c in verify.call_args_list}
                self.assertEqual(checked, {(f.name, "arm64") for f in (root / "pg18").rglob("*") if f.is_file()})
            self.assertEqual(app_dir.name, "Stravia.app")
            info = plistlib.loads((app_dir / "Contents/Info.plist").read_bytes())
            self.assertEqual(info["CFBundleIdentifier"], "cn.stravia.agent-infra")
            self.assertEqual(info["CFBundleShortVersionString"], "0.7.4")
            self.assertEqual(info["LSMinimumSystemVersion"], "12.0")

            archive = root / "out/stravia.app.tar.gz"
            packager.create_updater_archive(app_dir, archive)
            with tarfile.open(archive, "r:gz") as tar:
                self.assertIn("Stravia.app/Contents/MacOS/stravia-desktop", tar.getnames())
                self.assertIn("Stravia.app/Contents/Info.plist", tar.getnames())
                self.assertIn("Stravia.app/Contents/Resources/icon.icns", tar.getnames())
                for tool in ("postgres", "initdb", "pg_ctl"):
                    member = tar.getmember(f"Stravia.app/Contents/Resources/pg18/bin/{tool}")
                    self.assertTrue(member.isfile() and member.mode & 0o111)
            tool = app_dir / "Contents/Resources/pg18/bin/initdb"
            tool.unlink()
            with self.assertRaisesRegex(SystemExit, "initdb"):
                packager.create_updater_archive(app_dir, archive)
            tool.symlink_to("postgres")
            with self.assertRaisesRegex(SystemExit, "initdb"):
                packager.create_updater_archive(app_dir, archive)

    def test_convert_raw_image_to_udzo_dmg_roundtrip_and_checksums(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            raw_path = root / "raw.iso"
            dmg_path = root / "out/stravia.dmg"

            # Chunk 1 (1 MiB): highly compressible -> UDIF_CHUNK_ZLIB.
            # Chunk 2 (1 MiB): incompressible random bytes -> UDIF_CHUNK_RAW fallback.
            # Chunk 3 (700 bytes, non-512-aligned): padded to 1024 bytes -> UDIF_CHUNK_ZLIB.
            chunk1 = b"Stravia macOS DMG payload\n" * (packager.UDIF_CHUNK_BYTES // 26)
            chunk1 = chunk1.ljust(packager.UDIF_CHUNK_BYTES, b"\x00")
            chunk2 = os.urandom(packager.UDIF_CHUNK_BYTES)
            chunk3 = b"tail-sector-" * 58 + b"abcd"  # 700 bytes
            raw_bytes = chunk1 + chunk2 + chunk3
            expected_padded = raw_bytes + b"\x00" * (
                packager.UDIF_SECTOR_SIZE - (len(raw_bytes) % packager.UDIF_SECTOR_SIZE)
            )
            raw_path.write_bytes(raw_bytes)

            packager.convert_raw_image_to_udzo_dmg(raw_path, dmg_path)
            dmg_bytes = dmg_path.read_bytes()
            self.assertLess(len(dmg_bytes), len(raw_bytes))

            koly = dmg_bytes[-512:]
            (
                sig,
                version,
                header_size,
                flags,
                running_offset,
                data_offset,
                data_length,
                rsrc_offset,
                rsrc_length,
                seg_num,
                seg_count,
                seg_id,
            ) = struct.unpack_from(">4sIIIQQQQQII16s", koly, 0)
            self.assertEqual(sig, b"koly")
            self.assertEqual(version, 4)
            self.assertEqual(header_size, 512)
            self.assertEqual(flags, 1)
            self.assertEqual((running_offset, data_offset, rsrc_offset, rsrc_length), (0, 0, 0, 0))
            self.assertEqual((seg_num, seg_count), (1, 1))
            self.assertNotEqual(seg_id, b"\x00" * 16)

            df_type, df_size, df_crc = struct.unpack_from(">III", koly, 80)
            self.assertEqual((df_type, df_size), (2, 32))
            self.assertEqual(df_crc, zlib.crc32(dmg_bytes[:data_length]) & 0xFFFFFFFF)

            xml_offset, xml_length = struct.unpack_from(">QQ", koly, 216)
            self.assertEqual(xml_offset, data_length)
            self.assertEqual(xml_offset + xml_length + 512, len(dmg_bytes))

            master_type, master_size, master_crc = struct.unpack_from(">III", koly, 352)
            image_variant, sector_count = struct.unpack_from(">IQ", koly, 488)
            self.assertEqual((master_type, master_size), (2, 32))
            self.assertEqual(image_variant, 1)
            self.assertEqual(sector_count, len(expected_padded) // 512)

            plist = plistlib.loads(dmg_bytes[xml_offset : xml_offset + xml_length])
            blkx_entries = plist["resource-fork"]["blkx"]
            self.assertEqual(len(blkx_entries), 1)
            mish = blkx_entries[0]["Data"]
            (
                mish_sig,
                mish_ver,
                first_sector,
                mish_sectors,
                mish_data_offset,
                buffers_needed,
                descriptor,
            ) = struct.unpack_from(">4sIQQQII", mish, 0)
            self.assertEqual(mish_sig, b"mish")
            self.assertEqual(mish_ver, 1)
            self.assertEqual(first_sector, 0)
            self.assertEqual(mish_sectors, sector_count)
            self.assertEqual(mish_data_offset, 0)
            self.assertGreaterEqual(buffers_needed, packager.UDIF_CHUNK_SECTORS)
            self.assertEqual(descriptor, packager.UDIF_ENTIRE_DEVICE_DESCRIPTOR)

            blkx_csum_type, blkx_csum_size, blkx_crc = struct.unpack_from(">III", mish, 64)
            self.assertEqual((blkx_csum_type, blkx_csum_size), (2, 32))
            self.assertEqual(blkx_crc, zlib.crc32(expected_padded) & 0xFFFFFFFF)
            self.assertEqual(master_crc, zlib.crc32(struct.pack(">I", blkx_crc)) & 0xFFFFFFFF)

            (run_count,) = struct.unpack_from(">I", mish, 200)
            self.assertEqual(run_count, 4)  # 3 data chunks + terminator
            reconstructed = bytearray()
            chunk_types: list[int] = []
            for idx in range(run_count):
                ctype, _comment, _sstart, scount, coff, clen = struct.unpack_from(
                    ">IIQQQQ", mish, 204 + idx * 40
                )
                chunk_types.append(ctype)
                if ctype == packager.UDIF_CHUNK_ZLIB:
                    reconstructed.extend(zlib.decompress(dmg_bytes[coff : coff + clen]))
                elif ctype == packager.UDIF_CHUNK_RAW:
                    reconstructed.extend(dmg_bytes[coff : coff + clen])
                elif ctype == packager.UDIF_CHUNK_TERM:
                    self.assertEqual((scount, clen), (0, 0))
                else:
                    self.fail(f"Unexpected chunk type: {ctype:#x}")

            self.assertEqual(
                chunk_types,
                [
                    packager.UDIF_CHUNK_ZLIB,
                    packager.UDIF_CHUNK_RAW,
                    packager.UDIF_CHUNK_ZLIB,
                    packager.UDIF_CHUNK_TERM,
                ],
            )
            self.assertEqual(bytes(reconstructed), expected_padded)

    def test_create_dmg_compresses_genisoimage_output_to_udzo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app_dir = root / "Stravia.app"
            (app_dir / "Contents/MacOS").mkdir(parents=True)
            (app_dir / "Contents/MacOS/stravia-desktop").write_bytes(b"A" * 8192)
            out_dmg = root / "out/Stravia.dmg"
            fake_iso = b"ISO9660-PAYLOAD-" * 4096  # 64 KiB

            def fake_run(cmd: list[str], *, check: bool) -> None:
                self.assertTrue(check)
                out_idx = cmd.index("-o") + 1
                iso_target = Path(cmd[out_idx])
                stage_dir = Path(cmd[-1])
                self.assertNotEqual(iso_target, out_dmg)
                self.assertTrue((stage_dir / "Stravia.app").is_dir())
                self.assertTrue((stage_dir / "Applications").is_symlink())
                iso_target.write_bytes(fake_iso)

            with (
                patch.object(packager.shutil, "which", return_value="/usr/bin/genisoimage"),
                patch.object(packager.subprocess, "run", side_effect=fake_run),
            ):
                packager.create_dmg(app_dir, out_dmg, volume_name="Stravia")

            dmg_bytes = out_dmg.read_bytes()
            self.assertEqual(dmg_bytes[-512:-508], b"koly")
            self.assertLess(len(dmg_bytes), len(fake_iso))

    def test_convert_raw_image_to_udzo_dmg_parallel_matches_single_worker(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            raw_path = root / "raw.iso"
            dmg_single = root / "out/single.dmg"
            dmg_parallel = root / "out/parallel.dmg"

            # 6 chunks > max_workers * 2 (4) so bounded in-flight draining is exercised.
            raw_bytes = b"".join(
                [
                    (b"alpha-" * 200_000)[: packager.UDIF_CHUNK_BYTES],
                    os.urandom(packager.UDIF_CHUNK_BYTES),
                    (b"gamma-" * 200_000)[: packager.UDIF_CHUNK_BYTES],
                    (b"delta-" * 200_000)[: packager.UDIF_CHUNK_BYTES],
                    os.urandom(packager.UDIF_CHUNK_BYTES),
                    b"tail-chunk-data" * 30,
                ]
            )
            raw_path.write_bytes(raw_bytes)

            packager.convert_raw_image_to_udzo_dmg(raw_path, dmg_single, max_workers=1)
            packager.convert_raw_image_to_udzo_dmg(raw_path, dmg_parallel, max_workers=2)
            self.assertEqual(dmg_single.read_bytes(), dmg_parallel.read_bytes())

    def test_create_updater_archive_uses_pigz_when_available(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app_dir = root / "stage/Stravia.app"
            (app_dir / "Contents/MacOS").mkdir(parents=True)
            (app_dir / "Contents/MacOS/stravia-desktop").write_bytes(b"macho")
            (app_dir / "Contents/MacOS/stravia-desktop").chmod(0o755)
            archive = root / "out/stravia.app.tar.gz"
            recorded: list[list[str]] = []

            def fake_which(cmd: str) -> str | None:
                return {"tar": "/usr/bin/tar", "pigz": "/usr/bin/pigz"}.get(cmd)

            def fake_run(cmd: list[str], *, check: bool) -> None:
                self.assertTrue(check)
                recorded.append(cmd)
                with tarfile.open(archive, "w:gz", compresslevel=6) as tar:
                    tar.add(app_dir, arcname=app_dir.name)

            with (
                patch.object(packager.shutil, "which", side_effect=fake_which),
                patch.object(packager.subprocess, "run", side_effect=fake_run),
            ):
                packager.create_updater_archive(app_dir, archive, skip_pg_sidecar=True)

            self.assertEqual(len(recorded), 1)
            self.assertIn("-I", recorded[0])
            self.assertIn("/usr/bin/pigz -6", recorded[0])
            self.assertTrue(archive.is_file())


if __name__ == "__main__":
    unittest.main()
