"""Isolate irreversible first-currency configuration from USD billing scenarios."""

import pytest

from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_projects import _data, _input

pytestmark = [pytest.mark.e2e, pytest.mark.admin]


def test_account_currency_preferences_and_preview(cli, admin_env, tmp_path):
    authorize(cli, admin_env)
    assert _data(cli, "currency", "get")["custom"] is None
    source = _input(tmp_path, {"symbol": "¥", "usd_rate": "7"})
    assert _data(cli, "currency", "set", "--input", source, "--yes")["custom"]["first_rate"] == "7"
    assert _data(cli, "account", "background") is None
    owner = _data(cli, "account", "preferences")["owner"]
    _input(tmp_path, {"owner": owner, "theme": "dark"})
    assert _data(cli, "account", "set-preferences", "--input", source, "--yes") == {"ok": True}
    assert _data(cli, "account", "preferences")["theme"] == "dark"
    _input(tmp_path, {"owner": owner, "custom": {"previous": None, "value": {
        "revision": "v1", "name": "pic", "position": 5, "highlight": 10,
        "image": {"mime": "image/png", "data": "invalid-image-content"}}}})
    for option in ("--dry-run", "--yes"):
        result = cli("account", "set-preferences", "--input", source, option)
        assert "invalid-image-content" not in result.stdout + result.stderr
        assert result.returncode == (0 if option == "--dry-run" else 1)
    _input(tmp_path, {"type": "monthly", "day": 1, "time": "01:00", "timezone": "UTC"})
    assert _data(cli, "spend", "preview", "--input", source)["next_reset_at"]
