import * as m from '#lib/paraglide/messages.js'
import type { CapabilityStatus } from '#lib/capability-status.js'
import { effectiveModelDisplayName } from '#lib/logical-model.js'
import type { ApiKey, Project, ProjectModel, Route, RoutePurpose, ThinkingLevel } from '#lib/types.js'

export type CodeLanguage = 'python' | 'typescript' | 'curl'
export type GatewayProtocol = 'openai-compatible' | 'open-responses' | 'anthropic-messages' | 'google-gemini'
export type ImageCodeProtocol = 'openai-images-generations' | 'openai-images-edits' | 'google-gemini-image'
export type CodeProtocol = GatewayProtocol | ImageCodeProtocol

export type OpenAiImageSize =
  'auto' | '1024x1024' | '1024x1536' | '1536x1024' | '1792x1024' | '1024x1792' | '2048x2048' | '4096x4096'
export type OpenAiImageResponseFormat = 'b64_json' | 'url'
export type OpenAiImageBackground = 'auto' | 'opaque' | 'transparent'
export type GeminiImageMode = 'text-to-image' | 'image-to-image'
export type GeminiImageAspectRatio = '1:1' | '2:3' | '3:2' | '3:4' | '4:3' | '9:16' | '16:9'
export type GeminiImageSize = '1K' | '2K' | '4K'

export interface CodeImageOptions {
  size: OpenAiImageSize
  responseFormat: OpenAiImageResponseFormat
  background: OpenAiImageBackground
  n: number
  geminiMode: GeminiImageMode
  geminiAspectRatio: GeminiImageAspectRatio
  geminiImageSize: GeminiImageSize
  geminiCandidateCount: number
  geminiStream: boolean
}

export const DEFAULT_CODE_IMAGE_OPTIONS: Readonly<CodeImageOptions> = {
  size: '1024x1024',
  responseFormat: 'b64_json',
  background: 'auto',
  n: 1,
  geminiMode: 'text-to-image',
  geminiAspectRatio: '1:1',
  geminiImageSize: '1K',
  geminiCandidateCount: 1,
  geminiStream: false,
}

export function isImageCodeProtocol(protocol: CodeProtocol): protocol is ImageCodeProtocol {
  return (
    protocol === 'openai-images-generations' || protocol === 'openai-images-edits' || protocol === 'google-gemini-image'
  )
}

export function clampImageCount(value: number): number {
  if (!Number.isFinite(value)) return 1
  return Math.min(10, Math.max(1, Math.trunc(value)))
}
export type CliToolId =
  | 'codex-cli'
  | 'claude-code'
  | 'opencode'
  | 'openclaw'
  | 'hermes-agent'
  | 'trae'
  | 'workbuddy'
  | 'zcode'
  | 'deepseek-harness'
  | 'pi'
  | 'omp'
  | 'antigravity'

export interface ClaudeModelMappings {
  defaultModel: string
  haikuModel: string
  sonnetModel: string
  opusModel: string
}

export interface ClientModelDefinition {
  modelId: string
  purpose: RoutePurpose | null
  displayName: string
  supportedThinkingLevels: readonly ThinkingLevel[]
  defaultThinkingLevel?: ThinkingLevel
  supportsImageInput: boolean
  supportsRemoteCompaction: boolean
  contextWindow?: number
}

export type OmpWebSearchStatus = 'available' | 'disabled' | 'unbound'
export type OmpImageGenerationStatus = 'available' | 'disabled' | 'no_models'

/** Public, case-sensitive route identities, scoped by Core to one Key and purpose. */
export interface OmpOptions {
  models: Pick<ClientModelDefinition, 'modelId' | 'displayName'>[]
  imageGeneration: OmpImageGenerationStatus
  imageModelCount: number
  webSearch: OmpWebSearchStatus
}

const extensionClients = ['omp', 'pi', 'opencode', 'openclaw', 'deepseek-harness', 'hermes-agent'] as const
type ExtensionClient = (typeof extensionClients)[number]

/** These clients discover models at runtime and can use Stravia tools without a Stravia chat model. */
export function isExtensionClient(tool: CliToolId): tool is ExtensionClient {
  return extensionClients.some((client) => client === tool)
}

/** Only explicit choices override the client's preferences. Model IDs are never display names. */
export interface OmpSettings {
  webSearch: boolean
  imageGeneration: boolean
  compactionModel?: string
}

