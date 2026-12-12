#!/bin/sh

# Git 在工作树根目录运行客户端钩子。旧分支没有此文件，不启用这套门禁。
[ -f nix/git-hook.sh ] || exit 0

exec "${LEFTHOOK_BIN:?Run devenv shell before committing or pushing}" run --no-auto-install "${0##*/}" "$@"
