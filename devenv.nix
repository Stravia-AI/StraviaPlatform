{ pkgs, lib, config, inputs, ... }:

let
  packageJson = builtins.fromJSON (builtins.readFile ./package.json);
  nativeStdenv =
    if pkgs.stdenv.hostPlatform.isLinux
    then pkgs.stdenvAdapters.useMoldLinker pkgs.clangStdenv
    else pkgs.clangStdenv;
  replaceRustCompiler = oldCompiler: dependencies:
    map (dependency:
      if dependency.outPath == oldCompiler.outPath then nativeStdenv.cc else dependency
    ) dependencies;
  # 只替换聚合包传播的编译器，不改变预编译 Rust 组件及其运行库。
  rustToolchain = ((inputs.rust-overlay.lib.mkRustBin { } pkgs.buildPackages)
    .fromRustupToolchainFile config.languages.rust.toolchainFile).overrideAttrs (old: {
    depsHostHostPropagated = replaceRustCompiler
      pkgs.buildPackages.stdenv.cc old.depsHostHostPropagated;
    propagatedBuildInputs = replaceRustCompiler
      pkgs.pkgsTargetTarget.stdenv.cc old.propagatedBuildInputs;
  });
  # C 模块硬编码 pkgs.stdenv；保留它的开发工具，但由当前环境统一提供编译器。
  cDevelopmentPackages = with pkgs; [
    clang-tools
    gnumake
  ] ++ lib.optional config.languages.c.lsp.enable config.languages.c.lsp.package
    ++ lib.optional (config.languages.c.debugger != null) config.languages.c.debugger
    ++ lib.optional (lib.meta.availableOn pkgs.stdenv.hostPlatform pkgs.valgrind
      && !pkgs.valgrind.meta.broken) pkgs.valgrind;
  desktopPackages = with pkgs; [
    gtk3
    webkitgtk_4_1
    libayatana-appindicator
    librsvg
    gsettings-desktop-schemas
    xvfb-run
    xclip
    openbox
  ];
  isX86Linux = pkgs.stdenv.hostPlatform.system == "x86_64-linux";
  winVm = lib.optionalAttrs isX86Linux (import ./nix/win-vm { inherit pkgs; });
  patchCrate = pkgs.callPackage ./nix/patch-crate.nix { };
  # 运行期读取 PGHOST / PGDATA / PGPORT，不将工作区专属路径写入 Nix store，消除 devenv-profile 哈希漂移。
  # 使用 lib.getBin 避免把 postgresql_16-dev / doc 等输出拖入 devenv-profile 闭包。
  postgresBin = lib.getBin pkgs.postgresql_16;
  startPostgres = pkgs.writeShellScriptBin "start-postgres" ''
    export PATH="${lib.makeBinPath [ postgresBin pkgs.coreutils pkgs.gnused ]}:$PATH"
    exec ${pkgs.runtimeShell} ${./nix/start-postgres.sh} "$@"
  '';
  # npm 分发的 rsvelte 使用 FHS 解释器；从 Nix 加载，避免要求 NixOS 开启 nix-ld。
  straviaRsvelteLoader = pkgs.writeShellScriptBin "stravia-rsvelte-loader" ''
    exec ${pkgs.stdenv.cc.bintools.dynamicLinker} --library-path ${lib.makeLibraryPath [ pkgs.stdenv.cc.cc.lib ]} "$@"
  '';
  workspaceInit = pkgs.writeScript "stravia-workspace-init" ''
    #!${lib.getExe pkgs.python3}
    import errno
    import fcntl
    import json
    import os
    from pathlib import Path
    import signal
    import socket
    import subprocess
    import sys
    import tempfile

    def _on_signal(signum, _frame):
        raise SystemExit(128 + signum)

    for _sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(_sig, _on_signal)

    root = Path(os.environ["DEVENV_ROOT"]).resolve(strict=True)
    devenv_state = Path(os.environ["DEVENV_STATE"])
    devenv_state.mkdir(parents=True, exist_ok=True)
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    registry_directory = state / "stravia/devenv"
    registry_directory.mkdir(parents=True, exist_ok=True)
    registry = registry_directory / "server-ports.json"

    # 跨工作区串行分配；尚未启动的工作区也保留登记，避免其他工作区复用。
    with (registry_directory / "server-ports.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            allocations = json.loads(registry.read_text())
        except FileNotFoundError:
            allocations = {}
        allocations = {
            directory: port for directory, port in allocations.items()
            if Path(directory).is_dir()
        }
        # 复用已有登记，不重新探测可能正由本工作区 Server 使用的端口。
        if str(root) not in allocations:
            reserved = set(allocations.values())
            for port in range(23471, 65536):
                if port in reserved:
                    continue
                with socket.socket() as listener:
                    try:
                        listener.bind(("127.0.0.1", port))
                    except OSError as error:
                        if error.errno == errno.EADDRINUSE:
                            continue
                        raise
                    allocations[str(root)] = port
                    with tempfile.TemporaryDirectory(dir=registry_directory) as temporary:
                        staged = Path(temporary) / registry.name
                        staged.write_text(json.dumps(allocations) + "\n")
                        staged.replace(registry)
                    break
            else:
                raise SystemExit("No free Stravia development server port available")
        assigned_port = allocations[str(root)]
        with tempfile.TemporaryDirectory(dir=devenv_state) as temporary:
            staged_port = Path(temporary) / "stravia-port"
            staged_port.write_text(f"{assigned_port}\n")
            staged_port.replace(devenv_state / "stravia-port")
        print(assigned_port, flush=True)

    if not (root / ".git").is_file():
        raise SystemExit(0)

    git_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    worktrees = subprocess.check_output(
        ["${pkgs.git}/bin/git", "-C", str(root), "worktree", "list", "--porcelain", "-z"],
        env=git_env,
    )
    main = Path(os.fsdecode(worktrees.split(b"\0", 1)[0].removeprefix(b"worktree ")))
    if root.samefile(main):
        raise SystemExit(0)

    # 复用统一的 RO Golden Seed / 精简并发 reflink 助手预热 .stravia-dev 与 target；
    # 刷新 stdout 后 execve 替换当前进程，确保 SIGINT/SIGTERM 直接送达子脚本清理钩子。
    child_env = os.environ.copy()
    child_env["STRAVIA_CP_BIN"] = "${pkgs.coreutils}/bin/cp"
    child_env["STRAVIA_MV_BIN"] = "${pkgs.coreutils}/bin/mv"
    sys.stdout.flush()
    os.execve(
        "${lib.getExe pkgs.python3}",
        [
            "${lib.getExe pkgs.python3}",
            "${./nix/devenv-cache-seed.py}",
            "init-worktree",
            "--dest-root", str(root),
            "--main-root", str(main),
            "--state-dir", str(devenv_state),
        ],
        child_env,
    )
  '';
in
{
  options.stravia.windowsVm = {
    enable = lib.mkEnableOption "materialize the reproducible Windows KVM E2E golden image in devenv shell";
    package = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = if isX86Linux then winVm.image else null;
      description = "Read-only Windows KVM golden image package bound to WINDOWS_BASE_IMAGE when enabled.";
    };
  };

  config = {
    stdenv = nativeStdenv;
    cachix.enable = false;

    assertions = [
      {
        assertion = config.languages.javascript.bun.package.version == packageJson.engines.bun;
        message = "devenv.lock 中的 Bun 与 package.json 不一致，请选择包含所需 Bun 版本的 nixpkgs。";
      }
    ];

    packages = with pkgs; [
      go-task
      cargo-nextest
      uv
      python3
      git
      lefthook
      pkg-config
      cmake
      openssl
      docker-client
      (lib.getBin postgresql_16)
    ] ++ [ patchCrate startPostgres ] ++ cDevelopmentPackages
      ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux ([ pkgs.mold pkgs.perf straviaRsvelteLoader ] ++ desktopPackages)
      ++ lib.optionals isX86Linux [
        (if config.stravia.windowsVm.enable && config.stravia.windowsVm.package != null
         then pkgs.callPackage ./nix/win-vm/runner.nix { baseImage = config.stravia.windowsVm.package; }
         else winVm.lazyRunner)
      ];

    # 替代 services.postgres.enable：保持 devenv up / processes wait/down 与 PG* 兼容，
    # 同时不把工作区专属 socket 路径固化进 devenv-profile。
    processes.postgres = {
      exec = "${startPostgres}/bin/start-postgres";
      ready = {
        exec = ''
          if [ -f "$PGDATA/.devenv_initialized" ]; then
            ${postgresBin}/bin/pg_isready -U "$(${pkgs.coreutils}/bin/id -nu)" -h "$PGHOST" -p "''${PGPORT:-5432}" -d template1 && \
            ${postgresBin}/bin/psql -U "$(${pkgs.coreutils}/bin/id -nu)" -h "$PGHOST" -p "''${PGPORT:-5432}" -c "SELECT 1" template1 > /dev/null 2>&1
          else
            echo "Waiting for PostgreSQL initialization to complete..." >&2
            exit 1
          fi
        '';
        initial_delay = 2;
        period = 10;
        probe_timeout = 4;
        failure_threshold = 5;
        success_threshold = 1;
      };
      shutdown = {
        signal = 2;
        grace = 5;
      };
    };

    languages.c.enable = false;

    languages.rust = {
      enable = true;
      toolchainFile = ./rust-toolchain.toml;
      toolchainPackage = lib.mkForce rustToolchain;
      lsp.package = rustToolchain;
      # 不再额外注入默认 Clang wrapper；Cargo 直接使用同一套编译器和链接配置。
      clangLinker.enable = false;
    };

    languages.javascript = {
      enable = true;
      bun.enable = true;
    };

    env = {
      LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
      LEFTHOOK_BIN = lib.getExe pkgs.lefthook;
      LEFTHOOK_NO_AUTO_INSTALL = "1";
      PGDATA = "${config.devenv.state}/postgres";
      PGHOST = "${config.devenv.runtime}/postgres";
      PGPORT = "5432";
      "CARGO_TARGET_${pkgs.stdenv.hostPlatform.rust.cargoEnvVarTarget}_LINKER" =
        "${nativeStdenv.cc}/bin/clang";
    } // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
      STRAVIA_RSVELTE_LOADER = "${straviaRsvelteLoader}/bin/stravia-rsvelte-loader";
    } // lib.optionalAttrs (isX86Linux && config.stravia.windowsVm.enable && config.stravia.windowsVm.package != null) {
      WINDOWS_BASE_IMAGE = "${config.stravia.windowsVm.package}/${config.stravia.windowsVm.package.imagePath}";
    };

    # 放在实际 shell hook 中，避免 CLI 忽略初始化 task 的失败后继续启动。
    enterShell = ''
      if [ -e "$DEVENV_ROOT/.git" ]; then
        (
          cd "$DEVENV_ROOT" || exit $?
          common_dir=$(git rev-parse --path-format=absolute --git-common-dir) || exit $?
          hooks_dir="$common_dir/hooks"
          active_hooks_dir=$(git rev-parse --path-format=absolute --git-path hooks) || exit $?
          if [ "$active_hooks_dir" != "$hooks_dir" ] || [ -L "$hooks_dir" ]; then
            printf 'Stravia cannot register hooks outside the default Git hooks directory: %s\n' "$active_hooks_dir" >&2
            exit 1
          fi

          _stravia_is_managed_hook() {
            _hook_file="$1"
            cmp -s ${./nix/git-hook.sh} "$_hook_file" && return 0
            # 放行带稳定 Stravia 托管标记的各版钩子，避免新旧分支 worktree 互锁。
            _second_line=""
            { IFS= read -r _ && IFS= read -r _second_line; } < "$_hook_file" || true
            case "$_second_line" in
              "# stravia-managed-git-hook:"*) return 0 ;;
            esac
            # 放行历史无标记 Stravia 托管钩子（含 Item 299 / caf6dc258），同时继续拒绝非 Stravia 自定义钩子。
            read -r _hook_sha _ <<EOF
$(${pkgs.coreutils}/bin/sha256sum "$_hook_file")
EOF
            case "$_hook_sha" in
              b5c5f1856a5c4af28c4cb8fc072b30b858a8a556665add44188ba2bd76933bde|\
              edb976fdd59e3246ef1875e1ed9574b31072489bc03906bd1c5ff8359d85fd36|\
              2f6b2a74f8b15269aa1783e968b1eea270c17959dbe3cfd48aeed14618d70397)
                return 0
                ;;
            esac
            return 1
          }

          for hook in pre-commit pre-push; do
            hook_path="$hooks_dir/$hook"
            if [ -L "$hook_path" ] || { [ -e "$hook_path" ] &&
              { [ ! -x "$hook_path" ] || ! _stravia_is_managed_hook "$hook_path"; }; }; then
              printf 'Stravia will not replace an existing Git hook: %s\n' "$hook_path" >&2
              exit 1
            fi
          done

          for hook in pre-commit pre-push; do
            [ -x "$hooks_dir/$hook" ] && continue
            # 在同一目录暂存成品；硬链接只发布完整文件，不覆盖并发创建的钩子。
            mkdir -p "$hooks_dir" || exit $?
            (
              staged=$(mktemp "$hooks_dir/.stravia-hook.XXXXXXXX") || exit $?
              trap 'rm -f -- "$staged"' EXIT
              install -m 755 ${./nix/git-hook.sh} "$staged" &&
                ${pkgs.coreutils}/bin/ln -T "$staged" "$hooks_dir/$hook"
            ) || exit $?
          done
        ) || exit $?
      fi

      _stravia_port_file="$DEVENV_STATE/stravia-port"
      _stravia_need_init=0
      if [ ! -s "$_stravia_port_file" ]; then
        _stravia_need_init=1
      elif [ -f "$DEVENV_ROOT/.git" ] && { [ ! -f "$DEVENV_STATE/worktree-initialized" ] || [ ! -e "$DEVENV_ROOT/target" ]; }; then
        _stravia_need_init=1
      fi
      if [ "$_stravia_need_init" -eq 1 ]; then
        STRAVIA_PORT="$(${workspaceInit})" || exit $?
      else
        read -r STRAVIA_PORT < "$_stravia_port_file" || exit $?
      fi
      export STRAVIA_PORT
      unset _stravia_port_file _stravia_need_init

      _stravia_patch_stamp="$DEVENV_STATE/prepare-crates.ok"
      _stravia_need_prepare=0
      if [ ! -f "$_stravia_patch_stamp" ]; then
        _stravia_need_prepare=1
      else
        for _stravia_input in "$DEVENV_ROOT/Cargo.toml" "$DEVENV_ROOT/Cargo.lock" "$DEVENV_ROOT/Taskfile.yml"; do
          if [ -e "$_stravia_input" ] && [ "$_stravia_input" -nt "$_stravia_patch_stamp" ]; then
            _stravia_need_prepare=1
            break
          fi
        done
      fi
      if [ "$_stravia_need_prepare" -eq 0 ]; then
        _stravia_patch_found=0
        for _stravia_patch in "$DEVENV_ROOT"/patches/*+*.patch; do
          [ -e "$_stravia_patch" ] || break
          _stravia_patch_found=1
          if [ "$_stravia_patch" -nt "$_stravia_patch_stamp" ]; then
            _stravia_need_prepare=1
            break
          fi
          _stravia_crate="''${_stravia_patch##*/}"
          _stravia_crate="''${_stravia_crate%.patch}"
          _stravia_crate="''${_stravia_crate/+/-}"
          if [ ! -s "$DEVENV_ROOT/target/patch/$_stravia_crate/Cargo.toml" ]; then
            _stravia_need_prepare=1
            break
          fi
        done
        if [ "$_stravia_patch_found" -eq 0 ]; then
          _stravia_need_prepare=1
        fi
      fi
      if [ "$_stravia_need_prepare" -eq 1 ]; then
        (cd "$DEVENV_ROOT" && task prepare:crates) || exit $?
        mkdir -p "$DEVENV_STATE" && touch "$_stravia_patch_stamp"
      fi
      unset _stravia_patch_stamp _stravia_need_prepare _stravia_input _stravia_patch _stravia_patch_found _stravia_crate
    '' + lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
      # 未安装到系统目录的 GTK schema 仍须能被桌面进程找到。
      export XDG_DATA_DIRS="${lib.makeSearchPath "share/gsettings-schemas/${pkgs.gtk3.name}" [ pkgs.gtk3 ]}:${lib.makeSearchPath "share/gsettings-schemas/${pkgs.gsettings-desktop-schemas.name}" [ pkgs.gsettings-desktop-schemas ]}:''${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
      # @tauri-apps/cli-linux-x64-gnu 预编译二进制动态依赖 liblzma.so.5；
      # libappindicator-sys 在运行时 dlopen libayatana-appindicator3.so.1（不在 ELF RPATH 中）。
      export LD_LIBRARY_PATH="${lib.makeLibraryPath [ pkgs.xz pkgs.libayatana-appindicator ]}:''${LD_LIBRARY_PATH:-}"
    '';
  };
}
