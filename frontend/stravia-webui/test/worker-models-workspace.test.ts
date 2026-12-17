import { describe, expect, test } from 'bun:test'
import { decodeAdmin, isLicenseAcceptanceRequiredError, LicenseAcceptanceRequiredError } from '../src/lib/auth'
import type {
  ComponentJobEventPayload,
  DiscoverModelItem,
  DiscoverModelPackage,
  HubResolvedRepoView,
  ModelCardApiResponse,
  ModelCheckUpdateResponse,
  ModelDownloadEventPayload,
  WorkerModelDownloadJobRecord,
  WorkerModelInventoryItem,
} from '../src/lib/types/worker'
import {
  buildCardVariantDownloadRequest,
  buildFilesFromCardVariant,
  buildFilesFromDiscoverPackage,
  buildFilesFromHubSelection,
  buildFilesFromUpdateCheck,
  buildHubWorkerModelId,
  DEFAULT_DISCOVER_FIT_FILTER,
  discoverLicenseDisplay,
  downloadProgressPercent,
  formatCompactPackageLabel,
  formatShortReleaseDate,
  hardwareFitPresentation,
  isValidSelectionPolicy,
  matchesDiscoverFitFilter,
  parseTtsDefaults,
  patchComponentJobsFromSse,
  patchDownloadJobsFromSse,
  pickDefaultDiscoverPackage,
  serializeTtsDefaults,
  sortDiscoverItems,
  VALID_SELECTION_POLICIES,
  validateVoiceAliasRows,
  vramHeadroomBytes,
  vramUsageRatio,
  type LiveComponentJobState,
  type LiveDownloadJob,
} from '../src/lib/worker-models-workspace'

describe('LicenseAcceptanceRequiredError (HTTP 412)', () => {
  test('decodeAdmin throws typed LicenseAcceptanceRequiredError with full params', async () => {
    const response = new Response(
      JSON.stringify({
        code: 'license_acceptance_required',
        error: 'License acceptance required before downloading this model',
        params: {
          model_source_key: 'huggingface:org/restricted-tts@main',
          license_id: 'cc-by-nc-4.0',
          license_class: 'non_commercial',
          license_url: 'https://huggingface.co/org/restricted-tts',
          gated: true,
          gated_token_configured: false,
        },
      }),
      { status: 412, headers: { 'Content-Type': 'application/json' } },
    )

    let caught: unknown
    try {
      await decodeAdmin(response)
    } catch (error) {
      caught = error
    }

    expect(caught).toBeInstanceOf(LicenseAcceptanceRequiredError)
    expect(isLicenseAcceptanceRequiredError(caught)).toBe(true)
    if (isLicenseAcceptanceRequiredError(caught)) {
      expect(caught.status).toBe(412)
      expect(caught.code).toBe('license_acceptance_required')
      expect(caught.modelSourceKey).toBe('huggingface:org/restricted-tts@main')
      expect(caught.licenseId).toBe('cc-by-nc-4.0')
      expect(caught.licenseClass).toBe('non_commercial')
      expect(caught.licenseUrl).toBe('https://huggingface.co/org/restricted-tts')
      expect(caught.gated).toBe(true)
      expect(caught.gatedTokenConfigured).toBe(false)
    }
  })
})

describe('selection_policy contract (strictly auto | force_disabled)', () => {
  test('allows only auto and force_disabled and rejects force_enabled', () => {
    expect(VALID_SELECTION_POLICIES).toEqual(['auto', 'force_disabled'])
    expect(isValidSelectionPolicy('auto')).toBe(true)
    expect(isValidSelectionPolicy('force_disabled')).toBe(true)
    expect(isValidSelectionPolicy('force_enabled')).toBe(false)
    expect(isValidSelectionPolicy('')).toBe(false)
  })
})

