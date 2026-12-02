{
  lib,
  stdenv,
  bun,
  bun2nix,
  rustPlatform,
  rustToolchain,
  craneLib,
  source,
  autoPatchelfHook,
  callPackage,
  clang,
  cmake,
  gitMinimal,
  ninja,
  pkg-config,
  python3,
  symlinkJoin,
  zstd,
}:
let
  rootPackage = lib.importJSON (source + "/package.json");
  workspace = builtins.fromTOML (builtins.readFile (source + "/Cargo.toml"));
  toolchain = builtins.fromTOML (builtins.readFile (source + "/rust-toolchain.toml"));
  version = workspace.workspace.package.version;

  patchCrate = callPackage ./patch-crate.nix { };
  # path patch 的锁文件条目不含 registry checksum；按发布校验和补入原始 crate，
  # 让 Cargo 目录源解析未打补丁的依赖时也无需访问 registry。
  patchSources = rustPlatform.importCargoLock {
    lockFileContents = ''
      version = 4

      [[package]]
      name = "rustls"
      version = "0.23.46"
      source = "registry+https://github.com/rust-lang/crates.io-index"
      checksum = "48e13bd8c0e9365c43cfa5c9e8f9ad49d3c8444926c9aac819e0e4dc503c8fdf"

      [[package]]
      name = "rama-http-core"
      version = "0.4.0"
      source = "registry+https://github.com/rust-lang/crates.io-index"
      checksum = "bd832563002979754e619537a0d5861b1f1c8dfb505b71c314ccd781b2697324"

      [[package]]
      name = "rama-http-types"
      version = "0.4.0"
      source = "registry+https://github.com/rust-lang/crates.io-index"
      checksum = "5b09c027c4580a73643571953aa662429d8dab848aac6c45425f3f82b4a8eaa5"

      [[package]]
      name = "TinyUFO"
      version = "0.9.0"
      source = "registry+https://github.com/rust-lang/crates.io-index"
      checksum = "ec216270884504fd1df6bd4fb1cbf5086813883f1de411c4ed0b1df9a791b27b"
    '';
  };

  # 用白名单界定源码，避免把开发数据库、凭据和已有产物送入 store。
  cleanSource =
    include:
    lib.cleanSourceWith {
      name = "stravia-source";
      src = source;
      filter =
        path: type:
        let
          relative = lib.removePrefix (toString source + "/") (toString path);
          name = baseNameOf path;
        in
        (toString path == toString source || include relative)
        && !(builtins.elem name [
          "target"
          "dist"
          "dist-desktop-e2e"
          "node_modules"
          ".svelte-kit"
          ".git"
          ".devenv"
          ".direnv"
          ".stravia-dev"
          "paraglide"
        ])
        && !(lib.hasPrefix ".env" name)
        && type != "symlink";
    };
  inTree = root: path: path == root || lib.hasPrefix (root + "/") path;
  rustPatchInput =
    path: inTree "patches" path && lib.hasSuffix ".patch" path && lib.hasInfix "+" (baseNameOf path);
  rustPatches = cleanSource (path: path == "patches" || rustPatchInput path);
  frontendInput =
    path:
    builtins.elem path [
      "package.json"
      "bun.lock"
      "frontend"
    ]
    || (inTree "patches" path && !(lib.hasSuffix ".patch" path && lib.hasInfix "+" (baseNameOf path)))
    || inTree "frontend/stravia-webui" path;
  webSource = cleanSource frontendInput;
  serverSource = cleanSource (
    path:
    builtins.elem path [
      "Cargo.toml"
      "Cargo.lock"
      "rust-toolchain.toml"
      "LICENSE"
      "LICENSE-PLUGINS"
      "frontend"
      "frontend/stravia-webui"
      "frontend/stravia-webui/src"
      "frontend/stravia-webui/src/assets"
      "frontend/stravia-webui/static"
    ]
    || inTree ".cargo" path
    || inTree "backend" path
    || inTree "frontend/stravia-webui/src/assets/icons" path
    || path == "frontend/stravia-webui/static/stravia-logo.svg"
  );
  patchedDependencies = lib.mapAttrs (_: patch: source + "/${patch}") rootPackage.patchedDependencies;

  webui = stdenv.mkDerivation {
    pname = "stravia-webui";
    inherit version;
    src = webSource;
    bunDeps = bun2nix.fetchBunDeps {
      bunNix = ./bun.nix;
      overrides = bun2nix.patchedDependenciesToOverrides { inherit patchedDependencies; };
    };
    nativeBuildInputs = [
      bun
      bun2nix.hook
      autoPatchelfHook
    ];
    buildInputs = [ stdenv.cc.cc.lib ];
    strictDeps = true;
    dontConfigure = true;
    dontUseBunBuild = true;
    dontUseBunCheck = true;
    dontUseBunInstall = true;
    bunInstallFlags = [
      "--frozen-lockfile"
      "--linker=isolated"
      "--backend=copyfile"
    ];

    # Bun 同时安装 GNU 和 musl optional packages；glibc 构建只修补 GNU bindings。
    # 在 lifecycle scripts 前完成，Tailwind/LightningCSS 的 dlopen 才能找到运行库。
    postBunNodeModulesInstallPhase = ''
      chmod -R u+w node_modules
      mkdir -p frontend/stravia-webui/node_modules
      chmod u+w frontend/stravia-webui/node_modules
      autoPatchelf node_modules/.bun/*-linux-*-gnu@*
    '';
    buildPhase = ''
      runHook preBuild
      bun run build:web
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      mkdir -p "$out"
      cp -r frontend/stravia-webui/dist/. "$out/"
      runHook postInstall
    '';
  };
  # 将工作区成员在 Cargo.lock 中的版本号规范为固定占位值，使 cargoArtifacts 与
  # cargoDeps 在仅 bump 发布版本号时保持相同 Nix store 哈希，稳定复用跨版本缓存。
  dummyVersion = "0.0.0";
  dummyCargoLockContents =
    let
      parts = lib.splitString "\n[[package]]\n" (builtins.readFile (source + "/Cargo.lock"));
      header = builtins.head parts;
      blocks = builtins.tail parts;
      normalizeBlock =
        block:
        if lib.hasInfix "\nsource = " block then
          block
        else
          builtins.replaceStrings
            [ "\nversion = \"${version}\"\n" ]
            [ "\nversion = \"${dummyVersion}\"\n" ]
            block;
    in
    builtins.concatStringsSep "\n[[package]]\n" ([ header ] ++ map normalizeBlock blocks);
  dummyCargoLock = builtins.toFile "Cargo.lock" dummyCargoLockContents;

  mkCargoDeps =
    lockFile:
    symlinkJoin {
      # 主锁文件源必须在前，保留其 Cargo.lock 和包含 Git 依赖的 source 配置。
      name = "cargo-vendor-dir";
      paths = [
        (rustPlatform.importCargoLock {
          inherit lockFile;
          outputHashes = {
            "tokio-tungstenite-0.28.0" = "sha256-V1xmnrfRWOcZZogelZEA4vvyMj2awCfHVA5/glQ6KAI=";
            "tungstenite-0.27.0" = "sha256-VVHhk7l9J/sEmG3q/UuV/sQ3f+fGsmq5vumSy8vbMvw=";
          };
        })
        patchSources
      ];
    };

  dummyCargoDeps = mkCargoDeps dummyCargoLock;

  rustBuild = {
    inherit version;
    cargoDeps = mkCargoDeps (
      builtins.path {
        path = source + "/Cargo.lock";
        name = "Cargo.lock";
      }
    );
    # cargoSetupHook 默认复制 vendor 目录并刷新 mtime，导致 build script 的
    # fingerprint 失效。保留 importCargoLock 生成的相对路径，换成只读链接。
    cargoVendorDir = "../cargo-vendor-dir";
    cargoDepsHook = ''
      ln -s "$cargoDeps" "$sourceRoot/$cargoVendorDir"
    '';
    postPatch = ''
      cmp Cargo.lock "$cargoDeps/Cargo.lock"
    '';
    nativeBuildInputs = [
      rustToolchain
      rustPlatform.cargoSetupHook
      rustPlatform.bindgenHook
      clang
      cmake
      gitMinimal
      ninja
      pkg-config
      python3
      patchCrate
      zstd
    ];
    strictDeps = true;
    dontConfigure = true;

    # 两阶段使用相同的 feature、profile 和目标；不归档临时增量编译状态。
    env = {
      CARGO_INCREMENTAL = "0";
      CARGO_NET_OFFLINE = "true";
      CMAKE_POLICY_VERSION_MINIMUM = "3.5";
    };
    buildPhase = ''
      export CARGO_HOME="$TMPDIR/cargo-home"
      export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
      mkdir -p "$CARGO_HOME"
      runHook preBuild
      cargo run --locked --offline -p stravia-vendor-base --bin stravia-build-vendors -- --all
      cargo build --locked --offline --release -p stravia-server --bin stravia-server --features bundled-vendors
      runHook postBuild
    '';
  };

  vendorBuilderPath = "backend/crates/stravia-vendor-base/src/bin/stravia-build-vendors.rs";
  vendorBuilder = builtins.path {
    path = source + "/${vendorBuilderPath}";
    name = baseNameOf vendorBuilderPath;
  };
  cargoArtifactsSource = cleanSource (
    path:
    (
      builtins.elem path [
        "Cargo.toml"
        "rust-toolchain.toml"
      ]
      || inTree ".cargo" path
      || inTree "backend" path
    )
    && path != "Cargo.lock"
  );
  cargoArtifacts = stdenv.mkDerivation (
    rustBuild
    // {
      pname = "stravia-server-rust-deps";
      version = dummyVersion;
      cargoDeps = dummyCargoDeps;
      src = craneLib.mkDummySrc {
        src = cargoArtifactsSource;
        cargoLock = dummyCargoLock;
        # patch-crate 仍需工作区补丁元数据；剔除 workspace.package.version 后在
        # extraDummyScript 补回固定占位版本，避免纯发版版本号 bump 失效全部依赖缓存。
        cleanCargoTomlFilter =
          path:
          path != [
            "workspace"
            "package"
            "version"
          ]
          && (
            lib.take 2 path == [
              "workspace"
              "metadata"
            ]
            || craneLib.filters.cargoTomlDefault path
          );
        extraDummyScript = ''
          sed -i '/^\[workspace\.package\]$/a version = "${dummyVersion}"' "$out/Cargo.toml"
          cp -r ${rustPatches}/patches "$out/patches"
          cp --remove-destination ${vendorBuilder} "$out/${vendorBuilderPath}"
        '';
      };
      nativeBuildInputs = rustBuild.nativeBuildInputs ++ [ craneLib.installCargoArtifactsHook ];
      doInstallCargoArtifacts = true;
      preBuild = ''
        cargo patch-crate --force
      '';
      installPhase = ''
        runHook preInstall
        # 桩组件不能进入最终包；保留已经应用的补丁及其编译产物。
        rm -r target/vendor-plugins-all
        runHook postInstall
      '';
    }
  );
in
assert lib.assertMsg (
  bun.version == rootPackage.engines.bun
) "Stravia requires the Bun version in package.json engines.bun";
assert lib.assertMsg (
  rootPackage.packageManager == "bun@${bun.version}"
) "Stravia packageManager and Bun versions must agree";
assert lib.assertMsg (
  rustToolchain.version == toolchain.toolchain.channel
) "Stravia requires the Rust version in rust-toolchain.toml";
assert lib.assertMsg (builtins.elem "wasm32-wasip2" toolchain.toolchain.targets)
  "Stravia requires the wasm32-wasip2 Rust target";
stdenv.mkDerivation (
  rustBuild
  // {
    pname = "stravia-server";
    src = serverSource;
    inherit cargoArtifacts;
    nativeBuildInputs = rustBuild.nativeBuildInputs ++ [ craneLib.inheritCargoArtifactsHook ];
    preBuild = ''
      mkdir -p frontend/stravia-webui/dist
      cp -r ${webui}/. frontend/stravia-webui/dist/
    '';
    installPhase = ''
      runHook preInstall
      install -Dm755 target/release/stravia-server "$out/bin/stravia-server"
      install -Dm644 LICENSE "$out/share/licenses/stravia-server/LICENSE"
      install -Dm644 LICENSE-PLUGINS "$out/share/licenses/stravia-server/LICENSE-PLUGINS"
      runHook postInstall
    '';
    passthru = {
      inherit
        bun2nix
        patchCrate
        webui
        cargoArtifacts
        ;
      bunDeps = webui.bunDeps;
      cargoDeps = dummyCargoDeps;
    };
    meta = {
      description = "Stravia Server with embedded production WebUI and official Wasm vendors";
      homepage = "https://github.com/Stravia-AI/StraviaPlatform";
      # Core server and base vendor are AGPL-3.0-only; bundled dedicated vendor plugins are
      # governed by LICENSE-PLUGINS (non-commercial / personal research & learning only).
      license = lib.licenses.agpl3Only;
      mainProgram = "stravia-server";
      platforms = [
        "x86_64-linux"
        "aarch64-linux"
      ];
    };
  }
)
