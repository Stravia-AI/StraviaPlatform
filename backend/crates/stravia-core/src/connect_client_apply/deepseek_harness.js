import { homedir } from 'node:os';

const DSH_PROVIDER_ID = 'stravia';
const DSH_PROVIDER_NAME = 'Stravia Gateway';
const DSH_CLIENT_HEADER = 'dsh';
const DSH_RESPONSES_TIMEOUT_MS = 10 * 60_000;

function resolveDshHomeDir() {
  const configured = process.env.DSH_HOME?.trim();
  if (!configured) return resolve(homedir(), '.dsh');
  if (configured === '~') return resolve(homedir());
  if (configured.startsWith('~/') || configured.startsWith('~\\')) {
    return resolve(homedir(), configured.slice(2));
  }
  if (!isAbsolute(configured)) throw new Error('DSH_HOME must be absolute');
  return configured;
}

function resolveWorkspaceCwd(ctx, exec) {
  const wd = ctx.get('workingDirectory');
  const session = exec?.agent?.session;
  if (wd && session && typeof wd.current === 'function') {
    const dir = wd.current(session);
    if (typeof dir === 'string' && dir) return dir;
  }
  return wd?.defaultDirectory || process.cwd();
}

function toDshModelInfo(model) {
  const info = {
    provider: DSH_PROVIDER_ID,
    id: model.id,
    name: model.name,
    inputModalities: Array.isArray(model.input) && model.input.length ? [...model.input] : ['text'],
  };
  if (Number.isInteger(model.contextWindow) && model.contextWindow > 0) {
    info.context = { contextWindow: model.contextWindow };
  }
  const efforts = model.thinking?.efforts;
  if (Array.isArray(efforts) && efforts.length) {
    const mapped = efforts
      .filter(level => typeof level === 'string' && level.length > 0)
      .map(level => ({ id: level, name: level }));
    if (mapped.length) {
      info.reasoning = {
        efforts: mapped,
        ...(typeof model.thinking.defaultLevel === 'string' && mapped.some(e => e.id === model.thinking.defaultLevel)
          ? { defaultEffort: model.thinking.defaultLevel }
          : {}),
      };
    }
  }
  return info;
}

function extractTextBlocks(content) {
  return (content ?? [])
    .filter(block => block?.type === 'text' && typeof block.text === 'string')
    .map(block => block.text)
    .join('\n');
}

async function resolveImageDataUrl(ctx, block, signal) {
  if (block.offloaded) return null;
  const { data, ref } = await ctx.attachments.readImage(block.attachment, signal);
  return `data:${ref.mediaType};base64,${Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString('base64')}`;
}

async function buildResponsesPayload(ctx, options) {
  const instructions = [];
  const input = [];

  for (const message of options.messages ?? []) {
    if (message.role === 'system') {
      const text = extractTextBlocks(message.content);
      if (text) instructions.push(text);
      continue;
    }
    if (message.role === 'developer') {
      const text = extractTextBlocks(message.content);
      if (text) {
        input.push({
          type: 'message',
          role: 'developer',
          content: [{ type: 'input_text', text }],
        });
      }
      continue;
    }
    if (message.role === 'user') {
      const parts = [];
      for (const block of message.content ?? []) {
        if (block?.type === 'text' && typeof block.text === 'string') {
          parts.push({ type: 'input_text', text: block.text });
        } else if (block?.type === 'image') {
          const dataUrl = await resolveImageDataUrl(ctx, block, options.signal);
          if (dataUrl) {
            parts.push({ type: 'input_image', image_url: dataUrl });
          } else {
            parts.push({ type: 'input_text', text: '[image omitted]' });
          }
        }
      }
      if (parts.length) input.push({ type: 'message', role: 'user', content: parts });
      continue;
    }
    if (message.role === 'assistant') {
      const textParts = [];
      const flushText = () => {
        if (!textParts.length) return;
        input.push({ type: 'message', role: 'assistant', content: textParts.splice(0) });
      };
      for (const block of message.content ?? []) {
        if (block?.type === 'text' && typeof block.text === 'string') {
          textParts.push({ type: 'output_text', text: block.text });
        } else if (block?.type === 'tool-call') {
          flushText();
          input.push({
            type: 'function_call',
            call_id: String(block.id),
            name: String(block.name),
            arguments: typeof block.arguments === 'string' ? block.arguments : JSON.stringify(block.arguments ?? {}),
          });
        }
      }
      flushText();
      continue;
    }
    if (message.role === 'tool') {
      const callId = message.source?.callId;
      if (!callId) continue;
      const text = extractTextBlocks(message.content);
      input.push({
        type: 'function_call_output',
        call_id: String(callId),
        output: text,
      });
    }
  }

  const body = {
    model: options.model,
    input,
    stream: true,
    store: false,
  };
  if (instructions.length) body.instructions = instructions.join('\n\n');
  if (Array.isArray(options.tools) && options.tools.length) {
    body.tools = options.tools.map(tool => ({
      type: 'function',
      name: tool.name,
      description: tool.description,
      parameters: tool.parameters,
    }));
  }
  if (Number.isInteger(options.maxTokens) && options.maxTokens > 0) {
    body.max_output_tokens = options.maxTokens;
  }
  if (typeof options.reasoningEffort === 'string' && options.reasoningEffort.length > 0) {
    body.reasoning = {
      effort: options.reasoningEffort === 'off' ? 'none' : options.reasoningEffort,
    };
  }
  return body;
}