describe('hardware fit tiers & discover filtering', () => {
  test('defaults to suitable filter and filters 4 tiers accurately', () => {
    expect(DEFAULT_DISCOVER_FIT_FILTER).toBe('suitable')

    expect(matchesDiscoverFitFilter('recommended', 'suitable')).toBe(true)
    expect(matchesDiscoverFitFilter('compatible', 'suitable')).toBe(true)
    expect(matchesDiscoverFitFilter('insufficient_memory', 'suitable')).toBe(false)
    expect(matchesDiscoverFitFilter('engine_unavailable', 'suitable')).toBe(false)

    expect(matchesDiscoverFitFilter('recommended', 'recommended')).toBe(true)
    expect(matchesDiscoverFitFilter('compatible', 'recommended')).toBe(false)

    expect(matchesDiscoverFitFilter('engine_unavailable', 'all')).toBe(true)
    expect(matchesDiscoverFitFilter('insufficient_memory', 'all')).toBe(true)
  })

  test('flags insufficient_memory for soft confirm and engine_unavailable for engine install', () => {
    expect(hardwareFitPresentation('recommended', 'en-US')).toMatchObject({
      tier: 'recommended',
      tone: 'healthy',
      requiresSoftConfirm: false,
      requiresEngineInstall: false,
    })
    expect(hardwareFitPresentation('compatible', 'en-US')).toMatchObject({
      tier: 'compatible',
      requiresSoftConfirm: false,
      requiresEngineInstall: false,
    })
    expect(hardwareFitPresentation('insufficient_memory', 'en-US')).toMatchObject({
      tier: 'insufficient_memory',
      tone: 'warning',
      requiresSoftConfirm: true,
      requiresEngineInstall: false,
    })
    expect(hardwareFitPresentation('engine_unavailable', 'en-US')).toMatchObject({
      tier: 'engine_unavailable',
      tone: 'neutral',
      requiresSoftConfirm: false,
      requiresEngineInstall: true,
    })
    expect(hardwareFitPresentation('size_unknown', 'en-US')).toMatchObject({
      tier: 'size_unknown',
      tone: 'neutral',
      requiresSoftConfirm: false,
      requiresEngineInstall: false,
    })
    expect(matchesDiscoverFitFilter('size_unknown', 'suitable')).toBe(false)
    expect(matchesDiscoverFitFilter('size_unknown', 'all')).toBe(true)
  })

  test('computes VRAM bar tone and picks downloadable default packages', () => {
    expect(vramUsageRatio({ tier: 'size_unknown', estimated_vram_bytes: 0, available_memory_bytes: 16e9 })).toBeNull()
    expect(
      vramUsageRatio({ tier: 'recommended', estimated_vram_bytes: 4e9, available_memory_bytes: 16e9 }),
    ).toMatchObject({ actualPercent: 25, tone: 'healthy' })
    expect(
      vramUsageRatio({ tier: 'compatible', estimated_vram_bytes: 14e9, available_memory_bytes: 16e9 }),
    ).toMatchObject({ actualPercent: 88, tone: 'warning' })
    expect(
      vramUsageRatio({ tier: 'insufficient_memory', estimated_vram_bytes: 20e9, available_memory_bytes: 16e9 }),
    ).toMatchObject({ actualPercent: 125, barPercent: 100, tone: 'destructive' })

    expect(formatShortReleaseDate('2026-12-07T10:00:00Z')).toBe('2026-12-07')

    const item: DiscoverModelItem = {
      family: 'audio8_asr',
      display_name: 'Audio8 ASR',
      description: '',
      engine_id: 'audio.cpp',
      tasks: ['asr'],
      languages: ['en'],
      supports_streaming: false,
      builtin_voices: [],
      model_source_key: 'audio-cpp/audio.cpp-gguf',
      license_class: 'commercial_allowed',
      gated: false,
      license_accepted: true,
      hardware_fit: { tier: 'recommended', estimated_vram_bytes: 1e9, reason: 'ok' },
      packages: [
        {
          package_id: 'unsupported_gguf',
          worker_model_id: 'audiocpp/unsupported_gguf',
          is_default: true,
          downloadable: false,
          weight_bytes: 0,
          hardware_fit: { tier: 'size_unknown', estimated_vram_bytes: 0, reason: 'unknown' },
          files: [],
        },
        {
          package_id: 'downloadable_sf',
          worker_model_id: 'audiocpp/downloadable_sf',
          is_default: false,
          downloadable: true,
          weight_bytes: 500_000_000,
          hardware_fit: { tier: 'recommended', estimated_vram_bytes: 800_000_000, reason: 'ok' },
          files: [],
        },
      ],
    }
    expect(pickDefaultDiscoverPackage(item)?.package_id).toBe('downloadable_sf')
    expect(sortDiscoverItems([item], 'newest')).toHaveLength(1)
  })

  test('strips redundant display_name prefix from package labels and computes VRAM headroom', () => {
    expect(
      formatCompactPackageLabel('MOSS-TTS-Nano', {
        package_id: 'q8',
        label: 'MOSS-TTS-Nano 100M Q8_0 GGUF',
        quant: 'q8_0',
      }),
    ).toBe('100M Q8_0 GGUF')
    expect(
      formatCompactPackageLabel('LFM3-Audio', { package_id: 'q8', label: 'LFM3-Audio-2B Q8_0 GGUF', quant: 'q8_0' }),
    ).toBe('2B Q8_0 GGUF')
    expect(
      formatCompactPackageLabel('VoxCPM1', { package_id: 'q8', label: 'VoxCPM 0.5B Q8_0 GGUF', quant: 'q8_0' }),
    ).toBe('VoxCPM 0.5B Q8_0 GGUF')
    expect(formatCompactPackageLabel('VoxMel', { package_id: 'f16', label: 'VoxMel', quant: 'f16' })).toBe('F16')

    expect(vramHeadroomBytes({ tier: 'recommended', estimated_vram_bytes: 2e9, available_memory_bytes: 16e9 })).toEqual(
      { remainingBytes: 14e9, availableBytes: 16e9, exceeded: false },
    )
    expect(
      vramHeadroomBytes({ tier: 'insufficient_memory', estimated_vram_bytes: 18e9, available_memory_bytes: 16e9 }),
    ).toEqual({ remainingBytes: -2e9, availableBytes: 16e9, exceeded: true })
    expect(
      vramHeadroomBytes({ tier: 'size_unknown', estimated_vram_bytes: 0, available_memory_bytes: 16e9 }),
    ).toBeNull()

    expect(discoverLicenseDisplay('OpenMOSS-Team/MOSS-TTS-Nano-100M', 'unclear', 'en-US')).toMatchObject({
      isRestrictedWarning: false,
    })
    expect(discoverLicenseDisplay('OpenMOSS-Team/MOSS-TTS-Nano-100M', 'unclear', 'en-US').label).not.toContain('/')
    expect(discoverLicenseDisplay('CC-BY-NC-4.0', 'non_commercial', 'en-US')).toEqual({
      label: 'CC-BY-NC-4.0',
      isRestrictedWarning: true,
    })
    expect(discoverLicenseDisplay('MIT', 'commercial_allowed', 'en-US')).toEqual({
      label: 'MIT',
      isRestrictedWarning: false,
    })
  })
})

