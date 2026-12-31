import { mkdir, copyFile, rename, rm, writeFile } from 'node:fs/promises'
import { availableParallelism } from 'node:os'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const fixtures = dirname(fileURLToPath(import.meta.url))
const root = resolve(fixtures, '../../../..')
const preparation = Bun.spawnSync(['task', 'prepare:crates'], {
  cwd: root,
  stdout: 'inherit',
  stderr: 'inherit',
})
if (preparation.exitCode !== 0) throw new Error('Failed to prepare patched Cargo crates')
const target = resolve(root, 'target/vendor-fixture-build')
const output = resolve(root, 'target/vendor-test-fixtures')
const fixturePackages = {
  'capability-contract': 'stravia-vendor-capability-contract-fixture',
  'lifecycle-contract': 'stravia-vendor-lifecycle-contract-fixture',
  'management-contract': 'stravia-vendor-management-contract-fixture',
  'manual-contract': 'stravia-vendor-manual-contract-fixture',
  'net-1.0-compat': 'stravia-vendor-net-1-0-compat-fixture',
  'state-contract': 'stravia-vendor-state-contract-fixture',
} as const
const bundled = (await Bun.file(resolve(root, 'target/vendor-plugins/manifest.json')).json()) as Array<{
  vendor_id: string
  version: string
}>
const baseVersion = bundled.find((plugin) => plugin.vendor_id === 'base')?.version
if (!baseVersion) throw new Error('Build the bundled base component before the lifecycle fixtures')
const lifecycle = [
  [
    'lifecycle-v1',
    'fixture.lifecycle',
    'fixture.lifecycle',
    'dedicated',
    '1.0.0',
    '1',
    '1',
    'Unverified fixture author',
    'fixture-lifecycle',
  ],
  [
    'lifecycle-v2',
    'fixture.lifecycle',
    'fixture.lifecycle',
    'dedicated',
    '2.0.0',
    '1',
    '1',
    'Unverified fixture author',
    'fixture-lifecycle',
  ],
  [
    'lifecycle-v3',
    'fixture.lifecycle',
    'fixture.lifecycle',
    'dedicated',
    '3.0.0',
    '2',
    '1',
    'Unverified fixture author',
    'fixture-lifecycle',
  ],
  [
    'lifecycle-other-v1',
    'fixture.lifecycle.other',
    'fixture.lifecycle.other',
    'dedicated',
    '1.0.0',
    '1',
    '1',
    'Unverified fixture author',
    'fixture-lifecycle',
  ],
  [
    'lifecycle-base-local',
    'base',
    'openai',
    'fallback',
    '999.0.0',
    '1',
    '1',
    'Stravia Builtin Team',
    'openai-compatible',
  ],
  [
    'lifecycle-base-older',
    'base',
    'openai',
    'fallback',
    '0.0.0',
    '1',
    '1',
    'Stravia Builtin Team',
    'openai-compatible',
  ],
  [
    'lifecycle-base-same',
    'base',
    'openai',
    'fallback',
    baseVersion,
    '1',
    '1',
    'Stravia Builtin Team',
    'openai-compatible',
  ],
  [
    'lifecycle-base-incompatible',
    'base',
    'openai',
    'fallback',
    '0.0.0',
    '2',
    '1',
    'Stravia Builtin Team',
    'openai-compatible',
  ],
] as const