function mapUsage(raw) {
  if (!raw || typeof raw !== 'object') return undefined;
  const totalInput = Number(raw.input_tokens ?? 0);
  const cached = Number(raw.input_tokens_details?.cached_tokens ?? 0);
  const outputTokens = Number(raw.output_tokens ?? 0);
  const reasoningTokens = Number(raw.output_tokens_details?.reasoning_tokens ?? 0);
  if (!Number.isFinite(totalInput) || !Number.isFinite(outputTokens)) return undefined;
  const usage = {
    inputTokens: Math.max(0, totalInput - (Number.isFinite(cached) ? cached : 0)),
    outputTokens: Math.max(0, outputTokens),
  };
  if (Number.isFinite(Number(raw.total_tokens))) usage.totalTokens = Number(raw.total_tokens);
  if (Number.isFinite(cached) && cached > 0) usage.cacheReadTokens = cached;
  if (Number.isFinite(reasoningTokens) && reasoningTokens > 0) usage.reasoningTokens = reasoningTokens;
  return usage;
}

function* emitCompletedResponse(result) {
  const output = Array.isArray(result?.output) ? result.output : [];
  let hasToolCalls = false;
  let blockIndex = 0;

  for (const item of output) {
    if (item?.type === 'message') {
      const text = (item.content ?? [])
        .filter(part => part?.type === 'output_text' && typeof part.text === 'string')
        .map(part => part.text)
        .join('');
      yield { type: 'block-start', index: blockIndex, blockType: 'text' };
      if (text) yield { type: 'text-delta', index: blockIndex, text };
      yield { type: 'block-end', index: blockIndex, block: { type: 'text', text } };
      blockIndex += 1;
    } else if (item?.type === 'reasoning') {
      const text = (item.summary ?? [])
        .filter(part => typeof part?.text === 'string')
        .map(part => part.text)
        .join('');
      if (text) {
        yield { type: 'block-start', index: blockIndex, blockType: 'reasoning' };
        yield { type: 'reasoning-delta', index: blockIndex, text };
        yield { type: 'block-end', index: blockIndex, block: { type: 'reasoning', text } };
        blockIndex += 1;
      }
    } else if (item?.type === 'function_call') {
      hasToolCalls = true;
      const callId = String(item.call_id ?? item.id ?? `call_${blockIndex}`);
      const fnName = String(item.name ?? '');
      const args = typeof item.arguments === 'string' ? item.arguments : JSON.stringify(item.arguments ?? {});
      yield { type: 'block-start', index: blockIndex, blockType: 'tool-call' };
      if (args) yield { type: 'tool-call-delta', index: blockIndex, id: callId, name: fnName, argumentsDelta: args };
      yield { type: 'block-end', index: blockIndex, block: { type: 'tool-call', id: callId, name: fnName, arguments: args } };
      blockIndex += 1;
    }
  }

  const usage = mapUsage(result?.usage);
  if (usage) yield { type: 'usage', usage };

  if (result?.status === 'failed' || !Array.isArray(result?.output)) {
    const message = 'Stravia response failed';
    yield { type: 'finish', reason: { kind: 'error', failure: { message, code: 'PROVIDER_ERROR' } } };
    return;
  }
  if (result?.status === 'incomplete' && result?.incomplete_details?.reason === 'max_output_tokens') {
    yield { type: 'finish', reason: { kind: 'max-tokens' } };
    return;
  }
  yield { type: 'finish', reason: { kind: hasToolCalls ? 'tool-calls' : 'stop' } };
}

