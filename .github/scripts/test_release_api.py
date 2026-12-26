#!/usr/bin/env python3
"""Unit tests for .github/scripts/release_api.py (GitHub & Forgejo modes)."""

from __future__ import annotations

import http.client
import json
import sys
import tempfile
import threading
import unittest
import urllib.error
from email import policy
from email.parser import BytesParser
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from unittest import mock
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_api as api  # noqa: E402


class MockForgeHandler(BaseHTTPRequestHandler):
    state: dict = {}

    def log_message(self, format: str, *args) -> None:  # noqa: A003
        return

    def _send(self, code: int, body: object | None = None) -> None:
        raw = json.dumps(body).encode("utf-8") if body is not None else b""
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        if raw:
            self.wfile.write(raw)

    def do_GET(self) -> None:  # noqa: N802
        if self.path == "/api/v1/repos/o/r/releases/assets/11":
            self._send(200, {"data": 1})
            return
        if self.path in ("/api/v1/repos/o/r/releases/tags/v1.0.0", "/api/v1/repos/o/r/releases/42"):
            rel = self.state.get("release")
            self._send(200, rel) if rel else self._send(404, {"message": "not found"})
            return
        if self.path == "/api/v1/repos/o/r/releases?per_page=100":
            rel = self.state.get("release")
            self._send(200, [rel] if rel else [])
            return
        url = urlsplit(self.path)
        if url.path == "/api/v1/repos/o/r/releases/42/assets":
            query = parse_qs(url.query)
            page = int(query.get("page", [1])[0])
            limit = int(query.get("limit", query.get("per_page", [30]))[0])
            self._send(200, self.state.get("assets", [])[(page - 1) * limit:page * limit])
            return
        self._send(404, {"path": self.path})

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        if self.path == "/api/v1/repos/o/r/releases":
            payload = json.loads(body.decode("utf-8"))
            self.state["release"] = {
                "id": 42,
                "upload_url": f"http://127.0.0.1:{self.server.server_port}/uploads/42/assets{{?name,label}}",
                **payload,
            }
            self._send(201, self.state["release"])
            return
        url = urlsplit(self.path)
        if url.path not in ("/api/v1/repos/o/r/releases/42/assets", "/uploads/42/assets"):
            self._send(404, {"path": self.path})
            return
        name = parse_qs(url.query)["name"][0]
        if url.path.startswith("/api/"):
            header = f"Content-Type: {self.headers['Content-Type']}\r\n\r\n".encode()
            message = BytesParser(policy=policy.default).parsebytes(header + body)
            part, = message.iter_parts()
            body = part.get_payload(decode=True)
            self.state.setdefault("uploaded_forgejo", []).append(name)
        else:
            self.state.setdefault("uploaded_github", []).append((name, body))
        assets = self.state.setdefault("assets", [])
        asset_id = max((item["id"] for item in assets), default=0) + 1
        asset = {"id": asset_id, "name": name, "size": len(body)}
        assets.append(asset)
        self._send(201, asset)

    def do_PATCH(self) -> None:  # noqa: N802
        length = int(self.headers.get("Content-Length", "0"))
        payload = json.loads(self.rfile.read(length).decode("utf-8"))
        self.state["last_patch"] = payload
        self.state["release"].update(payload)
        self._send(200, self.state["release"])

    def do_DELETE(self) -> None:  # noqa: N802
        platform = "forgejo" if "/releases/42/assets/" in self.path else "github"
        asset_id = int(self.path.rsplit("/", 1)[-1])
        assets = self.state.get("assets", [])
        for index, asset in enumerate(assets):
            if asset["id"] == asset_id:
                del assets[index]
                self.state.setdefault(f"deleted_{platform}", []).append(asset_id)
                self._send(204)
                return
        self._send(404)


