import type { ProviderModelMetadata, ProviderModelModalities, RoutePurpose, VendorCapability } from '#lib/types.js'

interface OperationOption {
  operation: string
  purpose: RoutePurpose
  channel: VendorCapability
  input?: string
  output?: string
}

// 仅用于声明表单。实际可绑定用途始终取自服务端的 route_purposes。
const options: OperationOption[] = [
  { operation: 'infer', purpose: 'inference', channel: 'infer', output: 'text' },
  { operation: 'image_generation', purpose: 'image_generation', channel: 'media_image', output: 'image' },
  { operation: 'web_search', purpose: 'web_search', channel: 'search' },
  { operation: 'audio_speech', purpose: 'audio_speech', channel: 'infer', input: 'text', output: 'audio' },
  {
    operation: 'audio_transcription',
    purpose: 'audio_transcription',
    channel: 'infer',
    input: 'audio',
    output: 'text',
  },
]

export function declarationOptions(channel: readonly VendorCapability[]): OperationOption[] {
  return options.filter((option) => channel.includes(option.channel))
}

export function selectedPurposes(operations: readonly string[]): RoutePurpose[] {
  return options.filter((option) => operations.includes(option.operation)).map((option) => option.purpose)
}

export function declarationChanges(operations: string[], modalities?: ProviderModelModalities | null) {
  const changes: Record<string, string[]> = { operations: [...operations] }
  for (const target of ['input', 'output'] as const) {
    const values = new Set(modalities?.[target])
    for (const option of options) {
      const required = option[target]
      if (!required || !operations.includes(option.operation)) continue
      values.add(required)
      changes[`modalities.${target}`] = [...values]
    }
  }
  return changes
}

export function withDeclaredOperations(metadata: ProviderModelMetadata, operations: string[]): ProviderModelMetadata {
  const changes = declarationChanges(operations, metadata.modalities)
  const input = changes['modalities.input']
  const output = changes['modalities.output']
  if (!input && !output) return { ...metadata, operations }
  return {
    ...metadata,
    operations,
    modalities: {
      input: input ?? metadata.modalities?.input ?? [],
      output: output ?? metadata.modalities?.output ?? [],
    },
  }
}
