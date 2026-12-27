#!/usr/bin/env python3
"""Release notes context builder, Pi-backed bilingual generator, validator, and renderer.

Uses only the Python standard library so CI and local workflows share the exact
same baseline resolution, JSON schema validation, and bilingual-v1 Markdown
rendering without extra dependencies.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

HEADER_MARKER = "<!-- stravia-release-notes:v1 -->"
DEFAULT_REPOSITORY_URL = "https://github.com/Stravia-AI/StraviaPlatform"
DEFAULT_PROVIDER = "stravia"
DEFAULT_BASE_URL = "https://stravia.nas.939.me/v1"
DEFAULT_API_TYPE = "openai-responses"
DEFAULT_MODEL = "updatelog"
DEFAULT_THINKING = "medium"
DEFAULT_TIMEOUT_SECONDS = 180
DEFAULT_API_KEY_ENV = "RELEASE_NOTES_API_KEY"
DEFAULT_CONTEXT_MAX_BYTES = 60_000

# Keep prerelease identifiers in sync with generate_updater_manifest.SEMVER.
SEMVER_RE = re.compile(
    r"^v?"
    r"(?P<major>0|[1-9][0-9]*)\."
    r"(?P<minor>0|[1-9][0-9]*)\."
    r"(?P<patch>0|[1-9][0-9]*)"
    r"(?:-(?P<pre>(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?$"
)

VERSION_BUMP_SUBJECT_RE = re.compile(
    r"^(?:chore(?:\(release\))?:?\s*)?(?:bump|release|prepare)\s+v?\d+\.\d+\.\d+",
    re.IGNORECASE,
)

FORBIDDEN_JARGON_PATTERNS: list[tuple[str, re.Pattern[str]]] = [
    ("SQL migration filename", re.compile(r"\b\d{4}_[a-z0-9_]+\.sql\b", re.IGNORECASE)),
    (
        "internal Rust crate name",
        re.compile(
            r"\bstravia-(?:core|server|desktop|devtools|protocol-codec|runtime-contract|vendor-[a-z0-9-]+)\b"
        ),
    ),
    ("CI cache tool name", re.compile(r"\b(?:sccache|cargo-nextest)\b", re.IGNORECASE)),
    ("internal crypto backend", re.compile(r"\baws-lc-rs\b")),
    ("TLS JA4 fingerprint", re.compile(r"\bJA4\b")),
    (
        "boilerplate verification disclaimer",
        re.compile(r"Manual signed-update and native installation smoke checks", re.IGNORECASE),
    ),
]

SECTION_SPECS: list[tuple[str, str, str]] = [
    ("added", "新增功能", "What's New"),
    ("improved", "体验优化", "Improvements"),
    ("fixed", "问题修复", "Bug Fixes"),
    ("upgrade_notes", "升级提示", "Upgrade Notes"),
]


@dataclass(frozen=True, order=True)
class SemVer:
    major: int
    minor: int
    patch: int
    is_stable: bool
    pre_key: tuple[tuple[int, int | str], ...]

    @property
    def is_prerelease(self) -> bool:
        return not self.is_stable


def parse_semver(value: str) -> SemVer | None:
    match = SEMVER_RE.fullmatch(value.strip())
    if match is None:
        return None
    pre_raw = match.group("pre")
    if pre_raw is None:
        return SemVer(
            int(match.group("major")),
            int(match.group("minor")),
            int(match.group("patch")),
            True,
            (),
        )
    parts: list[tuple[int, int | str]] = []
    for ident in pre_raw.split("."):
        if ident.isdigit():
            parts.append((0, int(ident)))
        else:
            parts.append((1, ident))
    return SemVer(
        int(match.group("major")),
        int(match.group("minor")),
        int(match.group("patch")),
        False,
        tuple(parts),
    )


def git_output(args: list[str], cwd: Path | None = None, check: bool = True) -> str:
    result = subprocess.run(
        ["git", *args],
        cwd=str(cwd) if cwd else None,
        text=True,
        capture_output=True,
        check=False,
    )
    if check and result.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def resolve_baseline_tag(
    current_tag: str,
    target_rev: str | None = None,
    cwd: Path | None = None,
) -> str | None:
    """Resolve comparison baseline tag.

    Stable releases compare against the latest merged stable ancestor tag so all
    changes accumulated across preceding betas are included. Prereleases compare
    against the latest merged ancestor tag (beta or stable).
    """
    current_ver = parse_semver(current_tag)
    if current_ver is None:
        raise ValueError(f"Tag is not valid SemVer: {current_tag}")

    merged_ref = target_rev
    if merged_ref is None:
        probe = subprocess.run(
            ["git", "rev-parse", "--verify", f"{current_tag}^"],
            cwd=str(cwd) if cwd else None,
            capture_output=True,
            text=True,
            check=False,
        )
        merged_ref = f"{current_tag}^" if probe.returncode == 0 else "HEAD"

    raw_tags = git_output(["tag", "--merged", merged_ref, "v*"], cwd=cwd, check=False)
    candidates: list[tuple[SemVer, str]] = []
    for line in raw_tags.splitlines():
        tag = line.strip()
        if not tag or tag == current_tag:
            continue
        ver = parse_semver(tag)
        if ver is None or ver >= current_ver:
            continue
        if current_ver.is_stable and ver.is_prerelease:
            continue
        candidates.append((ver, tag))

    if not candidates:
        return None
    candidates.sort(key=lambda item: item[0], reverse=True)
    return candidates[0][1]


def extract_annotated_tag_notes(tag: str, cwd: Path | None = None) -> str | None:
    """Return annotated tag message body if tag is an annotated tag with text."""
    obj_type = git_output(["cat-file", "-t", f"refs/tags/{tag}"], cwd=cwd, check=False).strip()
    if obj_type != "tag":
        return None
    body = git_output(
        ["for-each-ref", "--format=%(contents)", f"refs/tags/{tag}"],
        cwd=cwd,
        check=False,
    ).strip()
    return body or None


def _summarize_i18n_changes(rev_range: str, cwd: Path | None) -> list[str]:
    summary_lines: list[str] = []
    for locale_file in (
        "frontend/stravia-webui/messages/zh-CN.json",
        "frontend/stravia-webui/messages/en-US.json",
    ):
        diff = git_output(
            ["diff", "--unified=0", rev_range, "--", locale_file],
            cwd=cwd,
            check=False,
        )
        added = [
            line[1:].strip()
            for line in diff.splitlines()
            if line.startswith("+") and not line.startswith("+++") and '": "' in line
        ]
        if added:
            summary_lines.append(f"### {locale_file} (added/updated entries, up to 40)")
            summary_lines.extend(f"- {entry}" for entry in added[:40])
            if len(added) > 40:
                summary_lines.append(f"- ... ({len(added) - 40} more entries)")
    return summary_lines


def _categorize_paths(paths: list[str]) -> dict[str, list[str]]:
    groups: dict[str, list[str]] = {
        "WebUI": [],
        "Core & Server": [],
        "Desktop": [],
        "Database Migrations": [],
        "Vendor Plugins": [],
        "Docs & Skills": [],
        "CI & Tooling": [],
        "Other": [],
    }
    for path in paths:
        if path.startswith("frontend/"):
            groups["WebUI"].append(path)
        elif "/migrations/" in path:
            groups["Database Migrations"].append(path)
        elif path.startswith("backend/crates/stravia-vendor-"):
            groups["Vendor Plugins"].append(path)
        elif path.startswith("backend/apps/stravia-desktop/"):
            groups["Desktop"].append(path)
        elif path.startswith("backend/"):
            groups["Core & Server"].append(path)
        elif path.startswith(("docs/", ".agents/", "README")):
            groups["Docs & Skills"].append(path)
        elif path.startswith((".github/", "tests/", "scripts/", "nix/")) or path in (
            "Taskfile.yml",
            "Cargo.toml",
            "Cargo.lock",
            "package.json",
            "bun.lock",
        ):
            groups["CI & Tooling"].append(path)
        else:
            groups["Other"].append(path)
    return {name: items for name, items in groups.items() if items}


def collect_release_context(
    tag: str,
    version: str,
    base_tag: str | None,
    selected_plugins: list[str],
    target_rev: str = "HEAD",
    cwd: Path | None = None,
    max_bytes: int = DEFAULT_CONTEXT_MAX_BYTES,
) -> str:
    ver = parse_semver(version)
    channel = "beta" if (ver and ver.is_prerelease) else "release"
    rev_range = f"{base_tag}..{target_rev}" if base_tag else target_rev

    raw_commits = git_output(
        [
            "log",
            "--no-merges",
            "--format=%x1e%h%x1f%s%x1f%b",
            rev_range,
        ],
        cwd=cwd,
        check=False,
    )
    commit_blocks: list[str] = []
    for record in raw_commits.split("\x1e"):
        record = record.strip()
        if not record:
            continue
        parts = record.split("\x1f", 2)
        sha = parts[0].strip()
        subject = parts[1].strip() if len(parts) > 1 else ""
        body = parts[2].strip() if len(parts) > 2 else ""
        if VERSION_BUMP_SUBJECT_RE.match(subject):
            continue
        entry = f"- `{sha}` {subject}"
        if body:
            indented = "\n".join(f"  {line}" for line in body.splitlines()[:20])
            entry = f"{entry}\n{indented}"
        commit_blocks.append(entry)

    changed_paths = [
        line.strip()
        for line in git_output(
            ["diff", "--name-only", rev_range] if base_tag else ["ls-tree", "-r", "--name-only", target_rev],
            cwd=cwd,
            check=False,
        ).splitlines()
        if line.strip()
    ]
    grouped = _categorize_paths(changed_paths)

    lines: list[str] = [
        f"# Release Context for {tag}",
        "",
        f"- Version: `{version}`",
        f"- Channel: `{channel}`",
        f"- Baseline tag: `{base_tag or 'none (initial release)'}`",
        f"- Rebuilt standalone vendor plugins: `{', '.join(selected_plugins) if selected_plugins else 'none'}`",
        "",
        "## Commits",
        "",
    ]
    if commit_blocks:
        lines.extend(commit_blocks)
    else:
        lines.append("- (no non-merge commits found in range)")

    lines.extend(["", "## Changed Files by Area", ""])
    for area, items in grouped.items():
        lines.append(f"### {area} ({len(items)} files)")
        for path in items[:25]:
            lines.append(f"- `{path}`")
        if len(items) > 25:
            lines.append(f"- ... ({len(items) - 25} more files)")

    if base_tag:
        i18n_summary = _summarize_i18n_changes(rev_range, cwd)
        if i18n_summary:
            lines.extend(["", "## WebUI Copy Changes", "", *i18n_summary])

    text = "\n".join(lines).strip() + "\n"
    encoded = text.encode("utf-8")
    if len(encoded) > max_bytes:
        notice = "\n\n[Context truncated to byte budget; inspect specific files with read/grep if needed.]\n"
        cutoff = max(0, max_bytes - len(notice.encode("utf-8")))
        text = encoded[:cutoff].decode("utf-8", errors="ignore").rstrip() + notice
    return text


def write_pi_agent_config(
    agent_dir: Path,
    provider: str = DEFAULT_PROVIDER,
    base_url: str = DEFAULT_BASE_URL,
    api_type: str = DEFAULT_API_TYPE,
    model_id: str = DEFAULT_MODEL,
    api_key_env: str = DEFAULT_API_KEY_ENV,
) -> Path:
    """Write isolated Pi (`@earendil-works/pi-coding-agent`) models.json.

    Uses `$ENV_NAME` environment interpolation so no API key is ever written to
    disk, while resolving the secret from the environment at runtime.
    """
    agent_dir.mkdir(parents=True, exist_ok=True)
    provider_entry: dict[str, Any] = {
        "baseUrl": base_url.rstrip("/"),
        "api": api_type,
        "apiKey": f"${api_key_env}",
        "authHeader": True,
        "models": [
            {
                "id": model_id,
                "name": model_id,
                "reasoning": True,
                "input": ["text"],
                "contextWindow": 500000,
                "maxTokens": 16384,
            }
        ],
    }
    if api_type in ("openai-responses", "openai-completions"):
        provider_entry["compat"] = {"supportsStrictMode": True}
    models_doc = {"providers": {provider: provider_entry}}
    models_path = agent_dir / "models.json"
    models_path.write_text(json.dumps(models_doc, indent=2) + "\n", encoding="utf-8")
    return models_path


def _extract_text_from_message(message: Any) -> str:
    if not isinstance(message, dict) or message.get("role") != "assistant":
        return ""
    content = message.get("content")
    if isinstance(content, str):
        return content.strip()
    if isinstance(content, list):
        chunks = [
            str(block.get("text", ""))
            for block in content
            if isinstance(block, dict) and block.get("type") == "text"
        ]
        return "\n".join(c for c in chunks if c).strip()
    return ""


def extract_final_assistant_text(stdout_text: str) -> tuple[str, dict[str, int]]:
    """Extract the final assistant text and token totals from `pi --mode json` output."""
    last_text = ""
    usage_totals = {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0}
    parsed_any_json = False

    for raw_line in stdout_text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(event, dict):
            continue
        parsed_any_json = True
        event_type = event.get("type")

        if event_type in ("message_end", "turn_end"):
            msg = event.get("message")
            text = _extract_text_from_message(msg)
            if text:
                last_text = text
            if event_type == "message_end" and isinstance(msg, dict):
                usage = msg.get("usage")
                if isinstance(usage, dict):
                    usage_totals["input"] += int(usage.get("input", 0) or 0)
                    usage_totals["output"] += int(usage.get("output", 0) or 0)
                    usage_totals["cache_read"] += int(usage.get("cacheRead", 0) or 0)
                    usage_totals["cache_write"] += int(usage.get("cacheWrite", 0) or 0)
        elif event_type == "agent_end":
            messages = event.get("messages")
            if isinstance(messages, list):
                for msg in reversed(messages):
                    text = _extract_text_from_message(msg)
                    if text:
                        last_text = text
                        break

    if not parsed_any_json:
        return stdout_text.strip(), usage_totals
    return last_text, usage_totals


def extract_json_object(text: str) -> dict[str, Any]:
    cleaned = text.strip()
    if not cleaned:
        raise ValueError("Model returned empty output")

    fenced = re.search(r"```(?:json)?\s*\n(.*?)\n```", cleaned, flags=re.DOTALL | re.IGNORECASE)
    if fenced:
        cleaned = fenced.group(1).strip()

    try:
        parsed = json.loads(cleaned)
        if isinstance(parsed, dict):
            return parsed
    except json.JSONDecodeError:
        pass

    start = cleaned.find("{")
    end = cleaned.rfind("}")
    if start != -1 and end > start:
        parsed = json.loads(cleaned[start : end + 1])
        if isinstance(parsed, dict):
            return parsed

    raise ValueError("Could not parse a JSON object from model output")


def _clean_bullet(item: str) -> str:
    text = item.strip()
    text = re.sub(r"^[-*•]\s+", "", text)
    return text.strip()


def validate_notes_payload(payload: Any) -> list[str]:
    errors: list[str] = []
    if not isinstance(payload, dict):
        return ["Top-level payload must be a JSON object"]

    section_counts: dict[str, dict[str, int]] = {}
    for lang_key in ("zh_cn", "en"):
        section = payload.get(lang_key)
        if not isinstance(section, dict):
            errors.append(f"Missing or invalid '{lang_key}' object")
            continue

        highlights = section.get("highlights")
        if not isinstance(highlights, str) or not highlights.strip():
            errors.append(f"'{lang_key}.highlights' must be a non-empty string")
        else:
            for label, pattern in FORBIDDEN_JARGON_PATTERNS:
                if pattern.search(highlights):
                    errors.append(f"'{lang_key}.highlights' contains forbidden {label}")

        counts: dict[str, int] = {}
        total_bullets = 0
        for field, _, _ in SECTION_SPECS:
            raw_list = section.get(field, [])
            if raw_list is None:
                raw_list = []
            if not isinstance(raw_list, list):
                errors.append(f"'{lang_key}.{field}' must be an array of strings")
                continue
            cleaned_items: list[str] = []
            for idx, entry in enumerate(raw_list):
                if not isinstance(entry, str) or not _clean_bullet(entry):
                    errors.append(f"'{lang_key}.{field}[{idx}]' must be a non-empty string")
                    continue
                cleaned = _clean_bullet(entry)
                if cleaned.lower() in ("none", "n/a", "无", "暂无"):
                    errors.append(f"'{lang_key}.{field}[{idx}]' must not be a placeholder; use [] instead")
                    continue
                for label, pattern in FORBIDDEN_JARGON_PATTERNS:
                    if pattern.search(cleaned):
                        errors.append(f"'{lang_key}.{field}[{idx}]' contains forbidden {label}")
                cleaned_items.append(cleaned)
            counts[field] = len(cleaned_items)
            total_bullets += len(cleaned_items)

        if total_bullets == 0:
            errors.append(f"'{lang_key}' must include at least one item across added/improved/fixed/upgrade_notes")
        section_counts[lang_key] = counts

    if "zh_cn" in section_counts and "en" in section_counts:
        for field, _, _ in SECTION_SPECS:
            zh_count = section_counts["zh_cn"].get(field, 0)
            en_count = section_counts["en"].get(field, 0)
            if (zh_count == 0) != (en_count == 0):
                errors.append(
                    f"Language parity mismatch in '{field}': zh_cn has {zh_count} items, en has {en_count}"
                )
            elif abs(zh_count - en_count) > 1:
                errors.append(
                    f"Item count drift in '{field}': zh_cn has {zh_count} items, en has {en_count}"
                )

    return errors


def render_bilingual_markdown(
    payload: dict[str, Any],
    tag: str,
    base_tag: str | None = None,
    repository_url: str = DEFAULT_REPOSITORY_URL,
) -> str:
    errors = validate_notes_payload(payload)
    if errors:
        raise ValueError("Invalid release notes payload: " + "; ".join(errors))

    def render_lang(lang_key: str, heading: str, idx: int) -> str:
        section = payload[lang_key]
        lines = [f"## {heading}", "", section["highlights"].strip()]
        for field, zh_title, en_title in SECTION_SPECS:
            items = [_clean_bullet(item) for item in (section.get(field) or []) if _clean_bullet(item)]
            if not items:
                continue
            title = zh_title if idx == 0 else en_title
            lines.extend(["", f"### {title}", ""])
            lines.extend(f"- {item}" for item in items)
        return "\n".join(lines).strip()

    zh_md = render_lang("zh_cn", "更新亮点", 0)
    en_md = render_lang("en", "Highlights", 1)

    repo = repository_url.rstrip("/")
    compare_url = f"{repo}/compare/{base_tag}...{tag}" if base_tag else f"{repo}/commits/{tag}"
    return (
        f"{HEADER_MARKER}\n"
        f"<!-- lang:zh-CN -->\n"
        f"{zh_md}\n"
        f"<!-- /lang:zh-CN -->\n\n"
        f"---\n\n"
        f"<!-- lang:en -->\n"
        f"{en_md}\n"
        f"<!-- /lang:en -->\n\n"
        f"---\n\n"
        f"**Full Changelog**: {compare_url}\n"
    )


def validate_bilingual_markdown(markdown: str) -> list[str]:
    errors: list[str] = []
    normalized = markdown.replace("\r\n", "\n").replace("\r", "\n")
    if HEADER_MARKER not in normalized:
        errors.append(f"Missing header marker '{HEADER_MARKER}'")

    for locale in ("zh-CN", "en"):
        open_tag = f"<!-- lang:{locale} -->"
        close_tag = f"<!-- /lang:{locale} -->"
        start = normalized.find(open_tag)
        if start == -1:
            errors.append(f"Missing opening marker '{open_tag}'")
            continue
        content_start = start + len(open_tag)
        end = normalized.find(close_tag, content_start)
        if end == -1:
            errors.append(f"Missing closing marker '{close_tag}'")
            continue
        content = normalized[content_start:end].strip()
        if not content:
            errors.append(f"Section '{locale}' is empty")
            continue
        for label, pattern in FORBIDDEN_JARGON_PATTERNS:
            if pattern.search(content):
                errors.append(f"Section '{locale}' contains forbidden {label}")

    if re.search(r"^## Commits (?:since|in) ", normalized, flags=re.MULTILINE):
        errors.append("Release notes must not append raw '## Commits since/in' logs")

    return errors


def run_pi_generation(
    *,
    context_path: Path,
    prompt_path: Path,
    tag: str,
    version: str,
    base_tag: str | None,
    repository_url: str,
    provider: str = DEFAULT_PROVIDER,
    base_url: str = DEFAULT_BASE_URL,
    api_type: str = DEFAULT_API_TYPE,
    model_id: str = DEFAULT_MODEL,
    thinking: str = DEFAULT_THINKING,
    timeout_seconds: int = DEFAULT_TIMEOUT_SECONDS,
    max_retries: int = 2,
    pi_bin: str = "pi",
    cwd: Path | None = None,
) -> str:
    if not os.environ.get(DEFAULT_API_KEY_ENV, "").strip():
        raise SystemExit(
            f"Missing {DEFAULT_API_KEY_ENV} environment variable for Pi release notes generation"
        )

    last_error = "unknown failure"
    with tempfile.TemporaryDirectory(prefix="stravia-pi-release-notes-") as tmp_dir:
        agent_dir = Path(tmp_dir) / "agent"
        write_pi_agent_config(
            agent_dir,
            provider=provider,
            base_url=base_url,
            api_type=api_type,
            model_id=model_id,
        )

        for attempt in range(1, max_retries + 2):
            retry_note = (
                f"\n\nPrevious attempt failed validation ({last_error}). Fix all issues and return only one valid JSON object."
                if attempt > 1
                else ""
            )
            user_prompt = (
                f"Generate user-facing bilingual (zh_cn and en) release notes JSON for Stravia {tag} "
                f"(version {version}) based on the attached release context file. "
                "Only inspect repository source files or frontend/stravia-webui/messages/*.json with "
                "read/grep/find/ls when a commit description is unclear; do not scan unrelated folders. "
                f"Return ONLY one valid JSON object matching the schema.{retry_note}"
            )
            cmd = [
                pi_bin,
                "--print",
                "--mode",
                "json",
                "--agent-dir",
                str(agent_dir),
                "--no-session",
                "--no-mcp",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-themes",
                "--no-context-files",
                "--no-approve",
                "--offline",
                "--tools",
                "read,grep,find,ls",
                "--provider",
                provider,
                "--model",
                model_id,
                "--thinking",
                thinking,
                "--append-system-prompt",
                str(prompt_path),
                "--",
                f"@{context_path}",
                user_prompt,
            ]
            run_env = dict(os.environ)
            run_env["PI_CODING_AGENT_DIR"] = str(agent_dir)
            try:
                proc = subprocess.run(
                    cmd,
                    cwd=str(cwd) if cwd else None,
                    env=run_env,
                    text=True,
                    capture_output=True,
                    timeout=timeout_seconds,
                    check=False,
                )
            except subprocess.TimeoutExpired:
                last_error = f"pi timed out after {timeout_seconds}s"
                print(f"[attempt {attempt}] {last_error}", file=sys.stderr)
                continue

            if proc.returncode != 0:
                stderr_tail = (proc.stderr or "").strip().splitlines()[-5:]
                last_error = f"pi exited with {proc.returncode}: {' | '.join(stderr_tail)}"
                print(f"[attempt {attempt}] {last_error}", file=sys.stderr)
                continue

            raw_text, usage = extract_final_assistant_text(proc.stdout)
            print(
                f"[attempt {attempt}] pi usage: input={usage['input']} output={usage['output']} "
                f"cache_read={usage['cache_read']} cache_write={usage['cache_write']}",
                file=sys.stderr,
            )
            try:
                payload = extract_json_object(raw_text)
                markdown = render_bilingual_markdown(
                    payload,
                    tag=tag,
                    base_tag=base_tag,
                    repository_url=repository_url,
                )
            except Exception as err:  # noqa: BLE001
                last_error = str(err)
                print(f"[attempt {attempt}] validation failed: {last_error}", file=sys.stderr)
                continue

            md_errors = validate_bilingual_markdown(markdown)
            if md_errors:
                last_error = "; ".join(md_errors)
                print(f"[attempt {attempt}] rendered markdown invalid: {last_error}", file=sys.stderr)
                continue

            return markdown

    raise SystemExit(f"Failed to generate valid release notes via pi: {last_error}")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Stravia bilingual release notes helper")
    sub = parser.add_subparsers(dest="command", required=True)

    base_cmd = sub.add_parser("resolve-base", help="Print the comparison baseline tag")
    base_cmd.add_argument("--tag", required=True)
    base_cmd.add_argument("--target-rev", default=None)

    tag_cmd = sub.add_parser("extract-tag-notes", help="Extract annotated tag notes if present")
    tag_cmd.add_argument("--tag", required=True)
    tag_cmd.add_argument("--output", required=True, type=Path)

    ctx_cmd = sub.add_parser("prepare-context", help="Collect structured git release context")
    ctx_cmd.add_argument("--tag", required=True)
    ctx_cmd.add_argument("--version", required=True)
    ctx_cmd.add_argument("--base-tag", default=None)
    ctx_cmd.add_argument("--target-rev", default="HEAD")
    ctx_cmd.add_argument("--selected-plugins", default="")
    ctx_cmd.add_argument("--max-bytes", type=int, default=DEFAULT_CONTEXT_MAX_BYTES)
    ctx_cmd.add_argument("--output", required=True, type=Path)

    gen_cmd = sub.add_parser("generate", help="Run read-only pi and render bilingual-v1 Markdown")
    gen_cmd.add_argument("--context", required=True, type=Path)
    gen_cmd.add_argument("--prompt", required=True, type=Path)
    gen_cmd.add_argument("--tag", required=True)
    gen_cmd.add_argument("--version", required=True)
    gen_cmd.add_argument("--base-tag", default=None)
    gen_cmd.add_argument("--repository-url", default=DEFAULT_REPOSITORY_URL)
    gen_cmd.add_argument("--provider", default=os.environ.get("RELEASE_NOTES_PROVIDER", DEFAULT_PROVIDER))
    gen_cmd.add_argument("--base-url", default=os.environ.get("RELEASE_NOTES_API_BASE_URL", DEFAULT_BASE_URL))
    gen_cmd.add_argument("--api-type", default=os.environ.get("RELEASE_NOTES_API_TYPE", DEFAULT_API_TYPE))
    gen_cmd.add_argument("--model", default=os.environ.get("RELEASE_NOTES_MODEL", DEFAULT_MODEL))
    gen_cmd.add_argument("--thinking", default=os.environ.get("RELEASE_NOTES_THINKING", DEFAULT_THINKING))
    gen_cmd.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT_SECONDS)
    gen_cmd.add_argument("--max-retries", type=int, default=2)
    gen_cmd.add_argument("--pi-bin", default="pi")
    gen_cmd.add_argument("--output", required=True, type=Path)

    render_cmd = sub.add_parser("render-json", help="Validate and render a JSON notes file")
    render_cmd.add_argument("--input", required=True, type=Path)
    render_cmd.add_argument("--tag", required=True)
    render_cmd.add_argument("--base-tag", default=None)
    render_cmd.add_argument("--repository-url", default=DEFAULT_REPOSITORY_URL)
    render_cmd.add_argument("--output", required=True, type=Path)

    val_cmd = sub.add_parser("validate", help="Validate bilingual-v1 release notes Markdown")
    val_cmd.add_argument("--file", required=True, type=Path)

    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    if args.command == "resolve-base":
        base = resolve_baseline_tag(args.tag, target_rev=args.target_rev)
        if base:
            print(base)
        return 0

    if args.command == "extract-tag-notes":
        notes = extract_annotated_tag_notes(args.tag)
        if not notes:
            return 1
        args.output.write_text(notes + "\n", encoding="utf-8")
        return 0

    if args.command == "prepare-context":
        base_tag = args.base_tag or resolve_baseline_tag(args.tag, target_rev=args.target_rev)
        plugins = [p.strip() for p in args.selected_plugins.split(",") if p.strip()]
        context = collect_release_context(
            tag=args.tag,
            version=args.version,
            base_tag=base_tag,
            selected_plugins=plugins,
            target_rev=args.target_rev,
            max_bytes=args.max_bytes,
        )
        args.output.write_text(context, encoding="utf-8")
        return 0

    if args.command == "generate":
        base_tag = args.base_tag if args.base_tag else None
        markdown = run_pi_generation(
            context_path=args.context,
            prompt_path=args.prompt,
            tag=args.tag,
            version=args.version,
            base_tag=base_tag,
            repository_url=args.repository_url,
            provider=args.provider,
            base_url=args.base_url,
            api_type=args.api_type,
            model_id=args.model,
            thinking=args.thinking,
            timeout_seconds=args.timeout,
            max_retries=args.max_retries,
            pi_bin=args.pi_bin,
        )
        args.output.write_text(markdown, encoding="utf-8")
        return 0

    if args.command == "render-json":
        payload = json.loads(args.input.read_text(encoding="utf-8"))
        markdown = render_bilingual_markdown(
            payload,
            tag=args.tag,
            base_tag=args.base_tag or None,
            repository_url=args.repository_url,
        )
        args.output.write_text(markdown, encoding="utf-8")
        return 0

    if args.command == "validate":
        text = args.file.read_text(encoding="utf-8")
        errors = validate_bilingual_markdown(text)
        if errors:
            for err in errors:
                print(f"ERROR: {err}", file=sys.stderr)
            return 1
        return 0

    raise AssertionError(f"Unhandled command: {args.command}")


if __name__ == "__main__":
    sys.exit(main())
