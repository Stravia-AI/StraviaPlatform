import { formatBytes } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import type {
  ComponentPreflightResult,
  PreflightCheck,
  PreflightSeverity,
  WorkerComponentItem,
} from '#lib/types/worker.js'
import { formatAcceleratorBackend, formatWorkerOsArch } from '#lib/workers.js'

export interface WorkerComponentPresentation {
  title: string
  description: string | null
  engineName: string | null
}

/**
 * Resolves user-facing component naming and plain-language purpose from `component_id`
 * so low-level engineering identifiers (e.g. `audio.cpp Engine`) stay secondary.
 */
export function resolveWorkerComponentPresentation(
  item: Pick<WorkerComponentItem, 'component_id' | 'display_name' | 'engine_id'>,
  locale: Locale = getLocale(),
): WorkerComponentPresentation {
  const opts = { locale }
  if (item.component_id === 'engine-llama') {
    return {
      title: m.workers_comp_name_engine_llama({}, opts),
      description: m.workers_comp_desc_engine_llama({}, opts),
      engineName: item.engine_id?.trim() || item.display_name,
    }
  }
  if (item.component_id === 'engine-audio') {
    return {
      title: m.workers_comp_name_engine_audio({}, opts),
      description: m.workers_comp_desc_engine_audio({}, opts),
      engineName: item.engine_id?.trim() || item.display_name,
    }
  }
  return { title: item.display_name, description: null, engineName: item.engine_id?.trim() || null }
}

export interface PreflightTextSegment {
  text: string
  kind: 'text' | 'code'
}

export interface FormattedPreflightCheck {
  id: string
  severity: PreflightSeverity
  title: string
  summary: string
  remediation: string | null
  remediationSteps: string[]
  remediationCommand: string | null
  technicalCode: string
  rawMessage: string
  rawRemediation: string | null
}

export interface PreflightReportSummary {
  passed: boolean
  okCount: number
  warningCount: number
  errorCount: number
  headline: string
  platformLabel: string
  freeDiskLabel: string
  detectedBackends: string[]
  recommendedVariant: string | null
  recommendedVariantLabel: string | null
  checks: FormattedPreflightCheck[]
}

const SEVERITY_SORT_ORDER: Record<PreflightSeverity, number> = { error: 0, warning: 1, ok: 2 }

/**
 * Replaces raw multi-digit byte counts like `214748364800 bytes` in fallback diagnostic strings
 * with human-readable units (e.g. `200 GiB`) so users never read 10+ digit numbers.
 */
export function humanizeRawByteMentions(text: string, locale: Locale = getLocale()): string {
  return text.replace(/\b(\d{6,})\s*bytes?\b/gi, (_match, rawDigits: string) => {
    const bytes = Number(rawDigits)
    return Number.isFinite(bytes) ? formatBytes(bytes, locale) : _match
  })
}

function extractRequiredBytes(message: string): number | null {
  const patterns = [/need\s*>=\s*(\d+)\s*bytes/i, /headroom\s*\((\d+)\s*bytes\)/i, /required[^0-9]*(\d+)\s*bytes/i]
  for (const pattern of patterns) {
    const match = message.match(pattern)
    if (match?.[1]) {
      const value = Number(match[1])
      if (Number.isFinite(value) && value > 0) return value
    }
  }
  return null
}

function extractShortfallBytes(remediation: string | null | undefined): number | null {
  if (!remediation) return null
  const match = remediation.match(/free\s+at\s+least\s+(\d+)\s*bytes/i)
  if (match?.[1]) {
    const value = Number(match[1])
    if (Number.isFinite(value) && value > 0) return value
  }
  return null
}

function extractMissingRuntimeLibs(message: string): string[] {
  const match = message.match(/\[([^\]]+)\]/)
  if (!match?.[1]) return []
  return match[1]
    .split(',')
    .map((item) => item.trim())
    .filter(Boolean)
}

