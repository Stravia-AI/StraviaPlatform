/**
 * Strict whitelist Markdown parser for untrusted remote Model Card README content.
 *
 * Security invariants:
 * - Zero raw HTML output: callers render structured AST nodes declaratively in Svelte (NO `{@html}`).
 * - Strips `<script>`, `<style>`, `<iframe>`, `<object>`, `<embed>`, `<svg>`, `<noscript>`, `<template>`
 *   along with their bodies, HTML comments, and any remaining raw HTML tags.
 * - Strips all Markdown images (`![alt](url)`) without emitting any image element or external URL,
 *   preventing Admin IP/Referer leaks to third-party servers.
 * - Links strictly allow only `https://` and `http://` URLs; `javascript:`, `vbscript:`, `data:`,
 *   `file:`, and malformed/control-character URLs are downgraded to plain text.
 */

export type SafeInlineToken =
  | { type: 'text'; text: string }
  | { type: 'code'; code: string }
  | { type: 'strong'; children: SafeInlineToken[] }
  | { type: 'em'; children: SafeInlineToken[] }
  | { type: 'link'; href: string; children: SafeInlineToken[] }

export type SafeMarkdownBlock =
  | { type: 'heading'; level: 1 | 2 | 3 | 4 | 5 | 6; tokens: SafeInlineToken[] }
  | { type: 'paragraph'; tokens: SafeInlineToken[] }
  | { type: 'list'; ordered: boolean; items: SafeInlineToken[][] }
  | { type: 'blockquote'; paragraphs: SafeInlineToken[][] }
  | { type: 'code'; language: string | null; code: string }
  | { type: 'hr' }

export interface SafeMarkdownDocument {
  blocks: SafeMarkdownBlock[]
  blockedExternalImages: number
  strippedHtmlTags: number
}

const DANGEROUS_BLOCK_TAGS = [
  'script',
  'style',
  'iframe',
  'object',
  'embed',
  'svg',
  'noscript',
  'template',
] as const

const MAX_INLINE_DEPTH = 4

/**
 * Validates that a URL is an explicit `https://` or `http://` URL without control characters.
 * Returns the trimmed safe URL or `null` if rejected.
 */
export function isSafeHttpUrl(raw: string | null | undefined): string | null {
  if (!raw) return null
  const trimmed = raw.trim()
  if (!trimmed) return null
  // Reject control characters and ASCII whitespace inside URLs (blocks `java\tscript:` tricks).
  for (let i = 0; i < trimmed.length; i += 1) {
    const code = trimmed.charCodeAt(i)
    if (code <= 0x20 || code === 0x7f) return null
  }
  try {
    const parsed = new URL(trimmed)
    if (parsed.protocol !== 'https:' && parsed.protocol !== 'http:') return null
    if (!parsed.hostname) return null
    return parsed.href
  } catch {
    return null
  }
}

function stripDangerousHtmlBlocks(input: string, counters: { strippedHtmlTags: number }): string {
  let current = input
  for (const tag of DANGEROUS_BLOCK_TAGS) {
    const openRegex = new RegExp(`<${tag}(?:[\\s>/]|$)`, 'i')
    const closeRegex = new RegExp(`</${tag}\\s*>`, 'i')
    while (true) {
      const openMatch = openRegex.exec(current)
      if (!openMatch) break
      counters.strippedHtmlTags += 1
      const start = openMatch.index
      const gtIdx = current.indexOf('>', start)
      if (gtIdx === -1) {
        current = current.slice(0, start)
        break
      }
      const openTagText = current.slice(start, gtIdx + 1)
      if (openTagText.trimEnd().endsWith('/>')) {
        current = current.slice(0, start) + current.slice(gtIdx + 1)
        continue
      }
      const rest = current.slice(gtIdx + 1)
      const closeMatch = closeRegex.exec(rest)
      if (closeMatch) {
        const end = gtIdx + 1 + closeMatch.index + closeMatch[0].length
        current = current.slice(0, start) + current.slice(end)
      } else {
        current = current.slice(0, start)
        break
      }
    }
  }
  return current
}

function stripHtmlComments(input: string, counters: { strippedHtmlTags: number }): string {
  return input.replace(/<!--[\s\S]*?(?:-->|$)/g, () => {
    counters.strippedHtmlTags += 1
    return ''
  })
}

