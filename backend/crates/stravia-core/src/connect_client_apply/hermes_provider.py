import time

from providers import register_provider
from providers.base import ProviderProfile


def _fetch_catalog(timeout: float) -> dict[str, dict[str, Any]]:
    models: dict[str, dict[str, Any]] = {}
    for model_id, _, meta in _catalog("inference", timeout):
        inputs = meta.get("input_modalities")
        if not isinstance(inputs, list) or "text" not in inputs:
            raise RuntimeError("Invalid Stravia model input")

        context_window = meta.get("context_window")
        output = meta.get("max_output_tokens")
        valid_context = context_window if type(context_window) is int and context_window > 0 else None
        valid_output = output if type(output) is int and output > 0 else None
        if valid_output is not None and valid_context is not None:
            valid_output = min(valid_output, valid_context)
        thinking = meta.get("thinking")
        levels = (
            thinking.get("levels")
            if isinstance(thinking, dict) and thinking.get("mode", "effort") == "effort"
            else None
        )
        efforts = tuple(
            level for level in ("minimal", "low", "medium", "high", "xhigh", "max")
            if isinstance(levels, list) and level in levels
        )

        models[model_id] = {
            "max_tokens": valid_output,
            "context_window": valid_context,
            "efforts": efforts,
        }
    return models


class StraviaProviderProfile(ProviderProfile):
    """Responses provider. Hermes loads user plugins separately for each profile home."""

    _snapshot: tuple[float, dict[str, dict[str, Any]]] | None = None

    def _models(self, *, refresh=False, timeout=15.0, cache_only=False):
        snapshot = self._snapshot
        if not refresh and snapshot is not None and time.monotonic() < snapshot[0]:
            return snapshot[1]
        if cache_only:
            return None
        try:
            catalog = _fetch_catalog(timeout)
        except RuntimeError as exc:
            self._snapshot = None
            logger.warning("Stravia catalog discovery failed: %s", exc)
            return None
        self._snapshot = (time.monotonic() + 60, catalog)
        return catalog

    def resolve_api_key_secret(self) -> tuple[str, str]:
        return _CONFIG["apiKey"], "stravia.json"

    def runtime_base_url(self, *, api_key: str, default: str, env_url: str) -> str:
        return self.base_url

    def api_mode_for_model(self, model: str, *, api_key: str | None = None) -> str | None:
        return "codex_responses"

    def fetch_models(
        self,
        *,
        api_key: str | None = None,
        base_url: str | None = None,
        timeout: float = 15.0,
    ) -> list[str] | None:
        catalog = self._models(refresh=True, timeout=timeout)
        return list(catalog.keys()) if catalog is not None else None

    def live_context_length(
        self, model: str, *, api_key: str = "", base_url: str = ""
    ) -> int | None:
        catalog = self._models(refresh=False)
        if catalog is None or model not in catalog:
            return None
        return catalog[model].get("context_window")

    def get_max_tokens(self, model: str) -> int | None:
        catalog = self._models()
        return catalog.get(model, {}).get("max_tokens") if catalog else None

    def get_model_context_length(self, model: str) -> int | None:
        catalog = self._models(cache_only=True)
        if catalog is None or model not in catalog:
            return None
        return catalog[model].get("context_window")

    def supported_reasoning_efforts(self, model: str | None) -> tuple[str, ...] | None:
        if not model:
            return None
        catalog = self._models(cache_only=True)
        if catalog is None or model not in catalog:
            return None
        return catalog[model].get("efforts")

    def invalidate_catalog_cache(self) -> None:
        self._snapshot = None


register_provider(
    StraviaProviderProfile(
        name="stravia",
        base_url=f"{_CONFIG['host']}/v1",
        ambient_credentials=True,
        api_mode="codex_responses",
        display_name="Stravia",
        description="Stravia AI Gateway (dynamic OpenAI Responses catalog)",
        auth_type="api_key",
        env_vars=("STRAVIA_API_KEY",),
        supports_vision=True,
        supports_model_listing=True,
        supports_health_check=False,
        default_headers={"X-Stravia-Client": "hermes"},
    )
)
