#!/usr/bin/env python3
"""Unified GitHub & Forgejo Release API client.

Uses only the Python standard library so release workflows run identically on
both GitHub Actions and Forgejo Actions without `gh` or `tea` CLI dependencies.
"""

from __future__ import annotations

import argparse
import http.client
import json
import mimetypes
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from collections.abc import Callable
from pathlib import Path
from typing import Any

TRANSIENT_HTTP_CODES = frozenset({408, 429, 500, 502, 503, 504})
TRANSIENT_NETWORK_ERRORS = (
    urllib.error.URLError,
    http.client.HTTPException,
    TimeoutError,
    OSError,
)

CATALOG = "stravia-plugin-catalog.json"
SIGNATURE = CATALOG + ".minisig"
PUBLIC_KEY = Path(__file__).resolve().parents[2] / "backend/crates/stravia-core/assets/stravia-plugin-catalog.pub"
STALE_PLUGIN_ASSET_PREFIX = "stravia-vendor-"
STALE_PLUGIN_ASSET_SUFFIX = ".wasm.zst"
STALE_PLUGIN_EXACT_NAMES = {
    CATALOG,
    SIGNATURE,
    "stravia-plugin-catalog.pub",
}


def is_stale_plugin_asset(name: str) -> bool:
    return name in STALE_PLUGIN_EXACT_NAMES or (
        name.startswith(STALE_PLUGIN_ASSET_PREFIX)
        and name.endswith(STALE_PLUGIN_ASSET_SUFFIX)
    )


def detect_platform(api_url: str, override: str = "auto") -> str:
    if override in ("github", "forgejo"):
        return override
    host = (urllib.parse.urlparse(api_url).hostname or "").lower()
    if host == "api.github.com" or host.endswith(".github.com"):
        return "github"
    return "forgejo"


def require_draft(release: dict[str, Any]) -> None:
    if release.get("draft") is not True or release.get("published_at"):
        raise RuntimeError("Cannot modify an already published release")


