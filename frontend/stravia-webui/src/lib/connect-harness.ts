export interface HarnessPreviewSection {
  path: string
  filename: string
  content: string
  isExecutable: boolean
}

export interface ParsedHarnessPreview {
  /** Primary configuration preview (masked by Core), rendered directly in the main code plane. */
  primary: string
  /** Collapsible executable extension/script previews shown below the primary config. */
  executables: HarnessPreviewSection[]
  /** Short digest extracted from `extensionSha256` in the primary JSON config, if present. */
  extensionDigest?: string
}

const EXECUTABLE_EXT = /\.(?:[cm]?js|ts|py|sh|ps1)$/i
// Python 扩展的顶层注释也以 “# ” 开头，只有文件路径才能切分预览。
const SECTION_HEADER = /^# ((?:~?[\\/]|[A-Za-z]:[\\/]|\$)[^\n]+)\n/gm

export function fileBasename(path: string): string {
  const normalized = path.replaceAll('\\', '/')
  const index = normalized.lastIndexOf('/')
  return index >= 0 ? normalized.slice(index + 1) : normalized
}

export function isExecutableHarnessFile(path: string): boolean {
  return EXECUTABLE_EXT.test(fileBasename(path))
}

function extractExtensionDigest(text: string): string | undefined {
  const match = /"extensionSha256"\s*:\s*"([0-9a-f]{16,})"/i.exec(text)
  if (!match) return undefined
  const hash = match[1]
  return `${hash.slice(0, 8)}…${hash.slice(-4)}`
}

/**
 * Splits a multi-file harness preview (`# <path>\n<content>`) into its primary configuration
 * preview and collapsible executable source sections. Single-file or plain previews stay intact.
 */
export function parseHarnessPreview(preview: string): ParsedHarnessPreview {
  if (!preview.startsWith('# ')) {
    return { primary: preview, executables: [] }
  }
  const matches = [...preview.matchAll(SECTION_HEADER)]
  if (matches.length < 2) {
    return { primary: preview, executables: [], extensionDigest: extractExtensionDigest(preview) }
  }
  const sections: HarnessPreviewSection[] = []
  for (let i = 0; i < matches.length; i++) {
    const current = matches[i]
    const path = current[1].trim()
    const start = (current.index ?? 0) + current[0].length
    const end = i + 1 < matches.length ? (matches[i + 1].index ?? preview.length) : preview.length
    const content = preview.slice(start, end).replace(/\n+$/, '')
    sections.push({ path, filename: fileBasename(path), content, isExecutable: isExecutableHarnessFile(path) })
  }
  const configSections = sections.filter((section) => !section.isExecutable)
  const executables = sections.filter((section) => section.isExecutable)
  if (!configSections.length || !executables.length) {
    return { primary: preview, executables: [], extensionDigest: extractExtensionDigest(preview) }
  }
  const primary =
    configSections.length === 1
      ? configSections[0].content
      : configSections.map((section) => `# ${section.path}\n${section.content}`).join('\n\n')
  return { primary, executables, extensionDigest: extractExtensionDigest(primary) }
}
