import { describe, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { isSafeHttpUrl, parseSafeMarkdown } from '../src/lib/safe-markdown'

describe('isSafeHttpUrl', () => {
  test('accepts only http and https URLs', () => {
    expect(isSafeHttpUrl('https://huggingface.co/hexgrad/Kokoro-82M')).toBe('https://huggingface.co/hexgrad/Kokoro-82M')
    expect(isSafeHttpUrl('http://localhost:8080/license')).toBe('http://localhost:8080/license')
  })

  test('rejects javascript:, data:, vbscript:, file:, protocol-relative, and control characters', () => {
    expect(isSafeHttpUrl('javascript:alert(1)')).toBeNull()
    expect(isSafeHttpUrl('JAVASCRIPT:alert(1)')).toBeNull()
    expect(isSafeHttpUrl('data:text/html,<script>alert(1)</script>')).toBeNull()
    expect(isSafeHttpUrl('vbscript:msgbox(1)')).toBeNull()
    expect(isSafeHttpUrl('file:///etc/passwd')).toBeNull()
    expect(isSafeHttpUrl('//evil.example/x.js')).toBeNull()
    expect(isSafeHttpUrl('https://example.com/\nfoo')).toBeNull()
    expect(isSafeHttpUrl('')).toBeNull()
    expect(isSafeHttpUrl(null)).toBeNull()
  })
})

describe('parseSafeMarkdown', () => {
  test('strips raw HTML tags, dangerous blocks, comments, and HTML img tags', () => {
    const raw = [
      '# Safe Title',
      '',
      '<script>window.pwned = true</script>',
      '<style>body { display: none }</style>',
      '<iframe src="https://evil.example"></iframe>',
      '<!-- secret comment -->',
      'Hello <img src="https://tracker.example/pixel.png" onerror="alert(1)" /> <b onclick="alert(1)">World</b>!',
    ].join('\n')

    const doc = parseSafeMarkdown(raw)
    expect(doc.blockedExternalImages).toBe(1)
    expect(doc.strippedHtmlTags).toBeGreaterThan(0)
    expect(doc.blocks.length).toBe(2)
    expect(doc.blocks[0]).toEqual({ type: 'heading', level: 1, tokens: [{ type: 'text', text: 'Safe Title' }] })
    // Confirm zero script/iframe text leaks into paragraphs
    const serialized = JSON.stringify(doc.blocks)
    expect(serialized).not.toContain('window.pwned')
    expect(serialized).not.toContain('evil.example')
    expect(serialized).not.toContain('onerror')
    expect(serialized).not.toContain('<script')
    expect(serialized).toContain('World')
  })

  test('blocks markdown external images and linked images without emitting any image nodes', () => {
    const raw = [
      '![tracking pixel](https://evil.example/pixel.gif)',
      '',
      '[![badge](https://img.shields.io/badge/test-green)](https://huggingface.co/repo)',
      '',
      'Keep this [safe link](https://huggingface.co/hexgrad/Kokoro-82M) and strip [bad link](javascript:alert(1)).',
    ].join('\n')

    const doc = parseSafeMarkdown(raw)
    expect(doc.blockedExternalImages).toBe(2)

    const serialized = JSON.stringify(doc.blocks)
    expect(serialized).not.toContain('pixel.gif')
    expect(serialized).not.toContain('shields.io')
    expect(serialized).not.toContain('javascript:')

    const lastBlock = doc.blocks[doc.blocks.length - 1]
    expect(lastBlock?.type).toBe('paragraph')
    if (lastBlock?.type === 'paragraph') {
      const linkTokens = lastBlock.tokens.filter((t) => t.type === 'link')
      expect(linkTokens).toEqual([
        {
          type: 'link',
          href: 'https://huggingface.co/hexgrad/Kokoro-82M',
          children: [{ type: 'text', text: 'safe link' }],
        },
      ])
      // Bad link keeps readable text without an href
      const allText = lastBlock.tokens.map((t) => (t.type === 'text' ? t.text : '')).join('')
      expect(allText).toContain('bad link')
    }
  })

  test('parses headings, lists, blockquotes, horizontal rules, inline emphasis, and code fences', () => {
    const raw = [
      '## Usage Guide',
      '',
      '- Use **Kokoro** with `audio.cpp`',
      '- Supports *streaming* synthesis',
      '',
      '1. First step',
      '2. Second step',
      '',
      '> Licensed under Apache-2.0',
      '',
      '---',
      '',
      '```bash',
      'echo "<script>not executed inside code text</script>"',
      '```',
    ].join('\n')

    const doc = parseSafeMarkdown(raw)
    expect(doc.blocks.map((b) => b.type)).toEqual(['heading', 'list', 'list', 'blockquote', 'hr', 'code'])

    const ul = doc.blocks[1]
    expect(ul).toEqual({
      type: 'list',
      ordered: false,
      items: [
        [
          { type: 'text', text: 'Use ' },
          { type: 'strong', children: [{ type: 'text', text: 'Kokoro' }] },
          { type: 'text', text: ' with ' },
          { type: 'code', code: 'audio.cpp' },
        ],
        [
          { type: 'text', text: 'Supports ' },
          { type: 'em', children: [{ type: 'text', text: 'streaming' }] },
          { type: 'text', text: ' synthesis' },
        ],
      ],
    })

    const codeBlock = doc.blocks[5]
    expect(codeBlock).toEqual({
      type: 'code',
      language: 'bash',
      code: 'echo "<script>not executed inside code text</script>"',
    })
  })

  test('counts inline HTML tags once across paragraphs, blockquotes, and list items without double-counting', () => {
    const raw = [
      'Paragraph with <span>one</span> inline tag pair.',
      '',
      '> Quote with <b>bold</b> tag pair.',
      '',
      '- List item with <em>emphasis</em> tag pair.',
    ].join('\n')

    const doc = parseSafeMarkdown(raw)
    // 3 opening + 3 closing inline HTML tags = 6 total (never doubled to 12)
    expect(doc.strippedHtmlTags).toBe(6)
    expect(doc.blocks.map((b) => b.type)).toEqual(['paragraph', 'blockquote', 'list'])
    const serialized = JSON.stringify(doc.blocks)
    expect(serialized).not.toContain('<span>')
    expect(serialized).not.toContain('<b>')
    expect(serialized).not.toContain('<em>')
    expect(serialized).toContain('one')
    expect(serialized).toContain('bold')
    expect(serialized).toContain('emphasis')
  })

  test('SafeMarkdown.svelte contains zero raw {@html} and zero <img> tags', () => {
    const source = readFileSync(resolve(import.meta.dir, '../src/lib/components/SafeMarkdown.svelte'), 'utf8')
    expect(source).not.toContain('{@html')
    expect(source).not.toMatch(/<img\b/i)
  })
})