/** Input shared by the portable preview and native planner; extensions share the existing omp wire format. */
export type ConnectClientApplyRequest =
  | { tool: ExtensionClient; host: string; apiKey: string; models: OmpOptions['models']; omp: OmpSettings }
  // Desktop extension-only update: preserve the installed configuration for the same host and Key.
  | { tool: ExtensionClient; host: string; apiKey: string; models: []; omp?: never }
  | {
      tool: 'claude-code'
      host: string
      apiKey: string
      models: readonly ClientModelDefinition[]
      mappings: ClaudeModelMappings
    }
  | {
      tool: Exclude<CliToolId, 'claude-code' | ExtensionClient>
      host: string
      apiKey: string
      models: readonly ClientModelDefinition[]
      transparentImageInputEnabled: boolean
    }

export const CLI_TOOLS: ReadonlyArray<{
  id: CliToolId
  name: string
  protocol: GatewayProtocol
  description: () => string
}> = [
  {
    id: 'codex-cli',
    name: 'Codex CLI / ChatGPT',
    protocol: 'open-responses',
    description: m.connect_tool_codex_description,
  },
  {
    id: 'claude-code',
    name: 'Claude Code',
    protocol: 'anthropic-messages',
    description: m.connect_tool_claude_description,
  },
  { id: 'opencode', name: 'OpenCode', protocol: 'open-responses', description: m.connect_tool_opencode_description },
  { id: 'openclaw', name: 'OpenClaw', protocol: 'open-responses', description: m.connect_tool_openclaw_description },
  {
    id: 'hermes-agent',
    name: 'Hermes Agent',
    protocol: 'open-responses',
    description: m.connect_tool_hermes_description,
  },
  { id: 'trae', name: 'TRAE', protocol: 'open-responses', description: m.connect_tool_trae_description },
  { id: 'workbuddy', name: 'WorkBuddy', protocol: 'open-responses', description: m.connect_tool_workbuddy_description },
  { id: 'zcode', name: 'ZCode', protocol: 'open-responses', description: m.connect_tool_zcode_description },
  {
    id: 'deepseek-harness',
    name: 'DeepSeek Harness',
    protocol: 'open-responses',
    description: m.connect_tool_deepseek_harness_description,
  },
  { id: 'pi', name: 'Pi', protocol: 'open-responses', description: m.connect_tool_pi_description },
  { id: 'omp', name: 'OMP', protocol: 'open-responses', description: m.connect_tool_omp_description },
  {
    id: 'antigravity',
    name: 'Antigravity / agy CLI',
    protocol: 'openai-compatible',
    description: m.connect_tool_antigravity_description,
  },
]

/** Only OpenCode declares image output in its generated model catalog. */
export function cliToolSupportsModel(tool: CliToolId, purpose: ProjectModel['purpose']): boolean {
  return purpose === 'inference' || (tool === 'opencode' && purpose === 'image_generation')
}

/** Project only client-facing capabilities into the preview and desktop write payload. */
export function defineClientModel(model: Route | ProjectModel): ClientModelDefinition {
  return {
    modelId: model.model_id,
    purpose: model.purpose,
    displayName: effectiveModelDisplayName(model),
    supportedThinkingLevels: [...new Set(model.supported_thinking_levels ?? [])],
    ...(model.default_thinking_level ? { defaultThinkingLevel: model.default_thinking_level } : {}),
    supportsImageInput: model.supports_image_input ?? false,
    supportsRemoteCompaction: model.supports_remote_compaction,
    ...(model.context_window ? { contextWindow: model.context_window } : {}),
  }
}

export type ProjectRouteScope = Pick<Project, 'id' | 'is_enabled' | 'expires_at' | 'allow_all_models' | 'model_ids'>

export function projectAllowsModel(
  project: Pick<Project, 'allow_all_models' | 'model_ids'> | undefined,
  modelId: string,
): boolean {
  if (!project) return false
  return project.allow_all_models || project.model_ids.includes(modelId)
}

export function apiKeyAllowsModel(
  key: Pick<ApiKey, 'project_id'>,
  modelId: string,
  projectsById?: ReadonlyMap<string, Pick<Project, 'allow_all_models' | 'model_ids'>>,
): boolean {
  if (!projectsById) return true
  return projectAllowsModel(projectsById.get(key.project_id), modelId)
}

export function apiKeyHasWebSearch(key: Pick<ApiKey, 'transparent_injection_enabled'>): boolean {
  return key.transparent_injection_enabled
}

