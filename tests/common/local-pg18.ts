import { spawnSync } from "node:child_process";
import { closeSync, mkdtempSync, openSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { isAbsolute, join } from "node:path";
import { clearPostgresEnvironment } from "./test-environment";

export type Interrupt = "SIGHUP" | "SIGINT" | "SIGTERM";

// 多次中断不能打断 finally。子进程刚启动时可能仍忽略 SIGINT。
export function watchInterrupts(onSignal: (signal: Interrupt) => void) {
  let interrupted: Interrupt | undefined;
  let fallback: ReturnType<typeof setTimeout> | undefined;
  const handlers = (["SIGHUP", "SIGINT", "SIGTERM"] as const).map((signal) => {
    const handler = () => {
      if (interrupted) return;
      interrupted = signal;
      onSignal(signal);
      if (signal === "SIGINT")
        fallback = setTimeout(() => onSignal("SIGTERM"), 1000);
    };
    process.on(signal, handler);
    return () => process.off(signal, handler);
  });
  return () => {
    clearTimeout(fallback);
    for (const remove of handlers) remove();
    return interrupted;
  };
}

// run-all 的 Python/桌面客户端仍需 SCRAM 回环 TCP；独立命令只开放私有 UDS。
type Loopback = { port: number; password: string; log: string };

export async function withLocalPg18<T>(
  run: (env: NodeJS.ProcessEnv) => Promise<T>,
  loopback?: Loopback,
): Promise<T> {
  const env = { ...process.env };
  clearPostgresEnvironment(env);
  for (const key of [
    "DATABASE_URL",
    "STRAVIA_STORAGE_TEST_POSTGRES_URLS",
  ])
    delete env[key];
  const bin = env.STRAVIA_TEST_PG_BIN;
  const base = env.TMPDIR || tmpdir();
  // PostgreSQL 按逗号解析 socket 目录；拒绝相对路径和特殊字符。
  for (const path of [base, ...(bin ? [bin] : [])]) {
    if (!isAbsolute(path) || !/^\/[\w./+-]+$/.test(path))
      throw new Error(
        "Expected safe absolute TMPDIR and STRAVIA_TEST_PG_BIN paths",
      );
  }
  const executable = (name: string) => (bin ? join(bin, name) : name);
  const tool = (name: string, args: string[], input?: string) => {
    const result = spawnSync(executable(name), args, {
      env,
      input,
      encoding: "utf8",
    });
    if (result.error) throw result.error;
    if (result.status !== 0)
      throw new Error(`${name} failed: ${result.stderr}`);
    return result.stdout;
  };
  if (!/^postgres \(PostgreSQL\) 18\./.test(tool("postgres", ["--version"])))
    throw new Error("Expected PostgreSQL 18");
  const root = mkdtempSync(join(base, "stravia-pg-"));
  const data = join(root, "data");
  const port = loopback?.port ?? 5432;
  let server: Bun.Subprocess | undefined;
  try {
    if (root.length + "/.s.PGSQL.5432".length >= 104)
      throw new Error("TMPDIR too long for PostgreSQL socket");
    tool(
      "initdb",
      [
        "-D",
        data,
        "-U",
        "stravia",
        "--no-sync",
        "--encoding=UTF8",
        "--locale-provider=builtin",
        "--builtin-locale=C.UTF-8",
        ...(loopback
          ? ["--auth=scram-sha-256", "--pwfile=/dev/stdin"]
          : ["--auth-local=trust", "--auth-host=reject"]),
      ],
      loopback && `${loopback.password}\n`,
    );
    // 仅用于本函数创建且退出必删的临时集群，不提供崩溃恢复。
    const log = openSync(
      loopback?.log ?? join(root, "postgres.log"),
      "w",
      0o600,
    );
    try {
      server = Bun.spawn(
        [
          executable("postgres"),
          "-D",
          data,
          "-h",
          loopback ? "127.0.0.1" : "",
          "-k",
          root,
          "-p",
          String(port),
          "-c",
          "max_connections=300",
          "-c",
          "max_locks_per_transaction=256",
          "-c",
          "autovacuum=off",
          "-c",
          "synchronous_commit=off",
          "-c",
          "full_page_writes=off",
          "-c",
          "fsync=off",
        ],
        { env, detached: true, stdio: ["ignore", log, log] },
      );
    } finally {
      closeSync(log);
    }
    const deadline = performance.now() + 60_000;
    while (true) {
      const ready = spawnSync(
        executable("pg_isready"),
        ["-h", root, "-p", String(port), "-d", "postgres", "-U", "stravia"],
        { env },
      );
      if (ready.error) throw ready.error;
      if (ready.status === 0) break;
      if (
        server.exitCode !== null ||
        server.signalCode ||
        performance.now() > deadline
      )
        throw new Error("PostgreSQL 18 did not become ready");
      await Bun.sleep(25);
    }
    const url = loopback
      ? `postgres://stravia:${loopback.password}@127.0.0.1:${port}/postgres?sslmode=disable`
      : `postgres://stravia@localhost:${port}/postgres?host=${encodeURIComponent(root)}&sslmode=disable`;
    env.DB_URL =
      env.STRAVIA_TEST_POSTGRES_URL =
      env.STRAVIA_TEST_PG18_URL =
        url;
    env.STRAVIA_TEST_PG18_TEMPLATE_CACHE = "1";
    return await run(env);
  } finally {
    try {
      // 只向自己拉起的 postmaster 发 fast shutdown，不根据可能陈旧的 pid 文件杀进程。
      if (server) {
        server.kill("SIGINT");
        const code = await server.exited;
        if (code !== 0) console.warn(`PostgreSQL exited with ${code}`);
      }
    } catch (error) {
      console.warn("Local PostgreSQL stop failed", error);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  }
}
