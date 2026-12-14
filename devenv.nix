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
  workspaceInit = pkgs.writeScript "stravia-workspace-init" ''
    #!${lib.getExe pkgs.python3}
    from concurrent.futures import ThreadPoolExecutor
    import errno
    import fcntl
    import json
    import os
    from pathlib import Path
    import shutil
    import socket
    import subprocess
    import sys
    import tempfile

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
        print(assigned_port)

    if not (root / ".git").is_file():
        raise SystemExit(0)

    worktrees = subprocess.check_output([
        "${pkgs.git}/bin/git", "-C", str(root), "worktree", "list", "--porcelain", "-z",
    ])
    main = Path(os.fsdecode(worktrees.split(b"\0", 1)[0].removeprefix(b"worktree ")))
    if root.samefile(main):
        raise SystemExit(0)

    bcachefs_bin = shutil.which("bcachefs")
    if not bcachefs_bin and os.access("/run/current-system/sw/bin/bcachefs", os.X_OK):
        bcachefs_bin = "/run/current-system/sw/bin/bcachefs"

    def copy_tree(pair):
        original, copied = pair
        copied.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run([
            "${pkgs.coreutils}/bin/cp", "--archive", "--reflink=always",
            "--", str(original), str(copied),
        ], check=True)

    print("Checking linked worktree initialization", file=sys.stderr, flush=True)
    # 锁文件保留原 inode，避免等待者与新进程锁住不同文件。
    with (devenv_state / "worktree-init.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        for name in (".stravia-dev", "target"):
            source = main / name
            destination = root / name
            if os.path.lexists(destination) or not source.is_dir():
                continue

            # 临时副本与目标同文件系统；失败不发布半成品，也不覆盖并发创建的目标。
            with tempfile.TemporaryDirectory(prefix=".devenv-worktree-init-", dir=root) as temporary:
                staged = Path(temporary) / name
                resolved_source = source.resolve()
                snapshotted = False
                if bcachefs_bin:
                    # 源目录是 bcachefs subvolume 时用 O(1) snapshot；非 subvolume 静默回退 reflink。
                    result = subprocess.run(
                        [bcachefs_bin, "subvolume", "snapshot", str(resolved_source), str(staged)],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    snapshotted = result.returncode == 0
                if not snapshotted:
                    if name == "target":
                        # reflink 仍逐文件创建元数据；只预热构建依赖与 Wasm 成品。
                        caches = (
                            "patch",
                            "debug/deps", "debug/.fingerprint", "debug/build",
                            "release/deps", "release/.fingerprint", "release/build",
                            "vendor-plugins", "vendor-plugins-all",
                        )
                        staged.mkdir()
                        copies = [(source / cache, staged / cache) for cache in caches
                                  if (source / cache).is_dir()]
                    else:
                        copies = [(resolved_source, staged)]
                    if len(copies) > 1:
                        with ThreadPoolExecutor(max_workers=min(4, len(copies))) as pool:
                            for _ in pool.map(copy_tree, copies):
                                pass
                    elif copies:
                        copy_tree(copies[0])
                subprocess.run([
                    "${pkgs.coreutils}/bin/mv", "--no-clobber", "--no-target-directory",
                    "--", str(staged), str(destination),
                ], check=True)
        # 复用主 worktree 的 prepare-crates 校验摘要，避免内容未变时重复执行 cargo patch-crate --force。
        src_checksum = main / ".task/checksum/prepare-crates"
        dst_checksum = root / ".task/checksum/prepare-crates"
        if (root / "target/patch").is_dir() and src_checksum.is_file() and not os.path.lexists(dst_checksum):
            dst_checksum.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src_checksum, dst_checksum)
        (devenv_state / "worktree-initialized").touch()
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
    ] ++ [ patchCrate ] ++ cDevelopmentPackages
      ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux ([ pkgs.mold pkgs.perf ] ++ desktopPackages)
      ++ lib.optionals isX86Linux [
        (if config.stravia.windowsVm.enable && config.stravia.windowsVm.package != null
         then pkgs.callPackage ./nix/win-vm/runner.nix { baseImage = config.stravia.windowsVm.package; }
         else winVm.lazyRunner)
      ];

    services.postgres = {
      enable = true;
      package = pkgs.postgresql_16;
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
      "CARGO_TARGET_${pkgs.stdenv.hostPlatform.rust.cargoEnvVarTarget}_LINKER" =
        "${nativeStdenv.cc}/bin/clang";
    } // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
      # npm 分发的 rsvelte 使用 FHS 解释器；从 Nix 加载，避免要求 NixOS 开启 nix-ld。
      STRAVIA_RSVELTE_LOADER = pkgs.writeShellScript "stravia-rsvelte-loader" ''
        exec ${pkgs.stdenv.cc.bintools.dynamicLinker} --library-path ${lib.makeLibraryPath [ pkgs.stdenv.cc.cc.lib ]} "$@"
      '';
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

          for hook in pre-commit pre-push; do
            hook_path="$hooks_dir/$hook"
            if [ -L "$hook_path" ] || { [ -e "$hook_path" ] &&
              { [ ! -x "$hook_path" ] || ! cmp -s ${./nix/git-hook.sh} "$hook_path"; }; }; then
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