const jobs: Array<(target: string) => Promise<void>> = []
const compiler = Bun.spawnSync([process.env.RUSTC ?? 'rustc', '-vV'], { cwd: root })
if (!compiler.success) throw new Error('Failed to identify fixture compiler')
const inputs = new Bun.CryptoHasher('sha256').update(compiler.stdout)
for (const key of Object.keys(process.env).sort()) {
  if (
    /^(RUSTC|RUSTUP_TOOLCHAIN|RUSTFLAGS|CARGO_BUILD_RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_PROFILE_|CARGO_TARGET_WASM32_|SOURCE_DATE_EPOCH|STRAVIA_FIXTURE_)/.test(
      key,
    )
  )
    inputs.update(JSON.stringify([key, process.env[key]]))
}
for (const pattern of [
  'Cargo.toml',
  'Cargo.lock',
  'rust-toolchain.toml',
  '.cargo/config.toml',
  'patches/*+*.patch',
  'backend/crates/stravia-vendor-sdk/Cargo.toml',
  'backend/crates/stravia-vendor-sdk/fixtures/build.ts',
  'backend/crates/stravia-vendor-sdk/{build-support,src,wit}/**/*',
  'backend/crates/stravia-protocol-contract/Cargo.toml',
  'backend/crates/stravia-protocol-contract/src/**/*',
]) {
  for (const path of [...new Bun.Glob(pattern).scanSync(root)].sort())
    inputs
      .update(path)
      .update('\0')
      .update(await Bun.file(resolve(root, path)).bytes())
}
const common = inputs.digest('hex')
const fingerprints = new Map<string, string>()
for (const directory of Object.keys(fixturePackages)) {
  const hash = new Bun.CryptoHasher('sha256').update(common)
  for (const path of [...new Bun.Glob(`${directory}/**/*`).scanSync(fixtures)].sort())
    hash
      .update(path)
      .update('\0')
      .update(await Bun.file(resolve(fixtures, path)).bytes())
  fingerprints.set(directory, hash.digest('hex'))
}

async function publish(destination: string, write: (pending: string) => Promise<void>) {
  const pending = `${destination}.${process.pid}.tmp`
  try {
    await write(pending)
    await rename(pending, destination)
  } finally {
    await rm(pending, { force: true })
  }
}

async function buildFixture(
  directory: keyof typeof fixturePackages,
  library: string,
  name: string,
  env: Record<string, string>,
) {
  const destination = resolve(output, `${name}.wasm`)
  const stamp = resolve(output, `${name}.sha256`)
  const key = JSON.stringify([fingerprints.get(directory), library, env])
  const digest = async () =>
    new Bun.CryptoHasher('sha256')
      .update(key)
      .update(await Bun.file(destination).bytes())
      .digest('hex')
  if (
    (await Bun.file(stamp).exists()) &&
    (await Bun.file(destination).exists()) &&
    (await Bun.file(stamp).text()) === (await digest())
  )
    return
  jobs.push(async (target) => {
    const child = Bun.spawn(
      [
        'cargo',
        'build',
        '--locked',
        '--profile',
        'wasm-test',
        '--jobs',
        String(Math.max(1, Math.floor(availableParallelism() / workers))),
        '--target',
        'wasm32-wasip2',
        '--target-dir',
        target,
        '--manifest-path',
        resolve(root, 'Cargo.toml'),
        '--package',
        fixturePackages[directory],
      ],
      {
        cwd: root,
        env: { ...process.env, ...env },
        stdout: 'inherit',
        stderr: 'inherit',
      },
    )
    if ((await child.exited) !== 0) throw new Error(`Failed to build ${name}`)
    await publish(destination, (pending) =>
      copyFile(resolve(target, `wasm32-wasip2/wasm-test/${library}.wasm`), pending),
    )
    await writeFile(stamp, await digest())
  })
}

