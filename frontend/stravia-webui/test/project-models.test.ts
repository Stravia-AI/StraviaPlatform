import { expect, test } from 'bun:test'
import { projectModelExample } from '../src/lib/project-models'

test('copy examples preserve the calling ID as data and refer only to the caller’s environment key', () => {
  const command = projectModelExample({ model_id: "lab's/alpha", purpose: 'inference' }, 'https://gateway.example')
  expect(command).toContain('/v1/chat/completions')
  expect(command).toContain('Authorization: Bearer $STRAVIA_API_KEY')
  expect(command).toContain(String.raw`"model":"lab'\''s/alpha"`)
})

test('media examples use the matching request format', () => {
  const example = (purpose: 'audio_speech' | 'audio_transcription' | 'image_generation') =>
    projectModelExample({ model_id: 'alpha', purpose }, 'https://gateway.example')
  expect(example('audio_transcription')).toContain("--form-string 'model=alpha'")
  expect(example('audio_speech')).toContain('/v1/audio/speech')
  expect(example('image_generation')).toContain('/v1/images/generations')
})
