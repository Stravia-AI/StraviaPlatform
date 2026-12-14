import { describe, expect, test } from 'bun:test'

import { fileBasename, isExecutableHarnessFile, parseHarnessPreview } from '../src/lib/connect-harness'

describe('connect-harness', () => {
  test('keeps Python comments in the extension and native settings in the masked preview', () => {
    const parsed = parseHarnessPreview(
      '# ~/.hermes/stravia.json\n{}\n\n# ~/.hermes/plugins/stravia/__init__.py\n# Plugin entry\ndef register(ctx): pass\n\n# ~/.hermes/config.yaml\nplugins: {}',
    )
    expect(parsed.primary).toBe('# ~/.hermes/stravia.json\n{}\n\n# ~/.hermes/config.yaml\nplugins: {}')
    expect(parsed.executables[0].content).toBe('# Plugin entry\ndef register(ctx): pass')
  })
  test('splits multi-file harness preview into primary config and collapsible executables', () => {
    const preview = [
      '# ~/.omp/agent/stravia.json',
      '{',
      '  "version": 1,',
      '  "extensionSha256": "0c32b3f199aabbccddeeff001122ed8a",',
      '  "apiKey": "sk-****"',
      '}',
      '',
      '# ~/.omp/agent/extensions/stravia.js',
      'export default function stravia() {}',
    ].join('\n')

    const parsed = parseHarnessPreview(preview)
    expect(parsed.primary).toContain('"extensionSha256"')
    expect(parsed.primary).not.toContain('export default function')
    expect(parsed.extensionDigest).toBe('0c32b3f1…ed8a')
    expect(parsed.executables).toEqual([
      {
        path: '~/.omp/agent/extensions/stravia.js',
        filename: 'stravia.js',
        content: 'export default function stravia() {}',
        isExecutable: true,
      },
    ])
  })

  test('keeps multiple non-executable files with headers while separating scripts', () => {
    const preview = [
      '# /home/u/.omp/agent/stravia.json',
      '{"version":1}',
      '',
      '# /home/u/.omp/agent/extensions/stravia.js',
      'console.log(1)',
      '',
      '# /home/u/.omp/agent/models.yml',
      '- providers.stravia',
    ].join('\n')

    const parsed = parseHarnessPreview(preview)
    expect(parsed.primary).toBe(
      '# /home/u/.omp/agent/stravia.json\n{"version":1}\n\n# /home/u/.omp/agent/models.yml\n- providers.stravia',
    )
    expect(parsed.executables).toHaveLength(1)
    expect(parsed.executables[0].filename).toBe('stravia.js')
  })

  test('preserves plain or single-section previews without hiding content', () => {
    expect(parseHarnessPreview('{"webSearch":false,"imageGeneration":false}')).toEqual({
      primary: '{"webSearch":false,"imageGeneration":false}',
      executables: [],
    })
    expect(parseHarnessPreview('# /home/u/.omp/agent/extensions/stravia.js\nexport {}')).toEqual({
      primary: '# /home/u/.omp/agent/extensions/stravia.js\nexport {}',
      executables: [],
      extensionDigest: undefined,
    })
  })

  test('classifies executable extensions across POSIX and Windows paths', () => {
    expect(fileBasename('C:\\Users\\demo\\.omp\\agent\\extensions\\stravia.js')).toBe('stravia.js')
    expect(isExecutableHarnessFile('~/.omp/agent/extensions/stravia.js')).toBe(true)
    expect(isExecutableHarnessFile('~/.omp/agent/stravia.json')).toBe(false)
  })
})