function stripInlineHtmlTags(
  line: string,
  counters: { blockedExternalImages: number; strippedHtmlTags: number },
): string {
  let out = ''
  let i = 0
  let inCode = false
  while (i < line.length) {
    const ch = line[i]
    if (ch === '`') {
      inCode = !inCode
      out += ch
      i += 1
      continue
    }
    if (!inCode && ch === '<') {
      const next = line[i + 1]
      if (next && /[a-zA-Z/!?]/.test(next)) {
        const closeIdx = line.indexOf('>', i + 1)
        if (closeIdx !== -1) {
          const tag = line.slice(i, closeIdx + 1)
          counters.strippedHtmlTags += 1
          if (/^<img(?:\s|\/|>)/i.test(tag)) {
            counters.blockedExternalImages += 1
          }
          i = closeIdx + 1
          continue
        }
      }
    }
    out += ch
    i += 1
  }
  return out
}

function findMatchingBracket(source: string, openIdx: number): number {
  let depth = 0
  for (let i = openIdx; i < source.length; i += 1) {
    const ch = source[i]
    if (ch === '\\') {
      i += 1
      continue
    }
    if (ch === '[') depth += 1
    else if (ch === ']') {
      depth -= 1
      if (depth === 0) return i
    }
  }
  return -1
}

function findMatchingParen(source: string, openIdx: number): number {
  let depth = 0
  for (let i = openIdx; i < source.length; i += 1) {
    const ch = source[i]
    if (ch === '\\') {
      i += 1
      continue
    }
    if (ch === '(') depth += 1
    else if (ch === ')') {
      depth -= 1
      if (depth === 0) return i
    }
  }
  return -1
}

function extractMarkdownUrl(rawInsideParens: string): string {
  const trimmed = rawInsideParens.trim()
  if (!trimmed) return ''
  if (trimmed.startsWith('<')) {
    const end = trimmed.indexOf('>')
    if (end > 1) return trimmed.slice(1, end).trim()
  }
  const spaceIdx = trimmed.search(/\s/)
  return spaceIdx === -1 ? trimmed : trimmed.slice(0, spaceIdx)
}

function pushText(tokens: SafeInlineToken[], text: string): void {
  if (!text) return
  const last = tokens[tokens.length - 1]
  if (last && last.type === 'text') {
    last.text += text
  } else {
    tokens.push({ type: 'text', text })
  }
}

