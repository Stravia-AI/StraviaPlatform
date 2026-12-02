import { describe, expect, test } from 'bun:test'
import { decodeAdmin, isResourceConflictError, ResourceConflictError } from '../src/lib/auth'

describe('ResourceConflictError', () => {
  test('decodeAdmin throws ResourceConflictError with parsed blockers on 409 resource_in_use', async () => {
    const response = new Response(
      JSON.stringify({
        code: 'resource_in_use',
        error: 'Unbind this Route from active platform features before deleting it',
        params: {
          blockers: [
            {
              kind: 'media_generation',
              id: 'image',
              label: 'Media Generation (Image)',
              detail: 'image',
            },
            {
              kind: 'web_search',
              id: 'external',
              label: 'Web Search',
            },
            { invalid: true },
          ],
        },
      }),
      {
        status: 409,
        headers: { 'Content-Type': 'application/json' },
      },
    )

    let caught: unknown
    try {
      await decodeAdmin(response)
    } catch (error) {
      caught = error
    }

    expect(caught).toBeInstanceOf(ResourceConflictError)
    expect(isResourceConflictError(caught)).toBe(true)
    if (isResourceConflictError(caught)) {
      expect(caught.status).toBe(409)
      expect(caught.code).toBe('resource_in_use')
      expect(caught.message).toBe('Unbind this Route from active platform features before deleting it')
      expect(caught.blockers).toEqual([
        {
          kind: 'media_generation',
          id: 'image',
          label: 'Media Generation (Image)',
          detail: 'image',
        },
        {
          kind: 'web_search',
          id: 'external',
          label: 'Web Search',
          detail: null,
        },
      ])
    }
  })

  test('decodeAdmin throws normal Error for non-resource_in_use 409', async () => {
    const response = new Response(
      JSON.stringify({
        code: 'WORKER_QUOTA_EXCEEDED',
        error: 'Only one online worker is supported',
      }),
      {
        status: 409,
        headers: { 'Content-Type': 'application/json' },
      },
    )

    let caught: unknown
    try {
      await decodeAdmin(response)
    } catch (error) {
      caught = error
    }

    expect(caught).toBeInstanceOf(Error)
    expect(isResourceConflictError(caught)).toBe(false)
    expect((caught as Error & { code?: string; status?: number }).code).toBe('WORKER_QUOTA_EXCEEDED')
    expect((caught as Error & { code?: string; status?: number }).status).toBe(409)
  })
})
