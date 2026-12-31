import { clearPostgresEnvironment } from "./test-environment";
import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
  auditWorkspace,
  classify,
  discoveryArgs,
  discoveryEnv,
  localArgs,
  localCapabilities,
  parseDiscovery,
} from "./rust-capabilities";

test("声明和既有理由使用同一分类，不因提到本地构建就运行上游测试", () => {
  for (const capability of localCapabilities) {
    expect(classify("renamed", capability)).toEqual({
      name: "renamed",
      capability,
      local: true,
    });
  }
  expect(classify("contract", "requires selected Codex Wasm").capability).toBe(
    "vendor-wasm",
  );
  const live = classify(
    "contract",
    "live upstream call; requires network and task build:vendors:all",
  );
  expect(live.capability).toBe("external-secret");
  expect(localArgs([live], 1)).toBeNull();
  expect(localArgs([], 1)).toBeNull();
});

test("平台及双版本条件必须满足", () => {
  expect(classify("win", "windows-only", "linux").local).toBeFalse();
  expect(classify("win", "windows-only", "win32").local).toBeTrue();
  expect(classify("dual", "pg16-matrix", "linux", false).local).toBeFalse();
  expect(classify("dual", "pg16-matrix", "linux", true).local).toBeTrue();
});

test("未知、无理由与不完整的发现结果不能静默降级", () => {
  for (const reason of [undefined, "requires PG 18 and a live account"]) {
    const listing = [
      {
        type: "test",
        event: "discovered",
        name: "new_case",
        ignore_message: reason,
      },
      { type: "suite", event: "completed", tests: 1 },
    ]
      .map((event) => JSON.stringify(event))
      .join("\n");
    expect(() => parseDiscovery("probe", listing)).toThrow(
      /Unknown .*new_case/,
    );
  }
  expect(() =>
    parseDiscovery("probe", '{"type":"suite","event":"completed","tests":1}'),
  ).toThrow(/Incomplete/);
});

test("真实 libtest 逐二进制发现宏展开与模块全名，只精确执行本地用例", () => {
  const dir = mkdtempSync(join(tmpdir(), "stravia-libtest-"));
  try {
    const probe = join(
      dir,
      process.platform === "win32" ? "probe.exe" : "probe",
    );
    execFileSync("rustc", ["--test", "-", "-o", probe], {
      input: `
        macro_rules! scenario {
          ($name:ident) => { #[test] #[ignore = "requires PG 18"] fn $name() {} };
        }
        mod nested { scenario!(renamed); scenario!(new_case); }
        #[test] #[ignore = "external-secret"] fn renamed() { panic!() }
        #[test] fn normal() { panic!() }
      `,
    });
    const listing = execFileSync(probe, discoveryArgs, {
      env: { ...process.env, ...discoveryEnv },
      encoding: "utf8",
    });
    const ignored = parseDiscovery(probe, listing);
    expect(ignored).toHaveLength(3);
    const args = localArgs(ignored, 1)!;
    const output = execFileSync(probe, args, { encoding: "utf8" });
    expect(output).toContain("2 passed");
    expect(output).toContain("nested::renamed");
    expect(output).toContain("nested::new_case");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test.skipIf(process.platform === "win32")(
  "nextest 跨临时目录复用缓存且保留显式覆盖",
  () => {
    const dir = mkdtempSync(join(tmpdir(), "stravia-cargo-"));
    try {
      writeFileSync(
        join(dir, "cargo"),
        '#!/bin/sh\nprintf "%s" "$STRAVIA_TEST_CACHE_DIR"\n',
        { mode: 0o700 },
      );
      const run = (subcommand: string, cache = "") =>
        execFileSync(
          process.execPath,
          [join(import.meta.dir, "run-in-tempdir.ts"), "cargo", subcommand],
          {
            env: { ...process.env, PATH: dir, STRAVIA_TEST_CACHE_DIR: cache },
            encoding: "utf8",
          },
        );
      expect(run("nextest")).toBe(
        resolve(import.meta.dir, "../../target/test-runtime-cache"),
      );
      expect(run("nextest", dir)).toBe(dir);
      expect(run("test")).toBe("");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  },
);

test("隔离矩阵清除所有 PG 前缀变量，保留显式测试配置", () => {
  const env = {
    PGHOST: "invalid",
    PGPORT: "0",
    PGDATA: "invalid",
    PGOPTIONS: "invalid",
    PGSSLMODE: "require",
    PGUNKNOWN: "future",
    STRAVIA_TEST_PG_BIN: "bin",
  };
  clearPostgresEnvironment(env);
  expect(env).toEqual({ STRAVIA_TEST_PG_BIN: "bin" });
});

test("nextest pg18 筛选与所有显式 pg18 声明一致", async () => {
  const root = resolve(import.meta.dir, "../..");
  const selectors: string[] = [];
  await auditWorkspace(root, (path, name) => {
    const [, pkg, source, target] = path
      .replaceAll("\\", "/")
      .split("/")
      .slice(1);
    if (source !== "src" && source !== "tests")
      throw new Error(`Unknown test target: ${path}`);
    const binary =
      source === "src" ? pkg : `${pkg}::${target.replace(/\.rs$/, "")}`;
    selectors.push(`(binary_id(=${binary}) & test(/(^|::)${name}$/))`);
  });
  expect(selectors.length).toBeGreaterThan(0);
  expect(new Set(selectors).size).toBe(selectors.length);
  const config = Bun.TOML.parse(
    await Bun.file(join(root, ".config/nextest.toml")).text(),
  );
  expect(config.profile.pg18["default-filter"].trim()).toBe(
    selectors.sort().join(" |\n"),
  );
});

test("工作区所有 ignore 声明均能分类，包括非本机平台", async () => {
  const audit = await auditWorkspace(resolve(import.meta.dir, "../.."));
  expect(audit.local + audit.gated).toBe(audit.total);
  for (const capability of [
    ...localCapabilities,
    "external-secret",
    "windows-only",
    "pg16-matrix",
  ]) {
    expect(audit.counts[capability]).toBeGreaterThan(0);
  }
});
