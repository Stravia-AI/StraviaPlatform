// 新测试直接声明 #[ignore = "pg18"] 等能力。旧理由只做精确映射，
// 不按测试名或关键词猜测：live upstream 也可能要求 build:vendors:all。
const reasons = {
  pg18: [
    "PG 18",
    "requires PG 18",
    "requires PG 18 and isolated STRAVIA_TEST_POSTGRES_URL",
    "requires private PostgreSQL 18 cluster",
    "requires private PostgreSQL 18 cluster with capacity for 800 days",
    "requires isolated PG18",
    "requires isolated PostgreSQL 18",
    "requires STRAVIA_TEST_PG_BIN (PG18), creates 1800 partitions",
    "synthetic throughput; requires STRAVIA_TEST_PG_BIN",
    "isolated PG18 binaries",
    "requires local PG 18 binaries",
    "requires local PG 18 binary (STRAVIA_TEST_PG_BIN / PATH) or STRAVIA_TEST_PG18_URL",
    "requires STRAVIA_TEST_PG18_URL pointing to an isolated PG 18 instance",
    "requires STRAVIA_TEST_PG_BIN",
    "requires STRAVIA_TEST_PG_BIN (PG 18)",
    "requires STRAVIA_TEST_PG_BIN (PG 18) and sparse files",
    "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18",
    "requires STRAVIA_TEST_PG_BIN with PostgreSQL 18 and psql",
  ],
  postgres: [
    "requires an isolated PostgreSQL database",
    "requires DATABASE_URL pointing at PostgreSQL",
    "requires DB_URL pointing to an isolated PostgreSQL test server",
    "requires isolated STRAVIA_TEST_POSTGRES_URL",
    "requires STRAVIA_TEST_POSTGRES_URL",
    "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test database",
    "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test PostgreSQL",
  ],
  "vendor-wasm": [
    "requires task build:vendors:all",
    "requires `task build:vendors:all`",
    "requires a built Kiro component; run task build:vendors:all",
    "requires built base component",
    "requires selected Codex Wasm",
    "opt-in: first build the real target/vendor-plugins base component",
  ],
  "external-secret": [
    "explicit live vendor alignment only",
    "explicit response code map probe",
    "live upstream call; requires network and task build:vendors:all",
    "live upstream test; requires DEEPSEEK_API_KEY",
    "requires an explicitly configured isolated S3-compatible bucket",
  ],
  "external-assets": [
    "requires a local lmfpd-data package",
    "requires STRAVIA_TEST_WORKER_BIN and STRAVIA_LLAMA_ASSETS",
    "requires STRAVIA_TEST_WORKER_BIN and STRAVIA_TEST_LLAMA_ARCHIVE",
  ],
  "manual-benchmark": [
    "dev microbenchmark",
    "requires built base component and STRAVIA_WASM_PHASE_STATS=1; run in isolation",
    "manual PG18 durable settlement throughput benchmark; seeds one million rows",
    "explicit large-DB benchmark for 0072 worker_foundation",
  ],
  "windows-only": ["requires Windows STRAVIA_TEST_PG_BIN with PostgreSQL 18"],
  "pg16-matrix": [
    "isolated PG16 and PG18 binaries",
    "PG16 + PG18 default configuration",
    "PG16 + PG18 desktop configuration",
  ],
};

type Capability = keyof typeof reasons;
const capabilities = new Map<string, Capability>();
for (const key of Object.keys(reasons) as Capability[]) {
  for (const reason of [key, ...reasons[key]]) {
    if (capabilities.has(reason))
      throw new Error(`Duplicate reason: ${reason}`);
    capabilities.set(reason, key);
  }
}

export const localCapabilities: readonly Capability[] = [
  "pg18",
  "postgres",
  "vendor-wasm",
];

export function classify(
  name: string,
  reason: string,
  platform = process.platform,
  hasPg16 = Boolean(process.env.STRAVIA_TEST_PG16_BIN),
) {
  const capability = capabilities.get(reason);
  if (!capability)
    throw new Error(
      `Unknown #[ignore] reason for ${name}: ${reason ?? "<missing>"}`,
    );
  const local =
    localCapabilities.includes(capability) ||
    (capability === "windows-only" && platform === "win32") ||
    (capability === "pg16-matrix" && hasPg16);
  return { name, capability, local };
}

// --ignored 过滤后 libtest 将 ignore 置为 false，但仍保留 ignore_message。
// 仅在已编译的测试二进制列举时打开 JSON，不影响 Cargo、编译或测试执行。
export const discoveryArgs = [
  "--list",
  "--ignored",
  "-Zunstable-options",
  "--format=json",
];
export const discoveryEnv = { RUSTC_BOOTSTRAP: "1" };

export function parseDiscovery(binary: string, output: string) {
  const events = output
    .trim()
    .split(/\r?\n/)
    .map((line) => JSON.parse(line));
  const tests = events.filter(
    (event) => event.type === "test" && event.event === "discovered",
  );
  const end = events.at(-1);
  if (
    end.type !== "suite" ||
    end.event !== "completed" ||
    end.tests !== tests.length
  )
    throw new Error(`Incomplete libtest discovery for ${binary}`);
  return tests.map(({ name, ignore_message }) => {
    if (typeof name !== "string" || !name || name.startsWith("-"))
      throw new Error(`Invalid libtest name in ${binary}`);
    return classify(name, ignore_message);
  });
}

export function localArgs(
  ignored: ReturnType<typeof parseDiscovery>,
  threads: number,
) {
  const selected = ignored
    .filter((test) => test.local)
    .map((test) => test.name);
  // --ignored 不带筛选会执行所有外部测试。
  return selected.length
    ? ["--ignored", "--exact", `--test-threads=${threads}`, ...selected]
    : null;
}

// 轻量预检也覆盖非当前平台。只统计属性（宏模板计一次），实际选择以 libtest 展开结果为准。
export async function auditWorkspace(
  root: string,
  onPg18?: (path: string, name: string) => void,
) {
  const counts = new Map<Capability, number>();
  let local = 0;
  let total = 0;
  for await (const path of new Bun.Glob("backend/**/*.rs").scan(root)) {
    const source = await Bun.file(`${root}/${path}`).text();
    for (const match of source.matchAll(/^[ \t]*#\[ignore\b(.*)$/gm)) {
      const reason = /^\s*=\s*"([^"]+)"\s*\]/.exec(match[1])?.[1];
      const { capability, local: selected } = classify(path, reason ?? "");
      if (reason === "pg18" && onPg18) {
        const following = source.slice(match.index + match[0].length);
        const name = /^\s*(?:async\s+)?fn\s+(\w+)\s*\(/.exec(following)?.[1];
        if (!name) throw new Error(`Cannot identify pg18 test in ${path}`);
        onPg18(path, name);
      }
      counts.set(capability, (counts.get(capability) ?? 0) + 1);
      total++;
      if (selected) local++;
    }
  }
  if (!total) throw new Error("No Rust ignore declarations found");
  return {
    total,
    local,
    gated: total - local,
    counts: Object.fromEntries(counts),
  };
}
