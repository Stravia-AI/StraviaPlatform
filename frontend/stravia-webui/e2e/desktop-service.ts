import { ChildProcess, execFile } from 'node:child_process'
import { subscribe, unsubscribe } from 'node:diagnostics_channel'
import { rmSync } from 'node:fs'
import { join } from 'node:path'
import { promisify } from 'node:util'

import TauriWorkerService, { launcher as TauriLauncher } from '@wdio/tauri-service'

export default TauriWorkerService

const MAX_STARTUP_STDERR_BYTES = 4096
const sidecarDiagnostic =
  /^\[pg-sidecar\] (?:initdb|postgres(?: --single)?|pg_ctl (?:status|stop)) exit=-?\d+ stderr=[A-Za-z]+$/
let startupStderr = ''

// 内嵌驱动由 WDIO launcher 启动，重启用例在另一个 worker 中运行。
// 只传递本次实际启动的 Desktop PID，不依赖 WDIO 私有进程表或按进程名查找。
// 同时缓存启动期 stderr 尾部，仅在 onPrepare 启动崩溃时输出，便于 CI 定位 code=101 等 panic。
function trackDesktop(message: unknown) {
  if (!message || typeof message !== 'object' || !('process' in message)) return
  const child = message.process
  if (!(child instanceof ChildProcess)) return
  child.once('spawn', () => {
    if (child.spawnfile === process.env.STRAVIA_DESKTOP_E2E_BINARY && child.pid) {
      process.env.STRAVIA_DESKTOP_E2E_PID = String(child.pid)
      startupStderr = ''
      let pending = ''
      child.stderr?.on('data', (chunk: Buffer | string) => {
        const text = typeof chunk === 'string' ? chunk : chunk.toString('utf8')
        startupStderr = (startupStderr + text).slice(-MAX_STARTUP_STDERR_BYTES)
        // 恢复窗口有正常的 WebDriver 会话，不会触发 onPrepare 的异常分支。
        // 只转发 sidecar 已分类的诊断行，不把原始 PostgreSQL 输出带到 CI。
        const lines = (pending + text).split(/\r?\n/)
        pending = (lines.pop() ?? '').slice(-MAX_STARTUP_STDERR_BYTES)
        for (const line of lines) {
          if (sidecarDiagnostic.test(line)) process.stderr.write(`${line}\n`)
        }
      })
    }
  })
}

// WDIO runs user onComplete hooks BEFORE launcher teardown. Directory cleanup
// belongs here, after the service has deleted sessions and stopped its drivers.
export class launcher extends TauriLauncher {
  override async onPrepare(...args: Parameters<TauriLauncher['onPrepare']>) {
    startupStderr = ''
    subscribe('child_process', trackDesktop)
    try {
      await super.onPrepare(...args)
    } catch (error) {
      const output = startupStderr.trim()
      if (output) {
        process.stderr.write(`[desktop-service] stravia-desktop stderr tail:\n${output}\n`)
      }
      throw error
    }
  }

  override async onComplete(...args: Parameters<TauriLauncher['onComplete']>) {
    unsubscribe('child_process', trackDesktop)
    await super.onComplete(...args)
    const runRoot = process.env.STRAVIA_DESKTOP_E2E_RUN_ROOT
    if (!runRoot) return

    if (process.platform === 'win32') {
      // A WebView child can outlive the native host. Match the complete private
      // profile argument, never executable names/prefixes belonging to the user.
      const script = String.raw`
$ErrorActionPreference = 'Stop'
$stage = 'enumerate'
$processId = 0
try {
  $webviewDir = $env:STRAVIA_CLEANUP_WEBVIEW_DIR
  if ([string]::IsNullOrWhiteSpace($webviewDir)) { throw 'Missing profile' }
  $owned = Get-CimInstance Win32_Process -Filter "Name = 'msedgewebview2.exe'" | Where-Object {
    if ([string]::IsNullOrWhiteSpace($_.CommandLine)) { return $false }
    $argument = [regex]::Match($_.CommandLine, '(?:^|\s)(?:"--user-data-dir=([^"]+)"|--user-data-dir=(?:"([^"]+)"|([^\s"]+)))(?=\s|$)')
    $directory = if ($argument.Groups[1].Success) { $argument.Groups[1].Value } elseif ($argument.Groups[2].Success) { $argument.Groups[2].Value } else { $argument.Groups[3].Value }
    $directory -eq $webviewDir -or $directory -eq ($webviewDir + '\EBWebView')
  }
  foreach ($entry in $owned) {
    $processId = $entry.ProcessId
    $child = $null
    try {
      $stage = 'open'
      $child = Get-Process -Id $processId
      if (!$child.Handle) { throw 'No process handle' }
      if ($child.HasExited) { continue }
      $stage = 'identity'
      if ($child.ProcessName -ne 'msedgewebview2' -or
          [Math]::Abs(($child.StartTime.ToUniversalTime() - $entry.CreationDate.ToUniversalTime()).TotalMilliseconds) -ge 1) {
        throw 'WebView PID changed'
      }
      $stage = 'kill'
      $child.Kill()
      $stage = 'wait'
      if (!$child.WaitForExit(5000)) { throw 'WebView exit timed out' }
    } catch {
      # 进程可能在枚举之后自行退出。只在确认 PID 已不存在时忽略失败。
      if (Get-CimInstance Win32_Process -Filter "ProcessId = $processId") { throw }
    } finally {
      if ($null -ne $child) { $child.Dispose() }
    }
  }
} catch {
  $failure = $_.Exception.GetBaseException()
  [Console]::Error.WriteLine("WebView cleanup: stage=$stage pid=$processId type=$($failure.GetType().Name) hresult=$($failure.HResult)")
  exit 1
}
# -Command 默认沿用最后一条命令的成功状态，即使进程已退出且错误已处理。
exit 0
`
      try {
        await promisify(execFile)('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', script], {
          windowsHide: true,
          env: { ...process.env, STRAVIA_CLEANUP_WEBVIEW_DIR: join(runRoot, 'webview') },
        })
      } catch (error) {
        const { stderr, code } = error as NodeJS.ErrnoException & { stderr?: string }
        const detail = stderr?.match(/^WebView cleanup: stage=\w+ pid=\d+ type=\w+ hresult=-?\d+$/m)?.[0]
        // eslint-disable-next-line preserve-caught-error -- 原始 execFile 错误包含脚本和未过滤的 stderr。
        throw new Error(detail ?? `WebView cleanup: PowerShell failed (exit=${code ?? 'unknown'})`)
      }
    }

    // An inherited root belongs to the caller, not this launcher.
    if (process.env.STRAVIA_DESKTOP_E2E_OWNS_RUN_ROOT !== '1') return
    for (let attempt = 1; ; attempt++) {
      try {
        rmSync(runRoot, { recursive: true, force: true })
        return
      } catch (error) {
        if (attempt >= 20) {
          throw new Error(`stravia-desktop-e2e: 无法清理临时目录 ${runRoot}`, { cause: error })
        }
        await new Promise<void>((resolve) => setTimeout(resolve, 250))
      }
    }
  }
}
