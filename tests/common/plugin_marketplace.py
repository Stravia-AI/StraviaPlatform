from __future__ import annotations

import argparse
import json
import threading
from collections import Counter
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlsplit

CATALOG = "stravia-plugin-catalog.json"
PUBLIC_KEY = "stravia-plugin-catalog.pub"
REPOSITORY = "fixture/plugins"
REPOSITORY_ID = 424242
OFFICIAL_REPOSITORY_ID = 1350654373


@dataclass
class RequestGate:
    """Hold matching HTTP responses until released; fail bounded waits explicitly."""

    entered: threading.Event = field(default_factory=threading.Event)
    released: threading.Event = field(default_factory=threading.Event)

    def wait_until_entered(self, timeout: float = 15) -> None:
        """Wait for a real request to reach the gate, raising if none arrives."""
        assert self.entered.wait(timeout), "marketplace request did not reach the gate"

    def release(self) -> None:
        """Release current and subsequent requests held by this gate."""
        self.released.set()


class MarketplaceFixture(ThreadingHTTPServer):
    """Signed isolated source with bounded event gates and observable HTTP counts."""

    daemon_threads = True

    def __init__(
        self, fixtures: Path, port: int = 0, *, repository_id: int = REPOSITORY_ID,
    ) -> None:
        self.fixtures = fixtures
        self.repository_id = repository_id
        self.versions = [1]
        self.variants: dict[int, str] = {}
        self.rotated = False
        self.corrupt_artifact = False
        self.artifact_status: int | None = None
        self.prerelease_versions: set[int] = set()
        self._condition = threading.Condition()
        self._counts: Counter[tuple[str, int | None]] = Counter()
        self._gates: dict[tuple[str, int | None], RequestGate] = {}
        super().__init__(("127.0.0.1", port), _Handler)

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.server_address[1]}"

    def gate(self, kind: str = "artifact", version: int | None = None) -> RequestGate:
        """Gate artifact/catalog/signature/key/releases responses, optionally by version."""
        gate = RequestGate()
        with self._condition:
            self._gates[kind, version] = gate
        return gate

    def request_count(self, kind: str = "artifact", version: int | None = None) -> int:
        """Return the number of requests received, including blocked or failed ones."""
        with self._condition:
            return sum(count for (item, release), count in self._counts.items()
                       if item == kind and (version is None or release == version))

    def wait_for_requests(self, kind: str, count: int, *, version: int | None = None, timeout: float = 15) -> None:
        """Wait without polling until at least count matching HTTP requests arrive."""
        with self._condition:
            assert self._condition.wait_for(
                lambda: self.request_count(kind, version) >= count, timeout,
            ), f"expected {count} {kind} requests for {version}"

    def before_response(self, kind: str, version: int | None) -> bool:
        """Record one request and wait at its configured gate; false means gate timeout."""
        with self._condition:
            self._counts[kind, version] += 1
            gate = self._gates.get((kind, version), self._gates.get((kind, None)))
            self._condition.notify_all()
        if gate is None:
            return True
        gate.entered.set()
        return gate.released.wait(30)

    def directory(self, version: int) -> Path:
        return self.fixtures / self.variants.get(
            version, "rotated" if self.rotated and version == 2 else f"v{version}",
        )

    def release(self, version: int) -> dict[str, object]:
        """Describe existing signed files, retaining their exact signed release tag."""
        directory = self.directory(version)
        catalog = json.loads((directory / CATALOG).read_text())
        names = [CATALOG, f"{CATALOG}.minisig", PUBLIC_KEY, catalog["releases"][0]["artifact"]["filename"]]
        tag = catalog["release_tag"]
        prefix = f"{self.base_url}/api/v1/plugin-repositories/{REPOSITORY}/releases/{tag}/assets"
        return {
            "id": 1000 + version,
            "tag_name": tag,
            "html_url": f"https://github.com/{REPOSITORY}/releases/tag/{tag}",
            "draft": False,
            "prerelease": version in self.prerelease_versions,
            "published_at": "2026-01-01T00:00:00Z",
            "assets": [
                {"id": version * 100 + index, "name": name, "size": (directory / name).stat().st_size,
                 "browser_download_url": f"{prefix}/{name}"}
                for index, name in enumerate(names)
            ],
        }

    def start(self) -> None:
        """Serve the isolated fixture on a daemon thread."""
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def close(self) -> None:
        """Release pending handlers before shutting down the fixture."""
        with self._condition:
            for gate in self._gates.values():
                gate.release()
        self.shutdown()
        self.server_close()


class _Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt: str, *args: object) -> None:
        return

    def do_GET(self) -> None:  # noqa: N802
        server = self.server
        assert isinstance(server, MarketplaceFixture)
        path = unquote(urlsplit(self.path).path)
        prefix = f"/api/v1/plugin-repositories/{REPOSITORY}"
        payload: bytes | None = None
        content_type = "application/json"
        kind, requested_version = "repository", None
        if path in {prefix, f"/repositories/{server.repository_id}", f"/repos/{REPOSITORY}"}:
            payload = json.dumps({"id": server.repository_id, "full_name": REPOSITORY, "private": False, "mirrored": True}).encode()
        elif path in {f"{prefix}/releases", f"/repositories/{server.repository_id}/releases", f"/repos/{REPOSITORY}/releases"}:
            kind = "releases"
            payload = json.dumps([server.release(version) for version in server.versions]).encode()
        elif path.startswith(f"{prefix}/releases/"):
            remainder = path.removeprefix(f"{prefix}/releases/").split("/")
            if len(remainder) == 3 and remainder[1] == "assets":
                tag, _, filename = remainder
                # Historical immutable assets remain available after discovery moves on.
                versions = set(server.versions) | {
                    int(directory.name[1:]) for directory in server.fixtures.glob("v[0-9]*")
                    if directory.is_dir() and directory.name[1:].isdigit()
                }
                for version in sorted(versions):
                    release = server.release(version)
                    if tag == release["tag_name"] and any(asset["name"] == filename for asset in release["assets"]):
                        requested_version = version
                        payload = (server.directory(version) / filename).read_bytes()
                        if filename.endswith(".zst"):
                            kind = "artifact"
                            content_type = "application/zstd"
                            if server.corrupt_artifact:
                                payload = payload[:-1] + bytes([payload[-1] ^ 1])
                        elif filename == CATALOG:
                            kind = "catalog"
                        else:
                            kind = "key" if filename == PUBLIC_KEY else "signature"
                            content_type = "text/plain"
                        break
        status = 200 if payload is not None else 404
        if not server.before_response(kind, requested_version):
            status = 504
        elif kind == "artifact" and server.artifact_status is not None:
            status = server.artifact_status
        if status != 200:
            payload = b'{"code":"fixture_unavailable","message":"Isolated fixture request failed"}'
        assert payload is not None
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(payload)))
        self.send_header("connection", "close")
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            # Cancellation of a gated download is an expected consumer action.
            return


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--fixtures", type=Path, required=True)
    parser.add_argument("--port", type=int, required=True)
    args = parser.parse_args()
    fixture = MarketplaceFixture(args.fixtures, args.port)
    fixture.versions = [2, 1]
    print(f"Marketplace fixture ready: {fixture.base_url}", flush=True)
    try:
        fixture.serve_forever()
    finally:
        fixture.server_close()
