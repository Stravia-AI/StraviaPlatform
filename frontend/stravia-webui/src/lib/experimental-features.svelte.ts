import {
  EXPERIMENTAL_FEATURES_STORAGE_KEY,
  parseExperimentalFeaturesFlag,
  readExperimentalFeaturesEnabled,
  writeExperimentalFeaturesEnabled,
  type ExperimentalFeatureId,
} from './experimental-features.js'

class ExperimentalFeaturesState {
  enabled = $state(false)
  #listening = false

  restore(): void {
    const storage = typeof window === 'undefined' ? null : window.localStorage
    this.enabled = readExperimentalFeaturesEnabled(storage)
    this.#listenStorage()
  }

  setEnabled(next: boolean, persist = true): void {
    this.enabled = next
    if (persist && typeof window !== 'undefined') {
      writeExperimentalFeaturesEnabled(next, window.localStorage)
    }
  }

  /** 按功能 ID 检查可见性，便于功能转正后借助类型检查一次性清理所有门控。 */
  isEnabled(_feature: ExperimentalFeatureId): boolean {
    return this.enabled
  }

  #listenStorage(): void {
    if (this.#listening || typeof window === 'undefined') return
    this.#listening = true
    window.addEventListener('storage', (event) => {
      if (event.key === null) {
        this.enabled = false
      } else if (event.key === EXPERIMENTAL_FEATURES_STORAGE_KEY) {
        this.enabled = parseExperimentalFeaturesFlag(event.newValue)
      }
    })
  }
}

export const experimentalFeatures = new ExperimentalFeaturesState()
