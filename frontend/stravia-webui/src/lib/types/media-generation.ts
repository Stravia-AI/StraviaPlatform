export type MediaGenerationKind = 'image' | 'speech'

export interface MediaGenerationCapabilityConfig {
  enabled: boolean
  route_id: string | null
}

export interface MediaGenerationConfig {
  image: MediaGenerationCapabilityConfig
  speech: MediaGenerationCapabilityConfig
}

export interface MediaGenerationValidation {
  valid: boolean
  code: string | null
  message: string | null
}

export interface MediaGenerationValidationView {
  image: MediaGenerationValidation
  speech: MediaGenerationValidation
}

export interface MediaGenerationConfigView {
  config: MediaGenerationConfig
  validation: MediaGenerationValidationView
}

export interface EligibleMediaGenerationRoute {
  id: string
  name: string | null
}
