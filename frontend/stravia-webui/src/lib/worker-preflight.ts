import { formatBytes } from '#lib/format.js'
import * as m from '#lib/paraglide/messages.js'
import { getLocale, type Locale } from '#lib/paraglide/runtime.js'
import type { ComponentPreflightResult, PreflightCheck, PreflightSeverity } from '#lib/types/worker.js'
import { formatAcceleratorBackend, formatWorkerOsArch } from '#lib/workers.js'

export interface FormattedPreflightCheck {
  id: string
  severity: PreflightSeverity
  title: string
  summary: string
  remediation: string | null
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
    return {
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
    }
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

    return {
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_backends_title({}, opts),
      summary,
      remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    }
  }

  if (check.code === 'disk_space') {
    const requiredBytes = extractRequiredBytes(check.message)
    const shortfallBytes =
      extractShortfallBytes(rawRemediation) ??
      (requiredBytes != null && requiredBytes > preflight.available_disk_bytes
        ? requiredBytes - preflight.available_disk_bytes
        : null)

    if (check.severity === 'ok') {
      return {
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
      }
    }

    return {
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
    }
  }

  if (check.code === 'linux_userns') {
    const isOk = check.severity === 'ok'
    return {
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
    }
  }

  if (check.code === 'linux_graphics') {
    const summary =
      check.severity === 'ok'
        ? m.workers_comp_preflight_check_graphics_ok({}, opts)
        : check.severity === 'warning'
          ? m.workers_comp_preflight_check_graphics_warn({}, opts)
          : m.workers_comp_preflight_check_graphics_fail({}, opts)
    return {
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_graphics_title({}, opts),
      summary,
      remediation:
        check.severity === 'ok' ? null : rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    }
  }

  if (check.code === 'audio_abi_health') {
    const isOk = check.severity === 'ok'
    return {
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
    }
  }

  if (check.code === 'installed_components') {
    return {
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_installed_title({}, opts),
      summary: humanizeRawByteMentions(check.message, locale),
      remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    }
  }

  if (check.code.startsWith('component:')) {
    const compName = check.code.slice('component:'.length)
    return {
      id,
      severity: check.severity,
      title: m.workers_comp_preflight_check_component_title({ name: compName }, opts),
      summary: humanizeRawByteMentions(check.message, locale),
      remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
      technicalCode: check.code,
      rawMessage: check.message,
      rawRemediation,
    }
  }

  return {
    id,
    severity: check.severity,
    title: m.workers_comp_preflight_check_generic_title({}, opts),
    summary: humanizeRawByteMentions(check.message, locale),
    remediation: rawRemediation ? humanizeRawByteMentions(rawRemediation, locale) : null,
    technicalCode: check.code,
    rawMessage: check.message,
    rawRemediation,
  }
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