function parseInline(
  source: string,
  counters: { blockedExternalImages: number },
  depth: number = 0,
): SafeInlineToken[] {
  if (!source) return []
  if (depth >= MAX_INLINE_DEPTH) return [{ type: 'text', text: source }]

  const tokens: SafeInlineToken[] = []
  let i = 0

  while (i < source.length) {
    const ch = source[i]

    // Backslash escape for punctuation
    if (ch === '\\' && i + 1 < source.length && /[\\`*_{}[\]()#+\-.!>]/.test(source[i + 1])) {
      pushText(tokens, source[i + 1])
      i += 2
      continue
    }

    // Inline code: `code`
    if (ch === '`') {
      const end = source.indexOf('`', i + 1)
      if (end > i + 1) {
        tokens.push({ type: 'code', code: source.slice(i + 1, end) })
        i = end + 1
        continue
      }
    }

    // Markdown image: ![alt](url) -> NEVER render <img>; count blocked external image and drop URL
    if (ch === '!' && source[i + 1] === '[') {
      const closeBracket = findMatchingBracket(source, i + 1)
      if (closeBracket !== -1 && source[closeBracket + 1] === '(') {
        const closeParen = findMatchingParen(source, closeBracket + 1)
        if (closeParen !== -1) {
          counters.blockedExternalImages += 1
          i = closeParen + 1
          continue
        }
      }
    }

    // Markdown link: [label](url)
    if (ch === '[') {
      const closeBracket = findMatchingBracket(source, i)
      if (closeBracket !== -1 && source[closeBracket + 1] === '(') {
        const closeParen = findMatchingParen(source, closeBracket + 1)
        if (closeParen !== -1) {
          const label = source.slice(i + 1, closeBracket)
          const rawUrl = extractMarkdownUrl(source.slice(closeBracket + 2, closeParen))
          const safeHref = isSafeHttpUrl(rawUrl)
          const children = parseInline(label, counters, depth + 1)
          if (safeHref) {
            tokens.push({
              type: 'link',
              href: safeHref,
              children: children.length > 0 ? children : [{ type: 'text', text: safeHref }],
            })
          } else {
            // Downgrade unsafe link scheme (`javascript:`, `data:`, etc.) to inert plain text
            for (const child of children) {
              tokens.push(child)
            }
          }
          i = closeParen + 1
          continue
        }
      }
    }

    // Bold: **text** or __text__
    if ((ch === '*' && source[i + 1] === '*') || (ch === '_' && source[i + 1] === '_')) {
      const delim = ch + ch
      const end = source.indexOf(delim, i + 2)
      if (end > i + 2) {
        const inner = source.slice(i + 2, end)
        tokens.push({ type: 'strong', children: parseInline(inner, counters, depth + 1) })
        i = end + 2
        continue
      }
    }

    // Emphasis: *text* or _text_
    if (ch === '*' || ch === '_') {
      const prev = i > 0 ? source[i - 1] : ''
      const next = source[i + 1] ?? ''
      if (next && !/\s/.test(next) && !(ch === '_' && /\w/.test(prev))) {
        const end = source.indexOf(ch, i + 1)
        if (end > i + 1 && !/\s/.test(source[end - 1])) {
          const after = source[end + 1] ?? ''
          if (!(ch === '_' && /\w/.test(after))) {
            const inner = source.slice(i + 1, end)
            tokens.push({ type: 'em', children: parseInline(inner, counters, depth + 1) })
            i = end + 1
            continue
          }
        }
      }
    }

    pushText(tokens, ch)
    i += 1
  }

  return tokens
}

function detectFence(trimmed: string): { char: '`' | '~'; length: number; language: string | null } | null {
  const first = trimmed[0]
  if (first !== '`' && first !== '~') return null
  let count = 0
  while (count < trimmed.length && trimmed[count] === first) count += 1
  if (count < 3) return null
  const lang = trimmed.slice(count).trim().split(/\s+/)[0] || null
  return { char: first, length: count, language: lang }
}

function isHorizontalRule(trimmed: string): boolean {
  return /^(?:---+|\*\*\*+|___+)$/.test(trimmed.replace(/\s+/g, ''))
}

function isUnorderedListItem(line: string): string | null {
  const match = /^\s*[-*+]\s+(.*)$/.exec(line)
  return match ? match[1] : null
}

function isOrderedListItem(line: string): string | null {
  const match = /^\s*\d+[.)]\s+(.*)$/.exec(line)
  return match ? match[1] : null
}

/**
 * Parses untrusted or backend-sanitized Markdown into a strictly safe block/inline AST.
 */
