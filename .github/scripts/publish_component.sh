#!/usr/bin/env bash
# Both component workflows reach this step only after CI and artifact validation.
set -euo pipefail
[[ -n "${GITHUB_TOKEN}" ]] || { echo 'Missing RELEASE_GITHUB_TOKEN secret' >&2; exit 1; }
auth_header="AUTHORIZATION: basic $(printf 'x-access-token:%s' "${GITHUB_TOKEN}" | base64 | tr -d '\n')"
bash .github/scripts/retry_transient.sh \
  --attempts 4 \
  --base-delay 5 \
  --label "git push tag ${TAG_NAME}" \
  -- \
  git -c "http.extraheader=${auth_header}" push \
  "${GITHUB_RELEASE_SERVER_URL}/${GITHUB_REPOSITORY}.git" \
  "refs/tags/${TAG_NAME}:refs/tags/${TAG_NAME}"

check_plugin_versions() {
  if [[ "$TAG_NAME" == plugins-* ]]; then
    python3 .github/scripts/select_vendor_plugins.py --check-catalog release-assets/stravia-plugin-catalog.json
  fi
}

prerelease=false
case "$TAG_NAME" in
  plugins-*-beta.*|cli-v*-*) prerelease=true ;;
esac
(cd release-assets && LC_ALL=C sha256sum -- * > SHA256SUMS)
args=(--platform github --tag "$TAG_NAME" --prerelease "$prerelease")
check_plugin_versions
python3 .github/scripts/release_api.py upsert-draft "${args[@]}" \
  --title "Stravia $TAG_NAME" --notes-file component-notes.txt --assets-dir release-assets
check_plugin_versions
python3 .github/scripts/release_api.py publish "${args[@]}" --assets-dir release-assets
