import { describe, expect, it } from 'bun:test'

import type { ComponentPreflightResult } from '../src/lib/types/worker.js'
import { formatComponentJobMessage } from '../src/lib/worker-models-workspace.js'
import {
  buildPreflightReportSummary,
  formatRawPreflightDiagnostics,
  humanizeRawByteMentions,
  resolveWorkerComponentPresentation,
  tokenizePreflightText,
} from '../src/lib/worker-preflight.js'

const GIB = 1024 * 1024 * 1024

describe('humanizeRawByteMentions', () => {
  it('replaces large raw byte strings with formatted units while preserving short numbers', () => {
    const raw = 'Available disk 214748364800 bytes satisfies 2x required headroom (4294967296 bytes)'
    const formatted = humanizeRawByteMentions(raw, 'en-US')
    expect(formatted).not.toContain('214748364800')
    expect(formatted).not.toContain('4294967296')
    expect(formatted).toContain('200')
    expect(formatted).toContain('4')
  })
})

describe('buildPreflightReportSummary', () => {
  it('formats passing checks cleanly in zh-CN without raw byte numbers or English code jargon', () => {
    const preflight: ComponentPreflightResult = {
      request_id: 'req-1',
      component_id: 'engine-audio',
      passed: true,
      os: 'linux',
      arch: 'x86_64',
      available_disk_bytes: 200 * GIB,
      detected_backends: ['cuda', 'cpu'],
      recommended_variant: 'cuda',
      checks: [
        {
          code: 'os_arch',
          severity: 'ok',
          message: 'Host platform linux/x86_64 supports component `engine-audio`',
          remediation: null,
        },
        {
          code: 'accelerator_backends',
          severity: 'ok',
          message: 'Detected backends: [cuda, cpu]; recommended variant `cuda`',
          remediation: null,
        },
        {
          code: 'disk_space',
          severity: 'ok',
          message: `Available disk ${200 * GIB} bytes satisfies 2x required headroom (${4 * GIB} bytes)`,
          remediation: null,
        },
      ],
    }

    const report = buildPreflightReportSummary(preflight, 'zh-CN')
    expect(report.passed).toBe(true)
    expect(report.okCount).toBe(3)
    expect(report.warningCount).toBe(0)
    expect(report.errorCount).toBe(0)
    expect(report.headline).toContain('通过')
    expect(report.recommendedVariantLabel).toBe('CUDA')

    const disk = report.checks.find((c) => c.technicalCode === 'disk_space')
    expect(disk?.title).toBe('可用磁盘空间')
    expect(disk?.summary).not.toContain('bytes')
    expect(disk?.summary).toContain('200')
    expect(disk?.summary).toContain('4')
    expect(disk?.rawMessage).toContain('bytes')
  })

  it('sorts blocking errors before warnings and passed items and computes shortfall remediation', () => {
    const preflight: ComponentPreflightResult = {
      request_id: 'req-2',
      component_id: 'engine-audio',
      passed: false,
      os: 'linux',
      arch: 'x86_64',
      available_disk_bytes: 1 * GIB,
      detected_backends: ['cpu'],
      recommended_variant: 'cpu',
      checks: [
        {
          code: 'os_arch',
          severity: 'ok',
          message: 'Host platform linux/x86_64 supports component `engine-audio`',
          remediation: null,
        },
        {
          code: 'audio_abi_health',
          severity: 'warning',
          message: 'Currently active engine-audio failed ABI probe: symbol mismatch',
          remediation: 'Upgrade or re-import a compatible `engine-audio` package matching the Worker ABI.',
        },
        {
          code: 'disk_space',
          severity: 'error',
          message: `Insufficient disk space: ${1 * GIB} bytes free, need >= ${4 * GIB} bytes (2x ${2 * GIB} bytes)`,
          remediation: `Free at least ${3 * GIB} bytes under runtime_root or run \`stravia-worker model gc\`.`,
        },
      ],
    }

    const report = buildPreflightReportSummary(preflight, 'zh-CN')
    expect(report.passed).toBe(false)
    expect(report.errorCount).toBe(1)
    expect(report.warningCount).toBe(1)
    expect(report.okCount).toBe(1)
    expect(report.checks.map((c) => c.severity)).toEqual(['error', 'warning', 'ok'])

    const disk = report.checks[0]
    expect(disk.technicalCode).toBe('disk_space')
    expect(disk.summary).toContain('空间不足')
    expect(disk.summary).toContain('3')
    expect(disk.remediation).toContain('3')
    expect(disk.remediation).not.toContain('bytes')

    const abi = report.checks[1]
    expect(abi.technicalCode).toBe('audio_abi_health')
    expect(abi.remediation).toContain('升级')
  })

  it('localizes audio_runtime_deps warnings and platform-specific remediation in zh-CN', () => {
    const preflight: ComponentPreflightResult = {
      request_id: 'req-audio-deps',
      component_id: 'engine-audio',
      passed: true,
      os: 'linux',
      arch: 'x86_64',
      available_disk_bytes: 500 * GIB,
      detected_backends: ['cuda', 'cpu'],
      recommended_variant: 'cuda',
      checks: [
        {
          code: 'audio_runtime_deps',
          severity: 'warning',
          message:
            'Host is missing native runtime libraries [libgomp.so.1, libvulkan.so.1]; if the downloaded `engine-audio` archive does not bundle them, activation will fail',
          remediation:
            'Missing GNU OpenMP runtime (`libgomp.so.1`, not bundled in this audio.cpp archive). On NixOS, enable `programs.nix-ld` with `pkgs.stdenv.cc.cc.lib` or add `${pkgs.stdenv.cc.cc.lib}/lib` to `LD_LIBRARY_PATH`. Missing Vulkan loader (`libvulkan.so.1`). On NixOS, ensure `hardware.graphics` is enabled (`/run/opengl-driver/lib`) and `${pkgs.vulkan-loader}/lib` is in `LD_LIBRARY_PATH`, or switch `engine-audio` to the `cpu` variant.',
        },
      ],
    }

    const report = buildPreflightReportSummary(preflight, 'zh-CN')
    expect(report.passed).toBe(true)
    expect(report.warningCount).toBe(1)
    const dep = report.checks[0]
    expect(dep.title).toBe('语音引擎系统运行库')
    expect(dep.summary).toContain('libgomp.so.1、libvulkan.so.1')
    expect(dep.summary).toContain('当前系统缺少所需运行库')
    expect(dep.remediation).toContain('NixOS')
    expect(dep.remediation).toContain('programs.nix-ld')
    expect(dep.remediation).toContain('hardware.graphics')
    expect(dep.remediation).toContain('缺少 Vulkan 运行库')

    const debianPreflight: ComponentPreflightResult = {
      ...preflight,
      checks: [
        {
          code: 'audio_runtime_deps',
          severity: 'warning',
          message:
            'Host is missing native runtime libraries [libgomp.so.1]; if the downloaded `engine-audio` archive does not bundle them, activation will fail',
          remediation:
            'Missing GNU OpenMP runtime (`libgomp.so.1`, not bundled in this audio.cpp archive). Install it with: `sudo apt-get update && sudo apt-get install -y libgomp1`.',
        },
      ],
    }
    const debReport = buildPreflightReportSummary(debianPreflight, 'zh-CN')
    expect(debReport.checks[0].remediation).toContain('sudo apt-get update && sudo apt-get install -y libgomp1')
    expect(debReport.checks[0].remediation).toContain('运行 sudo apt-get update')
    expect(debReport.checks[0].remediationCommand).toBe('sudo apt-get update && sudo apt-get install -y libgomp1')
    expect(dep.remediationSteps).toHaveLength(2)
    expect(dep.remediationCommand).toBeNull()
  })
})

