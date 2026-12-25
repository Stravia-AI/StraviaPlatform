import { extractBackendErrorCode } from '#lib/backend-error.js'
import type {
  OAuthCandidateConfiguration,
  Provider,
  ProviderConfigurationPreview,
  ProviderConfigurationPreviewInput,
  ProviderConnectionCheckInput,
  ProviderDescriptor,
  VendorChannelDescriptor,
  VendorConfigField,
} from '#lib/types.js'

/**
 * Provider 连接草稿的字段。视图通过 Svelte 壳代理直接写入；
 * controller 只在 chooseOption / 完整保存成功时整体替换对象。
 */
export interface ProviderConnectionDraftFields {
  name: string
  baseUrl: string
  protocol: string
  proxyMode: string
  values: Record<string, unknown>
}

export function emptyProviderConnectionDraft(): ProviderConnectionDraftFields {
  return { name: '', baseUrl: '', protocol: '', proxyMode: 'system', values: {} }
}

/** 条件读取当前协议而不写入 vendor_options；隐藏父字段同时隐藏其依赖字段。 */
export function visibleProviderConfigFields(
  fields: VendorConfigField[],
  values: Record<string, unknown>,
  protocol: string,
  availableSecretFields?: ReadonlySet<string>,
): VendorConfigField[] {
  return fields.filter((field) => {
    let current = field
    for (let depth = 0; depth <= fields.length; depth++) {
      const condition = current.visible_when
      if (!condition) return true
      if (condition.field === '$protocol') return condition.equals === protocol
      const retainedSecret =
        !Object.prototype.hasOwnProperty.call(values, condition.field) && availableSecretFields?.has(condition.field)
      if (!retainedSecret && !Object.is(values[condition.field], condition.equals)) return false
      const parent = fields.find((candidate) => candidate.key === condition.field)
      if (!parent) return false
      current = parent
    }
    return false
  })
}

/**
 * 连接目标：create = 编辑器中选中的 descriptor/channel；
 * edit = 已保存 provider 及其 descriptor/channel。undefined 表示尚不可提交。
 */
export type ProviderConnectionDraftTarget =
  | { kind: 'create'; descriptor: ProviderDescriptor; channel: VendorChannelDescriptor }
  | { kind: 'edit'; provider: Provider; descriptor: ProviderDescriptor; channel: VendorChannelDescriptor }

/** 交给写入适配器的规范化提交内容；baseUrl 已是 preview 规范化后的值。 */
export interface ProviderConnectionSubmission {
  target: ProviderConnectionDraftTarget
  name: string
  baseUrl: string
  protocol?: string
  proxyMode: string
  options: Record<string, unknown>
  credentials: Record<string, unknown>
  /** 当前 OAuth session（如有）；create 路径据此选择 createOAuth。 */
  sessionId?: string
}

export interface ProviderConnectionReceipt {
  provider: Provider
  commit_state: 'committed' | 'partial'
  provider_id: string
  session_id: string
}

export interface ProviderConnectionWriter {
  write(submission: ProviderConnectionSubmission): Promise<Provider | ProviderConnectionReceipt>
}

export interface ProviderConnectionDraftApi {
  previewConfiguration(
    input: ProviderConfigurationPreviewInput,
    signal?: AbortSignal,
  ): Promise<ProviderConfigurationPreview>
}

/** OAuth 子组件句柄。何时取消/消费/换代理由 controller 决定；交互细节留在子组件。 */
export interface ProviderConnectionOAuthHandle {
  /** 取消当前 session；session 未创建但 init 在途时同样生效。 */
  cancel(): Promise<void>
  /** 已写入成功：丢弃本地 session 状态，不再上报/取消。 */
  consume(): void
  updateProxy(proxyMode: string): Promise<void>
}

/** 只有明确拒绝、未写入的响应才允许重试；断线、超时和未分类的 5xx 需要续查。 */
export function providerWriteOutcome(error: unknown): 'committed' | 'unknown' | 'none' {
  const state = error && typeof error === 'object' && 'commit_state' in error ? error.commit_state : undefined
  if (state === 'committed' || state === 'none') return state
  if (extractBackendErrorCode(error) === 'CATALOG_SCOPE_REFRESH_FAILED') return 'none'
  const status = error && typeof error === 'object' && 'status' in error ? Number(error.status) : 0
  return state || !status || status === 408 || status >= 500 ? 'unknown' : 'none'
}

