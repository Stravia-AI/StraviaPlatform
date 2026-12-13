import { readFile as readConfigFile } from 'node:fs/promises';
import { homedir } from 'node:os';

// Only the user-level installation owns credentials. Never search cwd or a project .omp directory.
async function readStraviaConfig() {
  const path = resolve(homedir(), '.omp', 'agent', 'stravia.json');
  const text = await readConfigFile(path, 'utf8');
  let config;
  try {
    config = JSON.parse(text);
  } catch {
    throw new Error(`Invalid JSON in ${path}`);
  }
  if (typeof config?.host !== 'string' || !URL.canParse(config.host) ||
      typeof config.apiKey !== 'string' || !config.apiKey || /\s/.test(config.apiKey) ||
      typeof config.webSearch !== 'boolean' || typeof config.imageGeneration !== 'boolean' ||
      (config.compactionModel != null && (typeof config.compactionModel !== 'string' || !config.compactionModel.trim()))) {
    throw new Error(`Invalid Stravia configuration in ${path}`);
  }
  const url = new URL(config.host);
  if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || url.search || url.hash) {
    throw new Error(`Invalid Stravia host in ${path}`);
  }
  // omp interprets !command and environment variable names in provider credentials.
  if (config.apiKey.startsWith('!') || Object.hasOwn(process.env, config.apiKey)) {
    throw new Error('Use a literal Stravia API key that is not an omp command or environment variable name');
  }
  config.host = url.href.replace(/\/+$/, '');
  return config;
}

async function fetchStraviaCatalog(config) {
  const response = await fetch(`${config.host}/omp/models`, {
    headers: { Authorization: `Bearer ${config.apiKey}` },
    redirect: 'error', signal: AbortSignal.timeout(15_000),
  });
  if (response.status !== 200) throw new Error(`Stravia model discovery failed (HTTP ${response.status})`);
  let catalog;
  try {
    catalog = await response.json();
  } catch {
    throw new Error('Invalid Stravia model catalog response');
  }
  if (!Array.isArray(catalog?.models)) throw new Error('Missing Stravia model catalog');
  const models = catalog.models.map(model => {
    if (typeof model?.id !== 'string' || !model.id || typeof model.name !== 'string' ||
        !Array.isArray(model.input) || !model.input.includes('text')) {
      throw new Error('Invalid Stravia model');
    }
    // Only copy model capabilities. Never accept transport, headers or a new endpoint from a catalog.
    // In omp 19.5.1 model-specific headers cannot be restored from the provider-name-only
    // SQLite cache. This forces fresh discovery instead of reusing another key's roster or preference.
    return {
      id: model.id, name: model.name, input: model.input, reasoning: model.reasoning,
      contextWindow: model.contextWindow, imageCountBudget: model.imageCountBudget,
      thinking: model.thinking, preferWebsockets: model.preferWebsockets,
      headers: { 'X-Stravia-Client': 'omp' },
      ...(model.remoteCompaction?.enabled && model.remoteCompaction.v2StreamingEnabled
        ? { remoteCompaction: { enabled: true, v2StreamingEnabled: true } } : {}),
      ...(config.compactionModel ? { compactionModel: `stravia/${config.compactionModel}` } : {}),
    };
  });
  const rawImages = catalog.imageModels ?? [];
  if (!Array.isArray(rawImages)) throw new Error('Invalid Stravia image model catalog');
  const imageModels = rawImages.map(model => {
    if (typeof model?.id !== 'string' || !model.id.trim() || typeof model?.name !== 'string') {
      throw new Error('Invalid Stravia image model');
    }
    return { id: model.id, name: model.name };
  });
  return { models, imageModels };
}

/** User extension for omp 19.5.1. Model selection, compaction order and tool activation stay with omp. */
export default async function stravia(pi) {
  const config = await readStraviaConfig();
  registerStraviaWebSearch(pi, config);
  // omp 19.5.1 restores a session before session_start and caches even an empty
  // roster under the provider name. Resolve that first snapshot with this Key,
  // not the previous account's cache, including for `omp models` and --model.
  let startup = fetchStraviaCatalog(config);
  const provider = {
    api: 'openai-responses', baseUrl: `${config.host}/v1`, apiKey: config.apiKey, authHeader: true,
    compat: { supportsStrictMode: true, statefulResponses: true },
    fetchDynamicModels: () => (startup ?? fetchStraviaCatalog(config)).then(catalog => catalog.models),
  };
  let models;
  try {
    const catalog = await startup;
    models = catalog.models;
    registerStraviaImageGeneration(pi, config, catalog.imageModels);
  } catch (error) {
    // Keep independent web search available during a discovery outage. Report the
    // failure to omp's discovery manager rather than publishing an empty list.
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