describe('tokenizePreflightText & formatRawPreflightDiagnostics', () => {
  it('highlights libraries, NixOS options, paths, env vars, and commands as inline code tokens', () => {
    const nixText =
      '缺少 Vulkan 运行库（libvulkan.so.1）：在 NixOS 中启用 hardware.graphics（/run/opengl-driver/lib）并将 pkgs.vulkan-loader 的 lib 目录加入 LD_LIBRARY_PATH，或改用 CPU 版本。'
    const segments = tokenizePreflightText(nixText)
    const codeTokens = segments.filter((s) => s.kind === 'code').map((s) => s.text)
    expect(codeTokens).toEqual([
      'libvulkan.so.1',
      'hardware.graphics',
      '/run/opengl-driver/lib',
      'pkgs.vulkan-loader',
      'LD_LIBRARY_PATH',
    ])
    expect(segments.map((s) => s.text).join('')).toBe(nixText)

    const aptText =
      '缺少 OpenMP 运行库（libgomp.so.1）：运行 sudo apt-get update && sudo apt-get install -y libgomp1 安装。'
    const aptTokens = tokenizePreflightText(aptText)
      .filter((s) => s.kind === 'code')
      .map((s) => s.text)
    expect(aptTokens).toEqual(['libgomp.so.1', 'sudo apt-get update && sudo apt-get install -y libgomp1'])

    const enText = "On NixOS, add pkgs.vulkan-loader's lib directory on linux/x86_64."
    const enTokens = tokenizePreflightText(enText)
      .filter((s) => s.kind === 'code')
      .map((s) => s.text)
    expect(enTokens).toEqual(['pkgs.vulkan-loader', 'linux/x86_64'])
  })

  it('formats raw preflight diagnostics into readable plain text lines', () => {
    const preflight: ComponentPreflightResult = {
      request_id: 'req-raw',
      component_id: 'engine-audio',
      passed: true,
      os: 'linux',
      arch: 'x86_64',
      available_disk_bytes: 50 * GIB,
      detected_backends: ['cpu'],
      recommended_variant: 'cpu',
      checks: [
        {
          code: 'os_arch',
          severity: 'ok',
          message: 'Host platform linux/x86_64 supports component `engine-audio`',
          remediation: null,
        },
        {
          code: 'audio_runtime_deps',
          severity: 'warning',
          message: 'Host is missing native runtime libraries [libvulkan.so.1]',
          remediation: 'Missing Vulkan loader (`libvulkan.so.1`).',
        },
      ],
    }

    const report = buildPreflightReportSummary(preflight, 'zh-CN')
    const rawText = formatRawPreflightDiagnostics(report.checks)
    expect(rawText).toContain('[audio_runtime_deps] Host is missing native runtime libraries [libvulkan.so.1]')
    expect(rawText).toContain('-> Missing Vulkan loader (`libvulkan.so.1`).')
    expect(rawText).toContain('[os_arch] Host platform linux/x86_64 supports component `engine-audio`')
  })
})

