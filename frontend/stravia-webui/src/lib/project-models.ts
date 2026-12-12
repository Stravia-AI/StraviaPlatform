import type { ProjectModel } from './types.js'

function quote(value: string) {
  return "'" + value.replaceAll("'", "'\\''") + "'"
}

/** POSIX curl example for a project model and resolved gateway origin. Never reads credentials. */
export function projectModelExample(
  { model_id: model, purpose }: Pick<ProjectModel, 'model_id' | 'purpose'>,
  host: string,
): string {
  const auth = ' -H "Authorization: Bearer $STRAVIA_API_KEY"'
  const post = (path: string) => 'curl ' + quote(host + '/v1/' + path) + auth
  const json = (path: string, payload: object) =>
    post(path) + ' -H "Content-Type: application/json" -d ' + quote(JSON.stringify({ model, ...payload }))
  switch (purpose) {
    case 'inference':
      return json('chat/completions', { messages: [{ role: 'user', content: 'Hello' }] })
    case 'image_generation':
      return json('images/generations', { prompt: 'A wooden cabin at sunrise' })
    case 'audio_speech':
      return json('audio/speech', { input: 'Hello', voice: 'alloy' }) + ' --output speech.mp3'
    case 'audio_transcription':
      return post('audio/transcriptions') + ' --form-string ' + quote('model=' + model) + " -F 'file=@audio.wav'"
  }
}