export function cliToolSupportsWebSearchNotice(toolId: CliToolId): boolean {
  return toolId === 'codex-cli' || toolId === 'claude-code' || toolId === 'antigravity'
}

export type ConnectWebSearchNoticeState =
  'ready' | 'missing_both' | 'missing_platform' | 'missing_key' | 'loading' | 'unknown'

export function connectWebSearchNoticeState(
  webSearchStatus: CapabilityStatus,
  apiKey: Pick<ApiKey, 'transparent_injection_enabled'> | undefined,
): ConnectWebSearchNoticeState {
  const keyHasWebSearch = apiKey ? apiKeyHasWebSearch(apiKey) : undefined
  if (webSearchStatus === 'enabled') {
    if (keyHasWebSearch === true) return 'ready'
    if (keyHasWebSearch === false) return 'missing_key'
    return 'unknown'
  }
  if (webSearchStatus === 'disabled') {
    if (keyHasWebSearch === false) return 'missing_both'
    return 'missing_platform'
  }
  if (keyHasWebSearch === false) return 'missing_key'
  if (webSearchStatus === 'loading') return 'loading'
  return 'unknown'
}

export function isNonLoopbackHttpUrl(rawUrl: string): boolean {
  try {
    const parsed = new URL(rawUrl)
    if (parsed.protocol !== 'http:') return false
    const hostname = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, '')
    if (hostname === 'localhost' || hostname.endsWith('.localhost')) return false
    if (hostname === '::1' || hostname === '0:0:0:0:0:0:0:1') return false
    if (/^127(?:\.\d{1,3}){3}$/.test(hostname)) {
      const octets = hostname.split('.').map(Number)
      if (octets.every((octet) => octet >= 0 && octet <= 255)) return false
    }
    return true
  } catch {
    return false
  }
}

export function apiKeyExpiryTime(expiresAt: ApiKey['expires_at']): number {
  if (!expiresAt) return Infinity
  // PostgreSQL 的管理面时间可能不带时区；与网关一样按 UTC 解释。
  const expiry = expiresAt.includes('T') ? expiresAt : `${expiresAt.replace(' ', 'T')}Z`
  return Date.parse(expiry)
}

export function apiKeyReadOnlyReason(
  key: Pick<ApiKey, 'is_enabled' | 'expires_at'> | undefined,
  now = Date.now(),
): 'deleted' | 'disabled' | 'expired' | null {
  if (!key) return 'deleted'
  if (!key.is_enabled) return 'disabled'
  if (!(apiKeyExpiryTime(key.expires_at) > now)) return 'expired'
  return null
}

export function projectReadOnlyReason(
  project: Pick<Project, 'is_enabled' | 'expires_at'> | undefined,
  now = Date.now(),
): 'deleted' | 'disabled' | 'expired' | null {
  if (!project) return 'deleted'
  if (!project.is_enabled) return 'disabled'
  if (!(apiKeyExpiryTime(project.expires_at) > now)) return 'expired'
  return null
}

/** Filter inactive credentials and projects. Omit the model constraint for independently bound tools. */
export function eligibleConnectKeys(
  keys: readonly ApiKey[],
  models: readonly Pick<Route, 'id' | 'is_enabled'>[] | undefined,
  projects?: readonly ProjectRouteScope[],
): ApiKey[] {
  const now = Date.now()
  const projectsById = projects ? new Map(projects.map((project) => [project.id, project])) : undefined
  return keys.filter((key) => {
    if (apiKeyReadOnlyReason(key, now)) return false
    if (projectsById) {
      const project = projectsById.get(key.project_id)
      if (projectReadOnlyReason(project, now)) return false
      return !models || models.some((model) => model.is_enabled && projectAllowsModel(project, model.id))
    }
    return !models || models.some((model) => model.is_enabled && apiKeyAllowsModel(key, model.id))
  })
}

export function maskApiKey(key: string): string {
  return key.length <= 14 ? '••••••••••••' : `${key.slice(0, 6)}••••••••${key.slice(-4)}`
}

export function protocolLabel(protocol: CodeProtocol): string {
  if (protocol === 'openai-compatible') return 'OpenAI Compatible'
  if (protocol === 'open-responses') return 'Open Responses'
  if (protocol === 'anthropic-messages') return 'Anthropic Messages'
  if (protocol === 'google-gemini') return 'Google Gemini'
  if (protocol === 'openai-images-generations') return m.connect_protocol_openai_images_generations()
  if (protocol === 'openai-images-edits') return m.connect_protocol_openai_images_edits()
  return m.connect_protocol_google_gemini_image()
}