describe('resolveWorkerComponentPresentation', () => {
  it('maps engine-audio to plain-language localized name and description while preserving engine name', () => {
    const zh = resolveWorkerComponentPresentation(
      { component_id: 'engine-audio', display_name: 'audio.cpp Engine', engine_id: 'audio.cpp' },
      'zh-CN',
    )
    expect(zh.title).toBe('本地语音引擎')
    expect(zh.description).toContain('STT')
    expect(zh.engineName).toBe('audio.cpp')

    const en = resolveWorkerComponentPresentation(
      { component_id: 'engine-audio', display_name: 'audio.cpp Engine', engine_id: 'audio.cpp' },
      'en-US',
    )
    expect(en.title).toBe('Local Audio Engine')
    expect(en.description).toContain('speech-to-text')

    const fallback = resolveWorkerComponentPresentation(
      { component_id: 'custom-runtime', display_name: 'Custom Runtime', engine_id: null },
      'zh-CN',
    )
    expect(fallback.title).toBe('Custom Runtime')
    expect(fallback.description).toBeNull()
    expect(fallback.engineName).toBeNull()
  })
})

describe('formatComponentJobMessage', () => {
  it('localizes known component progress messages while running and hides stale progress after install', () => {
    expect(formatComponentJobMessage('probing libaudiocpp ABI and activating version', 'running', 'zh-CN')).toBe(
      '正在校验语音引擎接口并启用版本',
    )
    expect(formatComponentJobMessage('probing libaudiocpp ABI and activating version', 'installed', 'zh-CN')).toBeNull()
    expect(formatComponentJobMessage('downloading engine-audio release archive', 'running', 'en-US')).toBe(
      'Downloading audio engine package',
    )
    expect(formatComponentJobMessage('custom backend status', 'installed', 'zh-CN')).toBe('custom backend status')
  })
})
