#!/usr/bin/env python3
"""Unit tests for .github/scripts/sync_gcp_oci_cache.sh."""

from __future__ import annotations

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "sync_gcp_oci_cache.sh"


def _write_executable(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


FAKE_DOCKER_SH = """#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$@" > "${FAKE_DOCKER_ARGS_FILE}"

env_args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    run|--rm|--init)
      shift
      ;;
    --network|--entrypoint)
      shift 2
      ;;
    -e)
      spec="$2"
      shift 2
      if [[ "${spec}" == *=* ]]; then
        env_args+=("${spec}")
      elif [[ -n "${!spec+x}" ]]; then
        env_args+=("${spec}=${!spec}")
      fi
      ;;
    -c)
      shift
      script="$1"
      shift
      exec env "${env_args[@]}" sh -c "${script}"
      ;;
    *)
      shift
      ;;
  esac
done
echo "unexpected fake docker invocation" >&2
exit 99
"""


class SyncGcpOciCacheTests(unittest.TestCase):
    def _run_sync(
        self,
        tmp: Path,
        fake_crane_script: str,
        tags: list[str],
        extra_env: dict[str, str] | None = None,
    ) -> tuple[subprocess.CompletedProcess[str], list[str]]:
        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        fake_docker = bin_dir / "docker"
        fake_crane = bin_dir / "crane"
        args_file = tmp / "docker.args"
        _write_executable(fake_docker, FAKE_DOCKER_SH)
        _write_executable(fake_crane, fake_crane_script)

        env = os.environ.copy()
        env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
        env["DOCKER_BIN"] = str(fake_docker)
        env["FAKE_DOCKER_ARGS_FILE"] = str(args_file)
        env["CRANE_RETRY_BASE_DELAY_SECS"] = "0"
        env["CRANE_READY_DELAY_SECS"] = "0"
        env["CRANE_HEARTBEAT_SECS"] = "0"
        if extra_env:
            env.update(extra_env)

        proc = subprocess.run(
            ["bash", str(SCRIPT), *tags],
            capture_output=True,
            text=True,
            env=env,
            check=False,
        )
        docker_args = (
            args_file.read_text(encoding="utf-8").splitlines()
            if args_file.exists()
            else []
        )
        return proc, docker_args

    def test_retries_hung_copy_via_timeout_and_bounds_concurrency_and_memory(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            state_dir = tmp / "state"
            state_dir.mkdir()
            copy_log = tmp / "copy.log"
            fake_crane = f"""#!/usr/bin/env bash
set -euo pipefail
cmd="$1"
shift
case "${{cmd}}" in
  catalog)
    exit 0
    ;;
  digest)
    ref="${{@: -1}}"
    if [[ "${{ref}}" == git.stravia.cn/* ]]; then
      echo "sha256:srcdigest"
    elif [[ -f "{state_dir}/copied" ]]; then
      echo "sha256:srcdigest"
    else
      exit 1
    fi
    ;;
  copy)
    printf '%s\\n' "$*" >> "{copy_log}"
    count_file="{state_dir}/attempts"
    count=0
    if [[ -f "${{count_file}}" ]]; then
      count="$(cat "${{count_file}}")"
    fi
    count=$((count + 1))
    echo "${{count}}" > "${{count_file}}"
    if [[ "${{count}}" -eq 1 ]]; then
      sleep 30
    fi
    touch "{state_dir}/copied"
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"""
            proc, docker_args = self._run_sync(
                tmp,
                fake_crane,
                ["x64"],
                extra_env={
                    "CRANE_COPY_TIMEOUT_SECS": "2",
                    "CRANE_COPY_ATTEMPTS": "3",
                    "CRANE_COPY_JOBS": "2",
                    "CRANE_HEARTBEAT_SECS": "1",
                },
            )

            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn("--init", docker_args)
            self.assertIn("GOMEMLIMIT=512MiB", docker_args)
            self.assertIn("WARN copy git.stravia.cn/stravia/stravia-ci:x64", proc.stderr)
            self.assertIn("still running (1s elapsed)", proc.stderr)
            self.assertIn("[gcp-oci-cache] OK   127.0.0.1:5000/stravia/stravia-ci:x64 (sha256:srcdigest)", proc.stdout)

            copy_invocations = copy_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(copy_invocations), 2)
            for invocation in copy_invocations:
                self.assertIn("--insecure --jobs 2", invocation)

    def test_skips_copy_when_destination_digest_matches(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            copy_marker = tmp / "copied"
            fake_crane = f"""#!/usr/bin/env bash
set -euo pipefail
case "$1" in
  catalog) exit 0 ;;
  digest) echo "sha256:same" ;;
  copy) touch "{copy_marker}"; exit 0 ;;
  *) exit 0 ;;
esac
"""
            proc, _ = self._run_sync(tmp, fake_crane, ["nix"])
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertFalse(copy_marker.exists())
            self.assertIn("[gcp-oci-cache] HIT  127.0.0.1:5000/stravia/stravia-ci:nix (sha256:same)", proc.stdout)

    def test_fails_when_digest_mismatches_after_copy(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            fake_crane = """#!/usr/bin/env bash
set -euo pipefail
case "$1" in
  catalog) exit 0 ;;
  digest)
    ref="${@: -1}"
    if [[ "${ref}" == git.stravia.cn/* ]]; then
      echo "sha256:expected"
    else
      echo "sha256:corrupt"
    fi
    ;;
  copy) exit 0 ;;
  *) exit 0 ;;
esac
"""
            proc, _ = self._run_sync(tmp, fake_crane, ["x64"])
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("digest mismatch", proc.stderr)


if __name__ == "__main__":
    unittest.main()
