#!/bin/sh
# stravia-managed-git-hook: v2

# Git 在工作树根目录运行客户端钩子。旧分支没有此文件，不启用这套门禁。
[ -f nix/git-hook.sh ] || exit 0

if [ -n "${LEFTHOOK_BIN:-}" ]; then
  exec "$LEFTHOOK_BIN" run --no-auto-install "${0##*/}" "$@"
fi

# 快路径：工作树已有 .devenv/profile 时直接复用锁定工具链，免去每次提交/推送重进 devenv shell。
# Linux 上 pre-push 需要 rsvelte 加载器；若旧 profile 尚未提供则回退 devenv shell。
profile_bin="$PWD/.devenv/profile/bin"
if [ -x "$profile_bin/lefthook" ]; then
  hook_name=${0##*/}
  if [ "$hook_name" != "pre-push" ] ||
    [ -n "${STRAVIA_RSVELTE_LOADER:-}" ] ||
    [ -x "$profile_bin/stravia-rsvelte-loader" ] ||
    [ "$(uname -s)" != "Linux" ]; then
    PATH="$profile_bin:$PATH"
    export PATH
    LEFTHOOK_NO_AUTO_INSTALL=1
    export LEFTHOOK_NO_AUTO_INSTALL
    if [ -z "${STRAVIA_RSVELTE_LOADER:-}" ] && [ -x "$profile_bin/stravia-rsvelte-loader" ]; then
      STRAVIA_RSVELTE_LOADER="$profile_bin/stravia-rsvelte-loader"
      export STRAVIA_RSVELTE_LOADER
    fi
    exec "$profile_bin/lefthook" run --no-auto-install "$hook_name" "$@"
  fi
fi

# devenv 初始化会在依赖目录中建 Git 仓库。让 Git 从工作树根目录重新发现仓库，
# 仅在运行门禁时恢复 commit -a / 按路径提交所用的临时索引。
index_file=${GIT_INDEX_FILE:-}
local_vars=$(git rev-parse --local-env-vars) || exit $?
# shellcheck disable=SC2086 # Git 输出的是需要逐个 unset 的变量名。
unset $local_vars || exit $?

# 普通终端与 IDE 也使用锁定工具链；禁用 Lefthook 自动安装，避免改写仓库钩子。
# shellcheck disable=SC2016 # 由 devenv 内的 sh 展开。
exec devenv shell -- sh -c '
  if [ -n "$1" ]; then
    export GIT_INDEX_FILE="$1"
  fi
  shift
  exec "${LEFTHOOK_BIN:?devenv did not provide LEFTHOOK_BIN}" run --no-auto-install "$@"
' sh "$index_file" "${0##*/}" "$@"
