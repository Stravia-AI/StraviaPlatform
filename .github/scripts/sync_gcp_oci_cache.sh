#!/usr/bin/env bash
# Sync CI container images from upstream Forgejo registry into the GCP Spot VM's
# local GCS-backed OCI registry (127.0.0.1:5000 -> gs://<bucket>/oci-registry).
#
# Runs crane inside a `--network host` container so it reaches the host's
# 127.0.0.1:5000 stravia-oci-registry directly without DooD bind-mount issues or
# unpacking multi-GB layers onto the VM disk.
set -euo pipefail

SRC_REGISTRY="${SRC_REGISTRY:-git.stravia.cn}"
DST_REGISTRY="${DST_REGISTRY:-127.0.0.1:5000}"
IMAGE_REPO="${IMAGE_REPO:-stravia/stravia-ci}"
CRANE_IMAGE="${CRANE_IMAGE:-gcr.io/go-containerregistry/crane:debug}"
DOCKER_BIN="${DOCKER_BIN:-docker}"
CRANE_COPY_JOBS="${CRANE_COPY_JOBS:-2}"
CRANE_COPY_TIMEOUT_SECS="${CRANE_COPY_TIMEOUT_SECS:-420}"
CRANE_META_TIMEOUT_SECS="${CRANE_META_TIMEOUT_SECS:-60}"
CRANE_COPY_ATTEMPTS="${CRANE_COPY_ATTEMPTS:-4}"
CRANE_RETRY_BASE_DELAY_SECS="${CRANE_RETRY_BASE_DELAY_SECS:-5}"
CRANE_HEARTBEAT_SECS="${CRANE_HEARTBEAT_SECS:-60}"
CRANE_GOMEMLIMIT="${CRANE_GOMEMLIMIT:-512MiB}"
CRANE_READY_ATTEMPTS="${CRANE_READY_ATTEMPTS:-10}"
CRANE_READY_DELAY_SECS="${CRANE_READY_DELAY_SECS:-1}"
REGISTRY_USER="${REGISTRY_USER:-}"
REGISTRY_TOKEN="${REGISTRY_TOKEN:-}"