class ReleaseClient:
    """Release REST API client compatible with both GitHub and Forgejo."""

    def __init__(
        self,
        api_url: str,
        repository: str,
        token: str,
        platform: str = "auto",
        max_attempts: int = 4,
        base_delay: float = 3.0,
        sleep_fn: Callable[[float], None] = time.sleep,
    ) -> None:
        self.api_url = api_url.rstrip("/")
        self.base_url = f"{self.api_url}/repos/{repository}"
        self.token = token
        self.platform = detect_platform(self.api_url, platform)
        self.max_attempts = max(1, max_attempts)
        self.base_delay = max(0.0, base_delay)
        self._sleep = sleep_fn

    def _backoff(self, attempt: int, action: str, reason: object) -> None:
        delay = self.base_delay * attempt
        print(
            f"[release_api] transient error during {action} "
            f"(attempt {attempt}/{self.max_attempts}): {reason}; retrying in {delay:.1f}s...",
            file=sys.stderr,
            flush=True,
        )
        if delay > 0:
            self._sleep(delay)

    def _headers(self, content_type: str | None = "application/json") -> dict[str, str]:
        if self.platform == "github":
            headers = {
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {self.token}",
                "X-GitHub-Api-Version": "2022-11-28",
            }
        else:
            headers = {
                "Accept": "application/json",
                "Authorization": f"token {self.token}",
            }
        if content_type:
            headers["Content-Type"] = content_type
        return headers

    def request_json(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        allow_404: bool = False,
        draft_id: int | None = None,
        response_headers: dict[str, str] | None = None,
    ) -> Any:
        data = json.dumps(payload).encode("utf-8") if payload is not None else None
        headers = self._headers("application/json" if data is not None else None)
        url = f"{self.base_url}{path}"

        for attempt in range(1, self.max_attempts + 1):
            if draft_id is not None:
                self.require_remote_draft(draft_id)
            req = urllib.request.Request(url, data=data, headers=headers, method=method)
            try:
                with urllib.request.urlopen(req, timeout=60) as resp:
                    body = resp.read()
                    if response_headers is not None:
                        response_headers.update((k.lower(), v) for k, v in resp.headers.items())
                    return json.loads(body.decode("utf-8")) if body else None
            except urllib.error.HTTPError as err:
                try:
                    if allow_404 and err.code == 404:
                        return None
                    detail = err.read().decode("utf-8", errors="replace")
                finally:
                    err.close()
                if err.code in TRANSIENT_HTTP_CODES and attempt < self.max_attempts:
                    self._backoff(attempt, f"{method} {path}", f"HTTP {err.code}")
                    continue
                raise RuntimeError(
                    f"{self.platform} API {method} {path} failed ({err.code}): {detail}"
                ) from err
            except TRANSIENT_NETWORK_ERRORS as err:
                if attempt < self.max_attempts:
                    self._backoff(attempt, f"{method} {path}", err)
                    continue
                raise RuntimeError(
                    f"{self.platform} API {method} {path} failed after {attempt} attempts: {err}"
                ) from err

        raise AssertionError("unreachable")

    def require_remote_draft(self, release_id: int) -> None:
        require_draft(self.request_json("GET", f"/releases/{release_id}"))

    def get_release_by_tag(self, tag: str) -> dict[str, Any] | None:
        encoded = urllib.parse.quote(tag, safe="")
        release = self.request_json("GET", f"/releases/tags/{encoded}", allow_404=True)
        if release is not None or self.platform != "github":
            return release
        # GitHub's /releases/tags/{tag} omits draft releases; scan /releases to find drafts.
        releases = self.request_json("GET", "/releases?per_page=100") or []
        for candidate in releases:
            if candidate.get("tag_name") == tag:
                return candidate
        return None

    def create_release(
        self, tag: str, title: str, body: str, draft: bool, prerelease: bool
    ) -> dict[str, Any]:
        payload = {
            "tag_name": tag,
            "name": title,
            "body": body,
            "draft": draft,
            "prerelease": prerelease,
        }
        if self.platform == "github" and tag.startswith(("plugins-", "cli-v")):
            payload["make_latest"] = "false"
        try:
            return self.request_json("POST", "/releases", payload=payload)
        except RuntimeError:
            # A disconnect after the server already created the draft can surface
            # as HTTP 422 (already_exists) on retry; reconcile with the created draft.
            existing = self.get_release_by_tag(tag)
            if existing is not None:
                require_draft(existing)
                return self.update_release(
                    tag=tag,
                    release_id=int(existing["id"]),
                    draft=draft,
                    prerelease=prerelease,
                    title=title,
                    body=body,
                )
            raise

    def update_release(
        self,
        tag: str,
        release_id: int,
        draft: bool,
        prerelease: bool,
        title: str | None = None,
        body: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"prerelease": prerelease}
        # PATCH may publish a draft, but must never turn a release back into one.
        if not draft:
            payload["draft"] = False
        if self.platform == "github" and tag.startswith(("plugins-", "cli-v")):
            payload["make_latest"] = "false"
        if title is not None:
            payload["name"] = title
        if body is not None:
            payload["body"] = body
        return self.request_json(
            "PATCH", f"/releases/{release_id}", payload=payload, draft_id=release_id
        )

    def download_github_asset(self, asset: dict[str, Any], limit: int) -> bytes:
        size = asset["size"]
        if type(size) is not int or not 0 < size <= limit:
            raise ValueError(f"Invalid asset size: {asset['name']}")
        url = f"{self.base_url}/releases/assets/{int(asset['id'])}"
        request = urllib.request.Request(url, headers={"Accept": "application/octet-stream"})
        # GitHub may redirect to a signed object URL. Never forward API credentials.
        if self.token:
            request.add_unredirected_header("Authorization", f"Bearer {self.token}")
        with urllib.request.urlopen(request, timeout=30) as response:
            content = response.read(size + 1)
            if response.status != 200 or len(content) != size:
                raise ValueError(f"Incomplete or oversized asset: {asset['name']}")
        return content

    def list_assets(self, release_id: int) -> list[dict[str, Any]]:
        result = self.request_json("GET", f"/releases/{release_id}/assets")
        return list(result or [])

    def delete_asset(self, release_id: int, asset_id: int) -> None:
        prefix = "/releases" if self.platform == "github" else f"/releases/{release_id}"
        self.request_json("DELETE", f"{prefix}/assets/{asset_id}", draft_id=release_id)

    def _delete_named_asset_if_present(self, release_id: int, filename: str) -> None:
        for asset in self.list_assets(release_id):
            if str(asset.get("name", "")) == filename:
                self.delete_asset(release_id, int(asset["id"]))

    def upload_asset(self, release: dict[str, Any], file_path: Path) -> dict[str, Any]:
        filename = file_path.name
        mime_type = mimetypes.guess_type(filename)[0] or "application/octet-stream"
        file_bytes = file_path.read_bytes()
        encoded_name = urllib.parse.quote(filename, safe="")
        release_id = int(release["id"])

        if self.platform == "github":
            upload_template = release.get("upload_url")
            if not upload_template:
                raise RuntimeError("GitHub release payload missing upload_url")
            upload_base = re.sub(r"\{[^}]*\}$", "", str(upload_template))
            url = f"{upload_base}?name={encoded_name}"
            data = file_bytes
            headers = self._headers(mime_type)
        else:
            boundary = f"----StraviaRelease{uuid.uuid4().hex}"
            data = (
                f"--{boundary}\r\n"
                f'Content-Disposition: form-data; name="attachment"; filename="{filename}"\r\n'
                f"Content-Type: {mime_type}\r\n\r\n"
            ).encode("utf-8") + file_bytes + f"\r\n--{boundary}--\r\n".encode("utf-8")
            url = f"{self.base_url}/releases/{release_id}/assets?name={encoded_name}"
            headers = self._headers(f"multipart/form-data; boundary={boundary}")

        for attempt in range(1, self.max_attempts + 1):
            if attempt > 1:
                # A dropped upload on GitHub can leave a partial "starter" asset behind
                # that would reject subsequent uploads with HTTP 422 already_exists.
                self._delete_named_asset_if_present(release_id, filename)
            self.require_remote_draft(release_id)
            req = urllib.request.Request(url, data=data, headers=headers, method="POST")
            try:
                with urllib.request.urlopen(req, timeout=300) as resp:
                    resp_body = resp.read()
                    return json.loads(resp_body.decode("utf-8")) if resp_body else {}
            except urllib.error.HTTPError as err:
                try:
                    detail = err.read().decode("utf-8", errors="replace")
                finally:
                    err.close()
                if err.code in TRANSIENT_HTTP_CODES and attempt < self.max_attempts:
                    self._backoff(attempt, f"upload {filename}", f"HTTP {err.code}")
                    continue
                raise RuntimeError(
                    f"Uploading asset {filename} ({self.platform}) failed ({err.code}): {detail}"
                ) from err
            except TRANSIENT_NETWORK_ERRORS as err:
                if attempt < self.max_attempts:
                    self._backoff(attempt, f"upload {filename}", err)
                    continue
                raise RuntimeError(
                    f"Uploading asset {filename} ({self.platform}) failed after {attempt} attempts: {err}"
                ) from err

        raise AssertionError("unreachable")


