import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import {
  createWriteStream,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { availableParallelism, tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { finished } from "node:stream/promises";

const started = performance.now();
const repository = resolve(import.meta.dir, "../..");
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
  CARGO_BUILD_JOBS: "4",
  RAYON_NUM_THREADS: String(Math.max(1, Math.min(4, Math.floor(cpuCount / 8)))),
};
// 聚合入口只使用它自己创建的数据库，不继承可能指向非测试环境的连接。
delete environment.DB_URL;
delete environment.DATABASE_URL;
delete environment.STRAVIA_TEST_POSTGRES_URL;
delete environment.STRAVIA_STORAGE_TEST_POSTGRES_URLS;
delete environment.STRAVIA_TEST_REDIS_URL;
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
  localIgnored: string[];
  externallyGated: string[];
}
const results: Result[] = [];
const rustManifest: RustManifest[] = [];
const preparationFailures: unknown[] = [];

async function run(
  name: string,
  command: string[],
  options: { cwd?: string; env?: NodeJS.ProcessEnv; capture?: boolean } = {},
): Promise<string> {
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
const localIgnored: Record<string, true> = {
  "admin_routes::projects_tests::postgres_cli_history_requires_current_observation_body_access": true,
  "agent::artifact::tests::postgres_download_lifecycle_survives_reconstruction": true,
  "compaction::retention_tests::postgres_retention_contracts": true,
  "plugin::store::atomic_journal_tests::postgres_journal_persistence": true,
  "plugin::store::atomic_state_tests::postgres_atomic_operations_do_not_serialize_on_unrelated_provider": true,
  "interaction_observation::snapshot_tests::postgres_credential_discoveries_match_persisted_contract": true,
  "provider_model_history::postgres_admin_history_preserves_batches_and_retention": true,
  "route_output_modality::postgres_upgrade_defaults_unconfigured_routes_to_text_and_preserves_identity": true,
  postgres_write_leases_preserve_database_lock_concurrency: true,
  postgres_queries_transactions_and_database_errors_keep_their_results: true,
  paid_model_passes_through_without_injection: true,
  required_choice_with_complete_tools_does_not_trigger_native_400: true,
  separate_component_stores_derive_session_without_private_state: true,
  client_named_tool_overrides_placeholder: true,
  discovery_lists_only_free_models: true,
  device_flow_mints_once_and_keeps_account_token_out_of_inference: true,
  pending_slowdown_denial_expiry_and_entitlement_are_explicit_and_redacted: true,
  manual_key_is_rejected_and_discovery_does_not_claim_unknown_model_capabilities: true,
  responses_stream_preserves_tools_results_and_real_encrypted_reasoning: true,
  invalid_origins_credentials_refresh_and_upstream_errors_never_fallback: true,
  failed_response_stream_remains_a_terminal_failure: true,
  locally_expired_device_code_never_polls_or_onboards: true,
  meta_projection_omits_foreign_controls_and_keeps_supported_native_values: true,
  model_gates_and_continuation_do_not_invent_capabilities_or_mix_replay_modes: true,
  streaming_function_arguments_and_terminal_usage_reach_the_consumer: true,
  device_pending_approval_profile_and_expiry: true,
  device_denied_expired_and_unverified_org_membership: true,
  signed_in_catalog_and_organization_balance: true,
  route_alias_uses_the_target_model_and_requires_sign_in: true,
  billing_and_midstream_failure_never_complete_successfully: true,
  authorization_code_exchange_fills_identity_from_bootstrap: true,
  inference_is_sent_in_claude_code_shape_and_tool_names_round_trip: true,
  always_on_default_summary_preserves_explicit_omission_and_effort: true,
  responses_tail_prefill_is_dropped_without_losing_completed_tool_history: true,
  responses_auto_truncation_sends_complete_tool_continuation_history: true,
  declared_future_native_effort_survives_claude_code_normalization: true,
  scoped_ids_survive_reload_without_reusing_http_request_ids: true,
  oauth_and_inference_enforce_native_wire_at_real_http_boundary: true,
  native_images_preserve_selected_model_and_references_at_real_http_boundary: true,
  boolean_tool_schemas_preserve_constraints_at_real_http_boundary: true,
  no_code_continuation_error_requires_requested_id_before_response_created: true,
  affinity_and_account_headers_follow_actual_codex_frames: true,
  large_reasoning_signature_completes: true,
  http_sse_without_content_type_emits_before_eof: true,
  http_sse_with_content_type_emits_before_eof: true,
  http_reasoning_ignores_unsupported_logprobs: true,
  websocket_ignores_chat_logprobs_without_disabling_reasoning: true,
  http_nonstream_client_uses_native_stream: true,
  http_malformed_and_truncated_sse_fail: true,
  http_non_success_json_keeps_status: true,
  http_compaction_uses_the_trigger_stream_and_preserves_error: true,
  real_base_executes_with_stable_wasi_patches_and_mixed_imports: true,
  "runtime::compilation_cache_tests::in_memory_compilation_reuses_live_components_and_recompiles_after_release": true,
  "runtime::residency_tests::idle_plugin_is_released_and_restored_from_the_persistent_cache": true,
  "runtime::residency_tests::leased_plugin_is_kept_and_its_idle_period_restarts_when_returned": true,
  "runtime::residency_tests::concurrent_first_use_restores_once": true,
  "runtime::residency_tests::a_source_cannot_swap_in_different_code_for_an_admitted_plugin": true,
  "runtime::residency_tests::plugins_without_a_persistent_cache_stay_resident": true,
  "runtime::residency_tests::admitted_plugin_is_restored_without_loading_and_verified_on_first_use": true,
  "runtime::residency_tests::missing_foreign_or_unusable_records_do_not_restore": true,
  "runtime::residency_tests::a_record_that_disagrees_with_the_component_fails_first_use_and_is_dropped": true,
  "runtime_cache::tests::redis_expiry_eviction_remove_budget_and_namespace": true,
};

async function runRustBinaries(
  binaries: RustBinary[],
  requireLocalIgnored: boolean,
  postgresUrls: string[],
): Promise<void> {
  const failures: unknown[] = [];
  let next = 0;
  await Promise.all(
    Array.from({ length: rustProcesses }, async (_, worker) => {
      const env = {
        DB_URL: postgresUrls[worker],
        STRAVIA_TEST_POSTGRES_URL: postgresUrls[worker],
        STRAVIA_TEST_CACHE_DIR: join(repository, "target", "test-runtime-cache"),
      };
      while (next < binaries.length) {
        const binary = binaries[next++];
        const label = `rust-${basename(binary.executable, executableSuffix)}`;
        try {
          await run(
            label,
            [binary.executable, `--test-threads=${rustThreads}`],
            { env },
          );
        } catch (error) {
          failures.push(error);
        }
        try {
          const listing = await run(
            `${label}-ignored-list`,
            [binary.executable, "--list", "--ignored"],
            {
              capture: true,
            },
          );
          const ignored = listing
            .split(/\r?\n/)
            .filter((line) => line.endsWith(": test"))
            .map((line) => line.slice(0, -6));
          const selected = ignored.filter((name) =>
            Object.hasOwn(localIgnored, name),
          );
          rustManifest.push({
            name: binary.name,
            localIgnored: selected,
            externallyGated: ignored.filter(
              (name) => !Object.hasOwn(localIgnored, name),
            ),
          });
          if (selected.length > 0) {
            await run(
              `${label}-local-ignored`,
              [
                binary.executable,
                "--ignored",
                "--exact",
                `--test-threads=${rustThreads}`,
                ...selected,
              ],
              { env },
            );
          }
        } catch (error) {
          failures.push(error);
        }
      }
    }),
  );
  const selected = new Set(rustManifest.flatMap((entry) => entry.localIgnored));
  const missing = Object.keys(localIgnored).filter(
    (name) => !selected.has(name),
  );
  if (requireLocalIgnored && missing.length > 0)
    failures.push(
      new Error(`Missing local Rust scenarios: ${missing.join(", ")}`),
    );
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
let ownsPostgres = false;
let failure: unknown;

try {
  if (process.platform !== "win32" && process.platform !== "linux")
    throw new Error(
      "The complete native desktop matrix currently requires Windows or Linux",
    );
  console.log(`Full matrix: ${logDirectory}`);
  console.log(
    `Workers: Rust ${rustProcesses} x ${rustThreads}, Python ${pythonWorkers}, Chromium ${browserWorkers}`,
  );
  const password = randomUUID().replaceAll("-", "");
  writeFileSync(
    composeFile,
    JSON.stringify({
      services: {
        postgres: {
          image: "postgres:16",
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
            test: [
              "CMD",
              "pg_isready",
              "-h",
              "127.0.0.1",
              "-U",
              "stravia",
              "-d",
              "stravia_test",
            ],
            interval: "1s",
            timeout: "3s",
            retries: 30,
          },
        },
        redis: {
          image: "redis:8-alpine",
          pull_policy: "never",
          command: [
            "redis-server",
            "--save",
            "",
            "--appendonly",
            "no",
            "--maxmemory",
            "128mb",
            "--maxmemory-policy",
            "noeviction",
          ],
          ports: ["127.0.0.1::6379"],
          healthcheck: {
            test: ["CMD", "redis-cli", "ping"],
            interval: "1s",
            timeout: "3s",
            retries: 30,
          },
        },
      },
    }),
    { mode: 0o600 },
  );
  ownsPostgres = true;
  // Compose 等待真实 PostgreSQL/Redis 健康；镜像预装，不连接既有服务。
  await run("postgres-start", [
    ...compose,
    "up",
    "--detach",
    "--wait",
    "--wait-timeout",
    "60",
  ]);
  const address = (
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
  const redisAddress = (
    await run("redis-port", [...compose, "port", "redis", "6379"], {
      capture: true,
    })
  ).trim();
  const redisPort = /^127\.0\.0\.1:(\d+)$/.exec(redisAddress)?.[1];
  if (!redisPort)
    throw new Error("Isolated Redis did not expose exactly one localhost port");
  environment.STRAVIA_TEST_REDIS_URL = `redis://127.0.0.1:${redisPort}/0`;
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
  // 只向本次新建的私有容器发无密码 SQL；每个 -c 独立提交 CREATE DATABASE。
  await run("postgres-test-databases", [
    ...compose,
    "exec",
    "-T",
    "postgres",
    "psql",
    "-U",
    "stravia",
    "-d",
    "stravia_test",
    "-v",
    "ON_ERROR_STOP=1",
    ...postgresDatabaseCommands,
  ]);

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
  const workspaceReady = await prepare(
    "rust-build-tests",
    ["task", "--color=false", "build:test:workspace"],
    webReady && fixturesReady,
  );
  const desktopTestsReady = await prepare(
    "desktop-unit-build",
    ["task", "--color=false", "build:test:desktop-tests"],
    webReady && vendorsReady,
  );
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
  binaries.sort(
    (a, b) =>
      (priority[a.name] ?? 3) - (priority[b.name] ?? 3) ||
      a.name.localeCompare(b.name),
  );
  const servicesReady = await prepare(
    "release-server-and-harness",
    ["task", "--color=false", "build:test:services"],
    webReady && vendorsReady,
  );
  const releaseReady = await prepare(
    "release-server",
    ["task", "--color=false", "build:test:release"],
    webReady && vendorsReady,
  );
  const desktopReady = await prepare(
    "desktop-build",
    ["task", "--color=false", "build:test:desktop-native"],
    desktopWebReady && vendorsReady,
  );
  const developmentReady = await prepare(
    "development-server-build",
    ["task", "--color=false", "build:test:development"],
    webReady && vendorsReady,
  );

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
    binaries.length > 0
      ? [runRustBinaries(binaries, workspaceReady, rustPostgresUrls)]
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
} catch (error) {
  failure = error;
} finally {
  try {
    if (ownsPostgres)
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
        passed: !failure && seconds <= 300,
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
