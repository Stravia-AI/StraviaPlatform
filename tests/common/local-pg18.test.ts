import { expect, test } from "bun:test";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { constants, tmpdir } from "node:os";
import { join } from "node:path";

test("拒绝不安全的临时目录和工具路径", () => {
  for (const key of ["TMPDIR", "STRAVIA_TEST_PG_BIN"]) {
    const result = Bun.spawnSync(
      [process.execPath, join(import.meta.dir, "with-local-pg18.ts"), "true"],
      {
        env: { ...process.env, [key]: "relative,path" },
      },
    );
    expect(result.exitCode).not.toBe(0);
    expect(result.stderr.toString()).toContain("Expected safe absolute");
  }
});

// 显式指定 PG18 二进制目录运行，不依赖开发机数据库或 Redis。
const pg = test.skipIf(
  !process.env.STRAVIA_TEST_PG_BIN || process.platform === "win32",
);
async function probe(script: string, signal?: "SIGHUP" | "SIGINT" | "SIGTERM") {
  const root = mkdtempSync(join(tmpdir(), "probe-"));
  try {
    const child = Bun.spawn(
      [
        process.execPath,
        join(import.meta.dir, "with-local-pg18.ts"),
        process.execPath,
        "-e",
        script,
      ],
      {
        env: {
          ...process.env,
          TMPDIR: root,
          PGHOST: "invalid",
          PGOPTIONS: "invalid",
          PGFUTURE: "invalid",
        },
        stdout: "pipe",
        stderr: "inherit",
      },
    );
    if (signal) {
      const ready = await child.stdout.getReader().read();
      expect(new TextDecoder().decode(ready.value).trim()).toBe("ready");
      child.kill(signal);
    }
    const code = await child.exited;
    expect(readdirSync(root)).toEqual([]);
    return code;
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

pg("独立 UDS 不继承 PG*，即使陈旧 PID 也清理目录并保留退出码", async () => {
  expect(
    await probe(`
    import { execFileSync } from 'node:child_process';
    import { writeFileSync } from 'node:fs';
    import { join } from 'node:path';
    import assert from 'node:assert/strict';
    const env = process.env;
    assert(!Object.keys(env).some(k => k.startsWith('PG')));
    assert.equal(env.DB_URL, env.STRAVIA_TEST_PG18_URL);
    assert.equal(env.DB_URL, env.STRAVIA_TEST_POSTGRES_URL);
    const url = new URL(env.DB_URL);
    assert.equal(url.searchParams.get('sslmode'), 'disable');
    const data = join(url.searchParams.get('host'), 'data');
    const result = execFileSync(join(env.STRAVIA_TEST_PG_BIN, 'psql'), ['-XAt', env.DB_URL, '-c', 'select inet_server_addr() is null; show port; show max_connections; show fsync; show synchronous_commit; show autovacuum; show full_page_writes']);
    assert.equal(result.toString().trim(), 't\\n5432\\n300\\noff\\noff\\noff\\noff');
    execFileSync(join(env.STRAVIA_TEST_PG_BIN, 'pg_ctl'), ['-D', data, '-m', 'fast', '-w', 'stop']);
    writeFileSync(join(data, 'postmaster.pid'), '99999999\\n');
    process.exit(37);
  `),
  ).toBe(37);
});

for (const signal of ["SIGHUP", "SIGINT", "SIGTERM"] as const) {
  pg(`转发 ${signal} 并清理集群`, async () => {
    const code = await probe(
      `
      process.on('SIGINT', () => {});
      console.log('ready');
      setInterval(() => {}, 1000);
    `,
      signal,
    );
    expect(code).toBe(128 + constants.signals[signal]);
  });
}