def get_release_notes(client: ReleaseClient, tag: str) -> str | None:
    release = client.get_release_by_tag(tag)
    if release is None:
        return None
    body = str(release.get("body") or "").strip()
    return body or None


def sync_draft_release(
    client: ReleaseClient,
    tag: str,
    title: str,
    notes: str | None,
    prerelease: bool,
    assets_dir: Path,
) -> dict[str, Any]:
    release = client.get_release_by_tag(tag)
    if release is None:
        if not notes or not notes.strip():
            raise SystemExit(
                f"Cannot create new draft release for {tag} without release notes"
            )
        release = client.create_release(
            tag=tag, title=title, body=notes, draft=True, prerelease=prerelease
        )
    else:
        require_draft(release)
        release = client.update_release(
            tag=tag,
            release_id=int(release["id"]),
            title=title,
            body=notes,
            draft=True,
            prerelease=prerelease,
        )

    require_draft(release)
    release_id = int(release["id"])
    existing_assets = client.list_assets(release_id)
    new_files = sorted(p for p in assets_dir.iterdir() if p.is_file())
    new_names = {p.name for p in new_files}

    for asset in existing_assets:
        name = str(asset.get("name", ""))
        if name in new_names or is_stale_plugin_asset(name):
            client.delete_asset(release_id, int(asset["id"]))

    for file_path in new_files:
        client.upload_asset(release, file_path)

    return release


def pages(client, path):
    # Probe through the first empty page, even after a short page. A repeated
    # page or a short page followed by data cannot be a complete snapshot.
    page_size = 100
    size_key = "limit" if client.platform == "forgejo" else "per_page"
    seen = set()
    page = 1
    expected = False
    while True:
        headers = {}
        batch = client.request_json("GET", f"{path}?{size_key}={page_size}&page={page}",
                                    response_headers=headers)
        if not isinstance(batch, list) or len(batch) > page_size:
            raise ValueError(f"Invalid release page for {path}")
        has_next = 'rel="next"' in headers.get("link", "")
        if not batch:
            if expected or has_next:
                raise ValueError(f"Missing release page for {path}")
            return
        expected = has_next
        if len(seen) != (page - 1) * page_size:
            raise ValueError(f"Incomplete release pagination for {path}")
        for item in batch:
            if item["id"] in seen:
                raise ValueError(f"Repeated release record in {path}")
            seen.add(item["id"])
            yield item
        page += 1


