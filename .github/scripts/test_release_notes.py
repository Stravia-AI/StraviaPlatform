#!/usr/bin/env python3
"""Unit tests for .github/scripts/release_notes.py."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_notes as rn  # noqa: E402


def sample_payload() -> dict:
    return {
        "zh_cn": {
            "highlights": "本次更新支持在应用内直接查看中英双语更新说明，并提升多账号路由配置效率。",
            "added": ["**应用内双语更新日志**：更新设置与弹窗可直接浏览当前语言的新版本说明。"],
            "improved": ["**多账号路由管理更轻松**：同一模型的账号可共享配置并批量调整顺序。"],
            "fixed": ["**修复多轮工具调用报错**：切换模型继续对话时不再出现签名校验异常。"],
            "upgrade_notes": ["部分独立供应商插件已同步更新，升级后建议在「供应商插件」页面一键更新。"],
        },
        "en": {
            "highlights": "Read bilingual release notes directly inside Stravia and manage multi-account routes faster.",
            "added": ["**In-App Bilingual Release Notes**: View localized release notes directly in Settings and update dialogs."],
            "improved": ["**Easier Multi-Account Routing**: Share settings across accounts for the same model and reorder them in batches."],
            "fixed": ["**Fixed Multi-Turn Tool Call Errors**: Switching models mid-conversation no longer fails signature checks."],
            "upgrade_notes": ["Updated standalone vendor plugins are available; refresh installed plugins from Vendor Plugins after upgrading."],
        },
    }


class ReleaseNotesTests(unittest.TestCase):
    def test_semver_prerelease_identifiers(self) -> None:
        for version in ("1.2.3-beta.01", "v1.2.3-00", "v1.2.3+build"):
            with self.subTest(version=version):
                self.assertIsNone(rn.parse_semver(version))
        self.assertIsNotNone(rn.parse_semver("v1.2.3-01beta.0"))

    def test_semver_ordering_for_betas_and_stable(self) -> None:
        v_beta2 = rn.parse_semver("v0.8.0-beta.2")
        v_beta10 = rn.parse_semver("v0.8.0-beta.10")
        v_stable = rn.parse_semver("v0.8.0")
        assert v_beta2 and v_beta10 and v_stable
        self.assertLess(v_beta2, v_beta10)
        self.assertLess(v_beta10, v_stable)

    def test_baseline_resolution_skips_betas_for_stable_release(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            env = {
                **os.environ,
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }

            def git(*args: str) -> None:
                subprocess.run(["git", *args], cwd=repo, env=env, check=True, capture_output=True)

            git("init")
            (repo / "a.txt").write_text("1\n", encoding="utf-8")
            git("add", "a.txt")
            git("commit", "-m", "initial")
            git("tag", "v0.7.8")

            (repo / "a.txt").write_text("2\n", encoding="utf-8")
            git("commit", "-am", "beta work")
            git("tag", "v0.7.9-beta.1")

            (repo / "a.txt").write_text("3\n", encoding="utf-8")
            git("commit", "-am", "beta 2 work")
            git("tag", "v0.7.9-beta.2")

            (repo / "a.txt").write_text("4\n", encoding="utf-8")
            git("commit", "-am", "final release")
            git("tag", "-a", "v0.7.9", "-m", "custom annotated notes")

            self.assertEqual(rn.resolve_baseline_tag("v0.7.9", cwd=repo), "v0.7.8")
            self.assertEqual(rn.resolve_baseline_tag("v0.7.9-beta.2", cwd=repo), "v0.7.9-beta.1")
            self.assertEqual(rn.extract_annotated_tag_notes("v0.7.9", cwd=repo), "custom annotated notes")
            self.assertIsNone(rn.extract_annotated_tag_notes("v0.7.8", cwd=repo))

    def test_render_and_validate_bilingual_markdown(self) -> None:
        md = rn.render_bilingual_markdown(
            sample_payload(),
            tag="v0.8.0",
            base_tag="v0.7.9",
        )
        self.assertIn("<!-- stravia-release-notes:v1 -->", md)
        self.assertIn("<!-- lang:zh-CN -->", md)
        self.assertIn("<!-- lang:en -->", md)
        self.assertIn("https://github.com/Stravia-AI/StraviaPlatform/compare/v0.7.9...v0.8.0", md)
        self.assertEqual(rn.validate_bilingual_markdown(md), [])

    def test_validator_rejects_internal_jargon_and_parity_mismatch(self) -> None:
        bad = sample_payload()
        bad["en"]["added"] = ["Added migration 0061_target_config_mode.sql in stravia-core."]
        bad["en"]["upgrade_notes"] = []
        errors = rn.validate_notes_payload(bad)
        self.assertTrue(any("SQL migration filename" in e for e in errors))
        self.assertTrue(any("internal Rust crate name" in e for e in errors))
        self.assertTrue(any("Language parity mismatch" in e for e in errors))

    def test_extract_final_assistant_text_from_pi_jsonl(self) -> None:
        events = "\n".join(
            [
                json.dumps(
                    {
                        "type": "message_end",
                        "message": {
                            "role": "assistant",
                            "content": [{"type": "text", "text": "checking files..."}],
                            "usage": {"input": 100, "output": 20, "cacheRead": 50, "cacheWrite": 10},
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "message_end",
                        "message": {
                            "role": "assistant",
                            "content": [
                                {"type": "thinking", "thinking": "drafting"},
                                {"type": "text", "text": json.dumps(sample_payload(), ensure_ascii=False)},
                            ],
                            "usage": {"input": 200, "output": 150, "cacheRead": 100, "cacheWrite": 0},
                        },
                    }
                ),
            ]
        )
        text, usage = rn.extract_final_assistant_text(events)
        self.assertEqual(usage["input"], 300)
        self.assertEqual(usage["output"], 170)
        parsed = rn.extract_json_object(text)
        self.assertEqual(rn.validate_notes_payload(parsed), [])

    def test_write_pi_agent_config_uses_env_interpolation_not_literal_secret(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = rn.write_pi_agent_config(Path(tmp) / "agent")
            content = path.read_text(encoding="utf-8")
            self.assertIn('"$RELEASE_NOTES_API_KEY"', content)
            doc = json.loads(content)
            provider = doc["providers"]["stravia"]
            self.assertEqual(provider["baseUrl"], "https://stravia.nas.939.me/v1")
            self.assertEqual(provider["api"], "openai-responses")
            self.assertTrue(provider["authHeader"])
            self.assertEqual(provider["compat"], {"supportsStrictMode": True})
            self.assertEqual(provider["models"][0]["id"], "updatelog")

    def test_run_pi_generation_retries_on_validation_failure_and_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ctx = root / "context.md"
            prompt = root / "prompt.md"
            ctx.write_text("# Context\n", encoding="utf-8")
            prompt.write_text("# Prompt\n", encoding="utf-8")
            state_file = root / "count.txt"
            fake_pi = root / "fake-pi"
            fake_pi.write_text(
                f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
agent_dir = Path(os.environ["PI_CODING_AGENT_DIR"])
assert (agent_dir / "models.json").is_file(), "missing models.json in PI_CODING_AGENT_DIR"
for required in ("--agent-dir", "--no-mcp", "--no-approve", "--offline", "--"):
    assert required in sys.argv[1:], f"missing required pi 1.x flag: {{required}}"
state = Path({str(state_file)!r})
count = int(state.read_text()) if state.exists() else 0
count += 1
state.write_text(str(count))
if count == 1:
    payload = {{"zh_cn": {{"highlights": ""}}, "en": {{"highlights": ""}}}}
else:
    payload = {json.dumps(sample_payload(), ensure_ascii=False)}
print(json.dumps({{
    "type": "message_end",
    "message": {{
        "role": "assistant",
        "content": [{{"type": "text", "text": json.dumps(payload, ensure_ascii=False)}}],
        "usage": {{"input": 10, "output": 20}}
    }}
}}))
""",
                encoding="utf-8",
            )
            fake_pi.chmod(fake_pi.stat().st_mode | stat.S_IXUSR)

            with mock.patch.dict(os.environ, {"RELEASE_NOTES_API_KEY": "test-only-dummy"}):
                md = rn.run_pi_generation(
                    context_path=ctx,
                    prompt_path=prompt,
                    tag="v0.8.0",
                    version="0.8.0",
                    base_tag="v0.7.9",
                    repository_url=rn.DEFAULT_REPOSITORY_URL,
                    pi_bin=str(fake_pi),
                )

            self.assertEqual(int(state_file.read_text()), 2)
            self.assertEqual(rn.validate_bilingual_markdown(md), [])


if __name__ == "__main__":
    unittest.main()
