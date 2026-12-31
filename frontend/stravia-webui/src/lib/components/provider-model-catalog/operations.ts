import type {
  ProviderModelChanges,
  ProviderModelMetadata,
  ProviderModelModalities,
  ProviderModelOperation,
  RoutePurpose,
  VendorCapability,
} from '#lib/types.js'

interface OperationOption {
  operation: ProviderModelOperation
  purpose: RoutePurpose
  channel?: VendorCapability
  input?: string
  output?: string
}

// 仅用于声明表单。实际可绑定用途始终取自服务端的 route_purposes。
const options: OperationOption[] = [
  { operation: 'infer', purpose: 'inference', output: 'text' },
  { operation: 'image_generation', purpose: 'image_generation', output: 'image' },
  { operation: 'web_search', purpose: 'web_search', channel: 'search' },
  { operation: 'audio_speech', purpose: 'audio_speech', input: 'text', output: 'audio' },
  { operation: 'audio_transcription', purpose: 'audio_transcription', input: 'audio', output: 'text' },
]

export function declarationOptions(channel: readonly VendorCapability[]): OperationOption[] {
  // Core 仅对联网搜索要求通道能力，协议直连模型不要求插件实现对应操作。
  return options.filter((option) => !option.channel || channel.includes(option.channel))
}

export function selectedPurposes(operations: readonly ProviderModelOperation[]): RoutePurpose[] {
  return options.filter((option) => operations.includes(option.operation)).map((option) => option.purpose)
}

export function declarationChanges(operations: ProviderModelOperation[], modalities?: ProviderModelModalities | null) {
  const changes: ProviderModelChanges = { operations: [...operations] }
  for (const target of ['input', 'output'] as const) {
    const values = new Set(modalities?.[target])
    for (const option of options) {
      const required = option[target]
      if (!required || values.has(required) || !operations.includes(option.operation)) continue
      values.add(required)
      changes[`modalities.${target}`] = [...values]
    }
  }
  return changes
}

export function modalityCellChanges(
  confirmed: ProviderModelModalities | null | undefined,
  draft: ProviderModelModalities,
  operations?: ProviderModelOperation[],
): ProviderModelChanges {
  const changes: ProviderModelChanges = {}
  for (const target of ['input', 'output'] as const) {
    const values = draft[target]
    if (values && JSON.stringify(values) !== JSON.stringify(confirmed?.[target])) {
      changes[`modalities.${target}`] = [...values]
    }
  }
  return operations ? { ...changes, ...declarationChanges(operations, draft) } : changes
}

export function withDeclaredOperations(
  metadata: ProviderModelMetadata,
  operations: ProviderModelOperation[],
): ProviderModelMetadata {
  const changes = declarationChanges(operations, metadata.modalities)
  const input = changes['modalities.input']
  const output = changes['modalities.output']
  if (!input && !output) return { ...metadata, operations }
  return {
    ...metadata,
    operations,
    modalities: { ...metadata.modalities, ...(input && { input }), ...(output && { output }) },
  }
}
