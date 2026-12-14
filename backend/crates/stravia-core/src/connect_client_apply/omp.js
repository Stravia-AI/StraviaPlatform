import { homedir } from 'node:os';

async function fetchOmpCatalog(config) {
  const catalog = await fetchStraviaCatalog(config);
  for (const model of catalog.models) {
    // Model headers prevent omp 19.5.1 from restoring another key's provider-only SQLite cache.
    model.headers = { 'X-Stravia-Client': 'omp' };
    if (config.compactionModel) model.compactionModel = 'stravia/' + config.compactionModel;
  }
  return catalog;
}

/** User extension for omp 19.5.1. Model selection, compaction order and tool activation stay with omp. */
export default async function stravia(pi) {
  const config = await readStraviaConfig(resolve(homedir(), '.omp', 'agent', 'stravia.json'));
  registerStraviaWebSearch(pi, config);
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
