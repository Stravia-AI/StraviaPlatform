import { describe, expect, it } from 'bun:test'

import type { ComponentPreflightResult } from '../src/lib/types/worker.js'
import { buildPreflightReportSummary, humanizeRawByteMentions } from '../src/lib/worker-preflight.js'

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
})
