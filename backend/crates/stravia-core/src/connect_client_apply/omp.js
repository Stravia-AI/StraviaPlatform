import { homedir } from 'node:os';
import { stripSchemaDescriptions, toolWireSchema } from '@oh-my-pi/pi-ai';
import { streamOpenAIResponses } from '@oh-my-pi/pi-ai/providers/openai-responses';

function ompToolActive(context, choice, registered, field) {
  if (!registered || choice === 'none' || choice?.type === 'computer') return false;
  const forced = choice?.name ?? choice?.function?.name;
  if (forced && forced !== registered.name) return false;
  const tool = context.tools?.find(candidate => candidate.name === registered.name);
  if (!tool) return false;
  // omp memoizes both wire schemas. Intent tracing can copy the root but retains
  // the field objects. Identity distinguishes our tool from a same-name builtin.
  const schema = toolWireSchema(registered);
  const property = tool.parameters.properties?.[field];
  return !!property && (property === schema.properties[field] ||
    property === stripSchemaDescriptions(schema).properties[field]);
}

function ompResponses(searchTool, imageTool) {
  // The provider hook runs after omp selects tools and maps Responses options.
  // Delegate directly to its adapter, never replace the shared openai-responses API.
  return (model, context, options) => {
    const search = ompToolActive(context, options.toolChoice, searchTool, 'query');
    const image = ompToolActive(context, options.toolChoice, imageTool, 'prompt');
    if (!search && !image) return streamOpenAIResponses(model, context, options);
    const headers = straviaSkipHeaders(options.headers, search, image, model.headers);
    return streamOpenAIResponses(model, context, { ...options, headers });
  };
}

async function fetchOmpCatalog(config) {
  const catalog = await fetchStraviaCatalog(config);
  for (const model of catalog.models) {
    model.maxTokens = resolveDefaultMaxOutputTokens(model.maxOutputTokens, model.contextWindow);
    delete model.maxOutputTokens;
    delete model.thinkingLevels;
    model.preferWebsockets = true;
    // Retain up to 20 images so omp's default pruning does not break Responses history.
    if (model.input.includes('image')) model.imageCountBudget = 20;
    if (model.remoteCompaction) model.remoteCompaction = { enabled: true, v2StreamingEnabled: true };
    // Model headers prevent omp 19.5.1 from restoring another key's provider-only SQLite cache.
    model.headers = { 'X-Stravia-Client': 'omp' };
    if (config.compactionModel) model.compactionModel = 'stravia/' + config.compactionModel;
  }
  return catalog;
}

/** User extension for omp 19.5.1. Model selection, compaction order and tool activation stay with omp. */
export default async function stravia(pi) {
  const config = await readStraviaConfig(resolve(homedir(), '.omp', 'agent', 'stravia.json'));
  const searchTool = registerStraviaWebSearch(pi, config);
  // omp 19.5.1 restores a session before session_start and caches even an empty
  // roster under the provider name. Resolve that first snapshot with this Key,
  // not the previous account's cache, including for `omp models` and --model.
  let startup = fetchOmpCatalog(config);
  const provider = {
    api: 'openai-responses', baseUrl: `${config.host}/v1`, apiKey: config.apiKey, authHeader: true,
    compat: { supportsStrictMode: true, statefulResponses: true },
    fetchDynamicModels: () => (startup ?? fetchOmpCatalog(config)).then(catalog => catalog.models),
  };
  let models;
  try {
    const catalog = await startup;
    models = catalog.models;
    const imageTool = registerStraviaImageGeneration(pi, config, catalog.imageModels);
    if (searchTool || imageTool) provider.stream = ompResponses(searchTool, imageTool);
  } catch (error) {
    // Keep independent web search available during a discovery outage. Report the
    // failure to omp's discovery manager rather than publishing an empty list.
    if (searchTool) provider.stream = ompResponses(searchTool);
    pi.registerProvider('stravia', provider);
    pi.on('session_start', (_event, ctx) => {
      startup = undefined;
      ctx.ui.notify(`Stravia: ${error.message}`, 'error');
    });
    return;
  }
  pi.registerProvider('stravia', { ...provider, models });
  pi.on('session_start', async (_event, ctx) => {
    if (!startup) return;
    // Static rows outlive dynamic removals. Hand over to the live manager once
    // the initial selector is resolved, reusing the same request for both.
    try {
      if (models.length) {
        pi.unregisterProvider('stravia');
        pi.registerProvider('stravia', provider);
        await ctx.modelRegistry.refreshDiscoverableProviders(['stravia'], 'online');
      }
    } finally {
      startup = undefined;
      models = undefined;
    }
  });
}