export function parseSafeMarkdown(raw: string): SafeMarkdownDocument {
  const counters = { blockedExternalImages: 0, strippedHtmlTags: 0 }
  const normalized = (raw ?? '').replace(/\r\n/g, '\n').replace(/\r/g, '\n')

  // Split into alternating prose and fenced-code segments so dangerous HTML stripping
  // never mutates literal code examples inside ``` blocks (which render as escaped text).
  const rawLines = normalized.split('\n')
  const segments: Array<{ kind: 'prose'; text: string } | { kind: 'code'; language: string | null; code: string }> = []
  let proseBuf: string[] = []
  let lineIdx = 0
  while (lineIdx < rawLines.length) {
    const fence = detectFence(rawLines[lineIdx].trim())
    if (fence) {
      if (proseBuf.length > 0) {
        segments.push({ kind: 'prose', text: proseBuf.join('\n') })
        proseBuf = []
      }
      const codeLines: string[] = []
      lineIdx += 1
      while (lineIdx < rawLines.length) {
        const candidate = rawLines[lineIdx].trim()
        if (
          candidate.startsWith(fence.char.repeat(fence.length)) &&
          candidate.replaceAll(fence.char, '').trim() === ''
        ) {
          lineIdx += 1
          break
        }
        codeLines.push(rawLines[lineIdx])
        lineIdx += 1
      }
      segments.push({ kind: 'code', language: fence.language, code: codeLines.join('\n') })
      continue
    }
    proseBuf.push(rawLines[lineIdx])
    lineIdx += 1
  }
  if (proseBuf.length > 0) {
    segments.push({ kind: 'prose', text: proseBuf.join('\n') })
  }

  const blocks: SafeMarkdownBlock[] = []

  for (const segment of segments) {
    if (segment.kind === 'code') {
      blocks.push({ type: 'code', language: segment.language, code: segment.code })
      continue
    }

    const withoutDangerous = stripDangerousHtmlBlocks(segment.text, counters)
    const withoutComments = stripHtmlComments(withoutDangerous, counters)
    const lines = withoutComments.split('\n')
    let i = 0

    while (i < lines.length) {
      const rawLine = lines[i]
      const trimmed = rawLine.trim()

      if (!trimmed) {
        i += 1
        continue
      }

      const cleanLine = stripInlineHtmlTags(rawLine, counters)
      const cleanTrimmed = cleanLine.trim()
      if (!cleanTrimmed) {
        i += 1
        continue
      }

      // ATX Heading `#` through `######`
      const headingMatch = /^(#{1,6})\s+(.*?)\s*#*$/.exec(cleanTrimmed)
      if (headingMatch) {
        const level = headingMatch[1].length as 1 | 2 | 3 | 4 | 5 | 6
        blocks.push({ type: 'heading', level, tokens: parseInline(headingMatch[2], counters) })
        i += 1
        continue
      }

      // Horizontal rule
      if (isHorizontalRule(cleanTrimmed)) {
        blocks.push({ type: 'hr' })
        i += 1
        continue
      }

      // Blockquote
      if (cleanTrimmed.startsWith('>')) {
        const quoteLines: string[] = []
        while (i < lines.length) {
          const cleaned = stripInlineHtmlTags(lines[i], counters).trim()
          if (!cleaned.startsWith('>')) break
          quoteLines.push(cleaned.replace(/^>\s?/, ''))
          i += 1
        }
        const paragraphs: SafeInlineToken[][] = []
        let currentPara: string[] = []
        for (const ql of quoteLines) {
          if (!ql.trim()) {
            if (currentPara.length > 0) {
              paragraphs.push(parseInline(currentPara.join(' '), counters))
              currentPara = []
            }
          } else {
            currentPara.push(ql.trim())
          }
        }
        if (currentPara.length > 0) {
          paragraphs.push(parseInline(currentPara.join(' '), counters))
        }
        if (paragraphs.length > 0) {
          blocks.push({ type: 'blockquote', paragraphs })
        }
        continue
      }

      // Unordered list
      const unorderedFirst = isUnorderedListItem(cleanLine)
      if (unorderedFirst !== null) {
        const items: SafeInlineToken[][] = [parseInline(unorderedFirst.trim(), counters)]
        i += 1
        while (i < lines.length) {
          const cleaned = stripInlineHtmlTags(lines[i], counters)
          const nextItem = isUnorderedListItem(cleaned)
          if (nextItem === null) break
          items.push(parseInline(nextItem.trim(), counters))
          i += 1
        }
        blocks.push({ type: 'list', ordered: false, items })
        continue
      }

      // Ordered list
      const orderedFirst = isOrderedListItem(cleanLine)
      if (orderedFirst !== null) {
        const items: SafeInlineToken[][] = [parseInline(orderedFirst.trim(), counters)]
        i += 1
        while (i < lines.length) {
          const cleaned = stripInlineHtmlTags(lines[i], counters)
          const nextItem = isOrderedListItem(cleaned)
          if (nextItem === null) break
          items.push(parseInline(nextItem.trim(), counters))
          i += 1
        }
        blocks.push({ type: 'list', ordered: true, items })
        continue
      }

      // Paragraph (collect consecutive text lines until blank or next block starter)
      const paraLines: string[] = [cleanTrimmed]
      i += 1
      while (i < lines.length) {
        const nextRaw = lines[i]
        const nextTrim = nextRaw.trim()
        if (!nextTrim) break
        const nextClean = stripInlineHtmlTags(nextRaw, counters)
        const nextCleanTrim = nextClean.trim()
        if (!nextCleanTrim) {
          i += 1
          continue
        }
        if (
          /^#{1,6}\s+/.test(nextCleanTrim) ||
          isHorizontalRule(nextCleanTrim) ||
          nextCleanTrim.startsWith('>') ||
          isUnorderedListItem(nextClean) !== null ||
          isOrderedListItem(nextClean) !== null
        ) {
          break
        }
        paraLines.push(nextCleanTrim)
        i += 1
      }
      const tokens = parseInline(paraLines.join(' '), counters)
      if (tokens.length > 0) {
        blocks.push({ type: 'paragraph', tokens })
      }
    }
  }

  return {
    blocks,
    blockedExternalImages: counters.blockedExternalImages,
    strippedHtmlTags: counters.strippedHtmlTags,
  }
}
