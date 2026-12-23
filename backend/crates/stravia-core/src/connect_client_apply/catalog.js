import { readFile as readConfigFile } from 'node:fs/promises';

// Match stravia_protocol_contract::protocol::ir::default_max_output_tokens.
const DEFAULT_MAX_OUTPUT_TOKENS = 64000;
function resolveDefaultMaxOutputTokens(output, context) {
  if (Number.isInteger(output) && output > 0) return output;
  return Number.isInteger(context) && context > 0
    ? Math.min(DEFAULT_MAX_OUTPUT_TOKENS, context) : DEFAULT_MAX_OUTPUT_TOKENS;
}

// Only augment the model request. Never store session-specific choices in the catalog.
function straviaSkipHeaders(headers, search, image, defaults) {
  if (!search && !image) return headers;
  const name = 'X-Stravia-Skip-Injection';
  const match = key => key.toLowerCase() === 'x-stravia-skip-injection';
  const key = Object.keys(headers ?? {}).find(match) ?? Object.keys(defaults ?? {}).find(match) ?? name;
  const existing = headers?.[key] ?? defaults?.[key];
  if (existing?.split(',').some(value => value.trim() === '*')) return headers;
  const values = existing == null ? [] : [existing];
  if (search) values.push('web_search.query');
  if (image) values.push('media_generation.image');
  return { ...headers, [key]: values.join(', ') };
}

// Pi's before_provider_request and OpenCode's agent permissions can change the
// tools after registration. Inspect only this provider's final SDK request.
function straviaModelFetch(baseURL, tools, send = fetch) {
  const responses = `${baseURL}/responses`;
  const chat = `${baseURL}/chat/completions`;
  return (input, init) => {
    const url = String(input);
    if ((url !== responses && url !== chat) || typeof init?.body !== 'string') return send(input, init);
    const { tools: offered, tool_choice: choice } = JSON.parse(init.body);
    if (choice === 'none') return send(input, init);
    const forced = choice?.name ?? choice?.function?.name;
    const active = name => tools[name] && (!forced || name === forced) && offered?.some(t =>
      t.type === 'function' && (url === responses ? t.name : t.function?.name) === name);
    const search = active('web_search');
    const image = active('generate_image');
    if (!search && !image) return send(input, init);
    const headers = straviaSkipHeaders(Object.fromEntries(new Headers(init.headers)), search, image);
    return send(input, { ...init, headers, redirect: 'error' });
  };
}

// Callers resolve this path from the user's client directory, never the workspace.
async function readStraviaConfig(path) {
  return parseStraviaConfig(await readConfigFile(path, 'utf8'), path);
}

function parseStraviaConfig(text, path) {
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
  // Some clients interpret !command and environment variable names in provider credentials.
  if (config.apiKey.startsWith('!') || Object.hasOwn(process.env, config.apiKey)) {
    throw new Error('Use a literal Stravia API key that is not a command or environment variable name');
  }
  config.host = url.href.replace(/\/+$/, '');
  return config;
}

async function fetchStraviaCatalog(config, signal) {
  const timeout = AbortSignal.timeout(15_000);
  const response = await fetch(`${config.host}/omp/models`, {
    headers: { Authorization: `Bearer ${config.apiKey}` },
    redirect: 'error', signal: signal ? AbortSignal.any([signal, timeout]) : timeout,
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
    return {
      id: model.id, name: model.name, input: model.input, reasoning: model.reasoning,
      ...(Number.isInteger(model.maxOutputTokens) && model.maxOutputTokens > 0
        ? { maxOutputTokens: model.maxOutputTokens } : {}),
      contextWindow: model.contextWindow, imageCountBudget: model.imageCountBudget,
      thinking: model.thinking, preferWebsockets: model.preferWebsockets,
      ...(model.remoteCompaction?.enabled && model.remoteCompaction.v2StreamingEnabled
        ? { remoteCompaction: { enabled: true, v2StreamingEnabled: true } } : {}),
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