function extractBacktickCommand(segment: string): string | null {
  const cmdMatch = segment.match(/`((?:sudo\s+)?(?:apt-get|dnf|pacman|apk|zypper|brew|winget)\s+[^`]+)`/)
  return cmdMatch?.[1]?.trim() ?? null
}

const TECHNICAL_TOKEN_PATTERN = new RegExp(
  [
    // Explicit backtick-quoted spans in raw/fallback diagnostics
    '`([^`]+)`',
    // Full shell install commands (multi-token, never swallowing trailing sentence period)
    '\\b(?:sudo\\s+)?(?:apt-get|dnf|pacman|apk|zypper|brew|winget)(?:\\s+(?:&&|[A-Za-z0-9_/:=+-]+(?:\\.[A-Za-z0-9_+-]+)*))+',
    // Shared library filenames (e.g. libvulkan.so.1, libstdc++.so.6)
    '\\blib[A-Za-z0-9_+-]+\\.so(?:\\.\\d+)*\\b',
    // NixOS option / package paths (e.g. hardware.graphics, pkgs.vulkan-loader, programs.nix-ld)
    '\\b(?:programs|hardware|pkgs)\\.[A-Za-z0-9_-]+(?:\\.[A-Za-z0-9_-]+)*',
    // Multi-segment Unix paths (e.g. /run/opengl-driver/lib)
    '(?<![A-Za-z0-9_])\\/[A-Za-z0-9_-]+(?:\\/[A-Za-z0-9_-]+(?:\\.[A-Za-z0-9_-]+)*)+',
    // Uppercase environment variables with underscore (e.g. LD_LIBRARY_PATH)
    '\\b[A-Z][A-Z0-9]*_[A-Z0-9_]+\\b',
    // OS/Arch triples (e.g. linux/x86_64, darwin/arm64)
    '\\b(?:linux|darwin|macos|windows)\\/(?:x86_64|aarch64|arm64|x64)\\b',
    // Known Linux runtime package names in generic remediation hints
    '(?<![A-Za-z0-9_+-])(?:libvulkan1|vulkan-loader|vulkan-icd-loader|libstdc\\+\\+6?|gcc-libs|libgomp1)(?![A-Za-z0-9_+-])',
  ].join('|'),
  'g',
)

/**
 * Splits localized preflight prose into plain text and inline technical code spans
 * (libraries, paths, NixOS options, env vars, shell commands) for crisp typography.
 */
export function tokenizePreflightText(text: string): PreflightTextSegment[] {
  if (!text) return []
  const segments: PreflightTextSegment[] = []
  let lastIndex = 0
  TECHNICAL_TOKEN_PATTERN.lastIndex = 0

  for (const match of text.matchAll(TECHNICAL_TOKEN_PATTERN)) {
    const start = match.index ?? 0
    if (start > lastIndex) {
      segments.push({ text: text.slice(lastIndex, start), kind: 'text' })
    }
    const token = match[1] ?? match[0]
    segments.push({ text: token, kind: 'code' })
    lastIndex = start + match[0].length
  }

  if (lastIndex < text.length) {
    segments.push({ text: text.slice(lastIndex), kind: 'text' })
  }

  return segments
}

/** Formats raw check diagnostics into plain copyable text for troubleshooting / bug reports. */
export function formatRawPreflightDiagnostics(checks: readonly FormattedPreflightCheck[]): string {
  return checks
    .map((check) =>
      check.rawRemediation
        ? `[${check.technicalCode}] ${check.rawMessage}\n  -> ${check.rawRemediation}`
        : `[${check.technicalCode}] ${check.rawMessage}`,
    )
    .join('\n')
}

interface FormattedRemediation {
  text: string
  steps: string[]
  command: string | null
}

