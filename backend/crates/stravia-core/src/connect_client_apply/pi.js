import { homedir as piHomedir } from 'node:os';
import { getApiProvider } from '@earendil-works/pi-ai/compat';
import { compact as piCompact } from '@earendil-works/pi-coding-agent';

// Only the user-level pi agent directory owns credentials. Never search cwd or a project .pi directory.
function piConfigPath() {
  const configured = process.env.PI_CODING_AGENT_DIR?.trim();
  if (!configured) return resolve(piHomedir(), '.pi', 'agent', 'stravia.json');
  if (!isAbsolute(configured)) throw new Error('PI_CODING_AGENT_DIR must be absolute');
  return resolve(configured, 'stravia.json');
}

// Pi interprets $VAR, ${VAR}, and leading !command in provider apiKey values.
function piLiteralConfigValue(value) {
  return value.replace(/\$/g, () => '$$').replace(/^!/, () => '$!');
}

function piThinkingLevelMap({ reasoning, thinkingLevels }) {
  if (!reasoning || !Array.isArray(thinkingLevels) || !thinkingLevels.some(level => level !== 'off')) return;
  // Pi hides null levels; xhigh and max require explicit opt-in. Responses sends off as none.
  return Object.fromEntries(STRAVIA_THINKING_LEVELS.map(level => [
    level, thinkingLevels.includes(level) ? (level === 'off' ? 'none' : level) : null,
  ]));
}

function toPiModel(model) {
  const thinkingLevelMap = piThinkingLevelMap(model);
  const contextWindow = typeof model.contextWindow === 'number' && model.contextWindow > 0
    ? model.contextWindow
    : 128000;
  return {
    type: 'chat',
    id: model.id,
    name: model.name,
    reasoning: Boolean(model.reasoning),
    ...(thinkingLevelMap ? { thinkingLevelMap } : {}),
    input: model.input,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow,
    maxTokens: resolveDefaultMaxOutputTokens(model.maxOutputTokens, contextWindow),
    compat: { supportsStrictMode: true },
  };
}

function registerStraviaCompaction(pi, config) {
  if (!config.compactionModel) return;
  pi.on('session_before_compact', async (event, ctx) => {
    if (ctx.model?.provider !== 'stravia' || ctx.model.id === config.compactionModel) return;
    const target = ctx.modelRegistry.find('stravia', config.compactionModel);
    if (!target) return;
    const auth = await ctx.modelRegistry.getApiKeyAndHeaders(target);
    if (!auth.ok) return;
    try {
      const compaction = await piCompact(
        event.preparation,
        target,
        auth.apiKey,
        auth.headers,
        event.customInstructions,
        event.signal,
      );
      return { compaction };
    } catch (error) {
      if (event.signal?.aborted) throw error;
      ctx.ui.notify('Stravia compaction failed. Using the current model instead.', 'warning');
      return;
    }
  });
}

// Pi replays tool deltas from the transcript, including deserialized sessions.
// Check ownership against the live registry, not the transcript's schema identity.
function piStraviaStream(pi, baseUrl, search, getImage) {
  return (model, context, options) => {
    const api = getApiProvider(model.api);
    // Pi routes both API entry points through the provider's streamSimple hook.
    // Do not drop Responses-specific controls by simplifying an explicit request.
    const stream = options && ('reasoningEffort' in options || 'reasoningSummary' in options || 'serviceTier' in options)
      ? api.stream : api.streamSimple;
    if (model.provider !== 'stravia' || model.baseUrl !== baseUrl) return stream(model, context, options);
    const tools = pi.getAllTools();
    const active = pi.getActiveTools();
    const enabled = tool => Boolean(tool && active.includes(tool.name) &&
      tools.some(entry => entry.name === tool.name && entry.parameters === tool.parameters));
    const owned = { web_search: enabled(search), generate_image: enabled(getImage()) };
    if (!owned.web_search && !owned.generate_image) return stream(model, context, options);
    return stream(model, context, { ...options, fetch: straviaModelFetch(baseUrl, owned, options?.fetch) });
  };
}

