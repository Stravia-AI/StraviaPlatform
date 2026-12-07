{
  lib,
  runCommand,
  bun,
  libarchive,
  patch,
  cacheEntryCreator,
  packages,
  patchedDependencies ? { },
}:
let
  sources = lib.filterAttrs (_: lib.isStorePath) packages;
  # 仅提供别名，不为修正 shebang 再复制一份 Bun。
  bunWithNode = runCommand "stravia-bun-with-node" { } ''
    mkdir -p "$out/bin"
    for name in bun node npm npx; do
      ln -s ${lib.getExe bun} "$out/bin/$name"
    done
  '';
  prepare =
    name: source:
    let
      url = source.passthru.url or "";
      host = builtins.match "https?://([^/]+).*" url;
      registry = if host == null then "" else builtins.head host;
    in
    ''
      queueEntry ${
        lib.escapeShellArgs [
          name
          (toString source)
          (toString (patchedDependencies.${name} or ""))
          (if registry == "registry.npmjs.org" then "" else registry)
        ]
      }
    '';
in
assert lib.assertMsg (builtins.all (name: builtins.hasAttr name sources) (
  builtins.attrNames patchedDependencies
)) "Every Bun patch must refer to a locked package";
runCommand "stravia-bun-cache"
  {
    nativeBuildInputs = [
      bunWithNode
      libarchive
      patch
    ];
    passAsFile = [ "buildCommand" ];
  }
  ''
    # 单个 store 输出避免逐包沙箱、登记、fsync 和逐文件 symlinkJoin。
    prepareEntry() {
      local name="$1" source="$2" patchFile="$3" registry="$4"
      local destination="$out/share/bun-packages/$name"
      mkdir -p "$destination"
      if [[ "$source" == *.tgz ]]; then
        bsdtar --extract --file "$source" --directory "$destination" \
          --strip-components=1 --no-same-owner --no-same-permissions
      else
        cp -r "$source/." "$destination"
      fi
      chmod -R u+rwx "$destination"
      if [[ -n "$patchFile" ]]; then
        patch -p1 -d "$destination" < "$patchFile"
      fi
      patchShebangs "$destination"
      local registryArgs=()
      if [[ -n "$registry" ]]; then
        registryArgs=(--registry "$registry")
      fi
      ${lib.getExe cacheEntryCreator} --out "$out/share/bun-cache" \
        --name "$name" --package "$destination" "''${registryArgs[@]}"
    }

    waitEntries() {
      local pid failed=0
      for pid in "''${pids[@]}"; do
        wait "$pid" || failed=1
      done
      pids=()
      return "$failed"
    }

    queueEntry() {
      prepareEntry "$@" &
      pids+=("$!")
      if (( ''${#pids[@]} >= workers )); then
        waitEntries
      fi
    }

    workers="$NIX_BUILD_CORES"
    if (( workers > 16 )); then workers=16; fi
    pids=()
    ${lib.concatStrings (lib.mapAttrsToList prepare sources)}
    waitEntries
  ''