/** 完整保存的异步收尾仍受提交锁保护。 */
export interface ProviderConnectionDraftHooks {
  /** 完整成功（edit 含 bind）。 */
  onSaved(provider: Provider): void | Promise<void>
  /** 仅 edit：配置已写入但 OAuth bind 失败；草稿保持用户输入不替换。 */
  onPartialSave?(provider: Provider, error: unknown): void | Promise<void>
  /** 写入可能已生效，但没有可信的保存快照。只刷新读端。 */
  onWriteUncertain?(outcome: 'committed' | 'unknown'): Promise<void>
}

export interface ProviderConnectionDraftSnapshot {
  fields: ProviderConnectionDraftFields
  preview: ProviderConfigurationPreview | undefined
  /** 提交锁：preview → write 全程为 true；字段禁用、Sheet/导航封闭据此实现。 */
  submitting: boolean
  locked: boolean
  oauthSessionId: string | undefined
  oauthReady: boolean
  /** write/preview 请求失败（视图负责 toast / 内联展示）。 */
  submitError: unknown
  /** edit：配置已保存但 OAuth bind 失败（部分成功，草稿不替换）。 */
  partialSaveError: unknown
}

export type ProviderConnectionSubmitOutcome = 'saved' | 'partial' | 'failed' | 'issues' | 'aborted' | 'ignored'

export interface ProviderConnectionDraftDeps {
  fields?: ProviderConnectionDraftFields
  target(): ProviderConnectionDraftTarget | undefined
  api: ProviderConnectionDraftApi
  writer: ProviderConnectionWriter
  oauth: ProviderConnectionOAuthHandle
  hooks: ProviderConnectionDraftHooks
  onSnapshot?(snapshot: ProviderConnectionDraftSnapshot): void
}

/** 只发送声明字段；空凭据留给服务端合并。 */
function providerConfigValues(
  values: Record<string, unknown>,
  configFields: VendorConfigField[],
  secret: boolean,
): Record<string, unknown> {
  const entries: [string, unknown][] = []
  for (const field of configFields) {
    if (field.secret !== secret || !Object.hasOwn(values, field.key)) continue
    const value = values[field.key]
    if (value === undefined || (secret && (value === null || value === ''))) continue
    entries.push([field.key, value])
  }
  return Object.fromEntries(entries)
}

/** 历史选项只可回填非密字段，不能因插件新增同名凭据而变成用户输入。 */
export function savedProviderOptions(provider: Provider, configFields: VendorConfigField[]): Record<string, unknown> {
  return provider.vendor_options ? providerConfigValues(provider.vendor_options, configFields, false) : {}
}

/** 插件重新加载后，只保留声明仍存在且密性未变的输入。返回原对象表示没有失效字段。 */
export function retainProviderInputs(
  values: Record<string, unknown>,
  previous: VendorConfigField[],
  current: VendorConfigField[],
): Record<string, unknown> {
  let retained = values
  for (const field of previous) {
    if (!Object.hasOwn(values, field.key)) continue
    if (current.some((next) => next.key === field.key && next.secret === field.secret)) continue
    if (retained === values) retained = { ...values }
    delete retained[field.key]
  }
  return retained
}

// Antigravity 的 ACP 推理选项不参与 OAuth；未确认用途的字段继续使授权失效。
const antigravityAcpPromptKeys: Record<string, true> = {
  acp_workspace_dir: true,
  acp_app_data_dir: true,
  acp_append_prompt: true,
  acp_system_prompt_ack: true,
}

/**
 * Provider 连接草稿的编排状态机：草稿有效性、preview 代际与失效、
 * 提交互斥与 preview → write 时序、OAuth session 协调与手动提交、
 * 部分成功判定都收敛在这里。视图只负责 DOM、弹窗、toast 与导航封闭。
 * 竞态用内部 epoch 计数；调用方不可见版本号。
 */
