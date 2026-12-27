{
  lib,
  stdenv,
  postgresql_18,
  stdenvAdapters,
  bun,
  bun2nix,
  bun2nixCacheEntryCreator,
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
  # 默认使用 release（含 ThinLTO 与高压缩级别）；本地开发期可 .override { cargoProfile = "e2e"; } 加速构建。
  cargoProfile ? "release",
}:
let
  rootPackage = lib.importJSON (source + "/package.json");
  workspace = builtins.fromTOML (builtins.readFile (source + "/Cargo.toml"));
  toolchain = builtins.fromTOML (builtins.readFile (source + "/rust-toolchain.toml"));
  version = workspace.workspace.package.version;

  rustStdenv = stdenvAdapters.useMoldLinker stdenv;
  cargoProfileFlag = if cargoProfile == "release" then "--release" else "--profile ${cargoProfile}";
  cargoProfileDir = if cargoProfile == "release" then "release" else cargoProfile;

  patchCrate = callPackage ./patch-crate.nix { };
  # path patch 的锁文件条目不含 registry checksum；按发布校验和补入原始 crate，
  # 让 Cargo 目录源解析未打补丁的依赖时也无需访问 registry。
  patchSources = rustPlatform.importCargoLock {
    lockFileContents = ''
      version = 4

      [[package]]
      name = "rustls"
      version = "0.23.48"
      source = "registry+https://github.com/rust-lang/crates.io-index"
      checksum = "86c8de8f13bac4bb046743409c751e2343621c0293a805c143ede57c5c95c3f8"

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
      version = "0.9.1"
      source = "registry+https://github.com/rust-lang/crates.io-index"
      checksum = "72518a72324e6fefaa2d456e4ac4ff950c02f12e885e1ff5aab32c8549fc518d"

      [[package]]
      name = "tauri-plugin-updater"
      version = "2.14.1"
      source = "registry+https://github.com/rust-lang/crates.io-index"
      checksum = "d957abbcb3f9f6c76d22a3a0f012f30880640d0bccb5634d2b12a9937e4c872b"
    '';
  };

  # 用白名单界定源码，避免把开发数据库、凭据、测试和已有产物送入 store。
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
  inAnyTree = roots: path: builtins.any (root: inTree root path) roots;
  # 仅排除 crate 根级 tests/benches 目录（测试由 CI 兜底），不误伤 src/ 下模块路径。
  isCrateTestDir =
    path:
    let
      parts = lib.splitString "/" path;
    in
    builtins.length parts >= 4
    && builtins.elemAt parts 0 == "backend"
    && builtins.elem (builtins.elemAt parts 1) [
      "crates"
      "apps"
    ]
    && builtins.elem (builtins.elemAt parts 3) [
      "tests"
      "benches"
    ];
  # fixtures/* 是根 Cargo.toml 声明的 workspace members，mkDummySrc 需读其 Cargo.toml 生成占位，
  # 但真实源码层（vendorPlugins / coreArtifacts / stravia-server）完全不依赖其内容。
  isVendorFixtureDir = path: inTree "backend/crates/stravia-vendor-sdk/fixtures" path;

  rustPatchInput =
    path: inTree "patches" path && lib.hasSuffix ".patch" path && lib.hasInfix "+" (baseNameOf path);
  rustPatches = cleanSource (path: path == "patches" || rustPatchInput path);
  bunPatchInput = path: inTree "patches" path && !(rustPatchInput path);
  bunPatches = cleanSource bunPatchInput;

  frontendInput =
    path:
    builtins.elem path [
      "package.json"
      "bun.lock"
      "frontend"
    ]
    || bunPatchInput path
    || (
      inTree "frontend/stravia-webui" path
      && !(inTree "frontend/stravia-webui/test" path)
      && !(inTree "frontend/stravia-webui/e2e" path)
      && !(builtins.elem path [
        "frontend/stravia-webui/playwright.config.ts"
        "frontend/stravia-webui/wdio.desktop.conf.ts"
        "frontend/stravia-webui/eslint.config.js"
        "frontend/stravia-webui/prettier.config.js"
        "frontend/stravia-webui/tsconfig.eslint.json"
      ])
      && !(lib.hasSuffix ".test.ts" path)
      && !(lib.hasSuffix ".test.js" path)
      && !(lib.hasSuffix ".spec.ts" path)
      && !(lib.hasSuffix ".spec.js" path)
    );
  webSource = cleanSource frontendInput;

  # Wasm vendor 插件集合及其顺序；从 backend/vendor-plugins.toml 单一来源读取。
  vendorPluginsManifest = builtins.fromTOML (builtins.readFile (source + "/backend/vendor-plugins.toml"));
  packageMetadata = path: (builtins.fromTOML (builtins.readFile (source + "/${path}/Cargo.toml"))).package;
  vendorComponents = map (p: {
    id = p.vendor_id;
    pkg = p.package;
    version = if p.bundled or false then version else (packageMetadata "backend/crates/${p.package}").version;
    bundled = p.bundled or false;
  }) vendorPluginsManifest.plugins;
  buildVendorComponents = lib.concatMapStringsSep "\n" (c: ''
    env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
      cargo build --locked --offline --profile wasm-release --lib --target wasm32-wasip2 -p ${lib.escapeShellArg c.pkg}
  '') vendorComponents;

  vendorCrateDirs = [
    "backend/crates/stravia-protocol-contract"
    "backend/crates/stravia-vendor-sdk"
    "backend/crates/stravia-vendor-common"
  ] ++ map (c: "backend/crates/${c.pkg}") vendorComponents;

  coreCrateDirs = [
    "backend/crates/stravia-core"
    "backend/crates/stravia-admin"
    "backend/crates/stravia-api-contract"
    "backend/crates/stravia-worker"
    "backend/crates/stravia-observation"
    "backend/crates/stravia-protocol-contract"
    "backend/crates/stravia-runtime-contract"
    "backend/crates/stravia-worker-contract"
    "backend/crates/stravia-protocol-codec"
    "backend/crates/stravia-vendor-sdk"
    "backend/crates/stravia-vendor-platform"
    "backend/crates/stravia-vendor-runtime"
    "backend/crates/stravia-media"
    "backend/crates/stravia-web-search"
    "backend/crates/stravia-credential-protection"
    "backend/crates/stravia-web-access"
    "backend/crates/stravia-web-access-contract"
    "backend/crates/stravia-sql"
    "backend/crates/stravia-db"
    "backend/crates/stravia-host"
    "backend/crates/stravia-v1-to-v2"
    "backend/crates/stravia-pg-sidecar"
  ];

  # 仅包含 vendor Wasm 构建所需的真实源码与跨 crate 静态资源；
  # 改动 stravia-core/src、stravia-server、前端业务代码或测试均不使 vendorPlugins 失效。
  vendorRealSource = cleanSource (
    path:
    builtins.elem path [
      "Cargo.toml"
      "Cargo.lock"
      "rust-toolchain.toml"
      "LICENSE-PLUGINS"
      "backend"
      "backend/crates"
      "backend/crates/stravia-core"
      "backend/crates/stravia-core/assets"
      "backend/crates/stravia-core/assets/providers.stravia.json"
      "frontend"
      "frontend/stravia-webui"
      "frontend/stravia-webui/src"
      "frontend/stravia-webui/src/assets"
      "frontend/stravia-webui/src/assets/icons"
      "frontend/stravia-webui/src/assets/icons/anthropic.svg"
      "frontend/stravia-webui/src/assets/icons/openai.svg"
      "frontend/stravia-webui/src/assets/icons/xai.svg"
      "frontend/stravia-webui/src/assets/icons/opencode-logo-light.svg"
    ]
    || inTree ".cargo" path
    || (
      inAnyTree vendorCrateDirs path
      && !(isCrateTestDir path)
      && !(isVendorFixtureDir path)
      && !(inTree "backend/crates/stravia-vendor-base/src/bin" path)
    )
  );

  # 仅包含服务端内部库（含 33 万行 stravia-core）所需源码；
  # 不含 backend/apps/stravia-server/src、前端 WebUI 产物、桌面端、devtools 及任何 tests/fixtures。
  coreRealSource = cleanSource (
    path:
    builtins.elem path [
      "Cargo.toml"
      "Cargo.lock"
      "rust-toolchain.toml"
      "LICENSE"
      "LICENSE-PLUGINS"
      "backend"
      "backend/crates"
      "backend/retired-vendor-channels.json"
      "backend/migrations"
      "frontend"
      "frontend/stravia-webui"
      "frontend/stravia-webui/static"
      "frontend/stravia-webui/static/stravia-logo.svg"
    ]
    || inTree ".cargo" path
    || inTree "backend/migrations/postgres-v2" path
    || (inAnyTree coreCrateDirs path && !(isCrateTestDir path) && !(isVendorFixtureDir path))
  );

  # backend/apps 顶层的共享输出/操作文件：server 与 CLI 均以 #[path] 引入，须随各自源码一并落入构建树。
  sharedAppInput =
    path:
    lib.hasPrefix "backend/apps/" path
    && !(lib.hasInfix "/" (lib.removePrefix "backend/apps/" path))
    && lib.hasSuffix ".rs" path;

  serverAppSource = cleanSource (
    path:
    builtins.elem path [
      "backend"
      "backend/apps"
    ]
    || (inTree "backend/apps/stravia-server" path && !(isCrateTestDir path))
    || sharedAppInput path
  );

  patchedDependencies = lib.mapAttrs (
    _: patch: bunPatches + "/${patch}"
  ) rootPackage.patchedDependencies;
  # bun.nix 对 workspace 成员 `"stravia-webui"` 生成了整目录拷贝（含 e2e/test/src），
  # 会导致任意前端或测试改动都击穿整个 205 MiB bun-cache；覆写为仅含 package.json 的最小目录。
  webuiPkgMeta = lib.cleanSourceWith {
    name = "stravia-webui";
    src = source + "/frontend/stravia-webui";
    filter = path: _: baseNameOf path == "package.json";
  };

  webui = stdenv.mkDerivation {
    pname = "stravia-webui";
    inherit version;
    src = webSource;
    bunDeps = callPackage ./bun-cache.nix {
      inherit bun patchedDependencies;
      cacheEntryCreator = bun2nixCacheEntryCreator;
      packages = (callPackage ./bun.nix { }) // {
        "stravia-webui" = webuiPkgMeta;
      };
    };
    nativeBuildInputs = [
      bun
      bun2nix.hook
      autoPatchelfHook
    ];
    buildInputs = [ stdenv.cc.cc.lib ];
    strictDeps = true;
    dontConfigure = true;
    doCheck = false;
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
      inherited = map (p: p.name) (builtins.filter (p: p.version.workspace or false)
        (map packageMetadata workspace.workspace.members));
      normalizeBlock =
        block:
        if lib.hasInfix "\nsource = " block || !(builtins.elem (builtins.fromTOML block).name inherited) then
          block
        else
          builtins.replaceStrings [ "\nversion = \"${version}\"\n" ] [ "\nversion = \"${dummyVersion}\"\n" ]
            block;
    in
    builtins.concatStringsSep "\n[[package]]\n" ([ header ] ++ map normalizeBlock blocks);
  dummyCargoLock = builtins.toFile "Cargo.lock" dummyCargoLockContents;

  # 全流程共享唯一一份 cargo-vendor-dir；实际依赖包内容与 .cargo/config.toml
  # 不受工作区版本号影响，避免在 store 中重复生成与 fsync 第二份 vendor 目录。
  cargoVendorDir = symlinkJoin {
    # 主锁文件源必须在前，保留其 Cargo.lock 和包含 Git 依赖的 source 配置。
    name = "cargo-vendor-dir";
    paths = [
      (rustPlatform.importCargoLock {
        lockFile = dummyCargoLock;
        outputHashes = {
          "tokio-tungstenite-0.28.0" = "sha256-V1xmnrfRWOcZZogelZEA4vvyMj2awCfHVA5/glQ6KAI=";
          "tungstenite-0.27.0" = "sha256-VVHhk7l9J/sEmG3q/UuV/sQ3f+fGsmq5vumSy8vbMvw=";
        };
      })
      patchSources
    ];
  };

  cargoArtifactsSource = cleanSource (
    path:
    (
      builtins.elem path [
        "Cargo.toml"
        "rust-toolchain.toml"
      ]
      || inTree ".cargo" path
      || (inTree "backend" path && !(isCrateTestDir path))
    )
    && path != "Cargo.lock"
  );

  dummySrc = craneLib.mkDummySrc {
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
    '';
  };

  # 将补丁后的三方 crate 固化为只读 store 路径（永久保持 canonical mtime = @1）。
  # 否则 patch-crate 在 cargoArtifacts 中以当前墙钟时间写出 target/patch/rustls-*，
  # rustls 无 rerun-if-changed 的 build.rs 记录墙钟时间戳，经 tar --mtime=@1 归档后
  # 在下游必然失效，级联重编 rustls/sqlx/reqwest/redis/rmcp 等 13 个重型 crate。
  patchedCrates = stdenv.mkDerivation {
    pname = "stravia-patched-crates";
    version = dummyVersion;
    src = dummySrc;
    cargoDeps = cargoVendorDir;
    cargoVendorDir = "../cargo-vendor-dir";
    cargoDepsHook = ''
      ln -s "$cargoDeps" "$sourceRoot/$cargoVendorDir"
    '';
    nativeBuildInputs = [
      rustToolchain
      rustPlatform.cargoSetupHook
      gitMinimal
      patchCrate
    ];
    strictDeps = true;
    dontConfigure = true;
    doCheck = false;
    env = {
      CARGO_NET_OFFLINE = "true";
    };
    buildPhase = ''
      export CARGO_HOME="$TMPDIR/cargo-home"
      mkdir -p "$CARGO_HOME"
      runHook preBuild
      cp -r ${rustPatches}/patches patches
      chmod -R u+w patches
      cargo patch-crate --force
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      mkdir -p "$out"
      cp -r target/patch/. "$out/"
      runHook postInstall
    '';
  };

  # 复用 dummySrc 提供未参与本阶段编译的 workspace member 占位，覆盖真实源码后将全部文件
  # mtime 归一化为 @1，确保跨层继承 cargoArtifacts 时 Cargo fingerprint 稳定命中。
  mkWorkspaceUnpack =
    {
      overlayCrates,
      realSources,
    }:
    ''
      cp -rp ${dummySrc} stravia-source
      chmod -R u+w stravia-source
      sourceRoot=stravia-source
      for crate_dir in ${lib.escapeShellArgs overlayCrates}; do
        rm -rf \
          "$sourceRoot/$crate_dir/Cargo.toml" \
          "$sourceRoot/$crate_dir/build.rs" \
          "$sourceRoot/$crate_dir/src" \
          "$sourceRoot/$crate_dir/wit" \
          "$sourceRoot/$crate_dir/build-support" \
          "$sourceRoot/$crate_dir/messages" \
          "$sourceRoot/$crate_dir/assets" \
          "$sourceRoot/$crate_dir/migrations"
      done
      for real_src in ${lib.concatStringsSep " " (map toString realSources)}; do
        cp -a --no-preserve=ownership,mode "$real_src/." "$sourceRoot/"
      done
      chmod -R u+w "$sourceRoot"
      find "$sourceRoot" -exec touch -h -d @1 {} +
    '';

  rustCommon = {
    cargoDeps = cargoVendorDir;
    # cargoSetupHook 默认复制 vendor 目录并刷新 mtime，导致 build script 的
    # fingerprint 失效。保留 importCargoLock 生成的相对路径，换成只读链接。
    cargoVendorDir = "../cargo-vendor-dir";
    cargoDepsHook = ''
      ln -s "$cargoDeps" "$sourceRoot/$cargoVendorDir"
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
      zstd
    ];
    strictDeps = true;
    dontConfigure = true;
    doCheck = false;
    # 归档阶段不纳入临时增量编译状态；各层使用一致的离线与 CMake 策略。
    env = {
      CARGO_INCREMENTAL = "0";
      CARGO_NET_OFFLINE = "true";
      CMAKE_POLICY_VERSION_MINIMUM = "3.5";
    };
  };

  # CLI 只共享离线依赖源和 workspace 补丁，不继承服务端特性图、WebUI 或 Wasm 产物。
  # build.rs 另以 #[path] 复用凭证保护 crate 的规则身份与 Betterleaks 快照。
  cliSource = cleanSource (
    path:
    builtins.elem path [
      "Cargo.toml"
      "Cargo.lock"
      "LICENSE"
      "backend"
      "backend/apps"
      "backend/crates"
      "backend/crates/stravia-credential-protection"
      "backend/crates/stravia-credential-protection/src"
      "backend/crates/stravia-credential-protection/src/detection"
      "backend/crates/stravia-credential-protection/src/detection/identity.rs"
      "backend/crates/stravia-credential-protection/src/detection/betterleaks.toml"
    ]
    || inTree ".cargo" path
    || (inTree "backend/apps/stravia-cli" path && !(isCrateTestDir path))
    || sharedAppInput path
  );
  cli = rustStdenv.mkDerivation (
    rustCommon
    // {
      pname = "stravia-cli";
      version = (packageMetadata "backend/apps/stravia-cli").version;
      unpackPhase = ''
        runHook preUnpack
        ${mkWorkspaceUnpack {
          overlayCrates = [ "backend/apps/stravia-cli" ];
          realSources = [ cliSource ];
        }}
        runHook postUnpack
      '';
      buildPhase = ''
        export CARGO_HOME="$TMPDIR/cargo-home"
        export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
        mkdir -p "$CARGO_HOME" target
        ln -s "${patchedCrates}" target/patch
        runHook preBuild
        cargo build --locked --offline ${cargoProfileFlag} -p stravia-cli --bin stravia
        runHook postBuild
      '';
      installPhase = ''
        runHook preInstall
        install -Dm755 "target/${cargoProfileDir}/stravia" "$out/bin/stravia"
        install -Dm644 LICENSE "$out/share/licenses/stravia-cli/LICENSE"
        runHook postInstall
      '';
      meta = {
        description = "Stravia native command-line client";
        homepage = "https://github.com/Stravia-AI/StraviaPlatform";
        license = lib.licenses.agpl3Only;
        mainProgram = "stravia";
        platforms = [
          "x86_64-linux"
          "aarch64-linux"
        ];
      };
    }
  );

  # 第 1a 层：wasm32-wasip2 三方依赖缓存（体积小，与主机依赖解耦并可并行构建）。
  vendorCargoArtifacts = rustStdenv.mkDerivation (
    rustCommon
    // {
      pname = "stravia-vendor-rust-deps";
      version = dummyVersion;
      src = dummySrc;
      nativeBuildInputs = rustCommon.nativeBuildInputs ++ [ craneLib.installCargoArtifactsHook ];
      doInstallCargoArtifacts = true;
      postPatch = ''
        cmp Cargo.lock "$cargoDeps/Cargo.lock"
      '';
      preBuild = ''
        mkdir -p target
        rm -rf target/patch
        ln -s "${patchedCrates}" target/patch
      '';
      buildPhase = ''
        export CARGO_HOME="$TMPDIR/cargo-home"
        export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
        mkdir -p "$CARGO_HOME"
        runHook preBuild
        ${buildVendorComponents}
        runHook postBuild
      '';
      installPhase = ''
        runHook preInstall
        rm -f target/patch
        runHook postInstall
      '';
    }
  );

  # 第 1b 层：主机侧三方依赖缓存（不含 target/debug 与 wasm32，显著缩小 target.tar.zst）。
  hostCargoArtifacts = rustStdenv.mkDerivation (
    rustCommon
    // {
      pname = "stravia-server-rust-deps";
      version = dummyVersion;
      src = dummySrc;
      nativeBuildInputs = rustCommon.nativeBuildInputs ++ [ craneLib.installCargoArtifactsHook ];
      doInstallCargoArtifacts = true;
      postPatch = ''
        cmp Cargo.lock "$cargoDeps/Cargo.lock"
      '';
      preBuild = ''
        mkdir -p target
        rm -rf target/patch
        ln -s "${patchedCrates}" target/patch
      '';
      buildPhase = ''
        export CARGO_HOME="$TMPDIR/cargo-home"
        export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
        mkdir -p "$CARGO_HOME"
        runHook preBuild
        cargo build --locked --offline ${cargoProfileFlag} -p stravia-server --bin stravia-server --features bundled-vendors
        runHook postBuild
      '';
      installPhase = ''
        runHook preInstall
        rm -f target/patch
        runHook postInstall
      '';
    }
  );

  # 第 2 层：9 个官方 Wasm vendor 插件独立缓存层，附带多核预压缩的 .wasm.zst。
  # 改动 stravia-core/src、stravia-server、WebUI 均不触发重编。
  vendorPlugins = rustStdenv.mkDerivation (
    rustCommon
    // {
      pname = "stravia-vendor-plugins";
      inherit version;
      cargoArtifacts = vendorCargoArtifacts;
      nativeBuildInputs = rustCommon.nativeBuildInputs ++ [ craneLib.inheritCargoArtifactsHook ];
      unpackPhase = ''
        runHook preUnpack
        ${mkWorkspaceUnpack {
          overlayCrates = vendorCrateDirs;
          realSources = [ vendorRealSource ];
        }}
        runHook postUnpack
      '';
      preBuild = ''
        mkdir -p target
        rm -rf target/patch
        ln -s "${patchedCrates}" target/patch
      '';
      buildPhase = ''
        export CARGO_HOME="$TMPDIR/cargo-home"
        export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
        mkdir -p "$CARGO_HOME"
        runHook preBuild
        ${buildVendorComponents}
        runHook postBuild
      '';
      installPhase = ''
        runHook preInstall
        mkdir -p "$out"
        python3 - "$out" ${lib.escapeShellArg (builtins.toJSON vendorComponents)} <<'PY'
        import hashlib, json, pathlib, shutil, sys

        out_dir = pathlib.Path(sys.argv[1])
        components = json.loads(sys.argv[2])
        wasm_dir = pathlib.Path("target/wasm32-wasip2/wasm-release")
        records = []
        for entry in components:
            vendor_id = entry["id"]
            pkg = entry["pkg"]
            src = wasm_dir / f"{pkg.replace('-', '_')}.wasm"
            digest = hashlib.sha256(src.read_bytes()).hexdigest()
            filename = f"{vendor_id}-{digest}.wasm"
            shutil.copyfile(src, out_dir / filename)
            records.append({
                "vendor_id": vendor_id,
                "version": entry["version"],
                "file": filename,
                "sha256": digest,
            })
        (out_dir / "manifest.json").write_text(json.dumps(records, indent=2) + "\n", encoding="utf-8")
        PY
        # 多核并行预压缩，供 stravia-core/build.rs 校验后直接复用。
        find "$out" -maxdepth 1 -name '*.wasm' -print0 \
          | xargs -0 -n1 -P "$NIX_BUILD_CORES" sh -c 'zstd -19 -q -T1 -o "$1.zst" "$1"' _
        runHook postInstall
      '';
    }
  );

  # 第 3 层：33 万行 stravia-core 及全部服务端内部库预编译层（不依赖 WebUI 与 stravia-server/src）。
  # 使用真实 stravia-server/Cargo.toml + dummy 入口，保证与最终构建拥有完全一致的 Cargo feature 图；
  # 依赖 crane 增量归档（target.tar.zst.prev），只打包相对 hostCargoArtifacts 新增的内部库产物。
  coreArtifacts = rustStdenv.mkDerivation (
    rustCommon
    // {
      pname = "stravia-server-core-deps";
      inherit version;
      cargoArtifacts = hostCargoArtifacts;
      nativeBuildInputs = rustCommon.nativeBuildInputs ++ [
        craneLib.inheritCargoArtifactsHook
        craneLib.installCargoArtifactsHook
      ];
      doInstallCargoArtifacts = true;
      unpackPhase = ''
        runHook preUnpack
        ${mkWorkspaceUnpack {
          overlayCrates = coreCrateDirs;
          realSources = [ coreRealSource ];
        }}
        runHook postUnpack
      '';
      preBuild = ''
        mkdir -p target
        rm -rf target/patch target/vendor-plugins-all
        ln -s "${patchedCrates}" target/patch
        ln -s "${vendorPlugins}" target/vendor-plugins-all
      '';
      buildPhase = ''
        export CARGO_HOME="$TMPDIR/cargo-home"
        export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
        mkdir -p "$CARGO_HOME"
        runHook preBuild
        cargo build --locked --offline ${cargoProfileFlag} -p stravia-server --bin stravia-server --features bundled-vendors
        runHook postBuild
      '';
      installPhase = ''
        runHook preInstall
        # 剔除临时软链及 dummy stravia-server 产物，保证下游只重编真实 stravia-server 并减小增量包体积。
        rm -f target/patch target/vendor-plugins-all
        rm -rf \
          "target/${cargoProfileDir}/.fingerprint/stravia-server-"* \
          "target/${cargoProfileDir}/deps/libstravia_server"* \
          "target/${cargoProfileDir}/deps/stravia_server"* \
          "target/${cargoProfileDir}/stravia-server"*
        runHook postInstall
      '';
    }
  );