def release_assets(client, release):
    tag = release["tag_name"]
    assets = {}
    for asset in pages(client, f"/releases/{release['id']}/assets"):
        name = asset["name"]
        if name in assets:
            raise ValueError(f"Duplicate asset {name} in {tag}")
        assets[name] = asset
    return assets


def verified_catalog_bytes(client, assets, tag):
    if not {CATALOG, SIGNATURE} <= assets.keys():
        raise ValueError(f"Missing signed catalog in {tag}")
    data = client.download_github_asset(assets[CATALOG], 256 * 1024)
    signature = client.download_github_asset(assets[SIGNATURE], 4096)
    with tempfile.TemporaryDirectory() as work:
        path = Path(work) / CATALOG
        path.write_bytes(data)
        (path.parent / SIGNATURE).write_bytes(signature)
        subprocess.run(["minisign", "-V", "-q", "-p", PUBLIC_KEY, "-m", path], check=True)
    return data


def verify_draft_assets(client, release, assets_dir):
    expected = {path.name: path.stat().st_size for path in assets_dir.iterdir() if path.is_file()}
    assets = release_assets(client, release)
    if not expected or expected != {name: asset["size"] for name, asset in assets.items()}:
        raise ValueError("Remote draft assets do not match local filenames and sizes")
    tag = release["tag_name"]
    if tag.startswith("plugins-"):
        data = verified_catalog_bytes(client, assets, tag)
        if data != (assets_dir / CATALOG).read_bytes():
            raise ValueError("Remote plugin catalog differs from local catalog")


def publish_release(
    client: ReleaseClient,
    tag: str,
    prerelease: bool,
    assets_dir: Path,
    title: str | None = None,
    notes: str | None = None,
) -> dict[str, Any]:
    release = client.get_release_by_tag(tag)
    if release is None:
        raise SystemExit(f"Draft release for tag {tag} does not exist")
    require_draft(release)
    verify_draft_assets(client, release, assets_dir)
    return client.update_release(
        tag=tag,
        release_id=int(release["id"]),
        draft=False,
        prerelease=prerelease,
        title=title,
        body=notes,
    )


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Unified GitHub & Forgejo release management helper"
    )
    sub = parser.add_subparsers(dest="command", required=True)

    for name in ("get-notes", "upsert-draft", "publish"):
        cmd = sub.add_parser(name)
        cmd.add_argument("--api-url", default=os.environ.get("GITHUB_API_URL", ""))
        cmd.add_argument("--repository", default=os.environ.get("GITHUB_REPOSITORY", ""))
        cmd.add_argument("--token", default=os.environ.get("GITHUB_TOKEN", ""))
        cmd.add_argument(
            "--platform",
            choices=("auto", "github", "forgejo"),
            default="auto",
        )
        cmd.add_argument("--tag", required=True)
        if name == "get-notes":
            cmd.add_argument("--output", required=True, type=Path)
        elif name == "upsert-draft":
            cmd.add_argument("--prerelease", default="false")
            cmd.add_argument("--title", required=True)
            cmd.add_argument("--notes-file", default=None, type=Path)
            cmd.add_argument("--assets-dir", required=True, type=Path)
        else:
            cmd.add_argument("--assets-dir", required=True, type=Path)
            cmd.add_argument("--prerelease", default="false")
            cmd.add_argument("--title", default=None)
            cmd.add_argument("--notes-file", default=None, type=Path)

    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if not args.api_url or not args.repository or not args.token:
        raise SystemExit(
            "api-url, repository, and token (GITHUB_API_URL/GITHUB_REPOSITORY/GITHUB_TOKEN) are required"
        )

    client = ReleaseClient(
        args.api_url,
        args.repository,
        args.token,
        platform=args.platform,
    )

    if args.command == "get-notes":
        existing = get_release_notes(client, args.tag)
        if not existing:
            return 1
        args.output.write_text(existing + "\n", encoding="utf-8")
        return 0

    notes = args.notes_file.read_text(encoding="utf-8") if args.notes_file else None
    prerelease = str(args.prerelease).lower() == "true"

    if args.command == "upsert-draft":
        sync_draft_release(
            client=client,
            tag=args.tag,
            title=args.title,
            notes=notes,
            prerelease=prerelease,
            assets_dir=args.assets_dir,
        )
    elif args.command == "publish":
        publish_release(
            client=client,
            assets_dir=args.assets_dir,
            tag=args.tag,
            prerelease=prerelease,
            title=args.title,
            notes=notes,
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
