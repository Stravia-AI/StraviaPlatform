#!/bin/sh
# 运行期初始化并启动工作区本地 PostgreSQL 实例。
# 所有工作区路径（PGHOST / PGDATA / PGPORT）均在运行期从环境推导，
# 绝不将 /run/user/.../devenv-<hash> 写入 Nix store，避免跨 worktree 漂移 devenv-profile 哈希。

set -eu

if [ -z "${PGHOST:-}" ]; then
  if [ -z "${DEVENV_RUNTIME:-}" ]; then
    printf 'start-postgres: PGHOST or DEVENV_RUNTIME must be set\n' >&2
    exit 1
  fi
  PGHOST="$DEVENV_RUNTIME/postgres"
fi

if [ -z "${PGDATA:-}" ]; then
  if [ -z "${DEVENV_STATE:-}" ]; then
    printf 'start-postgres: PGDATA or DEVENV_STATE must be set\n' >&2
    exit 1
  fi
  PGDATA="$DEVENV_STATE/postgres"
fi

PGPORT="${PGPORT:-5432}"
case "$PGPORT" in
  ''|*[!0-9]*)
    printf 'start-postgres: invalid PGPORT (must be numeric): %s\n' "$PGPORT" >&2
    exit 1
    ;;
esac
if [ "${#PGPORT}" -gt 5 ] || [ "$PGPORT" -lt 1 ] || [ "$PGPORT" -gt 65535 ]; then
  printf 'start-postgres: PGPORT out of range (1-65535): %s\n' "$PGPORT" >&2
  exit 1
fi

# 拒绝含换行/回车/逗号的 PGHOST：换行破坏 postgresql.conf，逗号会被 libpq 拆分为多主机列表。
nl=$(printf '\n_')
nl=${nl%_}
cr=$(printf '\r')
case "$PGHOST" in
  *"$nl"*|*"$cr"*|*","*)
    printf 'start-postgres: PGHOST must not contain newline, carriage return, or comma: %s\n' "$PGHOST" >&2
    exit 1
    ;;
esac

export PGHOST PGDATA PGPORT

mkdir -p "$PGHOST"

if [ ! -f "$PGDATA/PG_VERSION" ]; then
  initdb -D "$PGDATA" --locale=C --encoding=UTF8
  printf '\nPostgreSQL initdb process complete.\n\n'
fi

# 按 PostgreSQL 配置解析与 SplitDirectoriesString 规则安全转义：
# 含逗号/双引号/空白的路径先用双引号包裹（内部 " -> ""），再按单引号字面量转义 \ -> \\ 与 ' -> ''。
pghost_list_entry="$PGHOST"
case "$pghost_list_entry" in
  *","*|*'"'*|*" "*|*"	"*)
    pghost_list_entry=$(printf '%s' "$pghost_list_entry" | sed 's/"/""/g')
    pghost_list_entry="\"$pghost_list_entry\""
    ;;
esac
escaped_pghost=$(printf '%s' "$pghost_list_entry" | sed -e 's/\\/\\\\/g' -e "s/'/''/g")

cat > "$PGDATA/postgresql.conf" <<EOF
listen_addresses = ''
port = $PGPORT
unix_socket_directories = '$escaped_pghost'
EOF

# 以 .devenv_initialized 标记驱动建库阶段，支持半初始化后幂等恢复。
if [ ! -f "$PGDATA/.devenv_initialized" ]; then
  printf '\nPostgreSQL is setting up the initial database.\n\n'
  cleanup_init_pg() {
    pg_ctl -D "$PGDATA" -m fast -w stop >/dev/null 2>&1 || true
  }
  on_init_int() {
    trap - EXIT INT TERM
    cleanup_init_pg
    exit 130
  }
  on_init_term() {
    trap - EXIT INT TERM
    cleanup_init_pg
    exit 143
  }
  trap cleanup_init_pg EXIT
  trap on_init_int INT
  trap on_init_term TERM

  pg_ctl -D "$PGDATA" -w start
  # 显式使用与 initdb 一致的本地操作系统用户作为 superuser，避免受外部 PGUSER=postgres 干扰。
  bootstrap_user=$(id -nu)
  db_user="${USER:-$bootstrap_user}"
  if [ "$db_user" != "postgres" ]; then
    db_exists=$(
      psql --username "$bootstrap_user" --host "$PGHOST" --port "$PGPORT" \
        --dbname postgres -tAq -v ON_ERROR_STOP=1 -v "db_name=$db_user" <<'SQL'
SELECT 1 FROM pg_database WHERE datname = :'db_name';
SQL
    )
    if [ "$db_exists" != "1" ]; then
      psql --username "$bootstrap_user" --host "$PGHOST" --port "$PGPORT" \
        --dbname postgres -v ON_ERROR_STOP=1 -v "db_name=$db_user" <<'SQL'
CREATE DATABASE :"db_name";
SQL
    fi
  fi
  pg_ctl -D "$PGDATA" -m fast -w stop
  trap - EXIT INT TERM
  touch "$PGDATA/.devenv_initialized"
else
  printf '\nPostgreSQL database directory appears to contain a database; Skipping initialization\n\n'
fi

exec postgres -D "$PGDATA" "$@"