class ReleaseApiTests(unittest.TestCase):
    def setUp(self) -> None:
        MockForgeHandler.state = {}
        self.server = HTTPServer(("127.0.0.1", 0), MockForgeHandler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.api_url = f"http://127.0.0.1:{self.server.server_port}/api/v1"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def test_component_releases_never_replace_latest_or_public_assets(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "test", platform="github")
        for tag in ("cli-v1.0.0", "plugins-20261222.1"):
            MockForgeHandler.state = {}
            with tempfile.TemporaryDirectory() as tmp:
                (Path(tmp) / "SHA256SUMS").write_bytes(b"checksums")
                if tag.startswith("plugins-"):
                    (Path(tmp) / api.CATALOG).write_bytes(b"{}")
                    (Path(tmp) / api.SIGNATURE).write_bytes(b"signature")
                draft = api.sync_draft_release(client, tag, tag, "notes", False, Path(tmp))
                self.assertEqual(draft["make_latest"], "false")
                del MockForgeHandler.state["release"]["make_latest"]
                with (mock.patch.object(client, "download_github_asset", side_effect=[b"{}", b"signature"]),
                      mock.patch.object(api.subprocess, "run")):
                    self.assertEqual(api.publish_release(client, tag, False, Path(tmp))["make_latest"], "false")
                with self.assertRaisesRegex(RuntimeError, "published"):
                    api.sync_draft_release(client, tag, tag, "changed", False, Path(tmp))
                self.assertFalse(MockForgeHandler.state["release"]["draft"])

    def test_draft_with_missing_extra_duplicate_or_resized_assets_stays_private(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "test", platform="github")
        tag = "cli-v1.0.0"
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / "cli.zip").write_bytes(b"archive")
            api.sync_draft_release(client, tag, tag, "notes", False, directory)
            asset, = MockForgeHandler.state["assets"]
            for remote in ([], [asset, dict(asset, id=5, name="extra.zip")],
                           [asset, dict(asset, id=6)], [dict(asset, size=1)]):
                MockForgeHandler.state["assets"] = remote
                with self.assertRaises(ValueError):
                    api.publish_release(client, tag, False, directory)
                self.assertTrue(MockForgeHandler.state["release"]["draft"])

    def test_draft_catalog_substitution_or_bad_signature_blocks_publication(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "test", platform="github")
        tag = "plugins-20261222.1"
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / api.CATALOG).write_bytes(b'{"version":1}')
            (directory / api.SIGNATURE).write_bytes(b"signature")
            api.sync_draft_release(client, tag, tag, "notes", False, directory)
            with (mock.patch.object(client, "download_github_asset", side_effect=[b'{"version":2}', b"signature"]),
                  mock.patch.object(api.subprocess, "run"),
                  self.assertRaisesRegex(ValueError, "differs from local")):
                api.publish_release(client, tag, False, directory)
            with (mock.patch.object(client, "download_github_asset", side_effect=[b'{"version":1}', b"signature"]),
                  mock.patch.object(api.subprocess, "run", side_effect=api.subprocess.CalledProcessError(1, "minisign")),
                  self.assertRaises(api.subprocess.CalledProcessError)):
                api.publish_release(client, tag, False, directory)
            self.assertTrue(MockForgeHandler.state["release"]["draft"])

    def test_create_conflict_cannot_reopen_a_public_release(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "test", platform="github")
        with mock.patch.object(client, "request_json", side_effect=[RuntimeError(), {"draft": False}]):
            with self.assertRaisesRegex(RuntimeError, "published"):
                client.create_release("cli-v1.0.0", "CLI", "notes", True, False)

    def test_download_checks_declared_and_actual_asset_lengths(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "test", platform="github")
        raw = b'{"data": 1}'
        asset = {"id": 11, "name": "catalog", "size": len(raw)}
        self.assertEqual(client.download_github_asset(asset, 100), raw)
        for size in (0, len(raw) - 1, len(raw) + 1, 101):
            with self.assertRaises(ValueError):
                client.download_github_asset(dict(asset, size=size), 100)

    def test_detect_platform(self) -> None:
        self.assertEqual(api.detect_platform("https://api.github.com"), "github")
        self.assertEqual(api.detect_platform("https://codeberg.org/api/v1"), "forgejo")
        self.assertEqual(api.detect_platform("https://git.internal/api/v1"), "forgejo")
        self.assertEqual(api.detect_platform("http://127.0.0.1:8080/api/v1", "github"), "github")

    def test_get_release_notes_and_preserve_draft_body(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "ghp_tok", platform="github")
        self.assertIsNone(api.get_release_notes(client, "v1.0.0"))

        MockForgeHandler.state["release"] = {
            "id": 42,
            "tag_name": "v1.0.0",
            "draft": True,
            "body": "<!-- stravia-release-notes:v1 -->\ncustom draft notes",
            "upload_url": f"http://127.0.0.1:{self.server.server_port}/uploads/42/assets{{?name,label}}",
        }
        self.assertEqual(
            api.get_release_notes(client, "v1.0.0"),
            "<!-- stravia-release-notes:v1 -->\ncustom draft notes",
        )

        with tempfile.TemporaryDirectory() as tmp:
            assets_dir = Path(tmp)
            (assets_dir / "latest.json").write_text('{"ok":true}', encoding="utf-8")
            api.sync_draft_release(client, "v1.0.0", "Stravia v1.0.0", None, False, assets_dir)
            self.assertNotIn("draft", MockForgeHandler.state["last_patch"])

        self.assertEqual(
            MockForgeHandler.state["release"]["body"],
            "<!-- stravia-release-notes:v1 -->\ncustom draft notes",
        )

    def test_unrelated_forgejo_asset_is_preserved_and_blocks_publish(self) -> None:
        MockForgeHandler.state["assets"] = [
            {"id": 1, "name": "stravia-vendor-old.wasm.zst"},
            {"id": 2, "name": "latest.json"},
            {"id": 3, "name": "keep-unrelated.txt", "size": 12},
        ]
        client = api.ReleaseClient(self.api_url, "o/r", "tok", platform="forgejo")
        with tempfile.TemporaryDirectory() as tmp:
            assets_dir = Path(tmp)
            (assets_dir / "latest.json").write_text("{}", encoding="utf-8")
            (assets_dir / "SHA256SUMS.txt").write_text("abc", encoding="utf-8")
            api.sync_draft_release(client, "v1.0.0", "Stravia v1.0.0", "notes", False, assets_dir)
            with self.assertRaisesRegex(ValueError, "Remote draft assets"):
                api.publish_release(client, "v1.0.0", False, assets_dir)
            self.assertTrue(MockForgeHandler.state["release"]["draft"])
            self.assertIn("keep-unrelated.txt", {asset["name"] for asset in client.list_assets(42)})

        self.assertEqual(MockForgeHandler.state["deleted_forgejo"], [1, 2])
        self.assertEqual(MockForgeHandler.state["uploaded_forgejo"], ["SHA256SUMS.txt", "latest.json"])

    def test_sync_draft_and_publish_forgejo(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "test", platform="forgejo")
        MockForgeHandler.state["assets"] = [{"id": 1, "name": "latest.json", "size": 55}]
        with tempfile.TemporaryDirectory() as tmp:
            assets_dir = Path(tmp)
            (assets_dir / "latest.json").write_bytes(b"{}")
            (assets_dir / "SHA256SUMS.txt").write_bytes(b"abc")
            api.sync_draft_release(client, "v1.0.0", "Stravia v1.0.0", "notes", False, assets_dir)
            api.publish_release(client, "v1.0.0", False, assets_dir)
        self.assertFalse(MockForgeHandler.state["release"]["draft"])

    def test_sync_draft_and_publish_github(self) -> None:
        MockForgeHandler.state["assets"] = [
            {"id": 10, "name": "stravia-plugin-catalog.json"},
            {"id": 11, "name": "latest.json"},
        ]
        client = api.ReleaseClient(self.api_url, "o/r", "ghp_tok", platform="github")
        with tempfile.TemporaryDirectory() as tmp:
            assets_dir = Path(tmp)
            (assets_dir / "latest.json").write_text('{"ok":true}', encoding="utf-8")
            api.sync_draft_release(client, "v1.0.0", "Stravia v1.0.0", "notes", False, assets_dir)
            self.assertTrue(MockForgeHandler.state["release"]["draft"])
            api.publish_release(client, "v1.0.0", False, assets_dir)

        self.assertEqual(MockForgeHandler.state["deleted_github"], [10, 11])
        self.assertEqual(MockForgeHandler.state["uploaded_github"], [("latest.json", b'{"ok":true}')])

        self.assertFalse(MockForgeHandler.state["release"]["draft"])

    def test_request_json_retries_transient_disconnect_and_502(self) -> None:
        client = api.ReleaseClient(
            self.api_url,
            "o/r",
            "ghp_tok",
            platform="github",
            max_attempts=3,
            base_delay=0.0,
        )
        MockForgeHandler.state["release"] = {
            "id": 42,
            "tag_name": "v1.0.0",
            "draft": True,
            "body": "ok",
            "upload_url": f"http://127.0.0.1:{self.server.server_port}/uploads/42/assets{{?name,label}}",
        }
        real_urlopen = api.urllib.request.urlopen
        calls = {"n": 0}

        def flaky_urlopen(req, timeout=60):
            calls["n"] += 1
            if calls["n"] == 1:
                raise http.client.RemoteDisconnected("Remote end closed connection without response")
            if calls["n"] == 2:
                raise urllib.error.HTTPError(req.full_url, 502, "Bad Gateway", {}, None)
            return real_urlopen(req, timeout=timeout)

        with mock.patch.object(api.urllib.request, "urlopen", side_effect=flaky_urlopen):
            release = client.request_json("GET", "/releases/tags/v1.0.0")
        self.assertEqual(calls["n"], 3)
        self.assertEqual(release["id"], 42)

    def test_request_json_fails_fast_on_non_transient_401(self) -> None:
        client = api.ReleaseClient(
            self.api_url,
            "o/r",
            "ghp_tok",
            platform="github",
            max_attempts=4,
            base_delay=0.0,
        )
        calls = {"n": 0}

        def unauthorized(req, timeout=60):
            calls["n"] += 1
            raise urllib.error.HTTPError(req.full_url, 401, "Unauthorized", {}, None)

        with mock.patch.object(api.urllib.request, "urlopen", side_effect=unauthorized):
            with self.assertRaises(RuntimeError):
                client.request_json("GET", "/releases/tags/v1.0.0")
        self.assertEqual(calls["n"], 1)

    def test_asset_changes_stop_when_release_published_after_lookup(self) -> None:
        client = api.ReleaseClient(self.api_url, "o/r", "test", platform="github")
        draft = client.create_release("cli-v1.0.0", "CLI", "notes", True, False)
        MockForgeHandler.state["release"]["draft"] = False
        with self.assertRaisesRegex(RuntimeError, "published"):
            client.delete_asset(42, 1)
        with self.assertRaisesRegex(RuntimeError, "published"):
            client.upload_asset(draft, Path(__file__))
        self.assertNotIn("deleted_github", MockForgeHandler.state)
        self.assertNotIn("uploaded_github", MockForgeHandler.state)

    def test_publication_during_retry_stops_asset_mutations(self) -> None:
        real_urlopen = api.urllib.request.urlopen
        for method in ("DELETE", "POST"):
            with self.subTest(method=method):
                client = api.ReleaseClient(self.api_url, "o/r", "test", platform="github", base_delay=0)
                draft = client.create_release("cli-v1.0.0", "CLI", "notes", True, False)
                MockForgeHandler.state["assets"] = [{"id": 1, "name": Path(__file__).name}]
                attempts = []

                def disconnect(req, timeout):
                    if req.method == method:
                        attempts.append(req.method)
                        MockForgeHandler.state["release"]["draft"] = False
                        raise ConnectionResetError("published during disconnect")
                    return real_urlopen(req, timeout=timeout)

                with mock.patch.object(api.urllib.request, "urlopen", side_effect=disconnect):
                    with self.assertRaisesRegex(RuntimeError, "published"):
                        if method == "DELETE":
                            client.delete_asset(42, 1)
                        else:
                            client.upload_asset(draft, Path(__file__))
                self.assertEqual(attempts, [method])
                self.assertNotIn("deleted_github", MockForgeHandler.state)

    def test_upload_asset_cleans_partial_asset_after_disconnect(self) -> None:
        MockForgeHandler.state["assets"] = []
        client = api.ReleaseClient(
            self.api_url,
            "o/r",
            "ghp_tok",
            platform="github",
            max_attempts=3,
            base_delay=0.0,
        )
        release = {
            "id": 42,
            "tag_name": "v1.0.0",
            "draft": True,
            "body": "notes",
            "upload_url": f"http://127.0.0.1:{self.server.server_port}/uploads/42/assets{{?name,label}}",
        }
        MockForgeHandler.state["release"] = release
        real_urlopen = api.urllib.request.urlopen
        upload_attempts = {"n": 0}

        def flaky_upload(req, timeout=60):
            if "/uploads/42/assets" in req.full_url:
                upload_attempts["n"] += 1
                if upload_attempts["n"] == 1:
                    # Simulate GitHub leaving a partial starter asset behind on disconnect.
                    MockForgeHandler.state["assets"].append({"id": 99, "name": "bundle.tar.gz"})
                    raise ConnectionResetError("Connection reset by peer")
            return real_urlopen(req, timeout=timeout)

        with tempfile.TemporaryDirectory() as tmp:
            asset = Path(tmp) / "bundle.tar.gz"
            asset.write_bytes(b"payload")
            with mock.patch.object(api.urllib.request, "urlopen", side_effect=flaky_upload):
                client.upload_asset(release, asset)

        self.assertEqual(upload_attempts["n"], 2)
        self.assertEqual(MockForgeHandler.state["deleted_github"], [99])
        self.assertEqual(MockForgeHandler.state["uploaded_github"], [("bundle.tar.gz", b"payload")])


if __name__ == "__main__":
    unittest.main()