describe('TTS defaults_json editor serialization', () => {
  test('round-trips default_voice, voice_aliases, and fallback while preserving unrelated keys', () => {
    const initial = {
      default_voice: 'af_heart',
      voice_aliases: { alloy: 'af_heart', nova: 'bf_emma' },
      fallback_unknown_voice_to_default: true,
      sample_rate_hz: 24000,
    }

    const parsed = parseTtsDefaults(initial)
    expect(parsed.defaultVoice).toBe('af_heart')
    expect(parsed.voiceAliases).toEqual([
      { alias: 'alloy', target: 'af_heart' },
      { alias: 'nova', target: 'bf_emma' },
    ])
    expect(parsed.fallbackUnknownVoiceToDefault).toBe(true)

    const serialized = serializeTtsDefaults(
      {
        defaultVoice: 'bf_emma',
        voiceAliases: [{ alias: 'shimmer', target: 'bf_emma' }],
        fallbackUnknownVoiceToDefault: false,
      },
      initial,
    )

    expect(serialized).toEqual({
      default_voice: 'bf_emma',
      voice_aliases: { shimmer: 'bf_emma' },
      fallback_unknown_voice_to_default: false,
      sample_rate_hz: 24000,
    })
  })

  test('detects duplicate and incomplete voice alias rows', () => {
    const res = validateVoiceAliasRows([
      { alias: 'alloy', target: 'af_heart' },
      { alias: 'alloy', target: 'bf_emma' },
      { alias: 'echo', target: '' },
      { alias: '', target: '' },
    ])
    expect(res.valid).toBe(false)
    expect(res.duplicateAliases).toEqual(['alloy'])
    expect(res.incompleteCount).toBe(1)
  })
})

