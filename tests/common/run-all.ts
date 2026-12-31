import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { clearPostgresEnvironment } from "./test-environment";
import { randomUUID } from "node:crypto";
import {
  createWriteStream,
  existsSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:net";
import { availableParallelism, tmpdir, totalmem } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { finished } from "node:stream/promises";
import {
  auditWorkspace,
  discoveryArgs,
  discoveryEnv,
  localArgs,
  localCapabilities,
  parseDiscovery,
} from "./rust-capabilities";

const started = performance.now();
const repository = resolve(import.meta.dir, "../..");
const mode = process.argv[2];
if (mode === "--discover-rust") {
  console.log(await auditWorkspace(repository));
  process.exit(0);
}
if (mode && mode !== "--rust-ignored") throw new Error(`Unknown mode: ${mode}`);
const preparation = spawnSync("task", ["prepare:crates"], {
  cwd: repository,
  stdio: "inherit",
});
if (preparation.error) throw preparation.error;
if (preparation.status !== 0) throw new Error("Failed to prepare patched Cargo crates");
const timestamp = new Date().toISOString().replace(/[:.]/g, "-");
const logDirectory = join(
  repository,
  "target",
  "test-results",
  "all",
  timestamp,
);
const temporaryDirectory = mkdtempSync(join(tmpdir(), "stravia-test-all-"));
mkdirSync(logDirectory, { recursive: true });
const cpuCount = availableParallelism();
const cargoJobs = Math.max(
  1,
  Math.min(cpuCount, 16, Math.floor(totalmem() / (1.5 * 2 ** 30))),
);
const rustThreads = Math.max(1, Math.min(8, Math.floor(cpuCount / 4)));
const rustProcesses = Math.max(1, Math.min(3, Math.floor(cpuCount / 8)));
const pythonWorkers = Math.max(1, Math.min(6, Math.floor(cpuCount / 4)));
const browserWorkers = Math.max(1, Math.min(8, Math.floor(cpuCount / 4)));
const executableSuffix = process.platform === "win32" ? ".exe" : "";
const environment: NodeJS.ProcessEnv = {
  ...process.env,
  TMP: temporaryDirectory,
  TEMP: temporaryDirectory,
  TMPDIR: temporaryDirectory,
  CI: "1",
  NO_COLOR: "1",
  FORCE_COLOR: "0",
  CARGO_TERM_COLOR: "never",
  CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS || String(cargoJobs),
  RAYON_NUM_THREADS: String(Math.max(1, Math.min(4, Math.floor(cpuCount / 8)))),
};
// 聚合入口只使用它自己创建的数据库，不继承可能指向非测试环境的连接。
delete environment.DB_URL;
delete environment.DATABASE_URL;
delete environment.STRAVIA_TEST_POSTGRES_URL;
delete environment.STRAVIA_TEST_PG18_URL;
delete environment.STRAVIA_STORAGE_TEST_POSTGRES_URLS;
clearPostgresEnvironment(environment);
delete environment.STRAVIA_STORAGE_HARNESS_BINARY;
delete environment.STRAVIA_DESKTOP_E2E_RUN_ROOT;

interface Result {
  name: string;
  seconds: number;
  exitCode: number;
  log: string;
}
interface RustBinary {
  name: string;
  executable: string;
}
interface RustManifest {
  name: string;
  ignored: ReturnType<typeof parseDiscovery>;
}
const results: Result[] = [];
const rustManifest: RustManifest[] = [];
const preparationFailures: unknown[] = [];
const children = new Set<ChildProcess>();
let interrupted: "SIGINT" | "SIGTERM" | undefined;
let cleaning = false;

function interrupt(signal: "SIGINT" | "SIGTERM") {
  if (interrupted) return;
  interrupted = signal;
  if (!cleaning) for (const child of children) child.kill(signal);
}
const onInterrupt = () => interrupt("SIGINT");
const onTerminate = () => interrupt("SIGTERM");

async function run(
  name: string,
  command: string[],
  options: { cwd?: string; env?: NodeJS.ProcessEnv; capture?: boolean } = {},
): Promise<string> {
  if (interrupted && !cleaning) throw new Error(`Interrupted by ${interrupted}`);
  const begin = performance.now();
  const log = join(
    logDirectory,
    `${name.replace(/[^a-zA-Z0-9._-]/g, "_")}.log`,
  );
  const output = createWriteStream(log);
  const child = spawn(command[0], command.slice(1), {
    cwd: options.cwd ?? repository,
    env: { ...environment, ...options.env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  // 等待服务启动命令返回，避免清理与守护进程创建并发。
  if (name !== "postgres-start" && name !== "postgres-local-start") children.add(child);
  let captured = "";
  child.stdout.setEncoding("utf8");
  child.stdout.on("data", (chunk: string) => {
    output.write(chunk);
    if (options.capture) captured += chunk;
  });
  child.stderr.on("data", (chunk: Buffer) => output.write(chunk));
  let exitCode = 1;
  try {
    exitCode = await new Promise<number>((resolveExit, reject) => {
      child.once("error", reject);
      child.once("close", (code) => resolveExit(code ?? 1));
    });
  } finally {
    children.delete(child);
    output.end();
    await finished(output);
    const seconds = (performance.now() - begin) / 1000;
    results.push({ name, seconds, exitCode, log });
    console.log(
      `[${exitCode === 0 ? "PASS" : "FAIL"}] ${name}: ${seconds.toFixed(2)}s`,
    );
  }
  if (exitCode !== 0) throw new Error(`${name} exited ${exitCode}; see ${log}`);
  return captured;
}

async function prepare(
  name: string,
  command: string[],
  inputsReady = true,
  options: { cwd?: string; env?: NodeJS.ProcessEnv } = {},
): Promise<boolean> {
  if (!inputsReady) {
    console.log(`[BLOCKED] ${name}: prerequisite build failed`);
    return false;
  }
  try {
    await run(name, command, options);
    return true;
  } catch (error) {
    preparationFailures.push(error);
    return false;
  }
}

const workspace = [
  "--locked",
  "--workspace",
  "--exclude",
  "stravia-desktop",
  "--exclude",
  "stravia-vendor-capability-contract-fixture",
  "--exclude",
  "stravia-vendor-lifecycle-contract-fixture",
  "--exclude",
  "stravia-vendor-management-contract-fixture",
  "--exclude",
  "stravia-vendor-manual-contract-fixture",
  "--exclude",
  "stravia-vendor-net-1-0-compat-fixture",
  "--exclude",
  "stravia-vendor-state-contract-fixture",
  "--features",
  "stravia-server/test-harness",
];

async function runRustBinaries(
  binaries: RustBinary[],
  postgresUrls: string[],
): Promise<void> {
  const initdb = Bun.which("initdb");
  const pgBin = environment.STRAVIA_TEST_PG_BIN || (initdb && dirname(initdb));
  if (!pgBin)
    throw new Error("Set STRAVIA_TEST_PG_BIN to PostgreSQL 18 bin directory");
  const failures: unknown[] = [];
  let next = 0;
  await Promise.all(
    Array.from({ length: rustProcesses }, async (_, worker) => {
      const env = {
        DB_URL: postgresUrls[worker],
        STRAVIA_TEST_POSTGRES_URL: postgresUrls[worker],
        STRAVIA_TEST_PG18_URL: postgresUrls[worker],
        STRAVIA_TEST_PG_BIN: pgBin,
        STRAVIA_TEST_CACHE_DIR: join(repository, "target", "test-runtime-cache"),
      };
      while (next < binaries.length) {
        const binary = binaries[next++];
        const label = `rust-${basename(binary.executable, executableSuffix)}`;
        if (mode !== "--rust-ignored") {
          try {
            await run(
              label,
              [binary.executable, `--test-threads=${rustThreads}`],
              { env },
            );
          } catch (error) {
            failures.push(error);
          }
        }
        try {
          const listing = await run(
            `${label}-ignored-list`,
            [binary.executable, ...discoveryArgs],
            { capture: true, env: discoveryEnv },
          );
          const ignored = parseDiscovery(binary.name, listing);
          rustManifest.push({ name: binary.name, ignored });
          const args = localArgs(ignored, rustThreads);
          if (args) {
            await run(`${label}-local-ignored`, [binary.executable, ...args], { env });
          }
        } catch (error) {
          failures.push(error);
        }
      }
    }),
  );
  const ignored = rustManifest.flatMap((entry) => entry.ignored);
  const selected = ignored.filter((test) => test.local);
  console.log(
    `Rust ignored: ${selected.length} local, ${ignored.length - selected.length} gated`,
  );
  for (const required of localCapabilities) {
    if (!selected.some((test) => test.capability === required))
      failures.push(new Error(`No local Rust tests discovered for ${required}`));
  }
  if (failures.length > 0)
    throw new AggregateError(failures, "Rust test failures");
}

const python = [
  "uv",
  "run",
  "--locked",
  "--default-index",
  "https://pypi.org/simple",
  "--group",
  "test",
  "python",
];
const composeFile = join(temporaryDirectory, "postgres.compose.json");
const project = `stravia-test-${randomUUID().replaceAll("-", "").slice(0, 16)}`;
const compose = [
  "docker",
  "compose",
  "--project-name",
  project,
  "--file",
  composeFile,
];
let ownsCompose = false;
// Linux 用 /dev/stdin 给 initdb 传随机口令；Windows 保留 Compose 服务。
const localBin = process.platform === "linux" ? environment.STRAVIA_TEST_PG_BIN : undefined;
const data = join(temporaryDirectory, "pgdata");
let localStarted = false;

async function startLocalPostgres(bin: string, password: string) {
  const version = await run(
    "postgres-version",
    [join(bin, "postgres"), "--version"],
    { capture: true },
  );
  if (!/^postgres \(PostgreSQL\) 18\./.test(version))
    throw new Error("Expected PostgreSQL 18");
  const init = spawnSync(
    join(bin, "initdb"),
    [
      "-D",
      data,
      "-U",
      "stravia",
      "--auth=scram-sha-256",
      "--pwfile=/dev/stdin",
      "--encoding=UTF8",
      "--locale-provider=builtin",
      "--builtin-locale=C.UTF-8",
    ],
    { env: environment, input: `${password}\n`, encoding: "utf8" },
  );
  if (init.error) throw init.error;
  if (init.status !== 0) throw new Error(`initdb failed: ${init.stderr}`);
  const probe = createServer();
  await new Promise<void>((ok, fail) =>
    probe.once("error", fail).listen(0, "127.0.0.1", ok),
  );
  const address = probe.address();
  await new Promise<void>((ok, fail) =>
    probe.close((err) => (err ? fail(err) : ok())),
  );
  if (!address || typeof address === "string")
    throw new Error("Expected loopback TCP port");
  const options = `-h 127.0.0.1 -p ${address.port} -c unix_socket_directories= -c synchronous_commit=off -c max_connections=300 -c max_locks_per_transaction=256`;
  await run("postgres-local-start", [
    join(bin, "pg_ctl"),
    "-D",
    data,
    "-l",
    join(logDirectory, "postgres.log"),
    "-o",
    options,
    "-w",
    "start",
  ]);
  localStarted = true;
  return `127.0.0.1:${address.port}`;
}
let failure: unknown;

async function startCompose(password: string) {
  writeFileSync(
    composeFile,
    JSON.stringify({
      services: {
        postgres: {
          image: "postgres:18",
          pull_policy: "never",
          command: [
            "postgres",
            "-c",
            "synchronous_commit=off",
            "-c",
            "max_connections=300",
            "-c",
            "max_locks_per_transaction=256",
          ],
          environment: {
            POSTGRES_USER: "stravia",
            POSTGRES_PASSWORD: password,
            POSTGRES_DB: "stravia_test",
          },
          ports: ["127.0.0.1::5432"],
          healthcheck: {
            test: ["CMD", "pg_isready", "-h", "127.0.0.1", "-U", "stravia", "-d", "stravia_test"],
            interval: "1s",
            timeout: "3s",
            retries: 30,
          },
        },
      },
    }),
    { mode: 0o600 },
  );
  ownsCompose = true;
  // Compose 等待真实 PostgreSQL 健康；镜像预装，不连接既有服务。
  await run("postgres-start", [
    ...compose,
    "up",
    "--detach",
    "--wait",
    "--wait-timeout",
    "60",
  ]);
}

async function runMatrix() {
  if (process.platform !== "win32" && process.platform !== "linux")
    throw new Error(
      "The complete native desktop matrix currently requires Windows or Linux",
    );
  console.log(`Full matrix: ${logDirectory}`);
  console.log(
    `Workers: Rust ${rustProcesses} x ${rustThreads}, Python ${pythonWorkers}, Chromium ${browserWorkers}`,
  );
  const password = randomUUID().replaceAll("-", "");
  if (!localBin) await startCompose(password);
  const address = localBin
    ? await startLocalPostgres(localBin, password)
    : (
        await run("postgres-port", [...compose, "port", "postgres", "5432"], {
          capture: true,
        })
      ).trim();
  const port = /^127\.0\.0\.1:(\d+)$/.exec(address)?.[1];
  if (!port)
    throw new Error(
      "Isolated PostgreSQL did not expose exactly one localhost port",
    );
  const postgresUrl = `postgres://stravia:${password}@127.0.0.1:${port}/stravia_test`;
  environment.DB_URL = postgresUrl;
  environment.STRAVIA_TEST_POSTGRES_URL = postgresUrl;
  // SQLx 的 session advisory 迁移锁按数据库隔离，随机 schema 不能隔离并行 worker。
  const storagePostgresUrls: Record<string, string> = {};
  const adminPostgresUrls: Record<string, string> = {};
  const postgresDatabaseCommands: string[] = [];
  for (const worker of [
    "master",
    ...Array.from({ length: pythonWorkers }, (_, index) => `gw${index}`),
  ]) {
    const database = `stravia_storage_${worker}`;
    postgresDatabaseCommands.push(
      "-c",
      `CREATE DATABASE ${database} OWNER stravia`,
    );
    storagePostgresUrls[worker] =
      `postgres://stravia:${password}@127.0.0.1:${port}/${database}`;
    const adminDatabase = `stravia_admin_${worker}`;
    postgresDatabaseCommands.push(
      "-c",
      `CREATE DATABASE ${adminDatabase} OWNER stravia`,
    );
    adminPostgresUrls[worker] =
      `postgres://stravia:${password}@127.0.0.1:${port}/${adminDatabase}`;
  }
  const rustPostgresUrls = Array.from({ length: rustProcesses }, (_, index) => {
    const database = `stravia_rust_${index}`;
    postgresDatabaseCommands.push(
      "-c",
      `CREATE DATABASE ${database} OWNER stravia`,
    );
    return `postgres://stravia:${password}@127.0.0.1:${port}/${database}`;
  });
  // 每个 -c 独立提交 CREATE DATABASE；本机实例也只连接本轮生成的随机端口。
  const psql = localBin
    ? [join(localBin, "psql"), "-X", "-h", "127.0.0.1", "-p", port]
    : [...compose, "exec", "-T", "postgres", "psql"];
  await run(
    "postgres-test-databases",
    [
      ...psql,
      "-U",
      "stravia",
      "-d",
      localBin ? "postgres" : "stravia_test",
      "-v",
      "ON_ERROR_STOP=1",
      ...(localBin ? ["-c", "CREATE DATABASE stravia_test OWNER stravia"] : []),
      ...postgresDatabaseCommands,
    ],
    localBin ? { env: { PGPASSWORD: password } } : {},
  );

  if (mode === "--rust-ignored") {
    // 两个构建任务自行准备 Web 与 Vendor 依赖；CI 不重复跑默认单测及 E2E。
    for (const target of ["workspace", "desktop-tests"]) {
      await run(`rust-build-${target}`, [
        "task",
        "--color=false",
        `build:test:${target}`,
      ]);
    }
    return runRustBinaries(await loadRustBinaries(true, true), rustPostgresUrls);
  }

  // 所有构建与 freshness 检查均在总计时内；按无共享写入目录的依赖 DAG 并行准备，再并行运行隔离的产品面。
  const [pythonReady, { webReady, desktopWebReady }, { vendorsReady, fixturesReady }] =
    await Promise.all([
      prepare("python-dependencies", [
        "uv",
        "sync",
        "--locked",
        "--group",
        "test",
      ]),
      (async () => {
        // Paraglide 会清空并重写生成目录；WebUI 相关的构建与单元测试必须互相串行，且在 dev:server 之前完成。
        const webReady = await prepare("production-web-assets", [
          "task",
          "--color=false",
          "build:web",
        ]);
        const desktopWebReady = await prepare("desktop-web-assets", [
          "task",
          "--color=false",
          "build:web:desktop-e2e",
        ]);
        await prepare("web-unit", [
          "bun",
          "run",
          "--filter",
          "stravia-webui",
          "test:unit",
        ]);
        return { webReady, desktopWebReady };
      })(),
      (async () => {
        const vendorsReady = await prepare("vendor-base", [
          "task",
          "--color=false",
          "build:vendors",
        ]);
        const fixturesReady = await prepare(
          "vendor-fixtures",
          ["task", "--color=false", "build:vendor-fixtures"],
          vendorsReady,
        );
        return { vendorsReady, fixturesReady };
      })(),
    ]);
  // 同一 debug 目录按顺序构建与保存；另一道使用独立 profile 或 target。
  // Windows 仍串行，避免多组大型 Core rlib 同时 mmap 耗尽 commit limit。
  const lanes = process.platform === "win32" || cargoJobs < 4 ? 1 : 2;
  const build = (label: string, target: string, ready: boolean) =>
    prepare(label, ["task", "--color=false", `build:test:${target}`], ready, {
      env: {
        CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS || String(Math.floor(cargoJobs / lanes)),
      },
    });
  const debug = (async () => [
    await build("rust-build-tests", "workspace", webReady && fixturesReady),
    await build("desktop-unit-build", "desktop-tests", webReady && vendorsReady),
    await build("desktop-build", "desktop-native", desktopWebReady && vendorsReady),
  ] as const)();
  if (lanes === 1) await debug;
  const servicesReady = await build("release-server-and-harness", "services", webReady && vendorsReady);
  const releaseReady = await build("release-server", "release", webReady && vendorsReady);
  const developmentReady = await build("development-server-build", "development", webReady && vendorsReady);
  const [workspaceReady, desktopTestsReady, desktopReady] = await debug;
  const binaries = await loadRustBinaries(workspaceReady, desktopTestsReady);

  const serviceServer = join(
    repository,
    "target",
    "test-artifacts",
    "services",
    `stravia-server${executableSuffix}`,
  );
  environment.STRAVIA_STORAGE_HARNESS_BINARY = join(
    repository,
    "target",
    "test-artifacts",
    "services",
    `stravia-storage-test-harness${executableSuffix}`,
  );
  environment.STRAVIA_TOOLS_BINARY = join(
    repository,
    "target",
    "test-artifacts",
    "services",
    `stravia-tools${executableSuffix}`,
  );
  environment.STRAVIA_DESKTOP_E2E_BINARY = join(
    repository,
    "target",
    "test-artifacts",
    "desktop-native",
    `stravia-desktop${executableSuffix}`,
  );
  // 已编译的 Rust 测试不执行 Cargo/生成；可与隔离 feature graph 的真实 dev:server 并行。
  const rustOutcomes = Promise.allSettled(
    workspaceReady || desktopTestsReady
      ? [runRustBinaries(binaries, rustPostgresUrls)]
      : [],
  );
  // dev:server 完成后才启动 doctests 与 WebUI，避免 Cargo 与 Paraglide 生成过程争用。
  await prepare(
    "admin-development",
    [
      ...python,
      "-m",
      "pytest",
      "tests/e2e/admin/test_auth.py::test_development_task_accepts_vite_origin_without_bypassing_csrf",
      "-q",
    ],
    developmentReady && pythonReady,
    {
      env: { CARGO_TARGET_DIR: join(repository, "target", "test-development") },
    },
  );
  const remainingOutcomes = Promise.allSettled([
    ...(workspaceReady
      ? [run("rust-doctests", ["cargo", "test", ...workspace, "--doc"])]
      : []),
    ...(desktopTestsReady
      ? [
          run("desktop-doctests", [
            "cargo",
            "test",
            "--locked",
            "-p",
            "stravia-desktop",
            "--doc",
          ]),
        ]
      : []),
    ...(pythonReady && servicesReady
      ? [
          run(
            "proxy",
            [
              ...python,
              "-m",
              "pytest",
              "tests/e2e/proxy",
              "-q",
              "-m",
              "proxy",
              "--durations=20",
            ],
            {
              env: { STRAVIA_BINARY: serviceServer },
            },
          ),
          run(
            "storage",
            [
              ...python,
              "-m",
              "pytest",
              "tests/e2e/storage",
              "-q",
              "-n",
              String(pythonWorkers),
              "--dist",
              "loadgroup",
              "--durations=20",
            ],
            {
              env: {
                STRAVIA_BINARY: serviceServer,
                STRAVIA_RUN_NATIVE_STORAGE_TESTS: "0",
                STRAVIA_TEST_CACHE_DIR: join(
                  repository,
                  "target",
                  "test-runtime-cache",
                ),
                STRAVIA_STORAGE_TEST_POSTGRES_URLS:
                  JSON.stringify(storagePostgresUrls),
              },
            },
          ),
        ]
      : []),
    ...(pythonReady && servicesReady
      ? [
          run(
            "admin",
            [
              ...python,
              "-m",
              "pytest",
              "tests/e2e/admin",
              "-q",
              "-n",
              String(pythonWorkers),
              "--dist",
              "loadscope",
              "--durations=20",
              "--deselect",
              "tests/e2e/admin/test_auth.py::test_development_task_accepts_vite_origin_without_bypassing_csrf",
            ],
            {
              env: {
                STRAVIA_BINARY: serviceServer,
                STRAVIA_STORAGE_TEST_POSTGRES_URLS:
                  JSON.stringify(adminPostgresUrls),
              },
            },
          ),
        ]
      : []),
    ...(releaseReady && servicesReady
      ? [
          run(
            "web-chromium",
            [
              "bun",
              "run",
              "--filter",
              "stravia-webui",
              "test:e2e",
              "--workers",
              String(browserWorkers),
              "--retries",
              "0",
              "--reporter",
              "line",
            ],
            {
              env: {
                PLAYWRIGHT_USE_PREBUILT: "1",
                STRAVIA_BINARY: serviceServer,
              },
            },
          ),
        ]
      : []),
    ...(desktopReady
      ? [
          (async () => {
            const failures: unknown[] = [];
            for (const mode of ["", "legacy", "database"]) {
              try {
                await run(
                  mode ? `desktop-${mode}-recovery` : "desktop",
                  [
                    "bun",
                    "tests/common/run-desktop-e2e.ts",
                    "bun",
                    "run",
                    "test:e2e:desktop",
                  ],
                  {
                    env: { STRAVIA_DESKTOP_E2E_STARTUP_FAILURE: mode },
                  },
                );
              } catch (error) {
                failures.push(error);
              }
            }
            // 原生存储故障验收只依赖 WDIO 退出，不等待无关的 Rust/HTTP 套件。
            // 隔离实际进程，验证相关失败后监听及后续业务仍可用。
            if (pythonReady) {
              try {
                await run(
                  "desktop-storage-failures",
                  [
                    "bun",
                    "tests/common/run-desktop-e2e.ts",
                    ...python,
                    "-m",
                    "pytest",
                    "tests/e2e/storage/test_storage_failures.py",
                    "-k",
                    "desktop",
                    "-q",
                    "--durations=20",
                  ],
                  {
                    env: {
                      STRAVIA_RUN_NATIVE_STORAGE_TESTS: "1",
                      STRAVIA_BINARY: serviceServer,
                    },
                  },
                );
              } catch (error) {
                failures.push(error);
              }
            }
            if (failures.length > 0)
              throw new AggregateError(
                failures,
                "Native desktop test failures",
              );
          })(),
        ]
      : []),
    ...(pythonReady
      ? [
          run("updater-manifest", [
            ...python,
            ".github/scripts/test_generate_updater_manifest.py",
          ]),
        ]
      : []),
  ]);
  const outcomes = [...(await rustOutcomes), ...(await remainingOutcomes)];
  const failures = [
    ...preparationFailures,
    ...outcomes
      .filter(
        (result): result is PromiseRejectedResult =>
          result.status === "rejected",
      )
      .map((result) => result.reason),
  ];
  if (failures.length > 0)
    throw new AggregateError(
      failures,
      "Full matrix failed; inspect per-suite logs",
    );
}

async function loadRustBinaries(
  workspaceReady: boolean,
  desktopTestsReady: boolean,
) {
  const binaries: RustBinary[] = [];
  const seen = new Set<string>();
  for (const [mode, ready] of [
    ["workspace", workspaceReady],
    ["desktop-tests", desktopTestsReady],
  ] as const) {
    if (!ready) continue;
    const manifest = await Bun.file(
      join(repository, "target", "test-artifacts", mode, "manifest.json"),
    ).json();
    for (const artifact of manifest.artifacts) {
      if (seen.has(artifact.executable)) continue;
      seen.add(artifact.executable);
      binaries.push({ name: artifact.name, executable: artifact.executable });
    }
  }
  const priority: Record<string, number> = {
    stravia_core: 0,
    integration: 1,
  };
  return binaries.sort(
    (a, b) =>
      (priority[a.name] ?? 3) - (priority[b.name] ?? 3) ||
      a.name.localeCompare(b.name),
  );
}

process.once("SIGINT", onInterrupt);
process.once("SIGTERM", onTerminate);
try {
  await runMatrix();
} catch (error) {
  failure = error;
} finally {
  cleaning = true;
  try {
    // pg_ctl -w 超时也可能留下仍在启动的进程；停机失败时保留现场，绝不删除活动数据目录。
    if (localBin && (localStarted || existsSync(join(data, "postmaster.pid")))) {
      localStarted = true;
      await run("postgres-local-stop", [
        join(localBin, "pg_ctl"),
        "-D",
        data,
        "-m",
        "fast",
        "-w",
        "stop",
      ]);
      localStarted = false;
    }
  } catch (error) {
    failure = failure ? new AggregateError([failure, error]) : error;
  }
  try {
    if (ownsCompose)
      await run("postgres-cleanup", [
        ...compose,
        "down",
        "--volumes",
        "--remove-orphans",
        "--timeout",
        "10",
      ]);
  } catch (error) {
    failure = failure
      ? new AggregateError(
          [failure, error],
          "Tests and PostgreSQL cleanup failed",
        )
      : error;
  }
  try {
    if (localStarted)
      throw new Error(`Postgres may still be running in ${data}`);
    rmSync(temporaryDirectory, {
      recursive: true,
      force: true,
      maxRetries: 20,
      retryDelay: 250,
    });
  } catch (error) {
    failure = failure
      ? new AggregateError(
          [failure, error],
          "Tests and temporary-directory cleanup failed",
        )
      : error;
  }
  const seconds = (performance.now() - started) / 1000;
  writeFileSync(
    join(logDirectory, "summary.json"),
    JSON.stringify(
      {
        seconds,
        budgetSeconds: 300,
        passed: !interrupted && !failure && seconds <= 300,
        results,
        rustManifest,
      },
      null,
      2,
    ),
  );
  console.log(
    `TOTAL ${seconds.toFixed(2)}s / 300s (builds, tests, cleanup included)`,
  );
  if (seconds > 300)
    failure = failure
      ? new AggregateError([failure, new Error("Five-minute budget exceeded")])
      : new Error("Five-minute budget exceeded");
}
if (failure) {
  console.error(failure);
  process.exitCode = 1;
}
process.off("SIGINT", onInterrupt);
process.off("SIGTERM", onTerminate);
if (interrupted) {
  process.exitCode = interrupted === "SIGINT" ? 130 : 143;
  process.kill(process.pid, interrupted);
}
