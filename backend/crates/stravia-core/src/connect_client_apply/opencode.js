import { homedir } from 'node:os';
import { basename } from 'node:path';
import { tool } from '@opencode-ai/plugin';

// Only the user-level installation owns credentials. Never search cwd or a project .opencode directory.
function straviaConfigPath() {
  const xdg = process.env.XDG_CONFIG_HOME?.trim();
  if (xdg && isAbsolute(xdg)) return resolve(xdg, 'opencode', 'stravia.json');
  if (process.platform === 'win32') {
    const appdata = process.env.APPDATA?.trim();
    if (appdata && isAbsolute(appdata)) return resolve(appdata, 'opencode', 'stravia.json');
  }
  return resolve(homedir(), '.config', 'opencode', 'stravia.json');
}

function toOpencodeModel(model) {
  const entry = {
    name: model.name,
    reasoning: Boolean(model.reasoning),
    modalities: {
      input: model.input,
      output: ['text'],
    },
  };
  const efforts = Array.isArray(model.thinking?.efforts)
    ? model.thinking.efforts.filter(level => typeof level === 'string' && level && level !== 'off')
    : [];
  if (efforts.length) {
    entry.variants = Object.fromEntries(efforts.map(level => [level, { reasoningEffort: level }]));
  }
  const defaultLevel = model.thinking?.defaultLevel;
  if (typeof defaultLevel === 'string' && defaultLevel && defaultLevel !== 'off') {
    entry.options = { reasoningEffort: defaultLevel };
  }
  const output = resolveDefaultMaxOutputTokens(model.maxOutputTokens, model.contextWindow);
  // OpenCode requires both limits. Without a known window, reserve at least the output budget.
  entry.limit = { context: Number.isInteger(model.contextWindow) && model.contextWindow > 0
    ? model.contextWindow : output, output };
  return entry;
}

function buildOpencodeTools(config, imageModels) {
  const z = tool.schema;
  const tools = {};
  if (config.webSearch) {
    tools.web_search = tool({
      description: 'Search the web via Stravia. Returns an answer, numbered sources and any limitations.',
      args: {
        query: z.string().min(1),
        allowed_domains: z.array(z.string().min(1)).max(20).optional(),
      },
      async execute(args, context) {
        const result = await searchStravia(config, args, context.abort);
        return {
          title: 'Web Search',
          output: result.content[0].text,
          metadata: result.details,
        };
      },
    });
  }
  if (config.imageGeneration && imageModels.length) {
    const ids = imageModels.map(model => model.id);
    const allowed = new Set(ids);
    const listed = imageModels
      .map(model => (model.name && model.name !== model.id ? `"${model.id}" (${model.name})` : `"${model.id}"`))
      .join(', ');
    tools.generate_image = tool({
      description: `Generate one image via Stravia or edit ordered reference images. Returns a preview and temporary file path. Available image models: ${listed}.`,
      args: {
        model: z.enum(ids).describe('Exact Stravia image model ID to use.'),
        prompt: z.string().min(1),
        reference_images: z.array(z.string().min(1)).max(imageReferenceLimit)
          .describe('Ordered workspace files to upload: PNG, JPEG or WebP, no links, 32 MiB each, 160 MiB total. The selected route may impose lower limits.')
          .optional(),
      },
      async execute(args, context) {
        const result = await generateStraviaImage(
          config, allowed, args, context.abort, { cwd: context.directory },
        );
        const [textPart, imagePart] = result.content;
        const filePath = result.details.imagePaths[0];
        return {
          title: 'Generate Image',
          output: textPart.text,
          metadata: result.details,
          ...(imagePart ? {
            attachments: [{
              type: 'file',
              mime: imagePart.mimeType,
              url: `data:${imagePart.mimeType};base64,${imagePart.data}`,
              filename: basename(filePath),
            }],
          } : {}),
        };
      },
    });
  }
  return tools;
}

/** User plugin for OpenCode 1.19.6. Default chat model and tool approvals stay with OpenCode. */
export const StraviaPlugin = async () => {
  const config = await readStraviaConfig(straviaConfigPath());
  let models = [];
  let imageModels = [];
  try {
    const catalog = await fetchStraviaCatalog(config);
    models = catalog.models;
    imageModels = catalog.imageModels;
  } catch (error) {
    // Keep independent web search available during a discovery outage.
    console.error(`Stravia: ${error.message}`);
  }
  const tools = buildOpencodeTools(config, imageModels);
  const hasTools = Object.keys(tools).length > 0;
  const baseURL = `${config.host}/v1`;
  return {
    async config(cfg) {
      if (models.length) {
        const previous = cfg.provider?.stravia;
        const options = previous?.options;
        const sameEndpoint = options?.baseURL === baseURL || options?.url === `${baseURL}/responses`;
        cfg.provider = {
          ...cfg.provider,
          stravia: {
            npm: '@ai-sdk/openai',
            name: 'Stravia',
            options: {
              baseURL,
              ...(hasTools ? { fetch: straviaModelFetch(baseURL, tools) } : {}),
              apiKey: config.apiKey,
              headers: { ...(sameEndpoint && options.headers), 'X-Stravia-Client': 'opencode' },
            },
            models: Object.fromEntries(models.map(model => {
              const entry = toOpencodeModel(model);
              const headers = sameEndpoint && previous.models?.[model.id]?.headers;
              if (headers) entry.headers = headers;
              return [model.id, entry];
            })),
          },
        };
      }
    },
    ...(hasTools ? { tool: tools } : {}),
  };
};
