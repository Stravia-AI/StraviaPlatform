import { spawnSync } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { basename, join } from 'node:path'

const [command, ...args] = process.argv.slice(2)
if (!command) throw new Error('Usage: bun tests/common/run-in-tempdir.ts <command> [args...]')

for (const wrapper of [process.env.RUSTC_WRAPPER, process.env.RUSTC_WORKSPACE_WRAPPER]) {
  if (wrapper && /^sccache(?:\.exe)?$/i.test(basename(wrapper))) {
    // 在切到临时 TMPDIR 前先用父进程持久环境预启动 sccache 守护进程，
    // 避免其继承即将被清理的 stravia-test-* 临时目录导致后续编译 ENOENT。
    spawnSync(wrapper, ['--start-server'], { env: process.env, stdio: 'ignore' })
    break
  }
}

const directory = mkdtempSync(join(tmpdir(), 'stravia-test-'))
let exitCode = 1
try {
  const result = spawnSync(command, args, {
    env: { ...process.env, TMP: directory, TEMP: directory, TMPDIR: directory },
    stdio: 'inherit',
  })
  if (result.error) throw result.error
  exitCode = result.status ?? 1
} finally {
  // 测试进程退出后，SQLite/WebView2 句柄不再阻止 Windows 删除整次运行的文件。
  rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 })
}
process.exitCode = exitCode