function formatAudioRuntimeDepsRemediation(
  missingLibs: string[],
  rawRemediation: string | null,
  locale: Locale,
): FormattedRemediation | null {
  if (!rawRemediation) return null
  const opts = { locale }
  const isNixos = /on nixos|programs\.nix-ld|hardware\.graphics/i.test(rawRemediation)
  const parts: string[] = []
  const commands: string[] = []

  const lowerLibs = missingLibs.map((l) => l.toLowerCase())
  const needsGomp = lowerLibs.some((l) => l.startsWith('libgomp.so')) || /libgomp\.so/i.test(rawRemediation)
  const needsVulkan = lowerLibs.some((l) => l.startsWith('libvulkan.so')) || /libvulkan\.so/i.test(rawRemediation)
  const needsStdcxx = lowerLibs.some((l) => l.startsWith('libstdc++.so')) || /libstdc\+\+\.so/i.test(rawRemediation)

  const segments = rawRemediation.split(/(?=Missing\s+)/i)

  if (needsGomp) {
    const seg = segments.find((s) => /libgomp\.so/i.test(s)) ?? rawRemediation
    const cmd = extractBacktickCommand(seg)
    if (isNixos) {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_gomp_nixos({}, opts))
    } else if (cmd && !/Debian\/Ubuntu/i.test(seg)) {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_gomp_cmd({ command: cmd }, opts))
      commands.push(cmd)
    } else {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_gomp_generic({}, opts))
    }
  }

  if (needsVulkan) {
    const seg = segments.find((s) => /libvulkan\.so/i.test(s)) ?? rawRemediation
    const cmd = extractBacktickCommand(seg)
    if (isNixos) {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_vulkan_nixos({}, opts))
    } else if (cmd && !/Debian\/Ubuntu/i.test(seg)) {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_vulkan_cmd({ command: cmd }, opts))
      commands.push(cmd)
    } else {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_vulkan_generic({}, opts))
    }
  }

  if (needsStdcxx) {
    const seg = segments.find((s) => /libstdc\+\+\.so/i.test(s)) ?? rawRemediation
    const cmd = extractBacktickCommand(seg)
    if (isNixos) {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_stdcxx_nixos({}, opts))
    } else if (cmd && !/package manager/i.test(seg)) {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_stdcxx_cmd({ command: cmd }, opts))
      commands.push(cmd)
    } else {
      parts.push(m.workers_comp_preflight_check_audio_runtime_fix_stdcxx_generic({}, opts))
    }
  }

  if (parts.length > 0) {
    return { text: parts.join(' '), steps: parts, command: commands.length === 1 ? commands[0] : null }
  }
  const fallback = humanizeRawByteMentions(rawRemediation, locale)
  return { text: fallback, steps: [fallback], command: null }
}

function buildFormattedCheck(
  base: Omit<FormattedPreflightCheck, 'remediationSteps' | 'remediationCommand'> & {
    remediationSteps?: string[]
    remediationCommand?: string | null
  },
): FormattedPreflightCheck {
  return {
    ...base,
    remediationSteps: base.remediationSteps ?? (base.remediation ? [base.remediation] : []),
    remediationCommand: base.remediationCommand ?? null,
  }
}