async function* parseSseEvents(body, signal) {
  const decoder = new TextDecoder('utf-8');
  let buffer = '';
  let dataLines = [];

  for await (const chunk of body) {
    signal?.throwIfAborted();
    buffer += decoder.decode(chunk, { stream: true });
    let newlineIndex;
    while ((newlineIndex = buffer.indexOf('\n')) !== -1) {
      const rawLine = buffer.slice(0, newlineIndex);
      buffer = buffer.slice(newlineIndex + 1);
      const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine;
      if (line === '') {
        if (dataLines.length) {
          const payload = dataLines.join('\n').trim();
          dataLines = [];
          if (payload && payload !== '[DONE]') yield JSON.parse(payload);
        }
        continue;
      }
      if (line.startsWith('data:')) {
        dataLines.push(line.slice(5).trimStart());
      }
    }
  }
  buffer += decoder.decode();
  if (buffer.trim()) {
    const line = buffer.endsWith('\r') ? buffer.slice(0, -1) : buffer;
    if (line.startsWith('data:')) dataLines.push(line.slice(5).trimStart());
  }
  if (dataLines.length) {
    const payload = dataLines.join('\n').trim();
    if (payload && payload !== '[DONE]') yield JSON.parse(payload);
  }
}

function createStraviaAdapter(ctx, config, getCatalog, tools) {
  async function findModel(modelId) {
    const catalog = await getCatalog(false);
    const matched = catalog.models.find(model => model.id === modelId);
    if (matched) return toDshModelInfo(matched);
    throw new Error(`Stravia model not available: ${modelId}`);
  }

  return {
    providerInfo: (provider) => ({ id: provider, name: DSH_PROVIDER_NAME }),
    providerRetryPolicy: () => undefined,
    imageRequestPricing: () => undefined,
    imageRequestTarget: (_provider, _model, image) => ({
      width: image.width,
      height: image.height,
      maxBytes: image.bytes,
    }),
    async listModels() {
      const catalog = await getCatalog(true);
      return catalog.models.map(toDshModelInfo);
    },
    async resolveModel(_provider, modelId) {
      return findModel(modelId);
    },
    async prepareCall(_provider, modelId, signal) {
      signal?.throwIfAborted();
      const model = await findModel(modelId);
      return {
        model,
        stream: (options) => this.stream(options),
      };
    },
    async *stream(options) {
      const timeout = AbortSignal.timeout(DSH_RESPONSES_TIMEOUT_MS);
      const signal = options.signal ? AbortSignal.any([options.signal, timeout]) : timeout;
      const body = await buildResponsesPayload(ctx, options);
      const active = tool => tool && body.tools?.some(entry => entry.name === tool.name) &&
        ctx.tools.get(tool.name) === tool;
      const response = await fetch(`${config.host}/v1/responses`, {
        method: 'POST',
        headers: straviaSkipHeaders({
          Authorization: `Bearer ${config.apiKey}`,
          'Content-Type': 'application/json',
          Accept: 'text/event-stream',
          'X-Stravia-Client': DSH_CLIENT_HEADER,
          'User-Agent': `dsh-stravia/1 ${process.env.DSH_USER_AGENT_SUFFIX ?? ''}`.trim(),
        }, active(tools.search), active(tools.image)),
        body: JSON.stringify(body),
        signal,
        redirect: 'error',
      });
      if (response.status !== 200) {
        await response.body?.cancel();
        throw new Error(`Stravia responses failed (HTTP ${response.status})`);
      }
      const contentType = response.headers.get('content-type') ?? '';
      if (!contentType.includes('text/event-stream')) {
        const result = await response.json();
        yield* emitCompletedResponse(result);
        return;
      }
      if (!response.body) throw new Error('Stravia responses stream missing body');

      const items = new Map();
      let hasToolCalls = false;
      let finished = false;

      for await (const event of parseSseEvents(response.body, signal)) {
        const type = event?.type;
        if (type === 'response.output_item.added') {
          const index = Number(event.output_index ?? items.size);
          const item = event.item ?? {};
          if (item.type === 'message') {
            items.set(index, { kind: 'text', text: '' });
            yield { type: 'block-start', index, blockType: 'text' };
          } else if (item.type === 'reasoning') {
            items.set(index, { kind: 'reasoning', text: '' });
            yield { type: 'block-start', index, blockType: 'reasoning' };
          } else if (item.type === 'function_call') {
            hasToolCalls = true;
            const callId = String(item.call_id ?? item.id ?? `call_${index}`);
            const fnName = String(item.name ?? '');
            items.set(index, { kind: 'tool-call', id: callId, name: fnName, arguments: '' });
            yield { type: 'block-start', index, blockType: 'tool-call' };
          }
          continue;
        }
        if (type === 'response.output_text.delta' && typeof event.delta === 'string') {
          const index = Number(event.output_index ?? 0);
          let state = items.get(index);
          if (!state) {
            state = { kind: 'text', text: '' };
            items.set(index, state);
            yield { type: 'block-start', index, blockType: 'text' };
          }
          state.text += event.delta;
          yield { type: 'text-delta', index, text: event.delta };
          continue;
        }
        if ((type === 'response.reasoning_summary_text.delta' || type === 'response.reasoning_text.delta')
            && typeof event.delta === 'string') {
          const index = Number(event.output_index ?? 0);
          let state = items.get(index);
          if (!state) {
            state = { kind: 'reasoning', text: '' };
            items.set(index, state);
            yield { type: 'block-start', index, blockType: 'reasoning' };
          }
          state.text += event.delta;
          yield { type: 'reasoning-delta', index, text: event.delta };
          continue;
        }
        if (type === 'response.function_call_arguments.delta' && typeof event.delta === 'string') {
          const index = Number(event.output_index ?? 0);
          const state = items.get(index);
          if (state?.kind === 'tool-call') {
            state.arguments += event.delta;
            yield {
              type: 'tool-call-delta',
              index,
              id: state.id,
              name: state.name,
              argumentsDelta: event.delta,
            };
          }
          continue;
        }
        if (type === 'response.output_item.done') {
          const index = Number(event.output_index ?? 0);
          const item = event.item ?? {};
          const state = items.get(index);
          if (item.type === 'message') {
            const text = (item.content ?? [])
              .filter(part => part?.type === 'output_text' && typeof part.text === 'string')
              .map(part => part.text)
              .join('') || state?.text || '';
            if (!state) yield { type: 'block-start', index, blockType: 'text' };
            yield { type: 'block-end', index, block: { type: 'text', text } };
          } else if (item.type === 'reasoning') {
            const text = (item.summary ?? [])
              .filter(part => typeof part?.text === 'string')
              .map(part => part.text)
              .join('') || state?.text || '';
            if (!state) yield { type: 'block-start', index, blockType: 'reasoning' };
            yield { type: 'block-end', index, block: { type: 'reasoning', text } };
          } else if (item.type === 'function_call') {
            hasToolCalls = true;
            const callId = String(item.call_id ?? state?.id ?? `call_${index}`);
            const fnName = String(item.name ?? state?.name ?? '');
            const args = typeof item.arguments === 'string' ? item.arguments : state?.arguments ?? '{}';
            if (!state) yield { type: 'block-start', index, blockType: 'tool-call' };
            yield {
              type: 'block-end',
              index,
              block: { type: 'tool-call', id: callId, name: fnName, arguments: args },
            };
          }
          continue;
        }
        if (type === 'error') throw new Error('Stravia response failed');
        if (type === 'response.completed' || type === 'response.incomplete' || type === 'response.failed') {
          const res = event.response ?? {};
          const usage = mapUsage(res.usage);
          if (usage) yield { type: 'usage', usage };
          finished = true;
          if (type === 'response.failed' || res.status === 'failed') {
            const message = 'Stravia response failed';
            yield { type: 'finish', reason: { kind: 'error', failure: { message, code: 'PROVIDER_ERROR' } } };
          } else if (type === 'response.incomplete' && res?.incomplete_details?.reason === 'max_output_tokens') {
            yield { type: 'finish', reason: { kind: 'max-tokens' } };
          } else {
            yield { type: 'finish', reason: { kind: hasToolCalls ? 'tool-calls' : 'stop' } };
          }
        }
      }

      if (!finished) throw new Error('Stravia response stream ended prematurely');
    },
  };
}

