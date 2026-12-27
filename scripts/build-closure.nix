# 仅推导需要覆盖 crane dummySrc 的本地源码，不替代 Cargo 的 feature 解析。
# nix-instantiate --eval --strict --json --arg source ./. scripts/build-closure.nix
{ source }:
let
  read = path: builtins.fromTOML (builtins.readFile (source + "/${path}"));
  workspace = (read "Cargo.toml").workspace;
  plugins = (read "backend/vendor-plugins.toml").plugins;
  members = builtins.listToAttrs (
    map (dir: {
      name = dir;
      value = read "${dir}/Cargo.toml";
    }) workspace.members
  );

  # workspace 依赖相对根目录，直接 path 依赖相对成员目录；别名不一定是包名。
  localDeps =
    dir: table:
    builtins.concatMap (
      name:
      let
        spec = table.${name};
        inherited = spec.workspace or false;
        dep = if inherited then workspace.dependencies.${name} else spec;
        base = if inherited then "" else dir;
        path = builtins.substring 1 (-1) (toString (/. + "/${base}/${dep.path}"));
      in
      if !(dep ? path) then
        [ ]
      else if !(members ? ${path}) || members.${path}.package.name != (dep.package or name) then
        throw "${dir}: ${name} -> ${path} does not match a workspace member"
      else
        [ { key = path; } ]
    ) (builtins.attrNames table);

  # 保守纳入 optional 和未知 cfg 分支，不漏掉平台相关依赖；不打包 dev-dependencies。
  closure =
    wasm: roots:
    map (node: node.key) (
      builtins.genericClosure {
        startSet = map (key: { inherit key; }) roots;
        operator =
          { key }:
          let
            manifest = members.${key};
            targets = manifest.target or { };
            enabled =
              cfg:
              if wasm then
                cfg != ''cfg(not(target_arch = "wasm32"))''
              else
                cfg != ''cfg(target_arch = "wasm32")'';
            deps =
              section:
              localDeps key (section.dependencies or { }) ++ localDeps key (section.build-dependencies or { });
          in
          deps manifest
          ++ builtins.concatMap (cfg: deps targets.${cfg}) (
            builtins.filter enabled (builtins.attrNames targets)
          );
      }
    );
  server = "backend/apps/stravia-server";
  pluginDirs = map (
    p:
    let
      dir = "backend/crates/${p.package}";
    in
    if members.${dir}.package.name or null == p.package then
      dir
    else
      throw "backend/vendor-plugins.toml: unknown workspace plugin ${p.package}"
  ) plugins;
  isPlugin =
    dir:
    builtins.match "backend/crates/stravia-vendor-[^/]+" dir != null
    && builtins.elem "cdylib" (members.${dir}.lib.crate-type or [ ]);
  expected = builtins.filter isPlugin workspace.members;
in
assert
  builtins.sort builtins.lessThan pluginDirs == builtins.sort builtins.lessThan expected
  || throw "backend/vendor-plugins.toml does not match workspace vendor cdylibs: ${toString expected}";
{
  inherit plugins;
  coreCrateDirs = builtins.filter (dir: dir != server) (closure false [ server ]);
  cliCrateDirs = closure false [ "backend/apps/stravia-cli" ];
  vendorCrateDirs = closure true pluginDirs;
}