export class ProviderConnectionDraftController {
  readonly #deps: ProviderConnectionDraftDeps

  #fields: ProviderConnectionDraftFields
  #preview: ProviderConfigurationPreview | undefined
  #submitting = false
  #oauthSessionId: string | undefined
  #oauthReady = false
  #submitError: unknown
  #partialSaveError: unknown
  #epoch = 0
  #disposed = false
  #previewRequest?: AbortController
  #locked = false

  constructor(deps: ProviderConnectionDraftDeps) {
    this.#deps = deps
    this.#fields = deps.fields ?? emptyProviderConnectionDraft()
  }

  get fields(): ProviderConnectionDraftFields {
    return this.#fields
  }

  get snapshot(): ProviderConnectionDraftSnapshot {
    return {
      fields: this.#fields,
      preview: this.#preview,
      submitting: this.#submitting,
      locked: this.#locked,
      oauthSessionId: this.#oauthSessionId,
      oauthReady: this.#oauthReady,
      submitError: this.#submitError,
      partialSaveError: this.#partialSaveError,
    }
  }

  /**
   * 组件销毁：进行中的编排全部作废，迟到的 init/ready 上报不再触发提交。
   * session 取消本身由 OAuth 子组件 onDestroy 负责。
   */
  dispose(): void {
    this.#disposed = true
    this.#invalidate()
    this.#oauthSessionId = undefined
    this.#oauthReady = false
  }

  /** 仅 edit 有未知 vendor_options 保留；keys 未在任何非 secret 声明字段中出现即保留项。 */
  unknownOptionKeys(target: ProviderConnectionDraftTarget | undefined): string[] {
    if (target?.kind !== 'edit') return []
    const declared = new Set(target.descriptor.config_fields.filter((field) => !field.secret).map((field) => field.key))
    return Object.keys(target.provider.vendor_options ?? {}).filter((key) => !declared.has(key))
  }

  submittable(
    fields: ProviderConnectionDraftFields,
    target: ProviderConnectionDraftTarget | undefined,
    oauthReady = this.#oauthReady,
  ): boolean {
    return (
      !!target &&
      (target.kind === 'edit' || !target.channel.auth || oauthReady) &&
      fields.name.trim().length > 0 &&
      this.unknownOptionKeys(target).length === 0
    )
  }

  /** OAuth 子组件的 configuration prop；随草稿与 target 当前值构建。 */
  oauthConfiguration(
    fields: ProviderConnectionDraftFields,
    target: ProviderConnectionDraftTarget | undefined,
  ): OAuthCandidateConfiguration {
    return {
      provider_id: target?.kind === 'edit' ? target.provider.id : undefined,
      base_url: fields.baseUrl.trim(),
      protocol:
        target?.kind === 'edit'
          ? target.provider.protocol || undefined
          : fields.protocol || target?.channel.protocol || undefined,
      options: target ? providerConfigValues(fields.values, target.descriptor.config_fields, false) : {},
      credentials: target ? providerConfigValues(fields.values, target.descriptor.config_fields, true) : {},
    }
  }