if [[ $# -eq 0 ]]; then
  echo "Usage: $0 <tag1> [tag2 ...]" >&2
  exit 2
fi

TAGS_CSV="$(IFS=,; echo "$*")"

"${DOCKER_BIN}" run --rm --init --network host \
  -e SRC_REGISTRY="${SRC_REGISTRY}" \
  -e DST_REGISTRY="${DST_REGISTRY}" \
  -e IMAGE_REPO="${IMAGE_REPO}" \
  -e TAGS_CSV="${TAGS_CSV}" \
  -e CRANE_COPY_JOBS="${CRANE_COPY_JOBS}" \
  -e CRANE_COPY_TIMEOUT_SECS="${CRANE_COPY_TIMEOUT_SECS}" \
  -e CRANE_META_TIMEOUT_SECS="${CRANE_META_TIMEOUT_SECS}" \
  -e CRANE_COPY_ATTEMPTS="${CRANE_COPY_ATTEMPTS}" \
  -e CRANE_RETRY_BASE_DELAY_SECS="${CRANE_RETRY_BASE_DELAY_SECS}" \
  -e CRANE_HEARTBEAT_SECS="${CRANE_HEARTBEAT_SECS}" \
  -e CRANE_READY_ATTEMPTS="${CRANE_READY_ATTEMPTS}" \
  -e CRANE_READY_DELAY_SECS="${CRANE_READY_DELAY_SECS}" \
  -e GOMEMLIMIT="${CRANE_GOMEMLIMIT}" \
  -e REGISTRY_USER \
  -e REGISTRY_TOKEN \
  --entrypoint sh \
  "${CRANE_IMAGE}" \
  -c '
set -eu

wait_for_dst_registry() {
  ready=0
  attempt=1
  while [ "${attempt}" -le "${CRANE_READY_ATTEMPTS}" ]; do
    if timeout -k 5 10 crane catalog --insecure "${DST_REGISTRY}" >/dev/null 2>&1; then
      ready=1
      break
    fi
    if [ "${attempt}" -lt "${CRANE_READY_ATTEMPTS}" ] && [ "${CRANE_READY_DELAY_SECS}" -gt 0 ]; then
      sleep "${CRANE_READY_DELAY_SECS}"
    fi
    attempt=$((attempt + 1))
  done
  if [ "${ready}" != "1" ]; then
    echo "ERROR: GCP local GCS OCI registry (${DST_REGISTRY}) is not reachable" >&2
    return 1
  fi
}

# Wait briefly in case stravia-oci-registry is still warming up on cold VM boot
wait_for_dst_registry

if [ -n "${REGISTRY_USER:-}" ] && [ -n "${REGISTRY_TOKEN:-}" ]; then
  login_ok=0
  for attempt in 1 2 3; do
    if printf "%s\n" "${REGISTRY_TOKEN}" | timeout -k 10 "${CRANE_META_TIMEOUT_SECS}" crane auth login "${SRC_REGISTRY}" -u "${REGISTRY_USER}" --password-stdin >/dev/null; then
      login_ok=1
      break
    fi
    if [ "${attempt}" -lt 3 ]; then
      delay=$((attempt * CRANE_RETRY_BASE_DELAY_SECS))
      echo "[gcp-oci-cache] WARN crane auth login failed (attempt ${attempt}/3); retrying in ${delay}s..." >&2
      if [ "${delay}" -gt 0 ]; then
        sleep "${delay}"
      fi
    fi
  done
  if [ "${login_ok}" != "1" ]; then
    echo "ERROR: crane auth login failed after 3 attempts" >&2
    exit 1
  fi
fi

run_with_heartbeat() {
  desc="$1"
  shift
  hb_pid=""
  if [ "${CRANE_HEARTBEAT_SECS}" -gt 0 ]; then
    (
      trap '\''kill "${sleep_pid:-}" 2>/dev/null || true; exit 0'\'' TERM INT
      elapsed=0
      while true; do
        sleep "${CRANE_HEARTBEAT_SECS}" &
        sleep_pid=$!
        wait "${sleep_pid}" || exit 0
        elapsed=$((elapsed + CRANE_HEARTBEAT_SECS))
        echo "[gcp-oci-cache] ... ${desc} still running (${elapsed}s elapsed)" >&2
      done
    ) &
    hb_pid=$!
  fi
  rc=0
  "$@" || rc=$?
  if [ -n "${hb_pid}" ]; then
    kill "${hb_pid}" 2>/dev/null || true
    wait "${hb_pid}" 2>/dev/null || true
  fi
  return "${rc}"
}

retry_crane() {
  desc="$1"
  max_attempts="$2"
  shift 2
  attempt=1
  while true; do
    if "$@"; then
      return 0
    fi
    rc=$?
    if [ "${attempt}" -ge "${max_attempts}" ]; then
      echo "ERROR: [gcp-oci-cache] ${desc} failed after ${attempt} attempts (exit ${rc})" >&2
      return "${rc}"
    fi
    delay=$((attempt * CRANE_RETRY_BASE_DELAY_SECS))
    echo "[gcp-oci-cache] WARN ${desc} failed (attempt ${attempt}/${max_attempts}, exit ${rc}); retrying in ${delay}s..." >&2
    if [ "${delay}" -gt 0 ]; then
      sleep "${delay}"
    fi
    attempt=$((attempt + 1))
  done
}

copy_image() {
  src="$1"
  dst="$2"
  wait_for_dst_registry
  run_with_heartbeat "copy ${src} -> ${dst}" \
    timeout -k 15 "${CRANE_COPY_TIMEOUT_SECS}" \
    crane copy --insecure --jobs "${CRANE_COPY_JOBS}" "${src}" "${dst}"
}

OLD_IFS="${IFS}"
IFS=","
for tag in ${TAGS_CSV}; do
  [ -z "${tag}" ] && continue
  src="${SRC_REGISTRY}/${IMAGE_REPO}:${tag}"
  dst="${DST_REGISTRY}/${IMAGE_REPO}:${tag}"
  src_digest="$(retry_crane "digest ${src}" 3 timeout -k 10 "${CRANE_META_TIMEOUT_SECS}" crane digest "${src}")"
  dst_digest="$(timeout -k 10 "${CRANE_META_TIMEOUT_SECS}" crane digest --insecure "${dst}" 2>/dev/null || true)"
  if [ -n "${dst_digest}" ] && [ "${src_digest}" = "${dst_digest}" ]; then
    echo "[gcp-oci-cache] HIT  ${dst} (${src_digest})"
  else
    echo "[gcp-oci-cache] SYNC ${src} -> ${dst} (${src_digest})"
    retry_crane "copy ${src} -> ${dst}" "${CRANE_COPY_ATTEMPTS}" copy_image "${src}" "${dst}"
    verified_digest="$(retry_crane "verify digest ${dst}" 3 timeout -k 10 "${CRANE_META_TIMEOUT_SECS}" crane digest --insecure "${dst}")"
    if [ "${verified_digest}" != "${src_digest}" ]; then
      echo "ERROR: digest mismatch after sync for ${dst}: got ${verified_digest}, expected ${src_digest}" >&2
      exit 1
    fi
    echo "[gcp-oci-cache] OK   ${dst} (${verified_digest})"
  fi
done
IFS="${OLD_IFS}"
'
