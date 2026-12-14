import base64
import re
import stat
import tempfile
from collections.abc import Callable, Iterator
from functools import partial
from pathlib import Path

_IMAGE_BYTE_LIMIT = 32 * _MIB
_IMAGE_TOTAL_LIMIT = 160 * _MIB
_IMAGE_REFERENCE_LIMIT = 16
_SEARCH_BYTE_LIMIT = 16 * _MIB
_IMAGE_RESPONSE_BYTE_LIMIT = 46 * _MIB
_IMAGE_EXT_RE = re.compile(r"\.(png|jpe?g|webp)$", re.IGNORECASE)


def _fetch_image_models() -> list[dict[str, str]]:
    raw_images = _catalog().get("imageModels", [])
    if not isinstance(raw_images, list):
        raise RuntimeError("Invalid Stravia image model catalog")
    models: list[dict[str, str]] = []
    for item in raw_images:
        if (
            not isinstance(item, dict)
            or not isinstance(item.get("id"), str)
            or not item["id"].strip()
            or not isinstance(item.get("name"), str)
        ):
            raise RuntimeError("Invalid Stravia image model")
        models.append({"id": item["id"], "name": item["name"]})
    return models


def _search_stravia(params: dict[str, Any]) -> str:
    query = params.get("query")
    allowed_domains = params.get("allowed_domains")
    if not isinstance(query, str) or not query.strip() or len(query.encode("utf-8")) > 64 * 1024:
        raise ValueError("Provide a non-blank query of at most 64 KiB")
    if allowed_domains is not None and (
        not isinstance(allowed_domains, list)
        or len(allowed_domains) > 20
        or any(not isinstance(domain, str) or not domain.strip() for domain in allowed_domains)
    ):
        raise ValueError("Provide at most 20 non-blank allowed_domains")

    payload: dict[str, Any] = {"query": query}
    if allowed_domains is not None:
        payload["allowed_domains"] = allowed_domains
    report = _request("v1/web/search", 15 * 60, _SEARCH_BYTE_LIMIT, json=payload)
    if (
        not isinstance(report, dict)
        or not isinstance(report.get("answer"), str)
        or not isinstance(report.get("sources"), list)
        or not isinstance(report.get("limitations"), list)
        or any(not isinstance(item, str) for item in report["limitations"])
    ):
        raise RuntimeError("Invalid Stravia search report")

    lines = [report["answer"]]
    if report["sources"]:
        lines.extend(["", "Sources:"])
    for index, source in enumerate(report["sources"]):
        if not isinstance(source, dict) or source.get("id") != index + 1:
            raise RuntimeError("Invalid Stravia search source")
        url = source.get("url")
        title = source.get("title")
        if not isinstance(url, str) or not re.match(r"^https?://", url, re.IGNORECASE):
            raise RuntimeError("Invalid Stravia search source")
        parsed = urllib.parse.urlsplit(url)
        if not parsed.netloc:
            raise RuntimeError("Invalid Stravia search source")
        if title is not None and not isinstance(title, str):
            raise RuntimeError("Invalid Stravia search source")
        clean_title = re.sub(r"\s+", " ", title).strip() if title else ""
        lines.append(f"[{source['id']}] {f'{clean_title} — ' if clean_title else ''}<{url}>")
    if report["limitations"]:
        lines.extend(["", "Limitations:", "\n".join(report["limitations"])])
    return "\n".join(lines)


def _stravia_image_format(data: bytes) -> str:
    if len(data) >= 33 and data[:8] == b"\x89PNG\r\n\x1a\n" and data[12:16] == b"IHDR":
        return "png"
    if len(data) >= 12 and data[:3] == b"\xff\xd8\xff":
        return "jpeg"
    if len(data) >= 20 and data[:4] == b"RIFF" and data[8:15] == b"WEBPVP8":
        return "webp"
    raise ValueError("Expected a PNG, JPEG or WebP image")


