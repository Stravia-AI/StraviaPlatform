import { describe, expect, test } from 'bun:test'

import { buildOpenApiDocsUrls } from '#lib/openapi-docs.js'

describe('buildOpenApiDocsUrls', () => {
  test('resolves relative server API base against HTTP origin', () => {
    expect(buildOpenApiDocsUrls('/api/v1', 'http://127.0.0.1:23471')).toEqual({
      interactiveDocsUrl: 'http://127.0.0.1:23471/api/v1/docs',
      specJsonUrl: 'http://127.0.0.1:23471/api/v1/openapi.json',
    })
  })

  test('resolves relative server API base behind HTTPS reverse proxy', () => {
    expect(buildOpenApiDocsUrls('/api/v1/', 'https://stravia.example.com')).toEqual({
      interactiveDocsUrl: 'https://stravia.example.com/api/v1/docs',
      specJsonUrl: 'https://stravia.example.com/api/v1/openapi.json',
    })
  })

  test('preserves absolute desktop API base and strips trailing slash', () => {
    expect(buildOpenApiDocsUrls('http://127.0.0.1:24567/api/v1/', 'tauri://localhost')).toEqual({
      interactiveDocsUrl: 'http://127.0.0.1:24567/api/v1/docs',
      specJsonUrl: 'http://127.0.0.1:24567/api/v1/openapi.json',
    })
  })

  test('falls back to relative path when origin is unavailable', () => {
    expect(buildOpenApiDocsUrls('/api/v1')).toEqual({
      interactiveDocsUrl: '/api/v1/docs',
      specJsonUrl: '/api/v1/openapi.json',
    })
  })
})
