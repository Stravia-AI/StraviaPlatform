import { createWebSearchProviderContractFields } from 'openclaw/plugin-sdk/provider-web-search-contract';

// OpenClaw 把插件工具投影为模型工具时保留 label，但不再携带 pluginId。
const openClawSearch = { name: 'stravia_web_search', label: 'Stravia Web Search' };
const openClawImage = { name: 'generate_image', label: 'Stravia Generate Image' };

// 原生搜索只接受用户显式选择，不参与凭据自动探测。独立工具不占用内置 web_search。
function registerOpenClawSearch(api, config) {
  const { description, parameters, execute } = straviaWebSearchTool(config);
  api.registerTool({ ...openClawSearch, description, parameters, execute }, { workspaceAccess: false });
  api.registerWebSearchProvider({
    id: 'stravia', label: 'Stravia', hint: 'Use the project and API key in stravia.json.',
    requiresCredential: false, envVars: [], placeholder: 'stravia.json', signupUrl: config.host,
    credentialPath: '', configPath: null,
    ...createWebSearchProviderContractFields({ credentialPath: '', searchCredential: { type: 'none' } }),
    createTool: () => ({
      description, parameters,
      async execute(args, context) {
        const domains = args.allowed_domains ?? args.domain_filter;
        if (Array.isArray(domains) && domains.some(domain => typeof domain === 'string' && domain.trimStart().startsWith('-'))) {
          throw new Error('Stravia supports domain allowlists, not exclusions');
        }
        const result = await straviaSearchResult(config, { query: args.query, allowed_domains: domains }, context?.signal);
        return {
          provider: 'stravia', content: result.text,
          citations: result.sources.map(({ url, title }) => ({ url, title })),
        };
      },
    }),
  });
}

// 原生 image_generate 已按宿主文件策略读入图片；不解析 URL 或再次访问文件系统。
function openClawReference({ buffer }, remaining) {
  if (!Buffer.isBuffer(buffer) || !buffer.length || buffer.length > imageByteLimit || buffer.length > remaining) {
    throw new Error('Expected image bytes, at most 32 MiB each and 160 MiB in total');
  }
  return new Blob([buffer], { type: 'image/' + straviaImageFormat(buffer) });
}

async function openClawImageModels(config, signal) {
  const { imageModels } = await fetchStraviaCatalog(config, signal);
  return new Set(imageModels.map(model => model.id));
}

function registerOpenClawImages(api, config) {
  api.registerImageGenerationProvider({
    id: 'stravia', label: 'Stravia', defaultTimeoutMs: 600_000,
    capabilities: {
      generate: { maxCount: 1 },
      edit: { enabled: true, maxCount: 1, maxInputImages: imageReferenceLimit },
    },
    isConfiguredAsync: async () => Boolean(config.apiKey),
    async generateImage({ model, prompt, signal, inputImages, count = 1 }) {
      if (count !== 1) throw new Error('Stravia generates one image per call');
      const allowed = await openClawImageModels(config, signal);
      const { bytes, format, usage } = await requestStraviaImage(config, allowed,
        { model, prompt, reference_images: inputImages }, signal, openClawReference);
      return { model, images: [{ buffer: bytes, mimeType: 'image/' + format }], metadata: { usage } };
    },
  });
  // OpenClaw 同步装载工具。调用时才取当前密钥的图片目录，不将安装时的模型快照写入插件。
  api.registerTool(ctx => {
    if (ctx.sandboxed || ctx.sandbox) return null;
    return {
      ...openClawImage,
      description: 'Call with no arguments to list Stravia image model IDs. Supply model and prompt to generate one image or edit ordered reference_images. Returns a preview and temporary file path.',
      parameters: { type: 'object', additionalProperties: false, properties: straviaImageProperties() },
      async execute(_id, args, signal) {
        const allowed = await openClawImageModels(config, signal);
        if (!Object.keys(args).length) {
          const models = [...allowed];
          return { content: [{ type: 'text', text: JSON.stringify({ models }) }], details: { models } };
        }
        const cwd = ctx.workspaceDir;
        if (args.reference_images?.length && (!cwd || !isAbsolute(cwd) ||
            (ctx.fsPolicy?.root && resolve(ctx.fsPolicy.root) !== resolve(cwd)))) {
          throw new Error('Editing requires an accessible OpenClaw workspace');
        }
        return generateStraviaImage(config, allowed, args, signal, { cwd });
      },
    };
  }, { name: openClawImage.name, workspaceAccess: 'execute' });
}

function registerOpenClawTools(api, config) {
  if (config.webSearch) registerOpenClawSearch(api, config);
  if (config.imageGeneration) registerOpenClawImages(api, config);
}
