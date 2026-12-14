import { readFileSync } from 'node:fs';
import { resolveManagedResourceStateDir } from 'openclaw/plugin-sdk/state-paths';

// agent exec 可重定向会话状态；扩展配置始终随宿主选定的插件资源目录走。
function readOpenClawStraviaConfig() {
  const configPath = resolve(resolveManagedResourceStateDir(), 'stravia.json');
  return parseStraviaConfig(readFileSync(configPath, 'utf8'), configPath);
}

function toOpenClawModel(model) {
  const compat = { supportsResponsesContinuation: true };
  if (Array.isArray(model.thinking?.efforts)) {
    const efforts = model.thinking.efforts.filter(level => typeof level === 'string' && level.trim());
    if (efforts.length > 0) compat.supportedReasoningEfforts = efforts;
  }
  if (typeof model.thinking?.defaultLevel === 'string' && model.thinking.defaultLevel.trim()) {
    compat.defaultThinkingLevel = model.thinking.defaultLevel.trim();
  }
  const entry = {
    id: model.id,
    name: model.name,
    api: 'openai-responses',
    reasoning: Boolean(model.reasoning),
    input: model.input,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    compat,
  };
  if (typeof model.contextWindow === 'number' && model.contextWindow > 0) {
    entry.contextWindow = model.contextWindow;
  }
  return entry;
}

/** User plugin for OpenClaw 2026.12.10. Model selection, compaction and tool policy stay with OpenClaw. */
export default {
  id: 'stravia',
  name: 'Stravia',
  description: 'Stravia dynamic models, web search, and image generation',
  register(api) {
    const config = readOpenClawStraviaConfig();
    const baseUrl = `${config.host}/v1`;
    registerOpenClawTools(api, config);
    api.registerProvider({
      id: 'stravia',
      label: 'Stravia',
      authScope: 'plugin',
      auth: [],
      resolveSyntheticAuth({ config: hostConfig, providerConfig }) {
        // 插件级认证只传入宿主配置；目录发现也可能单独提供 providerConfig。
        const providers = (hostConfig ?? api.config).models?.providers;
        const configured = providers?.stravia ?? Object.entries(providers ?? {})
          .find(([id]) => id.toLowerCase() === 'stravia')?.[1];
        for (const endpoint of [configured, providerConfig]) {
          if (endpoint && URL.parse(endpoint.baseUrl)?.href.replace(/\/+$/, '') !== baseUrl) return null;
        }
        return { apiKey: config.apiKey, source: 'stravia.json', mode: 'api-key' };
      },
      normalizeResolvedModel: ({ model }) => ({ ...model, api: 'openai-responses', baseUrl }),
      catalog: {
        order: 'simple',
        run: async (ctx) => {
          if (ctx.providerIds && !ctx.providerIds.includes('stravia')) return null;
          try {
            const catalog = await fetchStraviaCatalog(config, ctx.signal);
            const models = catalog.models.map(toOpenClawModel);
            const modelIds = models.map(model => model.id);
            return {
              provider: {
                baseUrl,
                api: 'openai-responses',
                headers: { 'X-Stravia-Client': 'openclaw' },
                models,
              },
              outcomes: [{
                provider: 'stravia',
                status: 'ready',
                listedModelIds: modelIds,
                modelIdCatalog: { baseUrl, modelIds },
              }],
            };
          } catch (error) {
            if (ctx.signal?.aborted) throw error;
            return {
              provider: { baseUrl, api: 'openai-responses', models: [] },
              outcomes: [{
                provider: 'stravia',
                status: /HTTP (401|403)\b/.test(error?.message ?? '') ? 'auth-rejected' : 'unavailable',
                rejectionScope: 'catalog',
              }],
            };
          }
        },
      },
    });
    api.registerModelCatalogProvider({
      provider: 'stravia',
      kinds: config.imageGeneration ? ['text', 'image_generation'] : ['text'],
      liveCatalog: async (ctx) => {
        const catalog = await fetchStraviaCatalog(config, ctx.signal);
        const now = Date.now();
        const entries = catalog.models.map(model => ({
          kind: 'text',
          provider: 'stravia',
          model: model.id,
          label: model.name,
          source: 'live',
          configured: true,
          fetchedAt: now,
        }));
        if (config.imageGeneration) {
          for (const model of catalog.imageModels) {
            entries.push({
              kind: 'image_generation',
              provider: 'stravia',
              model: model.id,
              label: model.name,
              source: 'live',
              configured: true,
              fetchedAt: now,
            });
          }
        }
        return entries;
      },
    });
  },
};
