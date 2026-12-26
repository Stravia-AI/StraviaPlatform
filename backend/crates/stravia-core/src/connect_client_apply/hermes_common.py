"""Stravia extension for Hermes Agent. Never read configuration from the workspace."""
from __future__ import annotations

import json
import logging
import os
import urllib.parse
from typing import Any

import httpx
from hermes_constants import get_hermes_home

logger = logging.getLogger(__name__)
_MIB = 1024 * 1024


def _read_stravia_config() -> dict[str, Any]:
    home = get_hermes_home()
    if not home.is_absolute():
        raise ValueError("HERMES_HOME must be absolute")
    path = home / "stravia.json"
    try:
        config = json.loads(path.read_text(encoding="utf-8"))
    except ValueError:
        raise ValueError(f"Invalid Stravia configuration in {path}") from None
    if not isinstance(config, dict):
        raise ValueError(f"Invalid Stravia configuration in {path}")

    host = config.get("host")
    api_key = config.get("apiKey")
    web_search = config.get("webSearch")
    image_generation = config.get("imageGeneration")

    if (
        not isinstance(host, str)
        or not isinstance(api_key, str)
        or not api_key
        or any(ch.isspace() for ch in api_key)
        or api_key.startswith("!")
        or not isinstance(web_search, bool)
        or not isinstance(image_generation, bool)
    ):
        raise ValueError(f"Invalid Stravia configuration in {path}")

    parsed = urllib.parse.urlsplit(host)
    if (
        parsed.scheme not in ("http", "https")
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
        or parsed.query
        or parsed.fragment
    ):
        raise ValueError(f"Invalid Stravia host in {path}")

    config["host"] = host.rstrip("/")
    return config


# 模型提供方和工具是两个独立加载的插件。每次加载只读一份配置，避免切换时混用密钥和地址。
_CONFIG = _read_stravia_config()


def _request(path: str, timeout: float, limit: int, **kwargs: Any) -> Any:
    """Use Hermes's HTTP client. Never redirect, retry, or echo an untrusted error body."""
    try:
        with httpx.stream(
            "POST" if kwargs else "GET", f"{_CONFIG['host']}/{path}",
            headers={"Authorization": f"Bearer {_CONFIG['apiKey']}", "X-Stravia-Client": "hermes"},
            timeout=timeout, follow_redirects=False, **kwargs,
        ) as response:
            if response.status_code != 200:
                raise RuntimeError(f"Stravia {path} (HTTP {response.status_code})")
            raw = bytearray()
            for chunk in response.iter_bytes():
                if len(raw) + len(chunk) > limit:
                    raise RuntimeError(f"Stravia {path}: response too large")
                raw.extend(chunk)
    except httpx.HTTPError:
        raise RuntimeError(f"Stravia {path}: request failed") from None
    try:
        return json.loads(raw.decode("utf-8"))
    except ValueError:
        raise RuntimeError(f"Stravia {path}: invalid JSON response") from None


def _catalog(purpose: str, timeout: float = 15.0) -> list[tuple[str, str, dict[str, Any]]]:
    result = _request("v1/models", timeout, 4 * _MIB)
    if not isinstance(result, dict) or not isinstance(result.get("data"), list):
        raise RuntimeError("Missing Stravia model catalog")
    models = []
    for item in result["data"]:
        meta = item.get("stravia") if isinstance(item, dict) else None
        if not isinstance(meta, dict):
            raise RuntimeError("Missing Stravia model metadata")
        if meta.get("purpose") != purpose:
            continue
        model_id = item.get("id")
        if not isinstance(model_id, str) or not model_id.strip():
            raise RuntimeError("Invalid Stravia model")
        name = item.get("display_name")
        models.append((model_id, name if isinstance(name, str) and name.strip() else model_id, meta))
    return models
