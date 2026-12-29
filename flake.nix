{
  description = "Stravia Server, CLI and NixOS service";

  nixConfig = {
    extra-substituters = [ "https://stravia-platform.cachix.org" ];
    extra-trusted-public-keys = [
      "stravia-platform.cachix.org-1:hL3Z7P4yIu42OshQ0TzlLRj23+lhujpq8l4gIH4C144="
    ];
  };

  inputs = {
    self.submodules = true;
    nixpkgs.url = "github:NixOS/nixpkgs/9215894a320ddc5c43b6bae70a5aee66b7fe061a";
    crane.url = "github:ipetkov/crane/5b11710bb76ad7a97764dc630775a89d34d8c019";
    rust-overlay = {
      url = "github:oxalica/rust-overlay/33323a2a71411c41414a6cd8e761ec76e436a2cc";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    bun2nix = {
      url = "github:nix-community/bun2nix/0f2a1f0b6f42cebe3b149bf62d38754c5e0e9729";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
      bun2nix,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      packagesFor = system: nixpkgs.legacyPackages.${system};
      generatorFor = system: import ./nix/bun2nix.nix bun2nix.packages.${system}.bun2nix;
      serverFor =
        system:
        let
          pkgs = packagesFor system;
          rustToolchain =
            (rust-overlay.lib.mkRustBin { } pkgs.buildPackages).fromRustupToolchainFile
              ./rust-toolchain.toml;
        in
        pkgs.callPackage ./nix/package.nix {
          source = self.outPath;
          inherit rustToolchain;
          craneLib = crane.mkLib pkgs;
          bun2nix = generatorFor system;
          bun2nixCacheEntryCreator = bun2nix.packages.${system}.cacheEntryCreator;
          bun = pkgs.bun;
        };
      winVmFor = system: import ./nix/win-vm { pkgs = packagesFor system; };
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = packagesFor system;
          server = serverFor system;
          winVm = winVmFor system;
        in
        {
          stravia-server = server;
          stravia-cli = server.cli;
          default = server;
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          windows-e2e-image = winVm.image;
          windows-e2e-runner = winVm.runner;
        }
      );

      nixosModules.default = import ./nix/nixos-module.nix { inherit self; };

      apps = forAllSystems (
        system:
        let
          pkgs = packagesFor system;
          updateBunDeps = pkgs.writeShellApplication {
            name = "stravia-update-bun-deps";
            runtimeInputs = [ (generatorFor system) ];
            text = ''
              bun2nix -l bun.lock -c ../ -o nix/bun.nix
            '';
          };
        in
        {
          update-bun-deps = {
            type = "app";
            program = pkgs.lib.getExe updateBunDeps;
            meta.description = "Regenerate Stravia's fixed Bun dependency sources";
          };
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          windows-e2e = {
            type = "app";
            program = pkgs.lib.getExe (winVmFor system).runner;
            meta.description = "Run Stravia Windows Desktop E2E in an ephemeral KVM overlay";
          };
        }
      );

      checks = forAllSystems (
        system:
        let
          pkgs = packagesFor system;
          generator = generatorFor system;
        in
        {
          server = self.packages.${system}.stravia-server;
          cli = self.packages.${system}.stravia-cli;
          bun-lock = pkgs.runCommand "stravia-bun-lock" { nativeBuildInputs = [ generator ]; } ''
            cp ${./bun.lock} bun.lock
            bun2nix -l bun.lock -c ../ -o bun.nix
            diff -u ${./nix/bun.nix} bun.nix
            touch "$out"
          '';
          bun-cache = import ./nix/tests/bun-cache.nix {
            inherit pkgs;
            bun2nix = generator;
            cacheEntryCreator = bun2nix.packages.${system}.cacheEntryCreator;
          };
          service = import ./nix/tests/service.nix {
            inherit pkgs self;
            serverPackage = self.packages.${system}.stravia-server;
          };
        }
      );

      formatter = forAllSystems (system: (packagesFor system).nixfmt);
    };
}
