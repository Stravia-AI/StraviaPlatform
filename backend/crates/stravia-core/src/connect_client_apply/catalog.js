import { readFile as readConfigFile } from 'node:fs/promises';

// Match stravia_protocol_contract::protocol::ir::{clamp_max_output_tokens, default_max_output_tokens}.
const DEFAULT_MAX_OUTPUT_TOKENS = 64000;
function clampMaxOutputTokens(output, context) {
  if (!Number.isSafeInteger(output) || output <= 0) return undefined;
  return Number.isSafeInteger(context) && context > 0 ? Math.min(output, context) : output;
}
function resolveDefaultMaxOutputTokens(output, context) {
  const clamped = clampMaxOutputTokens(output, context);
  if (clamped !== undefined) return clamped;
  return clampMaxOutputTokens(DEFAULT_MAX_OUTPUT_TOKENS, context) ?? DEFAULT_MAX_OUTPUT_TOKENS;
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

const STRAVIA_THINKING_LEVELS = ['off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'];

function straviaThinkingLevels(raw) {
  if (!Array.isArray(raw)) return [];
  const declared = new Set(raw.filter(level => typeof level === 'string').map(level => level.trim().toLowerCase()));
  return STRAVIA_THINKING_LEVELS.filter(level => declared.has(level));
}

async function fetchStraviaCatalog(config, signal) {
  const timeout = AbortSignal.timeout(15_000);
  const response = await fetch(`${config.host}/v1/models`, {
    headers: { Authorization: `Bearer ${config.apiKey}` },
    redirect: 'error', signal: signal ? AbortSignal.any([signal, timeout]) : timeout,
  });
  if (response.status !== 200) {
    const error = new Error(`Stravia model discovery failed (HTTP ${response.status})`);
    error.status = response.status;
    throw error;
  }
  let catalog;
  try {
    catalog = await response.json();
  } catch {
    throw new Error('Invalid Stravia model catalog response');
  }
  if (!Array.isArray(catalog?.data)) throw new Error('Missing Stravia model catalog');
  const models = [];
  const imageModels = [];
  for (const item of catalog.data) {
    const meta = item?.stravia;
    if (!meta || typeof meta !== 'object' || Array.isArray(meta)) throw new Error('Missing Stravia model metadata');
    const image = meta.purpose === 'image_generation' && meta.capabilities?.image_generation_tool === true;
    if (!image && meta.purpose !== 'inference') continue;
    const id = item.id;
    if (typeof id !== 'string' || !id.trim()) throw new Error('Invalid Stravia model');
    const name = typeof item.display_name === 'string' && item.display_name.trim() ? item.display_name : id;
    if (image) {
      imageModels.push({ id, name });
      continue;
    }
    const input = meta.input_modalities;
    if (!Array.isArray(input) || !input.includes('text')) throw new Error('Invalid Stravia model input');
    const mode = meta.thinking?.mode;
    const thinkingLevels = mode === undefined || mode === 'effort' ? straviaThinkingLevels(meta.thinking?.levels) : [];
    const efforts = thinkingLevels.filter(level => level !== 'off');
    const defaultLevel = meta.thinking?.default_level;
    const contextWindow = Number.isSafeInteger(meta.context_window) && meta.context_window > 0
      ? meta.context_window : undefined;
    const maxOutputTokens = clampMaxOutputTokens(meta.max_output_tokens, contextWindow);
    // Only copy model capabilities. Never accept transport, headers or a new endpoint from a catalog.
    models.push({
      id, name, input: input.includes('image') ? ['text', 'image'] : ['text'],
      reasoning: efforts.length > 0, thinkingLevels,
      ...(efforts.length ? { thinking: { mode: 'effort', efforts,
        ...(efforts.includes(defaultLevel) ? { defaultLevel } : {}) } } : {}),
      ...(maxOutputTokens !== undefined ? { maxOutputTokens } : {}),
      ...(contextWindow !== undefined ? { contextWindow } : {}),
      ...(meta.capabilities?.remote_compaction === true ? { remoteCompaction: true } : {}),
    });
  }
  return { models, imageModels };
}