def _read_stravia_reference(cwd: str, raw_path: Any, remaining: int) -> tuple[bytes, str]:
    """Only upload ordinary images within the current workspace. Resolve and check both
    the requested path and the opened file descriptor."""
    if not isinstance(raw_path, str) or not _IMAGE_EXT_RE.search(raw_path):
        raise ValueError("Use a local PNG, JPEG or WebP file")
    resolved_target = os.path.normpath(os.path.join(cwd, raw_path))
    local = os.path.relpath(resolved_target, cwd)
    if (
        os.path.isabs(local)
        or local == ".."
        or local.startswith(".." + os.sep)
        or ":" in local
    ):
        raise ValueError("Path must be inside the workspace")

    real_cwd = os.path.realpath(cwd)
    candidate = os.path.normpath(os.path.join(real_cwd, local))
    if os.path.realpath(candidate) != candidate or os.path.commonpath([real_cwd, candidate]) != real_cwd:
        raise ValueError("Symbolic links are not allowed")

    before = os.lstat(candidate)
    if not stat.S_ISREG(before.st_mode) or before.st_nlink != 1:
        raise ValueError("Expected a regular image file without hard links")

    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(candidate, flags)
    try:
        st = os.fstat(fd)
        if (
            not stat.S_ISREG(st.st_mode)
            or st.st_dev != before.st_dev
            or st.st_ino != before.st_ino
            or os.path.realpath(candidate) != candidate
        ):
            raise ValueError("File changed while opening")
        if st.st_size <= 0 or st.st_size > _IMAGE_BYTE_LIMIT or st.st_size > remaining:
            raise ValueError("Images must be non-empty, at most 32 MiB each and 160 MiB in total")

        with os.fdopen(fd, "rb", closefd=False) as file:
            data = file.read(st.st_size)
        if len(data) != st.st_size:
            raise ValueError("File truncated while reading")
        after = os.fstat(fd)
        if after.st_size != st.st_size or after.st_mtime_ns != st.st_mtime_ns:
            raise ValueError("File changed while reading")
        return data, _stravia_image_format(data)
    finally:
        os.close(fd)


def _edit_files(paths: list[str], cwd: str) -> list[tuple[str, tuple[str, bytes, str]]]:
    if not cwd or not os.path.isabs(cwd):
        raise ValueError("A local workspace is required for reference images")
    files = []
    remaining = _IMAGE_TOTAL_LIMIT
    for index, raw_path in enumerate(paths):
        try:
            data, fmt = _read_stravia_reference(cwd, raw_path, remaining)
        except (ValueError, OSError) as exc:
            raise ValueError(f"Cannot read reference image {index + 1}: {exc}") from None
        remaining -= len(data)
        files.append(("image[]", (f"reference-{index + 1}.{fmt}", data, f"image/{fmt}")))
    return files


def _save_stravia_image(data: bytes, fmt: str) -> str:
    with tempfile.NamedTemporaryFile(prefix="hermes-image-", suffix=f".{fmt}", delete=False) as file:
        try:
            file.write(data)
            file.flush()
        except OSError:
            file.close()
            Path(file.name).unlink()
            raise
    return file.name


def _generate_stravia_image(
    allowed_models: set[str], params: dict[str, Any], cwd: str
) -> str:
    model = params.get("model")
    prompt = params.get("prompt")
    paths = params.get("reference_images", [])
    if not isinstance(model, str) or not model.strip() or model not in allowed_models:
        raise ValueError("Choose an available Stravia image model ID")
    if not isinstance(prompt, str) or not prompt.strip():
        raise ValueError("Provide a non-blank image prompt")
    if not isinstance(paths, list) or len(paths) > _IMAGE_REFERENCE_LIMIT:
        raise ValueError(f"Provide at most {_IMAGE_REFERENCE_LIMIT} reference images")

    fields: dict[str, Any] = {"model": model, "prompt": prompt, "n": 1, "response_format": "b64_json"}
    if paths:
        result = _request("v1/images/edits", 600, _IMAGE_RESPONSE_BYTE_LIMIT,
                          data=fields, files=_edit_files(paths, cwd))
    else:
        result = _request("v1/images/generations", 600, _IMAGE_RESPONSE_BYTE_LIMIT, json=fields)
    items = result.get("data") if isinstance(result, dict) else None
    b64 = items[0].get("b64_json") if isinstance(items, list) and len(items) == 1 and isinstance(items[0], dict) else None
    if not isinstance(b64, str) or not b64:
        raise RuntimeError("Stravia must return exactly one image")

    if len(b64) > ((_IMAGE_BYTE_LIMIT + 2) // 3) * 4:
        raise RuntimeError("Stravia image exceeds 32 MiB")
    try:
        data = base64.b64decode(b64, validate=True)
    except ValueError:
        raise RuntimeError("Invalid Stravia image encoding") from None
    if len(data) > _IMAGE_BYTE_LIMIT:
        raise RuntimeError("Stravia image exceeds 32 MiB")
    fmt = _stravia_image_format(data)

    try:
        saved_path = _save_stravia_image(data, fmt)
    except OSError as exc:
        raise RuntimeError(
            f"Image generated but could not save it locally: {exc}. Retrying may incur another charge."
        ) from None
    return f"Generated image: {saved_path}"


def _selected_tools(ctx: Any) -> Iterator[tuple[dict[str, Any], Callable, str]]:
    if _CONFIG["webSearch"]:
        web_schema = {
            "name": "stravia_web_search",
            "description": "Search the web via Stravia. Returns an answer, numbered sources and any limitations.",
            "parameters": {
                "type": "object",
                "additionalProperties": False,
                "required": ["query"],
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "allowed_domains": {
                        "type": "array",
                        "maxItems": 20,
                        "items": {"type": "string", "minLength": 1},
                    },
                },
            },
        }
        yield web_schema, lambda args, **_kw: _search_stravia(args), "web_search.query"

    if _CONFIG["imageGeneration"]:
        try:
            image_models = _fetch_image_models()
        except RuntimeError as exc:
            logger.warning("Stravia image model discovery failed: %s", exc)
            return
        if not image_models:
            return
        ids = [model["id"] for model in image_models]
        allowed = set(ids)
        listed = ", ".join(
            f'"{m["id"]}" ({m["name"]})' if m["name"] and m["name"] != m["id"] else f'"{m["id"]}"'
            for m in image_models
        )
        image_schema = {
            "name": "generate_image",
            "description": (
                "Generate one image via Stravia or edit ordered reference images. "
                f"Returns a temporary file path. Available image models: {listed}."
            ),
            "parameters": {
                "type": "object",
                "additionalProperties": False,
                "required": ["model", "prompt"],
                "properties": {
                    "model": {
                        "type": "string",
                        "enum": ids,
                        "description": "Exact Stravia image model ID to use.",
                    },
                    "prompt": {"type": "string", "minLength": 1},
                    "reference_images": {
                        "type": "array",
                        "maxItems": _IMAGE_REFERENCE_LIMIT,
                        "items": {"type": "string", "minLength": 1},
                        "description": (
                            "Ordered workspace files to upload: PNG, JPEG or WebP, no links, "
                            "32 MiB each, 160 MiB total. The selected route may impose lower limits."
                        ),
                    },
                },
            },
        }
        def generate(args, **_kw):
            return _generate_stravia_image(allowed, args, ctx.session_cwd())

        yield image_schema, generate, "media_generation.image"


