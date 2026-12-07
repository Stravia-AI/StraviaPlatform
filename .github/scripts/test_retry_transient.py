#!/usr/bin/env python3
"""Unit tests for .github/scripts/retry_transient.sh."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "retry_transient.sh"


class RetryTransientTests(unittest.TestCase):
    def _run_helper(
        self,
        cmd: list[str],
        *,
        attempts: int = 3,
        base_delay: int = 0,
        stdin_env: str | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        args = [
            "bash",
            str(SCRIPT),
            "--attempts",
            str(attempts),
            "--base-delay",
            str(base_delay),
            "--label",
            "test-cmd",
        ]
        if stdin_env:
            args.extend(["--stdin-env", stdin_env])
        args.append("--")
        args.extend(cmd)
        env = os.environ.copy()
        if extra_env:
            env.update(extra_env)
        return subprocess.run(args, capture_output=True, text=True, env=env, check=False)

    def test_retries_ghcr_oauth_token_eof_and_succeeds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            counter = Path(tmp) / "count"
            result = self._run_helper(
                [
                    "bash",
                    "-c",
                    f'n=$(($(cat "{counter}" 2>/dev/null || echo 0) + 1)); '
                    f'echo "$n" > "{counter}"; '
                    'if [ "$n" -lt 3 ]; then '
                    '  echo \'#15 ERROR: failed to push ghcr.io/stravia-ai/straviaplatform:0.7.13: '
                    'failed to authorize: failed to fetch oauth token: Post "https://ghcr.io/token": unexpected EOF\' >&2; '
                    '  exit 1; '
                    'fi; '
                    'echo "pushed ok"',
                ],
                attempts=3,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(counter.read_text(encoding="utf-8").strip(), "3")
            self.assertIn("pushed ok", result.stdout)
            self.assertIn("retrying in 0s", result.stderr)

    def test_non_transient_failure_fails_fast_without_retry(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            counter = Path(tmp) / "count"
            result = self._run_helper(
                [
                    "bash",
                    "-c",
                    f'n=$(($(cat "{counter}" 2>/dev/null || echo 0) + 1)); '
                    f'echo "$n" > "{counter}"; '
                    'echo "ERROR: denied: permission_denied: write_package" >&2; '
                    'exit 42',
                ],
                attempts=4,
            )
            self.assertEqual(result.returncode, 42)
            self.assertEqual(counter.read_text(encoding="utf-8").strip(), "1")
            self.assertIn("non-transient failure", result.stderr)

    def test_stdin_env_refed_on_every_retry(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            counter = Path(tmp) / "count"
            seen = Path(tmp) / "seen"
            result = self._run_helper(
                [
                    "bash",
                    "-c",
                    f'read -r tok; echo "$tok" >> "{seen}"; '
                    f'n=$(($(cat "{counter}" 2>/dev/null || echo 0) + 1)); '
                    f'echo "$n" > "{counter}"; '
                    'if [ "$n" -eq 1 ]; then '
                    '  echo "Error response from daemon: TLS handshake timeout" >&2; '
                    '  exit 1; '
                    'fi; '
                    'echo "Login Succeeded"',
                ],
                attempts=3,
                stdin_env="TEST_SECRET_TOKEN",
                extra_env={"TEST_SECRET_TOKEN": "s3cr3t-value"},
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                seen.read_text(encoding="utf-8").splitlines(),
                ["s3cr3t-value", "s3cr3t-value"],
            )

    def test_exhausted_retries_preserves_exit_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            counter = Path(tmp) / "count"
            result = self._run_helper(
                [
                    "bash",
                    "-c",
                    f'n=$(($(cat "{counter}" 2>/dev/null || echo 0) + 1)); '
                    f'echo "$n" > "{counter}"; '
                    'echo "fatal: the remote end hung up unexpectedly; RPC failed; curl 56 GnuTLS recv error" >&2; '
                    'exit 128',
                ],
                attempts=2,
            )
            self.assertEqual(result.returncode, 128)
            self.assertEqual(counter.read_text(encoding="utf-8").strip(), "2")
            self.assertIn("persisted after 2 attempts", result.stderr)


if __name__ == "__main__":
    unittest.main()
