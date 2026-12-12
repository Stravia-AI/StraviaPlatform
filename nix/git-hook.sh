#!/bin/sh

# Git 在工作树根目录运行客户端钩子。旧分支没有此文件，不启用这套门禁。
[ -f nix/git-hook.sh ] || exit 0

if [ -n "${LEFTHOOK_BIN:-}" ]; then
  exec "$LEFTHOOK_BIN" run --no-auto-install "${0##*/}" "$@"
fi

# 普通终端与 IDE 也使用锁定工具链；禁用 Lefthook 自动安装，避免改写仓库钩子。
exec devenv shell -- sh -c '
  exec "${LEFTHOOK_BIN:?devenv did not provide LEFTHOOK_BIN}" run --no-auto-install "$@"
' sh "${0##*/}" "$@"