in
assert lib.assertMsg (builtins.elem cargoProfile [
  "release"
  "e2e"
]) "cargoProfile must be \"release\" or \"e2e\"";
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
# 第 4 层：最终 stravia-server，仅编译 1.2 万行 bin 壳层、嵌入 WebUI 并经 mold 链接。
rustStdenv.mkDerivation (
  rustCommon
  // {
    pname = "stravia-server";
    inherit version;
    cargoArtifacts = coreArtifacts;
    nativeBuildInputs = rustCommon.nativeBuildInputs ++ [ craneLib.inheritCargoArtifactsHook ];
    unpackPhase = ''
      runHook preUnpack
      ${mkWorkspaceUnpack {
        overlayCrates = coreCrateDirs ++ [ "backend/apps/stravia-server" ];
        realSources = [
          coreRealSource
          serverAppSource
        ];
      }}
      runHook postUnpack
    '';
    preBuild = ''
      mkdir -p target frontend/stravia-webui/dist
      rm -rf target/patch target/vendor-plugins-all
      ln -s "${patchedCrates}" target/patch
      ln -s "${vendorPlugins}" target/vendor-plugins-all
      cp -r ${webui}/. frontend/stravia-webui/dist/
    '';
    buildPhase = ''
      export CARGO_HOME="$TMPDIR/cargo-home"
      export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
      mkdir -p "$CARGO_HOME"
      runHook preBuild
      ${
        if cargoProfile == "release" then
          ''cargo rustc --locked --offline --release -p stravia-server --bin stravia-server --features bundled-vendors -- -C link-arg=-Wl,--icf=safe -C link-arg=-Wl,--pack-dyn-relocs=relr''
        else
          ''cargo build --locked --offline ${cargoProfileFlag} -p stravia-server --bin stravia-server --features bundled-vendors''
      }
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      install -Dm755 "target/${cargoProfileDir}/stravia-server" "$out/bin/stravia-server"
      install -Dm644 LICENSE "$out/share/licenses/stravia-server/LICENSE"
      install -Dm644 LICENSE-PLUGINS "$out/share/licenses/stravia-server/LICENSE-PLUGINS"
      # 宿主拒绝软链；直接执行 store 中的工具，保留 PostgreSQL 的 share/lib 查找路径。
      pg_bin="$out/lib/stravia/pg18/bin"
      mkdir -p "$pg_bin"
      for tool in postgres initdb pg_ctl; do
        printf '#!${stdenv.shell}\nexec "${postgresql_18}/bin/%s" "$@"\n' "$tool" > "$pg_bin/$tool"
        chmod 0755 "$pg_bin/$tool"
      done
      runHook postInstall
    '';
    passthru = {
      inherit
        bun2nix
        cli
        patchCrate
        patchedCrates
        webui
        vendorCargoArtifacts
        vendorPlugins
        coreArtifacts
        ;
      cargoArtifacts = hostCargoArtifacts;
      bunDeps = webui.bunDeps;
      cargoDeps = cargoVendorDir;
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
