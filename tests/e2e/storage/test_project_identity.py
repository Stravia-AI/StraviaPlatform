from __future__ import annotations

import base64

import pytest

from tests.common.helpers import http_request
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_usage_statistics import PNG, usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def test_project_identity_and_resource_updates_are_independent(usage_env):
    env = usage_env
    original = admin(env, "GET", "projects/default")
    assert original["icon"] == "orbit"
    created = admin(env, "POST", "projects", {
        "name": "Studio", "icon": "flask-conical", "rpm_limit": 23, "allow_all_models": False,
    })
    assert created["icon"] == "flask-conical"
    path = f"projects/{created['id']}"
    updated = admin(env, "PATCH", path, {"icon": "rocket", "name": "Launch", "description": "Team"})
    assert updated["rpm_limit"] == 23 and not updated["allow_all_models"]
    assert admin(env, "PATCH", path, {"rpm_limit": 31})["icon"] == "rocket"
    for invalid in ("unknown", None, "data:image/svg+xml;base64,PHN2Zy8+", "data:image/png;base64,YWJj",
                    "data:image/png;base64," + "A" * 32768):
        status, _ = http_request("PATCH", f"{env['admin']}/api/v1/{path}", headers=env["auth"],
                                 payload={"icon": invalid, "name": "Invalid"})
        assert 400 <= status < 500
    projects = {item["id"]: item for item in admin(env, "GET", "projects")["items"]}
    assert projects["default"]["icon"] == original["icon"]
    for view in (projects[created["id"]], admin(env, "GET", path)):
        assert (view["icon"], view["name"], view["description"], view["rpm_limit"]) == ("rocket", "Launch", "Team", 31)

    prefix = "data:image/png;base64,"
    png = base64.b64decode(PNG) + b"not part of the icon"
    custom = admin(env, "PATCH", path, {"icon": prefix + base64.b64encode(png).decode()})["icon"]
    assert custom.startswith(prefix)
    pixels = base64.b64decode(custom.removeprefix(prefix), validate=True)
    assert pixels.startswith(b"\x89PNG\r\n\x1a\n") and b"not part of the icon" not in pixels
    assert admin(env, "PATCH", path, {"name": "Studio"})["icon"] == custom
    assert next(p for p in admin(env, "GET", "projects")["items"] if p["id"] == created["id"])["icon"] == custom
    assert admin(env, "PATCH", path, {"icon": "orbit"})["icon"] == "orbit"
    assert admin(env, "GET", path)["icon"] == "orbit"