function registerDshTools(ctx, config, imageModels) {
  const tools = {};
  if (config.webSearch) {
    // DSH's built-in tool-web already occupies the global "web_search" name with a different schema ({ queries }).
    tools.search = {
      name: 'stravia_web_search',
      description: 'Search the web via Stravia. Returns an answer, numbered sources and any limitations.',
      parameters: {
        type: 'object',
        additionalProperties: false,
        required: ['query'],
        properties: {
          query: { type: 'string', minLength: 1 },
          allowed_domains: {
            type: 'array',
            maxItems: 20,
            items: { type: 'string', minLength: 1 },
          },
        },
      },
      output: {
        schema: {
          type: 'object',
          additionalProperties: false,
          required: ['text'],
          properties: { text: { type: 'string' } },
        },
        render: (_args, value) => [{ type: 'text', text: value.text }],
      },
      isConcurrencySafe: () => true,
      async execute(args, exec) {
        const result = await searchStravia(config, args, exec.signal);
        const text = result.content
          .filter(block => block.type === 'text' && typeof block.text === 'string')
          .map(block => block.text)
          .join('\n');
        return { text };
      },
    };
    ctx.tools.register(tools.search);
  }

  if (config.imageGeneration && imageModels.length) {
    const ids = imageModels.map(model => model.id);
    const allowed = new Set(ids);
    const listed = imageModels
      .map(model => (model.name && model.name !== model.id ? `"${model.id}" (${model.name})` : `"${model.id}"`))
      .join(', ');
    tools.image = {
      name: 'generate_image',
      description: `Generate one image via Stravia or edit ordered reference images. Returns a temporary file path. Available image models: ${listed}.`,
      parameters: {
        type: 'object',
        additionalProperties: false,
        required: ['model', 'prompt'],
        properties: {
          model: {
            type: 'string',
            enum: ids,
            description: 'Exact Stravia image model ID to use.',
          },
          prompt: { type: 'string', minLength: 1 },
          reference_images: {
            type: 'array',
            maxItems: imageReferenceLimit,
            items: { type: 'string', minLength: 1 },
            description: 'Ordered workspace files to upload: PNG, JPEG or WebP, no links, 32 MiB each, 160 MiB total. The selected route may impose lower limits.',
          },
        },
      },
      output: {
        schema: {
          type: 'object',
          additionalProperties: false,
          required: ['text', 'path', 'model'],
          properties: {
            text: { type: 'string' },
            path: { type: 'string' },
            model: { type: 'string' },
          },
        },
        render: (_args, value) => [{ type: 'text', text: value.text }],
      },
      async execute(args, exec) {
        const cwd = resolveWorkspaceCwd(ctx, exec);
        const result = await generateStraviaImage(config, allowed, args, exec.signal, { cwd });
        const text = result.content.find(block => block.type === 'text')?.text ?? '';
        return {
          text,
          path: result.details.imagePaths[0],
          model: result.details.model,
        };
      },
    };
    ctx.tools.register(tools.image);
  }
  return tools;
}

export const name = 'stravia';
export const inject = ['llm', 'tools'];

export async function apply(ctx) {
  const configPath = resolve(resolveDshHomeDir(), 'stravia.json');
  const config = await readStraviaConfig(configPath);

  let catalog;
  async function getCatalog(refresh) {
    if (!catalog || refresh) catalog = await fetchStraviaCatalog(config);
    return catalog;
  }
  try {
    await getCatalog(false);
  } catch (error) {
    ctx.logger.warn(`stravia: model discovery failed at startup: ${error.message}`);
  }
  const tools = registerDshTools(ctx, config, catalog?.imageModels ?? []);
  ctx.llm.registerAdapter([DSH_PROVIDER_ID], createStraviaAdapter(ctx, config, getCatalog, tools));

  if (config.compactionModel) {
    ctx.on('llm/stream', function (options, next) {
      if (options.purpose === 'compaction' && options.provider === DSH_PROVIDER_ID &&
          options.model !== config.compactionModel && catalog?.models.some(model => model.id === config.compactionModel)) {
        return ctx.llm.stream({ ...options, model: config.compactionModel });
      }
      return next();
    });
  }
}