await mkdir(output, { recursive: true })
await buildFixture('manual-contract', 'stravia_vendor_manual_contract_fixture', 'manual-entrypoints', {})
await buildFixture('net-1.0-compat', 'stravia_vendor_net_1_0_compat_fixture', 'net-1.0-compat', {})
await buildFixture('state-contract', 'stravia_vendor_state_contract_fixture', 'state-contract', {})
// 有效 Component 刻意缺少必需导出；descriptor 内 panic 是临时执行失败，不是 ABI 拒绝。
const incompatible = resolve(output, 'lifecycle-host-incompatible.wasm')
const bytes = Buffer.from([0, 97, 115, 109, 13, 0, 1, 0])
const existing = Bun.file(incompatible)
const changed = !(await existing.exists()) || !bytes.equals(await existing.bytes())
if (changed) await publish(incompatible, (pending) => writeFile(pending, bytes))
for (const [name, vendor, provider, kind, version, stateFormat, canonicalFormat, author, protocol] of lifecycle) {
  await buildFixture('lifecycle-contract', 'stravia_vendor_lifecycle_contract_fixture', name, {
    STRAVIA_FIXTURE_VENDOR_ID: vendor,
    STRAVIA_FIXTURE_PROVIDER_ID: provider,
    STRAVIA_FIXTURE_KIND: kind,
    STRAVIA_FIXTURE_VERSION: version,
    STRAVIA_FIXTURE_STATE_FORMAT: stateFormat,
    STRAVIA_FIXTURE_CANONICAL_FORMAT: canonicalFormat,
    STRAVIA_FIXTURE_AUTHOR: author,
    STRAVIA_FIXTURE_PROTOCOL: protocol,
    STRAVIA_FIXTURE_CREDENTIAL_KEY: 'apiKey',
  })
}
const capabilityProfiles = [
  'pure-search',
  'pure-image',
  'multi',
  'removed',
  'incompatible',
  'base-older',
  'dedicated-deepseek',
]
const exactOrigin = { scheme: 'https', host: 'api.example' }
const networkFixtures = [
  ['network-v1', '1.0.0', [exactOrigin]],
  ['network-same', '2.0.0', [{ ...exactOrigin, port: 443 }]],
  ['network-origin', '2.0.0', [exactOrigin, { scheme: 'https', host: 'extra.example' }]],
  ['network-port', '2.0.0', [{ ...exactOrigin, port: 8443 }]],
  ['network-scheme', '2.0.0', [{ scheme: 'http', host: 'api.example' }]],
  ['network-regex', '2.0.0', [{ scheme: 'https', host: { regex: '.*\\.example' } }]],
  ['network-pattern-v1', '1.0.0', [{ scheme: 'https', host: { regex: 'api\\.example' } }]],
  ['network-pattern-wider', '2.0.0', [{ scheme: 'https', host: { regex: '(?:api|extra)\\.example' } }]],
  ['network-pattern-change', '2.0.0', [{ scheme: 'https', host: { regex: '[a-z]+\\.example' } }]],
  ['network-field-v1', '1.0.0', [], ['auxUrl']],
  ['network-field-v2', '2.0.0', [], ['auxUrl', 'targetUrl']],
] as const
for (const [name, version, origins, fieldOrigins] of networkFixtures) {
  await buildFixture('lifecycle-contract', 'stravia_vendor_lifecycle_contract_fixture', name, {
    STRAVIA_FIXTURE_VENDOR_ID: 'fixture.lifecycle',
    STRAVIA_FIXTURE_PROVIDER_ID: 'fixture.lifecycle',
    STRAVIA_FIXTURE_KIND: 'dedicated',
    STRAVIA_FIXTURE_VERSION: version,
    STRAVIA_FIXTURE_STATE_FORMAT: '1',
    STRAVIA_FIXTURE_CANONICAL_FORMAT: '1',
    STRAVIA_FIXTURE_ORIGINS_JSON: JSON.stringify(origins),
    STRAVIA_FIXTURE_FIELD_ORIGINS_JSON: JSON.stringify(fieldOrigins ?? ['auxUrl']),
  })
}
for (const profile of capabilityProfiles) {
  await buildFixture('capability-contract', 'stravia_vendor_capability_contract_fixture', `capability-${profile}`, {
    STRAVIA_CAPABILITY_PROFILE: profile,
  })
}
const managementProfiles = ['v1', 'v2', 'v3', 'other', 'core-test']
for (const profile of managementProfiles) {
  await buildFixture('management-contract', 'stravia_vendor_management_contract_fixture', `management-${profile}`, {
    STRAVIA_FIXTURE_PROFILE: profile,
  })
}
// 同一 package 的不同环境变体会覆盖同名 wasm，每道独占一个 Cargo target。
const workers = Math.min(4, availableParallelism(), jobs.length)
await Promise.all(
  Array.from({ length: workers }, async (_, lane) => {
    const directory = resolve(target, `lane-${lane}`)
    for (let i = lane; i < jobs.length; i += workers) await jobs[i](directory)
  }),
)
console.log(
  `Built ${jobs.length + Number(changed)} of ${4 + lifecycle.length + networkFixtures.length + capabilityProfiles.length + managementProfiles.length} real test components in ${output}`,
)
