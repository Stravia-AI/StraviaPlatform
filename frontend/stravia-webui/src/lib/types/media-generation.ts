export type MediaGenerationKind = 'image' | 'speech'

/** Global defaults and project overrides only control availability; models are derived from eligible routes. */
export interface MediaGenerationCapabilityConfig {
  enabled: boolean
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
  revision: number
  config: MediaGenerationConfig
  validation: MediaGenerationValidationView
}
export interface EligibleMediaGenerationRoute {
  id: string
  name: string | null
}