_SKIP_HEADER = "X-Stravia-Skip-Injection"


def _skip_headers(defaults: dict[str, str], extra: dict[str, str], skips: list[str]) -> dict[str, str]:
    # The SDK overlays extra_headers by exact key before HTTP case folding.
    key = _SKIP_HEADER
    values = []
    merged = {}
    for name, value in defaults.items():
        if name.lower() == _SKIP_HEADER.lower():
            key = name
            values.extend(part.strip(" \t") for part in value.split(","))
    for name, value in extra.items():
        if name.lower() == _SKIP_HEADER.lower():
            values.extend(part.strip(" \t") for part in value.split(","))
        else:
            merged[name] = value
    # Leave malformed combinations intact for the gateway's invalid_skip_injection response.
    if "*" not in values:
        values.extend(skips)
    merged[key] = ", ".join(dict.fromkeys(values))
    return merged


def _model_request(
    owned: tuple[tuple[str, Callable, str], ...], *, request: dict[str, Any],
    provider: str, base_url: str, api_mode: str, **_kw: Any,
) -> dict[str, Any] | None:
    if (
        provider != "stravia" or api_mode != "codex_responses"
        or base_url.rstrip("/") != f"{_CONFIG['host']}/v1"
        or not request.get("tools") or request.get("tool_choice") == "none"
    ):
        return None

    from agent.subagent_lifecycle import get_active_subagent_parent
    from tools import deferral, schemas
    from tools.registry import registry

    # Hermes binds the running agent (including a delegated child) to this turn.
    agent = get_active_subagent_parent()
    if agent is None:
        return None
    names = {tool["name"] for tool in request["tools"] if tool.get("type") == "function"}
    if deferral.TOOL_CALL_NAME in names and any(name not in names for name, _, _ in owned):
        # Use the same session-scoped catalog as the tool_call bridge, not the global registry.
        names.update(deferral.scoped_deferrable_names(schemas.get_tool_definitions(
            enabled_toolsets=agent.enabled_toolsets, disabled_toolsets=agent.disabled_toolsets,
            quiet_mode=True, skip_tool_search_assembly=True,
        )))
    skips = [
        capability for name, handler, capability in owned
        if name in names and getattr(registry.get_entry(name), "handler", None) is handler
    ]
    if not skips:
        return None

    extra = _skip_headers(agent.client.default_headers, request.get("extra_headers") or {}, skips)
    return {"request": {**request, "extra_headers": extra}}


def register(ctx: Any) -> None:
    """Declare only the tools Hermes accepted and this plugin still owns on each request."""
    owned = []
    for schema, handler, capability in _selected_tools(ctx):
        name = schema["name"]
        if ctx.register_tool(
            name=name, toolset="stravia", schema=schema, handler=handler,
            description=schema["description"],
        ) is not None:
            owned.append((name, handler, capability))
    if owned:
        ctx.register_middleware("llm_request", partial(_model_request, tuple(owned)))