describe('SSE download & component job patching', () => {
  const baseJob: WorkerModelDownloadJobRecord = {
    id: 'dl_01',
    worker_id: 'wrk_01',
    engine_id: 'audio.cpp',
    worker_model_id: 'kokoro-82m',
    status: 'queued',
    stage: null,
    request_spec_json: {},
    downloaded_bytes: 0,
    total_bytes: 1_000_000,
    selected_mirror: null,
    retry_count: 0,
    error_code: null,
    error_message: null,
    created_at: 1733011000000,
    updated_at: 1733011000000,
    finished_at: null,
  }

  test('patches live download progress and detects completion', () => {
    const progressEvent: ModelDownloadEventPayload = {
      worker_id: 'wrk_01',
      job_id: 'dl_01',
      progress: {
        job_id: 'dl_01',
        stage: 'downloading',
        downloaded_bytes: 450_000,
        total_bytes: 1_000_000,
        bytes_per_sec: 125_000,
        current_file: 'kokoro-v1.0.gguf',
        completed_files: 0,
        total_files: 1,
      },
      timestamp_ms: 1733011200000,
    }

    const step1 = patchDownloadJobsFromSse([baseJob] as LiveDownloadJob[], progressEvent)
    expect(step1.needsRefetch).toBe(false)
    expect(step1.completedModel).toBeNull()
    expect(step1.jobs[0]).toMatchObject({
      status: 'running',
      stage: 'downloading',
      downloaded_bytes: 450_000,
      bytes_per_sec: 125_000,
      current_file: 'kokoro-v1.0.gguf',
    })
    expect(downloadProgressPercent(450_000, 1_000_000)).toBe(45)

    const completedEvent: ModelDownloadEventPayload = {
      worker_id: 'wrk_01',
      job_id: 'dl_01',
      finished: {
        job_id: 'dl_01',
        outcome: {
          status: 'completed',
          model: {
            engine_id: 'audio.cpp',
            model_id: 'kokoro-82m',
            install_state: 'ready',
            capabilities: {
              supported_purposes: ['audio_speech'],
              supports_streaming: true,
              supports_timestamps: false,
              supports_word_timestamps: false,
              supports_diarization: false,
              supports_instructions: false,
              supports_speed: true,
              supports_logprobs: false,
              languages: ['en'],
              builtin_voices: ['af_heart'],
            },
            disk_bytes: 1_000_000,
          },
        },
      },
      timestamp_ms: 1733011260000,
    }

    const step2 = patchDownloadJobsFromSse(step1.jobs, completedEvent)
    expect(step2.completedModel).toBe('kokoro-82m')
    expect(step2.needsRefetch).toBe(true)
    expect(step2.jobs[0]).toMatchObject({ status: 'completed', downloaded_bytes: 1_000_000, bytes_per_sec: null })
    expect(patchDownloadJobsFromSse(step2.jobs, completedEvent).completedModel).toBeNull()
  })

  test('late progress cannot reopen a finished download', () => {
    const finished = {
      ...baseJob,
      status: 'completed' as const,
      downloaded_bytes: 1_000_000,
      finished_at: baseJob.updated_at,
    }
    const late = patchDownloadJobsFromSse([finished], {
      worker_id: 'wrk_01',
      job_id: 'dl_01',
      timestamp_ms: baseJob.updated_at - 1,
      progress: { job_id: 'dl_01', stage: 'downloading', downloaded_bytes: 100, total_bytes: 1_000_000 },
    })
    expect(late.jobs[0]).toEqual(finished)
    expect(late.completedModel).toBeNull()
  })

  test('flags refetch when download SSE event refers to an unknown job_id', () => {
    const unknownEvent: ModelDownloadEventPayload = {
      worker_id: 'wrk_01',
      job_id: 'dl_unknown',
      progress: { job_id: 'dl_unknown', stage: 'downloading', downloaded_bytes: 100, total_bytes: 1000 },
      timestamp_ms: 1733011200000,
    }
    const res = patchDownloadJobsFromSse([baseJob], unknownEvent)
    expect(res.needsRefetch).toBe(true)
  })

  test('patches component_job SSE progress and reports terminal finishedOutcome', () => {
    const progressEvt: ComponentJobEventPayload = {
      worker_id: 'wrk_01',
      job_id: 'cj_01',
      component_id: 'engine-audio',
      progress: {
        job_id: 'cj_01',
        component_id: 'engine-audio',
        stage: 'downloading',
        downloaded_bytes: 50_000_000,
        total_bytes: 100_000_000,
        message: 'Fetching engine-audio CUDA package',
      },
      timestamp_ms: 1733011200000,
    }

    const emptyComponentMap: Record<string, LiveComponentJobState> = {}
    const s1 = patchComponentJobsFromSse(emptyComponentMap, progressEvt)
    expect(s1.finishedOutcome).toBeUndefined()
    expect(s1.jobs['engine-audio']).toMatchObject({
      status: 'running',
      stage: 'downloading',
      downloaded_bytes: 50_000_000,
      total_bytes: 100_000_000,
    })

    const doneEvt: ComponentJobEventPayload = {
      worker_id: 'wrk_01',
      job_id: 'cj_01',
      component_id: 'engine-audio',
      finished: {
        status: 'installed',
        component: { component_id: 'engine-audio', version: '0.4.2', variant: 'cuda', active: true },
      },
      timestamp_ms: 1733011260000,
    }

    const s2 = patchComponentJobsFromSse(s1.jobs, doneEvt)
    expect(s2.finishedOutcome).toEqual({
      status: 'installed',
      component: { component_id: 'engine-audio', version: '0.4.2', variant: 'cuda', active: true },
    })
    expect(s2.jobs['engine-audio']?.status).toBe('installed')

    const failedEvt: ComponentJobEventPayload = {
      worker_id: 'wrk_01',
      job_id: 'cj_02',
      component_id: 'engine-audio',
      finished: { status: 'failed', error: { code: 'transfer_failed', message: 'connection reset by peer' } },
      timestamp_ms: 1733011270000,
    }
    const s3 = patchComponentJobsFromSse(s1.jobs, failedEvt)
    expect(s3.finishedOutcome?.status).toBe('failed')
    expect(s3.jobs['engine-audio']?.status).toBe('failed')
    expect(s3.jobs['engine-audio']?.error_message).toBe('connection reset by peer')
  })
})

