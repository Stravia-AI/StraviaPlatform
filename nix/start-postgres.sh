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
export PGHOST PGDATA PGPORT

mkdir -p "$PGHOST"

run_initial_script=0
if [ ! -f "$PGDATA/PG_VERSION" ]; then
  initdb -D "$PGDATA" --locale=C --encoding=UTF8
  run_initial_script=1
  printf '\nPostgreSQL initdb process complete.\n\n'
fi

# 单引号按 postgresql.conf 字面量规范转义为两个单引号。
escaped_pghost=$(printf '%s' "$PGHOST" | sed "s/'/''/g")
cat > "$PGDATA/postgresql.conf" <<EOF
listen_addresses = ''
port = $PGPORT
unix_socket_directories = '$escaped_pghost'
EOF

if [ "$run_initial_script" -eq 1 ]; then
  printf '\nPostgreSQL is setting up the initial database.\n\n'
  cleanup_init_pg() {
    pg_ctl -D "$PGDATA" -m fast -w stop >/dev/null 2>&1 || true
  }
  trap cleanup_init_pg EXIT INT TERM
  pg_ctl -D "$PGDATA" -w start
  db_user="${USER:-$(id -nu)}"
  if [ "$db_user" != "postgres" ]; then
    psql --host "$PGHOST" --port "$PGPORT" --dbname postgres -v ON_ERROR_STOP=1 -v "db_name=$db_user" <<'SQL'
CREATE DATABASE :"db_name";
SQL
  fi
  pg_ctl -D "$PGDATA" -m fast -w stop
  trap - EXIT INT TERM
else
  printf '\nPostgreSQL database directory appears to contain a database; Skipping initialization\n\n'
fi

touch "$PGDATA/.devenv_initialized"
exec postgres -D "$PGDATA"