// RPC set_model resolves against the live registry before any prompt hook runs.
// Only a running session needs background work; --list-models must not wait for it.
function recoverPiCatalog(pi, provider, failure) {
  const refresh = provider.refreshModels;
  let timer, flight;
  let attempt = 0;
  let started = false;
  let stopped = false;

  function stop() {
    stopped = true;
    clearTimeout(timer);
    flight?.controller.abort();
  }

  function schedule(error) {
    const status = error?.status;
    if (stopped || timer || attempt >= 10 || error?.name === 'AbortError') return;
    if (status && status < 500 && status !== 408 && status !== 429) return;
    const delay = Math.min(1000 * 2 ** attempt++, 8000);
    timer = setTimeout(async () => {
      timer = undefined;
      try {
        await discover(true);
      } catch (error) {
        schedule(error);
      }
    }, delay);
    timer.unref?.();
  }

  // A host refresh can lose its generation after we return. Only a background
  // waiter commits recovery, before releasing the flight to newer requests.
  async function load(current) {
    try {
      const { signal } = current.controller;
      const models = await refresh({ signal });
      signal.throwIfAborted();
      if (current.background) {
        pi.registerProvider('stravia', { ...provider, models, refreshModels: refresh });
        stopped = true;
      }
      return models;
    } finally {
      if (flight === current) flight = undefined;
    }
  }

  async function discover(background, signal) {
    signal?.throwIfAborted();
    if (!flight) {
      flight = { controller: new AbortController(), waiters: 0 };
      flight.promise = load(flight);
    }
    const current = flight;
    if (background) current.background = true;
    current.waiters++;
    if (!signal) return current.promise;

    // Detach synchronously on abort: Pi may start the replacement refresh
    // before the old transport rejects, or while another waiter still needs it.
    let cancel;
    const cancelled = new Promise((_, reject) => {
      cancel = () => {
        if (--current.waiters === 0 && flight === current) {
          flight = undefined;
          current.controller.abort();
        }
        reject(signal.reason);
      };
      signal.addEventListener('abort', cancel, { once: true });
    });
    try {
      return await Promise.race([current.promise, cancelled]);
    } finally {
      signal.removeEventListener('abort', cancel);
    }
  }

  provider.refreshModels = async context => {
    if (context?.allowNetwork === false) return;
    return stopped ? refresh(context) : discover(false, context?.signal);
  };
  pi.on('session_start', (_event, ctx) => {
    if (stopped || started) return;
    started = true;
    schedule(failure);
    ctx.ui.notify(`Stravia: ${failure.message}`, 'error');
  });
  pi.on('session_shutdown', stop);
}

/** User extension for pi (@earendil-works/pi-coding-agent 1.10.0–1.12.0). Model selection and tool activation stay with pi. */
export default async function stravia(pi) {
  const config = await readStraviaConfig(piConfigPath());
  const search = registerStraviaWebSearch(pi, config);
  registerStraviaCompaction(pi, config);
  let catalog, failure;
  try {
    // Pi awaits the factory. Budget one short snapshot here, not the whole backoff.
    catalog = await fetchStraviaCatalog(config, AbortSignal.timeout(3000));
  } catch (error) {
    // Keep independent web search available during a discovery outage.
    catalog = { models: [], imageModels: [] };
    failure = error;
  }
  let image = registerStraviaImageGeneration(pi, config, catalog.imageModels);
  const baseUrl = `${config.host}/v1`;
  const provider = {
    name: 'Stravia',
    api: 'openai-responses',
    baseUrl,
    apiKey: piLiteralConfigValue(config.apiKey),
    authHeader: true,
    headers: { 'X-Stravia-Client': 'pi' },
    async refreshModels(context) {
      // Pi refreshes cached state first, including immediately after registration.
      if (context?.allowNetwork === false) return;
      const updated = await fetchStraviaCatalog(config, context?.signal);
      context?.signal?.throwIfAborted();
      if (failure && !image) image = registerStraviaImageGeneration(pi, config, updated.imageModels);
      return updated.models.map(toPiModel);
    },
    streamSimple: search || image || (failure && config.imageGeneration)
      ? piStraviaStream(pi, baseUrl, search, () => image) : undefined,
    models: catalog.models.map(toPiModel),
  };
  if (failure) recoverPiCatalog(pi, provider, failure);
  pi.registerProvider('stravia', provider);
}
