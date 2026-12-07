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
REGISTRY_USER="${REGISTRY_USER:-}"
REGISTRY_TOKEN="${REGISTRY_TOKEN:-}"

if [[ $# -eq 0 ]]; then
  echo "Usage: $0 <tag1> [tag2 ...]" >&2
  exit 2
fi

TAGS_CSV="$(IFS=,; echo "$*")"

docker run --rm --network host \
  -e SRC_REGISTRY="${SRC_REGISTRY}" \
  -e DST_REGISTRY="${DST_REGISTRY}" \
  -e IMAGE_REPO="${IMAGE_REPO}" \
  -e TAGS_CSV="${TAGS_CSV}" \
  -e REGISTRY_USER \
  -e REGISTRY_TOKEN \
  --entrypoint sh \
  "${CRANE_IMAGE}" \
  -c '
set -eu

# Wait briefly in case stravia-oci-registry is still warming up on cold VM boot
ready=0
for _ in 1 2 3 4 5 6 7 8 9 10; do
  if crane catalog --insecure "${DST_REGISTRY}" >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 1
done
if [ "${ready}" != "1" ]; then
  echo "ERROR: GCP local GCS OCI registry (${DST_REGISTRY}) is not reachable" >&2
  exit 1
fi

if [ -n "${REGISTRY_USER:-}" ] && [ -n "${REGISTRY_TOKEN:-}" ]; then
  printf "%s\n" "${REGISTRY_TOKEN}" | crane auth login "${SRC_REGISTRY}" -u "${REGISTRY_USER}" --password-stdin >/dev/null
fi

OLD_IFS="${IFS}"
IFS=","
for tag in ${TAGS_CSV}; do
  [ -z "${tag}" ] && continue
  src="${SRC_REGISTRY}/${IMAGE_REPO}:${tag}"
  dst="${DST_REGISTRY}/${IMAGE_REPO}:${tag}"
  src_digest="$(crane digest "${src}")"
  dst_digest="$(crane digest --insecure "${dst}" 2>/dev/null || true)"
  if [ -n "${dst_digest}" ] && [ "${src_digest}" = "${dst_digest}" ]; then
    echo "[gcp-oci-cache] HIT  ${dst} (${src_digest})"
  else
    echo "[gcp-oci-cache] SYNC ${src} -> ${dst} (${src_digest})"
    crane copy --insecure "${src}" "${dst}"
    verified_digest="$(crane digest --insecure "${dst}")"
    if [ "${verified_digest}" != "${src_digest}" ]; then
      echo "ERROR: digest mismatch after sync for ${dst}: got ${verified_digest}, expected ${src_digest}" >&2
      exit 1
    fi
    echo "[gcp-oci-cache] OK   ${dst} (${verified_digest})"
  fi
done
IFS="${OLD_IFS}"
'