  /**
   * 当前草稿的连接检查请求：与保存共用同一份字段过滤与 preview 输入，
   * 空 secret 继续留给服务端合并；只有 ready 的 OAuth session 才引用临时账号快照。
   */
  connectionCheckInput(target: ProviderConnectionDraftTarget): ProviderConnectionCheckInput {
    return {
      configuration: this.#previewInput(target),
      proxy_mode: this.#fields.proxyMode,
      ...(this.#oauthReady && this.#oauthSessionId ? { authorization_id: this.#oauthSessionId } : {}),
    }
  }

  /** 名称变化：只使 preview 失效；名称不参与 OAuth configuration。 */
  nameChanged(): void {
    if (this.#disposed) return
    this.#invalidate()
    this.#deps.onSnapshot?.(this.snapshot)
  }

  /**
   * 连接配置变化始终使 preview 作废。只有明确属于推理配置的字段改动才保留 OAuth；
   * 不传字段键（例如修改 Base URL 或协议）时，一并取消会话及尚未返回的 init。
   */
  configurationChanged(fieldKeys?: readonly string[]): void {
    if (this.#disposed) return
    this.#invalidate()
    if (!this.#isAcpPromptChange(fieldKeys)) {
      this.#oauthSessionId = undefined
      this.#oauthReady = false
      void this.#deps.oauth.cancel()
    }
    this.#deps.onSnapshot?.(this.snapshot)
  }

  #isAcpPromptChange(fieldKeys: readonly string[] | undefined): boolean {
    if (!fieldKeys?.length) return false
    const target = this.#deps.target()
    return (
      target?.descriptor.provider_id === 'antigravity' &&
      target.channel.protocol === 'google-gemini' &&
      fieldKeys.every(
        (key) =>
          Object.hasOwn(antigravityAcpPromptKeys, key) &&
          target.descriptor.config_fields.some((field) => field.key === key && !field.secret),
      )
    )
  }

  /** 代理切换：preview 失效；ready session 不能换代理直接丢弃，其余交给子组件 updateProxy。 */
  proxyModeChanged(): void {
    if (this.#disposed) return
    this.#invalidate()
    if (this.#oauthReady) {
      this.#oauthSessionId = undefined
      this.#oauthReady = false
    }
    void this.#deps.oauth.updateProxy(this.#fields.proxyMode)
    this.#deps.onSnapshot?.(this.snapshot)
  }

  /**
   * OAuth 子组件上报 session 状态。相同 (sessionId, ready) 上报直接忽略。
   * 非提交期：更新会话、使 preview 失效，但不自动提交——由用户显式点击「连接」/「保存连接」保存。
   * 提交中：只记录最新 session（write 读取当前值），不触发失效。
   */
  oauthStateChanged(sessionId: string | undefined, ready: boolean): void {
    if (this.#disposed) return
    if (sessionId === this.#oauthSessionId && ready === this.#oauthReady) return
    this.#oauthSessionId = sessionId
    this.#oauthReady = !!sessionId && ready
    if (this.#submitting) {
      this.#deps.onSnapshot?.(this.snapshot)
      return
    }
    this.#invalidate()
    this.#deps.onSnapshot?.(this.snapshot)
  }

  /** 核实写后快照只推进表单基线。保留未随写入提交的 OAuth 会话。 */
  applyVerifiedProvider(provider: Provider): void {
    if (this.#disposed || this.#submitting) return
    this.#invalidate()
    this.#locked = false
    this.#applySavedFields(provider)
    this.#deps.onSnapshot?.(this.snapshot)
  }

  #applySavedFields(provider: Provider): void {
    this.#fields.name = provider.name
    this.#fields.baseUrl = provider.base_url
    this.#fields.protocol = provider.protocol
    this.#fields.proxyMode = provider.proxy_mode
    // 写入期间描述符也可能刷新；不能用旧的密性声明回填当前表单。
    this.#fields.values = savedProviderOptions(provider, this.#deps.target()?.descriptor.config_fields ?? [])
  }

  /** 换服务 / 回退 / 关闭 Sheet：取消 OAuth（含在途 init）；未指定新草稿时清空全部字段。 */
  resetConnection(fields = emptyProviderConnectionDraft()): void {
    if (this.#disposed || (this.#locked && this.#deps.target()?.kind !== 'create')) return
    // 子组件同步作废旧会话；远端取消完成时不得再改写重开的草稿。
    void this.#deps.oauth.cancel()
    this.#invalidate()
    this.#oauthSessionId = undefined
    this.#oauthReady = false
    // 保留 Svelte 代理与视图绑定的对象 identity。
    this.#locked = false
    Object.assign(this.#fields, fields)
    this.#deps.onSnapshot?.(this.snapshot)
  }

  /**
   * 提交：preview（可跳过）→ write（包含可选的授权绑定）→ 刷新。
   * 互斥 + epoch 守卫：提交期间的 preview 响应若已过期不得写回草稿。
   * 保存后的刷新也属于提交；防止旧视图仍可见时再次写入。
   */
  async submit(): Promise<ProviderConnectionSubmitOutcome> {
    const target = this.#deps.target()
    if (this.#locked || this.#submitting || this.#disposed || !target || !this.submittable(this.#fields, target))
      return 'ignored'
    this.#submitting = true
    this.#submitError = undefined
    this.#partialSaveError = undefined
    this.#deps.onSnapshot?.(this.snapshot)
    const generation = this.#epoch
    let submissionHasSession = false
    let writing = false
    let committed = false
    try {
      let baseUrl = this.#fields.baseUrl.trim()
      if (target.channel.capabilities.includes('config_validation') || baseUrl) {
        this.#previewRequest = new AbortController()
        const preview = await this.#deps.api.previewConfiguration(
          this.#previewInput(target),
          this.#previewRequest.signal,
        )
        if (generation !== this.#epoch || this.#disposed) return 'aborted'
        this.#preview = preview
        this.#deps.onSnapshot?.(this.snapshot)
        if (preview.issues.length > 0) return 'issues'
        baseUrl = preview.base_url
      }
      if (!this.submittable(this.#fields, target)) return 'aborted'
      const submission = this.#submission(target, baseUrl)
      submissionHasSession = Boolean(submission.sessionId)
      writing = true
      const result = await this.#deps.writer.write(submission)
      committed = true
      if (this.#disposed) return 'aborted'
      const provider = 'commit_state' in result ? result.provider : result
      if ('commit_state' in result && result.commit_state === 'partial') {
        this.#partialSaveError = result
        this.#locked = true
        await this.#deps.hooks.onPartialSave?.(provider, result)
        return 'partial'
      }
      if (target.kind === 'create' || submission.sessionId || !this.#oauthSessionId) this.#deps.oauth.consume()
      this.#preview = undefined
      if (target.kind === 'edit') this.#applySavedFields(provider)
      if (!this.#disposed) await this.#deps.hooks.onSaved(provider)
      return 'saved'
    } catch (error) {
      if (!writing && generation !== this.#epoch) return 'aborted'
      const outcome = writing ? providerWriteOutcome(error) : 'none'
      this.#locked = committed || outcome !== 'none'
      this.#submitError = error
      if (outcome !== 'none' && !committed) {
        if (submissionHasSession) this.#deps.oauth.consume()
        await this.#deps.hooks.onWriteUncertain?.(outcome)
      }
      this.#finish()
      return 'failed'
    } finally {
      if (this.#submitting) this.#finish()
    }
  }

  #previewInput(target: ProviderConnectionDraftTarget): ProviderConfigurationPreviewInput {
    return {
      provider_id: target.kind === 'edit' ? target.provider.id : undefined,
      vendor_id: target.descriptor.provider_id,
      channel: target.channel.id,
      protocol: this.#fields.protocol || target.channel.protocol || undefined,
      base_url: this.#fields.baseUrl.trim(),
      // 连接测试也走预览输入；未知的已保存选项仍需提示，但不传给当前插件。
      options: providerConfigValues(this.#fields.values, target.descriptor.config_fields, false),
      credentials: providerConfigValues(this.#fields.values, target.descriptor.config_fields, true),
    }
  }

  #submission(target: ProviderConnectionDraftTarget, baseUrl: string): ProviderConnectionSubmission {
    return {
      target,
      name: this.#fields.name.trim(),
      baseUrl,
      protocol: this.#fields.protocol || target.channel.protocol || undefined,
      proxyMode: this.#fields.proxyMode,
      options: providerConfigValues(this.#fields.values, target.descriptor.config_fields, false),
      credentials: providerConfigValues(this.#fields.values, target.descriptor.config_fields, true),
      sessionId: this.#oauthReady ? this.#oauthSessionId : undefined,
    }
  }

  #invalidate(): void {
    this.#previewRequest?.abort()
    this.#epoch += 1
    this.#preview = undefined
    this.#submitError = undefined
    this.#partialSaveError = undefined
  }

  #finish(): void {
    this.#submitting = false
    this.#deps.onSnapshot?.(this.snapshot)
  }
}
