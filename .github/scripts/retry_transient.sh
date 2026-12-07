#!/usr/bin/env bash
# Retry a command only when its output indicates a transient network/registry
# disconnect, timeout, or upstream 5xx/429 failure. Non-transient errors
# (invalid credentials, build/syntax failures, missing files, non-fast-forward
# pushes, etc.) fail immediately on attempt 1 so real failures are never masked.
#
# Usage:
#   bash .github/scripts/retry_transient.sh \
#     [--attempts 4] [--base-delay 5] [--label "docker push"] \
#     [--stdin-env SECRET_VAR] -- <command> [args...]
set -euo pipefail

attempts=4
base_delay=5
label=""
stdin_env=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --attempts)
      attempts="$2"
      shift 2
      ;;
    --base-delay)
      base_delay="$2"
      shift 2
      ;;
    --label)
      label="$2"
      shift 2
      ;;
    --stdin-env)
      stdin_env="$2"
      shift 2
      ;;
    --)
      shift
      break
      ;;
    *)
      echo "Unknown option for retry_transient.sh: $1" >&2
      exit 2
      ;;
  esac
done

if [[ $# -eq 0 ]]; then
  echo "Usage: retry_transient.sh [--attempts N] [--base-delay S] [--label NAME] [--stdin-env VAR] -- <cmd...>" >&2
  exit 2
fi

if ! [[ "${attempts}" =~ ^[1-9][0-9]*$ ]]; then
  echo "Invalid --attempts value: ${attempts}" >&2
  exit 2
fi

if ! [[ "${base_delay}" =~ ^[0-9]+$ ]]; then
  echo "Invalid --base-delay value: ${base_delay}" >&2
  exit 2
fi

if [[ -z "${label}" ]]; then
  label="$1"
fi

# Matches transport disconnects, TLS/DNS/socket timeouts, HTTP/2 stream resets,
# and registry/proxy 429/5xx responses without matching deterministic 4xx/build
# failures (401/403/404, denied, Dockerfile errors, non-fast-forward, etc.).
TRANSIENT_PATTERN='(unexpected EOF|unexpected end of|early EOF|connection reset|connection refused|broken pipe|TLS handshake timeout|i/o timeout|Client\.Timeout exceeded|context deadline exceeded|http2: client connection lost|http2: server sent GOAWAY|stream error:|RPC failed|GnuTLS recv error|SSL_ERROR_SYSCALL|RemoteDisconnected|IncompleteRead|Temporary failure in name resolution|Could not resolve host|Network is unreachable|No route to host|no such host|toomanyrequests|429 Too Many Requests|500 Internal Server Error|502 Bad Gateway|503 Service Unavailable|504 Gateway Timeout|received unexpected HTTP status: 5[0-9]{2}|The requested URL returned error: (429|5[0-9]{2}))'

tmp_log="$(mktemp)"
trap 'rm -f "${tmp_log}"' EXIT

attempt=1
while true; do
  : > "${tmp_log}"
  set +e
  if [[ -n "${stdin_env}" ]]; then
    printf '%s\n' "${!stdin_env}" | "$@" 2>&1 | tee "${tmp_log}"
    cmd_status="${PIPESTATUS[1]}"
  else
    "$@" 2>&1 | tee "${tmp_log}"
    cmd_status="${PIPESTATUS[0]}"
  fi
  set -e

  if [[ "${cmd_status}" -eq 0 ]]; then
    exit 0
  fi

  if ! grep -Eiq "${TRANSIENT_PATTERN}" "${tmp_log}"; then
    echo "[retry_transient] ${label}: non-transient failure (exit ${cmd_status}); not retrying." >&2
    exit "${cmd_status}"
  fi

  if [[ "${attempt}" -ge "${attempts}" ]]; then
    echo "[retry_transient] ${label}: transient network failure persisted after ${attempt} attempts (exit ${cmd_status})." >&2
    exit "${cmd_status}"
  fi

  delay=$((attempt * base_delay))
  echo "[retry_transient] ${label}: transient network error on attempt ${attempt}/${attempts} (exit ${cmd_status}); retrying in ${delay}s..." >&2
  if [[ "${delay}" -gt 0 ]]; then
    sleep "${delay}"
  fi
  attempt=$((attempt + 1))
done