describe('download file payload builders', () => {
  test('builds verified file entries for discover package, hub selection, and update check', () => {
    expect(buildHubWorkerModelId('huggingface', 'hexgrad/Kokoro-82M', ['kokoro-q8.gguf'])).toBe(
      'hf/hexgrad/Kokoro-82M@kokoro-q8',
    )
    expect(buildHubWorkerModelId('modelscope', 'org/repo', ['a.gguf', 'b.json'])).toBe('ms/org/repo@a-2f')

    const fit = {
      tier: 'recommended' as const,
      estimated_vram_bytes: 200_000_000,
      available_memory_bytes: 8_000_000_000,
      active_backend: 'cuda',
      reason: 'Fits in VRAM',
    }

    const discoverItem = {
      family: 'kokoro',
      display_name: 'Kokoro 82M',
      description: 'Fast neural TTS',
      engine_id: 'audio.cpp',
      tasks: ['tts'],
      languages: ['en'],
      supports_streaming: true,
      builtin_voices: ['af_heart'],
      source_repo: 'hexgrad/Kokoro-82M',
      model_source_key: 'huggingface:hexgrad/Kokoro-82M@main',
      license_id: 'apache-2.0',
      license_class: 'commercial_allowed',
      gated: false,
      license_accepted: true,
      hardware_fit: fit,
      packages: [],
    } as DiscoverModelItem

    const pkg: DiscoverModelPackage = {
      package_id: 'q8',
      worker_model_id: 'kokoro-82m-q8',
      label: 'Q8_0',
      quant: 'Q8_0',
      weight_bytes: 120_000_000,
      hardware_fit: fit,
      files: [{ file_key: 'kokoro-q8.gguf', size_bytes: 120_000_000, checksum: { kind: 'sha256', sha256: 'abcd' } }],
    }

    const pkgFiles = buildFilesFromDiscoverPackage(discoverItem, pkg)
    expect(pkgFiles).toEqual({
      ok: true,
      files: [
        {
          file_key: 'kokoro-q8.gguf',
          size_bytes: 120_000_000,
          checksum: { kind: 'sha256', sha256: 'abcd' },
          candidate_urls: ['https://huggingface.co/hexgrad/Kokoro-82M/resolve/main/kokoro-q8.gguf'],
          hub_path: 'kokoro-q8.gguf',
        },
      ],
    })

    const resolved: HubResolvedRepoView = {
      hub: 'huggingface',
      repo_id: 'hexgrad/Kokoro-82M',
      revision: 'abc123',
      model_source_key: 'huggingface:hexgrad/Kokoro-82M@abc123',
      gated: false,
      license_accepted: true,
      gated_token_configured: false,
      license_id: 'apache-2.0',
      license_class: 'commercial_allowed',
      tags: ['tts'],
      files: [
        {
          path: 'kokoro-q8.gguf',
          size_bytes: 120_000_000,
          checksum: { kind: 'sha256', sha256: 'a'.repeat(64) },
          lfs: true,
        },
        {
          path: 'kokoro-f16.gguf',
          size_bytes: 240_000_000,
          checksum: { kind: 'git_blob_sha1', oid: 'b'.repeat(40), size: 240_000_000 },
          lfs: true,
        },
      ],
      variants: [
        {
          filename: 'kokoro-q8.gguf',
          size_bytes: 120_000_000,
          checksum: { kind: 'sha256', sha256: 'a'.repeat(64) },
          hardware_fit: fit,
        },
        {
          filename: 'kokoro-f16.gguf',
          size_bytes: 240_000_000,
          checksum: { kind: 'git_blob_sha1', oid: 'b'.repeat(40), size: 240_000_000 },
          hardware_fit: fit,
        },
      ],
      hardware_fit: fit,
    }

    // A partial manifest must not silently drop a file selected from the variants list.
    const partial = buildFilesFromHubSelection({ ...resolved, files: [resolved.files[0]] }, [
      'kokoro-q8.gguf',
      'kokoro-f16.gguf',
    ])
    expect(partial.files.map((file) => file.file_key)).toEqual(['kokoro-q8.gguf', 'kokoro-f16.gguf'])

    const hubFiles = buildFilesFromHubSelection(resolved, ['kokoro-f16.gguf'])
    expect(hubFiles.ok).toBe(true)
    if (hubFiles.ok) {
      expect(hubFiles.files).toHaveLength(1)
      expect(hubFiles.files[0]?.file_key).toBe('kokoro-f16.gguf')
      expect(hubFiles.files[0]?.checksum).toEqual({ kind: 'git_blob_sha1', oid: 'b'.repeat(40), size: 240_000_000 })
    }

    const installed = {
      engine_id: 'audio.cpp',
      model_id: 'kokoro-82m',
      source: { source_kind: 'hf', source_repo: 'hexgrad/Kokoro-82M', source_revision: 'old', gated: false },
    } as WorkerModelInventoryItem

    const updateResp: ModelCheckUpdateResponse = {
      has_update: true,
      net_download_bytes: 120_000_000,
      current_revision: 'old',
      remote_revision: 'new',
      changed_files: [
        { path: 'kokoro-q8.gguf', size_bytes: 120_000_000, checksum: { kind: 'sha256', sha256: 'c'.repeat(64) } },
      ],
    }
    const updateFiles = buildFilesFromUpdateCheck(installed, updateResp)
    expect(updateFiles.ok).toBe(true)
    if (updateFiles.ok) {
      expect(updateFiles.files[0]?.file_key).toBe('kokoro-q8.gguf')
    }
  })

  test('blocks downloads instead of fabricating zero SHA-256 or synthetic filenames and preserves card engine family', () => {
    const fit = {
      tier: 'recommended' as const,
      estimated_vram_bytes: 500_000_000,
      available_memory_bytes: 8_000_000_000,
      reason: 'fits comfortably in VRAM',
    }

    const discoverItem = {
      family: 'whisper',
      display_name: 'Whisper',
      description: 'ASR',
      engine_id: 'whisper.cpp',
      tasks: ['asr'],
      languages: ['en'],
      supports_streaming: false,
      builtin_voices: [],
      source_repo: 'ggerganov/whisper.cpp',
      model_source_key: 'huggingface:ggerganov/whisper.cpp@main',
      license_id: 'mit',
      license_class: 'commercial_allowed',
      gated: false,
      license_accepted: true,
      hardware_fit: fit,
      packages: [],
    } as DiscoverModelItem

    expect(
      buildFilesFromDiscoverPackage(discoverItem, {
        package_id: 'base',
        worker_model_id: 'whisper-base',
        label: 'Base',
        weight_bytes: 100,
        hardware_fit: fit,
        files: [],
      }),
    ).toEqual({ ok: false, reason: 'no_files', files: [] })

    expect(
      buildFilesFromDiscoverPackage(discoverItem, {
        package_id: 'base',
        worker_model_id: 'whisper-base',
        label: 'Base',
        weight_bytes: 100,
        hardware_fit: fit,
        files: [{ file_key: 'ggml-base.bin', size_bytes: 100, checksum: { kind: 'sha256', sha256: '0'.repeat(64) } }],
      }),
    ).toEqual({ ok: false, reason: 'missing_checksum', files: [] })

    const card: ModelCardApiResponse = {
      hub: 'huggingface',
      repo_id: 'ggerganov/whisper.cpp',
      revision: 'main',
      model_source_key: 'huggingface:ggerganov/whisper.cpp@main',
      sanitized_markdown: '# Whisper',
      blocked_external_images: 0,
      stripped_html_tags: 0,
      license_id: 'mit',
      license_class: 'commercial_allowed',
      gated: false,
      license_accepted: true,
      gated_token_configured: false,
      tasks: ['asr'],
      languages: ['en'],
      supports_streaming: false,
      builtin_voices: [],
      variants: [],
      hardware_fit: fit,
    }

    const unverifiedVariant = { filename: 'ggml-base.bin', size_bytes: 140_000_000, checksum: null, hardware_fit: fit }
    expect(buildFilesFromCardVariant(card, unverifiedVariant)).toEqual({
      ok: false,
      reason: 'missing_checksum',
      files: [],
    })
    expect(buildCardVariantDownloadRequest(card, unverifiedVariant, 'whisper.cpp')).toEqual({
      ok: false,
      reason: 'missing_checksum',
    })

    const verifiedVariant = {
      filename: 'ggml-base.bin',
      size_bytes: 140_000_000,
      checksum: { kind: 'sha256' as const, sha256: 'd'.repeat(64) },
      hardware_fit: fit,
    }
    const built = buildCardVariantDownloadRequest(card, verifiedVariant, 'whisper.cpp')
    expect(built.ok).toBe(true)
    if (built.ok) {
      expect(built.payload.engine_id).toBe('whisper.cpp')
      expect(built.payload.files[0]?.checksum).toEqual({ kind: 'sha256', sha256: 'd'.repeat(64) })
    }
  })
})
