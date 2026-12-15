/// <reference types="bun" />
// bun scripts/sync-model-labs.ts <models 仓库目录>。仅同步展示用的厂商标识，不导入价格、规格或路由。
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { modelLabKey } from '../src/lib/model-lab-key.js'

if (!process.argv[2]) throw new Error('Expected a local models repository path')
const root = resolve(process.argv[2])
const output = resolve(import.meta.dirname, '../src/assets/model-labs')
const canonical = new Map<string, string>()
const owners = new Map<string, string | null>()
function register(id: string, lab: string) {
  const key = modelLabKey(id)
  const previous = owners.get(key)
  // 在筛选有图标的厂商前排除歧义，不能因为只有一方提供 SVG 就误认归属。
  owners.set(key, previous === undefined || previous === lab ? lab : null)
}

for (const file of new Bun.Glob('models/**/*.toml').scanSync({ cwd: root })) {
  const id = file.slice('models/'.length, -'.toml'.length)
  const lab = id.split('/')[0]
  canonical.set(id, lab)
  register(id, lab)
}
if (!canonical.size) throw new Error('No canonical models found')

// 转发商的可调用 ID 可能不同。只有明确声明 base_model 的别名才算，不把转发商当作厂商。
for (const file of new Bun.Glob('providers/*/models/**/*.toml').scanSync({ cwd: root })) {
  const { base_model: base }: { base_model?: unknown } = Bun.TOML.parse(readFileSync(join(root, file), 'utf8'))
  const lab = typeof base === 'string' && canonical.get(base)
  if (lab) register(file.slice(0, -'.toml'.length), lab)
}

mkdirSync(output, { recursive: true })
const available = new Set<string>()
for (const lab of new Set(canonical.values())) {
  const logo = ['labs', 'providers'].map((dir) => join(root, dir, lab, 'logo.svg')).find(existsSync)
  if (!logo) continue
  copyFileSync(logo, join(output, `${lab}.svg`))
  available.add(lab)
}
const entries = [...owners.keys()].sort().flatMap((key) => {
  const lab = owners.get(key)
  return lab && available.has(lab) ? [[key, lab]] : []
})
copyFileSync(join(root, 'LICENSE'), join(output, 'LICENSE'))
writeFileSync(join(output, 'index.json'), JSON.stringify(Object.fromEntries(entries), null, 2) + '\n')
console.log(`Synced ${entries.length} model IDs and ${available.size} lab logos`)
