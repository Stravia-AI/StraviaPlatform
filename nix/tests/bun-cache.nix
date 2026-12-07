{
  pkgs,
  bun2nix,
  cacheEntryCreator,
}:
let
  fixtures = pkgs.runCommand "bun-cache-fixtures" { } ''
    export TAR_OPTIONS="--sort=name --mtime=@1 --owner=0 --group=0 --numeric-owner"
    mkdir -p "$out/cli/package" "$out/leaf" "$out/workspace"
    cat > "$out/cli/package/package.json" <<'EOF'
    {"name":"@probe/cli","version":"1.0.0-beta.1","bin":{"cache-probe":"cli.js"}}
    EOF
    cat > "$out/cli/package/cli.js" <<'EOF'
    #!/usr/bin/env node
    console.log("unpatched");
    EOF
    chmod +x "$out/cli/package/cli.js"
    tar -czf "$out/cli.tgz" -C "$out/cli" package
    echo '{"name":"probe-leaf","version":"1.0.0","main":"index.js"}' > "$out/leaf/package.json"
    echo 'module.exports = "leaf";' > "$out/leaf/index.js"
    mkdir -p "$out/leaf-tar/package"
    cp -r "$out/leaf/." "$out/leaf-tar/package"
    tar -czf "$out/leaf.tgz" -C "$out/leaf-tar" package
    echo '{"name":"probe-workspace"}' > "$out/workspace/package.json"
    for i in 1 2 3 4 5; do
      mkdir -p "$out/extra-$i/package"
      echo "{\"name\":\"probe-extra-$i\",\"version\":\"1.0.0\"}" > "$out/extra-$i/package/package.json"
      tar -czf "$out/extra-$i.tgz" -C "$out/extra-$i" package
    done
  '';
  fixtureSource =
    name: path:
    pkgs.runCommand name { } ''
      cp -r ${fixtures}/${path} "$out"
    '';
  packages = {
    "@probe/cli@1.0.0-beta.1" = fixtureSource "probe-cli.tgz" "cli.tgz";
    "probe-leaf@1.0.0" = fixtureSource "probe-leaf" "leaf";
    "probe-workspace" = fixtureSource "probe-workspace" "workspace";
  }
  // builtins.listToAttrs (
    map (i: {
      name = "probe-extra-${toString i}@1.0.0";
      value = fixtureSource "probe-extra-${toString i}.tgz" "extra-${toString i}.tgz";
    }) (pkgs.lib.range 1 5)
  );
  patchFile = builtins.toFile "bun-cache-probe.patch" ''
    --- a/cli.js
    +++ b/cli.js
    @@ -1,2 +1,2 @@
     #!/usr/bin/env node
    -console.log("unpatched");
    +console.log("patched");
  '';
  patchedDependencies."@probe/cli@1.0.0-beta.1" = patchFile;
  cache = pkgs.callPackage ../bun-cache.nix {
    inherit packages patchedDependencies cacheEntryCreator;
  };
  baseline = bun2nix.fetchBunDeps {
    bunNix = { ... }: packages;
    overrides = bun2nix.patchedDependenciesToOverrides { inherit patchedDependencies; };
  };
  badPatch = pkgs.callPackage ../bun-cache.nix {
    inherit packages cacheEntryCreator;
    patchedDependencies."@probe/cli@1.0.0-beta.1" = builtins.toFile "invalid-bun-cache.patch" ''
      --- a/cli.js
      +++ b/cli.js
      @@ -1 +1 @@
      -this line does not exist
      +must not silently succeed
    '';
  };
in
pkgs.runCommand "stravia-bun-cache-check"
  {
    nativeBuildInputs = [ pkgs.bun ];
    passthru = { inherit baseline cache badPatch; };
  }
  ''
    export HOME="$TMPDIR/home"
    mkdir -p "$HOME"
    # 与生产构建一样使用锁文件；没有锁时 --offline 仍需要 registry manifest。
    bun -e '
      const root = "${fixtures}";
      const manifest = { name: "cache-consumer", dependencies: {} };
      const lock = {
        lockfileVersion: 2, configVersion: 1,
        workspaces: { "": manifest }, packages: {},
      };
      for (const [directory, tarball] of [["cli/package", "cli"], ["leaf", "leaf"]]) {
        const pkg = await Bun.file(root + "/" + directory + "/package.json").json();
        const bytes = await Bun.file(root + "/" + tarball + ".tgz").arrayBuffer();
        const integrity = "sha512-" + new Bun.CryptoHasher("sha512").update(bytes).digest("base64");
        manifest.dependencies[pkg.name] = pkg.version;
        lock.packages[pkg.name] = [
          pkg.name + "@" + pkg.version, "", pkg.bin ? { bin: pkg.bin } : {}, integrity,
        ];
      }
      await Bun.write("consumer.json", JSON.stringify(manifest));
      await Bun.write("consumer.lock", JSON.stringify(lock));
    '
    for source in ${baseline} ${cache}; do
      mkdir "''${source##*/}"
      cd "''${source##*/}"
      export BUN_INSTALL_CACHE_DIR="$PWD/cache"
      mkdir cache
      cp -r "$source/share/bun-cache/." cache
      cp ../consumer.json package.json
      cp ../consumer.lock bun.lock
      bun install --offline --frozen-lockfile --ignore-scripts --linker=isolated --backend=copyfile
      test "$(node_modules/.bin/cache-probe)" = patched
      test "$(bun -e 'console.log(require("probe-leaf"))')" = leaf
      cd ..
    done
    touch "$out"
  ''
