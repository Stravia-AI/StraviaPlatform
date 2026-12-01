#!/usr/bin/env bash
# Manage local directory Nix binary caches (file:// substituters) backed by actions/cache.
#
# Subcommands:
#   substituters <dir>...
#     Prints space-separated `file://<dir>?trusted=true&priority=10` URIs for each
#     directory containing a valid `nix-cache-info` file.
#
#   export <dir> <store-path>
#     Exports <store-path> and its runtime closure into a clean local Nix binary
#     cache at <dir> using `compression=none` (actions/cache already zstd-compresses
#     the archive once). Skips cleanly when <store-path> does not exist locally
#     (e.g. skipped due to an upstream cache hit). When OUTPUT_KEY and GITHUB_OUTPUT
#     are set, writes `<OUTPUT_KEY>=true|false` to GITHUB_OUTPUT.
set -euo pipefail

write_output() {
  local value="$1"
  if [[ -n "${OUTPUT_KEY:-}" && -n "${GITHUB_OUTPUT:-}" ]]; then
    printf '%s=%s\n' "${OUTPUT_KEY}" "${value}" >> "${GITHUB_OUTPUT}"
  fi
}

cmd="${1:-}"
shift || true

case "${cmd}" in
  substituters)
    uris=()
    for dir in "$@"; do
      if [[ -n "${dir}" && -f "${dir}/nix-cache-info" ]]; then
        uris+=("file://${dir}?trusted=true&priority=10")
      fi
    done
    if [[ "${#uris[@]}" -gt 0 ]]; then
      printf '%s\n' "${uris[*]}"
    fi
    ;;

  export)
    if [[ $# -ne 2 ]]; then
      echo "Usage: $0 export <dir> <store-path>" >&2
      exit 2
    fi

    target_dir="$1"
    store_path="$2"

    if [[ -z "${store_path}" || ! -e "${store_path}" ]]; then
      echo "Skipping local Nix cache export (${target_dir}): store path not materialized (${store_path:-<empty>})" >&2
      write_output "false"
      exit 0
    fi

    parent_dir="$(dirname "${target_dir}")"
    mkdir -p "${parent_dir}"
    staging_dir="$(mktemp -d "${parent_dir}/.nix-cache-stage.XXXXXX")"
    cleanup() {
      rm -rf "${staging_dir}"
    }
    trap cleanup EXIT

    "${NIX_BIN:-nix}" copy --to "file://${staging_dir}?compression=none" "${store_path}"
    if [[ ! -f "${staging_dir}/nix-cache-info" ]]; then
      echo "Expected nix-cache-info after nix copy into ${staging_dir}" >&2
      write_output "false"
      exit 1
    fi

    rm -rf "${target_dir}"
    mv "${staging_dir}" "${target_dir}"
    trap - EXIT
    echo "Exported ${store_path} into local Nix cache ${target_dir}" >&2
    write_output "true"
    ;;

  *)
    echo "Usage: $0 <substituters|export> ..." >&2
    exit 2
    ;;
esac
