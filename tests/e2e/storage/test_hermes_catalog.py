"""Offline tests for the two independently loaded Hermes plugins."""
import json
import sys
from types import SimpleNamespace

import pytest


def test_hermes_catalog(repo_root, tmp_path, monkeypatch):
    source = repo_root / "backend/crates/stravia-core/src/connect_client_apply"
    (tmp_path / "stravia.json").write_text(json.dumps({
        "host": "https://example.invalid", "apiKey": "fixture", "webSearch": False, "imageGeneration": True,
    }))
    monkeypatch.setitem(sys.modules, "hermes_constants", SimpleNamespace(get_hermes_home=lambda: tmp_path))
    monkeypatch.setitem(sys.modules, "providers", SimpleNamespace(register_provider=lambda profile: None))
    monkeypatch.setitem(sys.modules, "providers.base", SimpleNamespace(ProviderProfile=SimpleNamespace))
    monkeypatch.setitem(sys.modules, "httpx", SimpleNamespace())
    data = [
        {"id": "chat", "stravia": {"purpose": "inference", "input_modalities": ["text"],
            "context_window": 200000, "max_output_tokens": 96000, "thinking": {"levels": ["off", "high", "max"]}}},
        {"id": "clamped", "stravia": {"purpose": "inference", "input_modalities": ["text"],
            "context_window": 272000, "max_output_tokens": 393216}},
        {"id": "no-context", "stravia": {"purpose": "inference", "input_modalities": ["text"],
            "max_output_tokens": 128000}},
        {"id": "plain", "maxTokens": 64000, "stravia": {"purpose": "inference", "input_modalities": ["text"],
            "max_output_tokens": True, "thinking": {"levels": ["off"]}}},
        {"id": "direct", "stravia": {"purpose": "image_generation"}},
        {"id": "invalid", "stravia": {"purpose": "image_generation", "capabilities": {"image_generation_tool": 1}}},
        {"id": "art", "display_name": "Studio", "stravia": {"purpose": "image_generation",
            "capabilities": {"image_generation_tool": True}}},
        {"id": "other", "stravia": {"purpose": "audio_speech"}},
    ]

    def request(path, timeout, limit):
        assert path == "v1/models"
        return {"object": "list", "data": data}

    def plugin(name):
        script = "\n".join((source / f"hermes_{part}.py").read_text() for part in ("common", name))
        namespace = {"__name__": name}
        exec(compile(script, name, "exec"), namespace)
        namespace["_request"] = request
        return namespace

    provider = plugin("provider")
    tools = plugin("tools")
    assert provider["_fetch_catalog"](15) == {
        "chat": {"context_window": 200000, "max_tokens": 96000, "efforts": ("high", "max")},
        "clamped": {"context_window": 272000, "max_tokens": 272000, "efforts": ()},
        "no-context": {"context_window": None, "max_tokens": 128000, "efforts": ()},
        "plain": {"context_window": None, "max_tokens": None, "efforts": ()},
    }
    assert tools["_fetch_image_models"]() == [{"id": "art", "name": "Studio"}]
    for mode in ("budget", "", None, 1, "effort"):
        data[0]["stravia"]["thinking"]["mode"] = mode
        expected = ("high", "max") if mode == "effort" else ()
        assert provider["_fetch_catalog"](15)["chat"]["efforts"] == expected
    data.append({"id": "missing-metadata"})
    with pytest.raises(RuntimeError, match="Missing Stravia model metadata"):
        provider["_fetch_catalog"](15)