export function buildCode(params: {
  protocol: CodeProtocol
  model: string
  apiKey?: string
  host: string
  language: CodeLanguage
  imageOptions?: Partial<CodeImageOptions>
}): string {
  const { protocol, model, apiKey, host, language } = params
  const img: CodeImageOptions = {
    ...DEFAULT_CODE_IMAGE_OPTIONS,
    ...params.imageOptions,
    n: clampImageCount(params.imageOptions?.n ?? DEFAULT_CODE_IMAGE_OPTIONS.n),
    geminiCandidateCount: clampImageCount(
      params.imageOptions?.geminiCandidateCount ?? DEFAULT_CODE_IMAGE_OPTIONS.geminiCandidateCount,
    ),
  }
  const clientApiKey = apiKey ?? 'not-required'
  const encodedGeminiModel = encodeURIComponent(model).replace(/%3A/gi, ':')

  if (protocol === 'openai-images-generations') {
    const prompt = 'A wooden cabin beside a snow-capped mountain at sunrise'
    const sizeArg = img.size === 'auto' ? '' : img.size
    const bgArg = img.background === 'auto' ? '' : img.background
    if (language === 'curl') {
      const authHeader = apiKey ? `  -H "Authorization: Bearer ${apiKey}" \\\n` : ''
      const payload: Record<string, unknown> = {
        model,
        prompt,
        n: img.n,
        ...(sizeArg ? { size: sizeArg } : {}),
        ...(bgArg ? { background: bgArg } : {}),
        response_format: img.responseFormat,
      }
      return `curl ${host}/v1/images/generations \\
${authHeader}  -H "Content-Type: application/json" \\
  -d '${JSON.stringify(payload)}'`
    }
    if (language === 'python') {
      const sizeLine = sizeArg ? `    size="${sizeArg}",\n` : ''
      const bgLine = bgArg ? `    background="${bgArg}",\n` : ''
      const readLine =
        img.responseFormat === 'url'
          ? 'print([item.url for item in response.data])'
          : 'print(len(response.data), "image(s) returned as b64_json")'
      return `# pip install openai
from openai import OpenAI

client = OpenAI(api_key="${clientApiKey}", base_url="${host}/v1")
response = client.images.generate(
    model="${model}",
    prompt="${prompt}",
    n=${img.n},
${sizeLine}${bgLine}    response_format="${img.responseFormat}",
)
${readLine}`
    }
    const sizeLine = sizeArg ? `  size: "${sizeArg}",\n` : ''
    const bgLine = bgArg ? `  background: "${bgArg}",\n` : ''
    const returnLine =
      img.responseFormat === 'url'
        ? 'return response.data?.map((item) => item.url);'
        : 'return response.data?.map((item) => item.b64_json);'
    return `// npm install openai
import OpenAI from "openai";

const client = new OpenAI({ apiKey: "${clientApiKey}", baseURL: "${host}/v1" });
const response = await client.images.generate({
  model: "${model}",
  prompt: "${prompt}",
  n: ${img.n},
${sizeLine}${bgLine}  response_format: "${img.responseFormat}",
});
${returnLine}`
  }

  if (protocol === 'openai-images-edits') {
    const prompt = 'Keep the cabin in the reference image and change the background to snow mountains'
    const sizeArg = img.size === 'auto' ? '' : img.size
    const bgArg = img.background === 'auto' ? '' : img.background
    if (language === 'curl') {
      const authHeader = apiKey ? `  -H "Authorization: Bearer ${apiKey}" \\\n` : ''
      const sizeLine = sizeArg ? `  -F "size=${sizeArg}" \\\n` : ''
      const bgLine = bgArg ? `  -F "background=${bgArg}" \\\n` : ''
      return `curl ${host}/v1/images/edits \\
${authHeader}  -F "model=${model}" \\
  -F "prompt=${prompt}" \\
  -F "image[]=@./reference.png" \\
  -F "n=${img.n}" \\
${sizeLine}${bgLine}  -F "response_format=${img.responseFormat}"`
    }
    if (language === 'python') {
      const sizeLine = sizeArg ? `    size="${sizeArg}",\n` : ''
      const bgLine = bgArg ? `        background="${bgArg}",\n` : ''
      const readLine =
        img.responseFormat === 'url'
          ? 'print([item.url for item in response.data])'
          : 'print(len(response.data), "edited image(s) returned as b64_json")'
      return `# pip install openai
from openai import OpenAI

client = OpenAI(api_key="${clientApiKey}", base_url="${host}/v1")
with open("reference.png", "rb") as ref_image:
    response = client.images.edit(
        model="${model}",
        image=[ref_image],
        prompt="${prompt}",
        n=${img.n},
${sizeLine}${bgLine}        response_format="${img.responseFormat}",
    )
${readLine}`
    }
    const sizeLine = sizeArg ? `  size: "${sizeArg}",\n` : ''
    const bgLine = bgArg ? `  background: "${bgArg}",\n` : ''
    const returnLine =
      img.responseFormat === 'url'
        ? 'return response.data?.map((item) => item.url);'
        : 'return response.data?.map((item) => item.b64_json);'
    return `// npm install openai
import fs from "node:fs";
import OpenAI, { toFile } from "openai";

const client = new OpenAI({ apiKey: "${clientApiKey}", baseURL: "${host}/v1" });
const refImage = await toFile(fs.createReadStream("reference.png"), "reference.png", { type: "image/png" });
const response = await client.images.edit({
  model: "${model}",
  image: [refImage],
  prompt: "${prompt}",
  n: ${img.n},
${sizeLine}${bgLine}  response_format: "${img.responseFormat}",
});
${returnLine}`
  }

  if (protocol === 'google-gemini-image') {
    const isEdit = img.geminiMode === 'image-to-image'
    const prompt = isEdit
      ? 'Keep the cabin in the reference image and change the background to snow mountains'
      : 'A wooden cabin beside a snow-capped mountain at sunrise'
    const action = img.geminiStream ? 'streamGenerateContent?alt=sse' : 'generateContent'
    if (language === 'curl') {
      const authHeader = apiKey ? `  -H "x-goog-api-key: ${apiKey}" \\\n` : ''
      const parts = isEdit
        ? [{ text: prompt }, { inlineData: { mimeType: 'image/png', data: '<BASE64_REFERENCE_IMAGE>' } }]
        : [{ text: prompt }]
      const payload = {
        contents: [{ role: 'user', parts }],
        generationConfig: {
          responseModalities: ['IMAGE'],
          candidateCount: img.geminiCandidateCount,
          imageConfig: { aspectRatio: img.geminiAspectRatio, imageSize: img.geminiImageSize },
        },
      }
      return `curl ${host}/v1beta/models/${encodedGeminiModel}:${action} \\
${authHeader}  -H "Content-Type: application/json" \\
  -d '${JSON.stringify(payload)}'`
    }
    if (language === 'python') {
      const callName = img.geminiStream ? 'generate_content_stream' : 'generate_content'
      const refSetup = isEdit
        ? `from pathlib import Path
from google.genai import types

ref_part = types.Part.from_bytes(data=Path("reference.png").read_bytes(), mime_type="image/png")
contents = ["${prompt}", ref_part]`
        : `contents = "${prompt}"`
      const consume = img.geminiStream
        ? `for chunk in response:
    print(chunk.candidates[0].content.parts[0].inline_data.mime_type)`
        : `print(response.candidates[0].content.parts[0].inline_data.mime_type)`
      return `# pip install google-genai
from google import genai
${isEdit ? refSetup + '\n' : ''}
client = genai.Client(api_key="${clientApiKey}", http_options={"base_url": "${host}", "api_version": "v1beta"})
${isEdit ? '' : refSetup + '\n'}response = client.models.${callName}(
    model="${model}",
    contents=contents,
    config={
        "response_modalities": ["IMAGE"],
        "candidate_count": ${img.geminiCandidateCount},
        "image_config": {
            "aspect_ratio": "${img.geminiAspectRatio}",
            "image_size": "${img.geminiImageSize}",
        },
    },
)
${consume}`
    }
    const callName = img.geminiStream ? 'generateContentStream' : 'generateContent'
    const refImport = isEdit ? `import fs from "node:fs";\n` : ''
    const contentsCode = isEdit
      ? `const refBase64 = fs.readFileSync("reference.png").toString("base64");
const contents = [
  {
    role: "user",
    parts: [
      { text: "${prompt}" },
      { inlineData: { mimeType: "image/png", data: refBase64 } },
    ],
  },
];`
      : `const contents = "${prompt}";`
    const consumeCode = img.geminiStream
      ? `const chunks = [];
for await (const chunk of response) chunks.push(chunk);
return chunks;`
      : `return response.candidates?.[0]?.content?.parts;`
    return `// npm install @google/genai
${refImport}import { GoogleGenAI } from "@google/genai";

const client = new GoogleGenAI({ apiKey: "${clientApiKey}", baseUrl: "${host}" });
${contentsCode}
const response = await client.models.${callName}({
  model: "${model}",
  contents,
  config: {
    responseModalities: ["IMAGE"],
    candidateCount: ${img.geminiCandidateCount},
    imageConfig: {
      aspectRatio: "${img.geminiAspectRatio}",
      imageSize: "${img.geminiImageSize}",
    },
  },
});
${consumeCode}`
  }

  if (language === 'curl') {
    if (protocol === 'open-responses') {
      const authHeader = apiKey ? `  -H "Authorization: Bearer ${apiKey}" \\\n` : ''
      return `curl ${host}/v1/responses \\
${authHeader}  -H "Content-Type: application/json" \\
  -d '{"model":"${model}","input":"Hello"}'`
    }
    if (protocol === 'anthropic-messages') {
      const authHeader = apiKey ? `  -H "x-api-key: ${apiKey}" \\\n` : ''
      return `curl ${host}/v1/messages \\
${authHeader}  -H "anthropic-version: 2023-06-01" \\
  -H "Content-Type: application/json" \\
  -d '{"model":"${model}","max_tokens":1024,"messages":[{"role":"user","content":"Hello"}]}'`
    }
    if (protocol === 'google-gemini') {
      const authHeader = apiKey ? `  -H "x-goog-api-key: ${apiKey}" \\\n` : ''
      return `curl ${host}/v1beta/models/${encodedGeminiModel}:generateContent \\
${authHeader}  -H "Content-Type: application/json" \\
  -d '{"contents":[{"role":"user","parts":[{"text":"Hello"}]}]}'`
    }
    const authHeader = apiKey ? `  -H "Authorization: Bearer ${apiKey}" \\\n` : ''
    return `curl ${host}/v1/chat/completions \\
${authHeader}  -H "Content-Type: application/json" \\
  -d '{"model":"${model}","messages":[{"role":"user","content":"Hello"}]}'`
  }
  if (language === 'python') {
    if (protocol === 'open-responses')
      return `# pip install openai
from openai import OpenAI

client = OpenAI(api_key="${clientApiKey}", base_url="${host}/v1")
response = client.responses.create(model="${model}", input="Hello")
print(response.output_text)`
    if (protocol === 'anthropic-messages')
      return `# pip install anthropic
from anthropic import Anthropic

client = Anthropic(api_key="${clientApiKey}", base_url="${host}")
response = client.messages.create(model="${model}", max_tokens=1024, messages=[{"role": "user", "content": "Hello"}])
print(response.content[0].text)`
    if (protocol === 'google-gemini')
      return `# pip install google-genai
from google import genai

client = genai.Client(api_key="${clientApiKey}", http_options={"base_url": "${host}"})
response = client.models.generate_content(model="${model}", contents="Hello")
print(response.text)`
    return `# pip install openai
from openai import OpenAI

client = OpenAI(api_key="${clientApiKey}", base_url="${host}/v1")
response = client.chat.completions.create(model="${model}", messages=[{"role": "user", "content": "Hello"}])
print(response.choices[0].message.content)`
  }
  if (protocol === 'open-responses')
    return `// npm install openai
import OpenAI from "openai";

const client = new OpenAI({ apiKey: "${clientApiKey}", baseURL: "${host}/v1" });
const response = await client.responses.create({ model: "${model}", input: "Hello" });
return response.output_text;`
  if (protocol === 'anthropic-messages')
    return `// npm install @anthropic-ai/sdk
import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic({ apiKey: "${clientApiKey}", baseURL: "${host}" });
const response = await client.messages.create({ model: "${model}", max_tokens: 1024, messages: [{ role: "user", content: "Hello" }] });
return response.content[0];`
  if (protocol === 'google-gemini')
    return `// npm install @google/genai
import { GoogleGenAI } from "@google/genai";

const client = new GoogleGenAI({ apiKey: "${clientApiKey}", baseUrl: "${host}" });
const response = await client.models.generateContent({ model: "${model}", contents: "Hello" });
return response.text;`
  return `// npm install openai
import OpenAI from "openai";

const client = new OpenAI({ apiKey: "${clientApiKey}", baseURL: "${host}/v1" });
const response = await client.chat.completions.create({ model: "${model}", messages: [{ role: "user", content: "Hello" }] });
return response.choices[0]?.message?.content;`
}