export function formatPreflightCheck(
  check: PreflightCheck,
  preflight: Pick<
    ComponentPreflightResult,
    'os' | 'arch' | 'available_disk_bytes' | 'detected_backends' | 'recommended_variant'
  >,
  locale: Locale = getLocale(),
): FormattedPreflightCheck {
  const opts = { locale }
  const platform = formatWorkerOsArch(preflight.os, preflight.arch) ?? `${preflight.os}/${preflight.arch}`
  const freeDisk = formatBytes(preflight.available_disk_bytes, locale)
  const rawRemediation = check.remediation?.trim() || null
  const id = `${check.code}:${check.severity}:${check.message}`

  if (check.code === 'os_arch') {
    const isOk = check.severity === 'ok'
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_os_arch_title({}, opts),
      summary: isOk
        ? m.workers_comp_preflight_check_os_arch_ok({ platform }, opts)
        : m.workers_comp_preflight_check_os_arch_fail({ platform }, opts),
      remediation: isOk ? null : m.workers_comp_preflight_check_os_arch_fix({}, opts),
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code === 'accelerator_backends') {
    const formattedBackends = preflight.detected_backends.map((b) => formatAcceleratorBackend(b))
    const hasNonCpu = preflight.detected_backends.some((b) => b.toLowerCase() !== 'cpu')
    const recLabel = preflight.recommended_variant ? formatAcceleratorBackend(preflight.recommended_variant) : null
    const sep = locale.startsWith('zh') ? '、' : ', '

    let summary: string
    if (!hasNonCpu && formattedBackends.length <= 1) {
      summary = m.workers_comp_preflight_check_backends_cpu_only({}, opts)
    } else if (recLabel) {
      summary = m.workers_comp_preflight_check_backends_with_rec(
        { backends: formattedBackends.join(sep), recommended: recLabel },
        opts,
      )
    } else {
      summary = m.workers_comp_preflight_check_backends_plain({ backends: formattedBackends.join(sep) }, opts)
    }

    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_backends_title({}, opts),
      summary,
      remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code === 'disk_space') {
    const requiredBytes = extractRequiredBytes(check.message)
    const shortfallBytes =
      extractShortfallBytes(rawRemediation) ??
      (requiredBytes != null && requiredBytes > preflight.available_disk_bytes
        ? requiredBytes - preflight.available_disk_bytes
        : null)

    if (check.severity === 'ok') {
      return buildFormattedCheck({
        id,
        severity: check.severity,
        title: m.workers_comp_preflight_check_disk_title({}, opts),
        summary:
          requiredBytes != null
            ? m.workers_comp_preflight_check_disk_ok_with_req(
                { free: freeDisk, required: formatBytes(requiredBytes, locale) },
                opts,
              )
            : m.workers_comp_preflight_check_disk_ok_simple({ free: freeDisk }, opts),
        remediation: null,
        technicalCode: check.code,
        rawMessage: check.message,
        rawRemediation,
      })
    }

    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_disk_title({}, opts),
      summary:
        requiredBytes != null && shortfallBytes != null
          ? m.workers_comp_preflight_check_disk_fail_with_req(
              {
                free: freeDisk,
                required: formatBytes(requiredBytes, locale),
                shortfall: formatBytes(shortfallBytes, locale),
              },
              opts,
            )
          : m.workers_comp_preflight_check_disk_fail_simple({ free: freeDisk }, opts),
      remediation:
        shortfallBytes != null
          ? m.workers_comp_preflight_check_disk_fix_with_shortfall(
              { shortfall: formatBytes(shortfallBytes, locale) },
              opts,
            )
          : m.workers_comp_preflight_check_disk_fix_simple({}, opts),
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code === 'linux_userns') {
    const isOk = check.severity === 'ok'
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_userns_title({}, opts),
      summary: isOk
        ? m.workers_comp_preflight_check_userns_ok({}, opts)
        : m.workers_comp_preflight_check_userns_fail({}, opts),
      remediation: isOk ? null : rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code === 'linux_graphics') {
    const summary =
      check.severity === 'ok'
        ? m.workers_comp_preflight_check_graphics_ok({}, opts)
        : check.severity === 'warning'
          ? m.workers_comp_preflight_check_graphics_warn({}, opts)
          : m.workers_comp_preflight_check_graphics_fail({}, opts)
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_graphics_title({}, opts),
      summary,
      remediation:
        check.severity === 'ok' ? null : rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code.startsWith('llama_')) {
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_llama_title({}, opts),
      summary:
        check.severity === 'ok'
          ? m.workers_comp_preflight_check_llama_ok({}, opts)
          : check.severity === 'error'
            ? m.workers_comp_preflight_check_llama_fail({}, opts)
            : check.message,
      remediation: check.severity === 'ok' ? null : m.workers_comp_preflight_check_llama_fix({}, opts),
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code === 'audio_runtime_deps') {
    const isOk = check.severity === 'ok'
    const missingLibs = extractMissingRuntimeLibs(check.message)
    const sep = locale.startsWith('zh') ? '、' : ', '
    const formattedFix = isOk ? null : formatAudioRuntimeDepsRemediation(missingLibs, rawRemediation, locale)
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_audio_runtime_deps_title({}, opts),
      summary: isOk
        ? m.workers_comp_preflight_check_audio_runtime_deps_ok({}, opts)
        : missingLibs.length > 0
          ? m.workers_comp_preflight_check_audio_runtime_deps_warn({ libs: missingLibs.join(sep) }, opts)
          : m.workers_comp_preflight_check_audio_runtime_deps_warn_generic({}, opts),
      remediation: formattedFix?.text ?? null,
      remediationSteps: formattedFix?.steps ?? [],
      remediationCommand: formattedFix?.command ?? null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code === 'audio_abi_health') {
    const isOk = check.severity === 'ok'
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_audio_abi_title({}, opts),
      summary: isOk
        ? m.workers_comp_preflight_check_audio_abi_ok({}, opts)
        : m.workers_comp_preflight_check_audio_abi_fail({}, opts),
      remediation: isOk ? null : m.workers_comp_preflight_check_audio_abi_fix({}, opts),
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code === 'installed_components') {
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_installed_title({}, opts),
      summary: humanizeRawByteMentions(check.message, locale),
      remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  if (check.code.startsWith('component:')) {
    const compName = check.code.slice('component:'.length)
    return buildFormattedCheck({
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_component_title({ name: compName }, opts),
      summary: humanizeRawByteMentions(check.message, locale),
      remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    })
  }

  return buildFormattedCheck({
    id,
    severity: check.severity,
    title: m.workers_comp_preflight_check_generic_title({}, opts),
    summary: humanizeRawByteMentions(check.message, locale),
    remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
    technicalCode: check.code,
    rawMessage: check.message,
    rawRemediation,
  })
}

/**
 * Formats, counts, and orders preflight checks (blocking issues first, then notices, then passed)
 * into a user-friendly summary ready for UI rendering.
 */
export function buildPreflightReportSummary(
  preflight: ComponentPreflightResult,
  locale: Locale = getLocale(),
): PreflightReportSummary {
  const opts = { locale }
  let okCount = 0
  let warningCount = 0
  let errorCount = 0

  const formatted = preflight.checks.map((check) => {
    if (check.severity === 'ok') okCount += 1
    else if (check.severity === 'warning') warningCount += 1
    else errorCount += 1
    return formatPreflightCheck(check, preflight, locale)
  })

  formatted.sort((a, b) => SEVERITY_SORT_ORDER[a.severity] - SEVERITY_SORT_ORDER[b.severity])

  const headline =
    !preflight.passed || errorCount > 0
      ? m.workers_comp_preflight_summary_fail({ errors: Math.max(errorCount, 1) }, opts)
      : warningCount > 0
        ? m.workers_comp_preflight_summary_pass_warn({ warnings: warningCount }, opts)
        : m.workers_comp_preflight_summary_pass({}, opts)

  return {
    passed: preflight.passed,
    okCount,
    warningCount,
    errorCount,
    headline,
    platformLabel: formatWorkerOsArch(preflight.os, preflight.arch) ?? `${preflight.os}/${preflight.arch}`,
    freeDiskLabel: formatBytes(preflight.available_disk_bytes, locale),
    detectedBackends: preflight.detected_backends.map((b) => formatAcceleratorBackend(b)),
    recommendedVariant: preflight.recommended_variant ?? null,
    recommendedVariantLabel: preflight.recommended_variant
      ? formatAcceleratorBackend(preflight.recommended_variant)
      : null,
    checks: formatted,
  }
}
