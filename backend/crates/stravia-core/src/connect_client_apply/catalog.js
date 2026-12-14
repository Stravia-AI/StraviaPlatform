import { readFile as readConfigFile } from 'node:fs/promises';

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
