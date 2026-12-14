import { randomUUID } from 'node:crypto';
import { constants as fileFlags } from 'node:fs';
import { lstat, open, realpath, unlink } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { isAbsolute, relative, resolve, sep } from 'node:path';

const toolMiB = 1024 * 1024;
const imageByteLimit = 32 * toolMiB;
const imageReferenceLimit = 16; // Largest supported direct image route; the gateway checks the chosen route.
const imageAspectRatios = ['1:1', '2:3', '3:2', '3:4', '4:3', '9:16', '16:9'];
const imageResolutions = ['1K', '2K', '4K'];
const imageBackgrounds = ['auto', 'opaque', 'transparent'];

// A redirect or retry could send the user's inputs elsewhere or bill a second call.
async function postStraviaTool(config, path, body, signal, minutes, byteLimit) {
  const timeout = AbortSignal.timeout(minutes * 60_000);
  const requestSignal = signal ? AbortSignal.any([signal, timeout]) : timeout;
  const headers = { Authorization: `Bearer ${config.apiKey}` };
  if (!(body instanceof FormData)) {
    headers['Content-Type'] = 'application/json';
    body = JSON.stringify(body);
  }
  const response = await fetch(`${config.host}/v1/${path}`, {
    method: 'POST', headers, body, signal: requestSignal, redirect: 'error',
    timeout: false, // Bun's default idle timeout is shorter than a synchronous search.
  });
  const status = `Stravia ${path} (HTTP ${response.status})`;
  if (!response.body) throw new Error(`${status}: missing response`);
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let text = '';
  let size = 0;
  for await (const chunk of response.body) {
    size += chunk.byteLength;
    if (size > byteLimit) throw new Error(`${status}: response too large`);
    text += decoder.decode(chunk, { stream: true });
  }
  text += decoder.decode();
  let result;
  try {
    result = JSON.parse(text);
  } catch {
    // Parser diagnostics can quote arbitrary response text, including credentials.
    throw new Error(`${status}: invalid JSON response`);
  }
  if (response.status !== 200) {
    const code = result?.error?.type ?? result?.error?.code;
    throw new Error(typeof code === 'string' && /^[a-z0-9_]{1,80}$/i.test(code) && !code.includes(config.apiKey)
      ? `${status}: ${code}` : status);
  }
  return result;
}

async function straviaSearchResult(config, params, signal) {
  const { query, allowed_domains } = params;
  if (typeof query !== 'string' || !query.trim() || Buffer.byteLength(query) > 64 * 1024) {
    throw new Error('Provide a non-blank query of at most 64 KiB');
  }
  if (allowed_domains !== undefined && (!Array.isArray(allowed_domains) || allowed_domains.length > 20 ||
      allowed_domains.some(domain => typeof domain !== 'string' || !domain.trim()))) {
    throw new Error('Provide at most 20 non-blank allowed_domains');
  }
  const report = await postStraviaTool(config, 'web/search', { query, allowed_domains }, signal, 15, 16 * toolMiB);
  if (typeof report?.answer !== 'string' || !Array.isArray(report.sources) ||
      !Array.isArray(report.limitations) || report.limitations.some(item => typeof item !== 'string')) {
    throw new Error('Invalid Stravia search report');
  }
  const lines = [report.answer];
  if (report.sources.length) lines.push('', 'Sources:');
  for (const [index, source] of report.sources.entries()) {
    if (source?.id !== index + 1 || typeof source.url !== 'string' || !/^https?:\/\//i.test(source.url) ||
        !URL.canParse(source.url) || (source.title !== undefined && typeof source.title !== 'string')) {
      throw new Error('Invalid Stravia search source');
    }
    const title = source.title?.replace(/\s+/g, ' ').trim();
    lines.push(`[${source.id}] ${title ? `${title} — ` : ''}<${source.url}>`);
  }
  if (report.limitations.length) lines.push('', 'Limitations:', report.limitations.join('\n'));
  return { text: lines.join('\n'), sources: report.sources };
}

async function searchStravia(config, params, signal) {
  const { text } = await straviaSearchResult(config, params, signal);
  return { content: [{ type: 'text', text }], details: { provider: 'stravia' } };
}

function straviaImageFormat(bytes) {
  if (bytes.length >= 33 && bytes.readUInt32BE() === 0x89504e47 && bytes.readUInt32BE(4) === 0x0d0a1a0a &&
      bytes.toString('latin1', 12, 16) === 'IHDR') return 'png';
  if (bytes.length >= 12 && bytes.readUInt16BE() === 0xffd8 && bytes[2] === 0xff) return 'jpeg';
  if (bytes.length >= 20 && bytes.toString('latin1', 0, 4) === 'RIFF' &&
      bytes.toString('latin1', 8, 15) === 'WEBPVP8') return 'webp';
  throw new Error('Expected a PNG, JPEG or WebP image');
}

// Only upload ordinary images within the current workspace. Resolve and check both
// the requested path and the opened file, not just the user-supplied suffix.
async function readStraviaReference(cwd, path, remaining, signal) {
  if (typeof path !== 'string' || !/\.(png|jpe?g|webp)$/i.test(path)) {
    throw new Error('Use a local PNG, JPEG or WebP file');
  }
  const local = relative(cwd, resolve(cwd, path));
  if (isAbsolute(local) || local.startsWith('..' + sep) || local.includes(':')) {
    throw new Error('Path must be inside the workspace');
  }
  const file = resolve(await realpath(cwd), local);
  if (await realpath(file) !== file) throw new Error('Symbolic links are not allowed');
  const before = await lstat(file);
  if (!before.isFile() || before.nlink !== 1) throw new Error('Expected a regular image file without hard links');
  const handle = await open(file, fileFlags.O_RDONLY | fileFlags.O_NOFOLLOW | fileFlags.O_NONBLOCK);
  try {
    const stat = await handle.stat();
    if (!stat.isFile() || stat.dev !== before.dev || stat.ino !== before.ino || await realpath(file) !== file) {
      throw new Error('File changed while opening');
    }
    if (!stat.size || stat.size > imageByteLimit || stat.size > remaining) {
      throw new Error('Images must be non-empty, at most 32 MiB each and 160 MiB in total');
    }
    // Bound the read even if another process appends data after stat().
    const bytes = Buffer.allocUnsafe(stat.size);
    for (let offset = 0; offset < bytes.length;) {
      signal?.throwIfAborted();
      const { bytesRead } = await handle.read(bytes, offset, bytes.length - offset, offset);
      if (!bytesRead) throw new Error('File truncated while reading');
      offset += bytesRead;
    }
    const after = await handle.stat();
    if (after.size !== stat.size || after.mtimeMs !== stat.mtimeMs) throw new Error('File changed while reading');
    return new Blob([bytes], { type: 'image/' + straviaImageFormat(bytes) });
  } finally {
    await handle.close();
  }
}

async function straviaEditBody(fields, references, readReference, signal) {
  const form = new FormData();
  for (const [key, value] of Object.entries(fields)) form.append(key, String(value));
  let remaining = 160 * toolMiB;
  for (const [index, reference] of references.entries()) {
    signal?.throwIfAborted();
    try {
      const image = await readReference(reference, remaining, signal);
      remaining -= image.size;
      form.append('image[]', image, `reference-${index + 1}.${image.type.slice(6)}`);
    } catch (error) {
      signal?.throwIfAborted();
      throw new Error(`Cannot read reference image ${index + 1}: ${error.message}`);
    }
  }
  return form;
}

async function saveStraviaImage(bytes, format) {
  const path = resolve(tmpdir(), `omp-image-${randomUUID()}.${format}`);
  const handle = await open(path, 'wx', 0o600);
  try {
    try {
      await handle.writeFile(bytes);
    } finally {
      await handle.close();
    }
  } catch (error) {
    await unlink(path);
    throw error;
  }
  return path;
}

async function requestStraviaImage(config, allowedModels, params, signal, readReference) {
  const { model, prompt, aspect_ratio, resolution, background, reference_images: paths = [] } = params;
  if (typeof model !== 'string' || !model.trim() || !allowedModels.has(model)) {
    throw new Error('Choose an available Stravia image model ID');
  }
  if (typeof prompt !== 'string' || !prompt.trim()) throw new Error('Provide a non-blank image prompt');
  if (aspect_ratio !== undefined && !imageAspectRatios.includes(aspect_ratio)) {
    throw new Error(`aspect_ratio must be one of ${imageAspectRatios.join(', ')}`);
  }
  if (resolution !== undefined && !imageResolutions.includes(resolution)) {
    throw new Error(`resolution must be one of ${imageResolutions.join(', ')}`);
  }
  if (background !== undefined && !imageBackgrounds.includes(background)) {
    throw new Error(`background must be one of ${imageBackgrounds.join(', ')}`);
  }
  if (!Array.isArray(paths) || paths.length > imageReferenceLimit) {
    throw new Error(`Provide at most ${imageReferenceLimit} reference images`);
  }
  const fields = { model, prompt, n: 1, response_format: 'b64_json' };
  if (aspect_ratio !== undefined) fields.aspect_ratio = aspect_ratio;
  if (resolution !== undefined) fields.resolution = resolution;
  if (background !== undefined) fields.background = background;
  const body = paths.length ? await straviaEditBody(fields, paths, readReference, signal) : fields;
  const endpoint = paths.length ? 'images/edits' : 'images/generations';
  const result = await postStraviaTool(config, endpoint, body, signal, 10, 46 * toolMiB);
  const data = result?.data?.[0]?.b64_json;
  if (!Array.isArray(result?.data) || result.data.length !== 1 || typeof data !== 'string' || !data) {
    throw new Error('Stravia must return exactly one image');
  }
  if (data.length % 4 || data.length > Math.ceil(imageByteLimit / 3) * 4 || /[^A-Za-z0-9+/]/.test(data.slice(0, -2)) ||
      !/^(?:[A-Za-z0-9+/]{2}|[A-Za-z0-9+/]=|==)$/.test(data.slice(-2))) {
    throw new Error('Invalid Stravia image encoding');
  }
  const bytes = Buffer.from(data, 'base64');
  if (bytes.length > imageByteLimit) throw new Error('Stravia image exceeds 32 MiB');
  return { bytes, format: straviaImageFormat(bytes), data, usage: result.usage };
}

async function generateStraviaImage(config, allowedModels, params, signal, ctx) {
  const { bytes, format, data, usage } = await requestStraviaImage(config, allowedModels, params, signal,
    (path, remaining, signal) => readStraviaReference(ctx.cwd, path, remaining, signal));
  let path;
  try {
    path = await saveStraviaImage(bytes, format);
  } catch (error) {
    throw new Error(`Image generated but could not save it locally: ${error.message}. Retrying may incur another charge.`);
  }
  // As in omp's built-in tool, the preview is for the user too. The model
  // transport omits image blocks when the active model cannot accept them.
  return {
    content: [{ type: 'text', text: `Generated image: ${path}` }, { type: 'image', data, mimeType: 'image/' + format }],
    details: { provider: 'stravia', model: params.model, imageCount: 1, imagePaths: [path], usage },
  };
}

// Activation, restricted sessions and approval decisions belong to the host.
function straviaWebSearchTool(config) {
  return {
    name: 'web_search', label: 'Web Search', approval: 'read',
    description: 'Search the web via Stravia. Returns an answer, numbered sources and any limitations.',
    parameters: {
      type: 'object', additionalProperties: false, required: ['query'],
      properties: {
        query: { type: 'string', minLength: 1 },
        allowed_domains: { type: 'array', maxItems: 20, items: { type: 'string', minLength: 1 } },
      },
    },
    execute: (_id, params, signal) => searchStravia(config, params, signal),
  };
}

function registerStraviaWebSearch(pi, config) {
  if (!config.webSearch) return;
  const tool = straviaWebSearchTool(config);
  pi.registerTool(tool);
  return tool;
}

function straviaImageProperties(ids) {
  return {
    model: { type: 'string', ...(ids && { enum: ids }), description: 'Exact Stravia image model ID to use.' },
    prompt: { type: 'string', minLength: 1 },
    aspect_ratio: {
      type: 'string', enum: imageAspectRatios,
      description: 'Preferred output aspect ratio (provider preference, not a strict guarantee).',
    },
    resolution: {
      type: 'string', enum: imageResolutions,
      description: 'Preferred output resolution tier (provider preference, not a strict guarantee).',
    },
    background: {
      type: 'string', enum: imageBackgrounds,
      description: 'Background transparency preference; "transparent" only routes to targets supporting transparent backgrounds.',
    },
    reference_images: {
      type: 'array', maxItems: imageReferenceLimit, items: { type: 'string', minLength: 1 },
      description: 'Ordered workspace files to upload: PNG, JPEG or WebP, no links, 32 MiB each, 160 MiB total. The selected route may impose lower limits.',
    },
  };
}

function registerStraviaImageGeneration(pi, config, imageModels) {
  if (!config.imageGeneration || !imageModels.length) return;
  const ids = imageModels.map(model => model.id);
  const allowed = new Set(ids);
  const listed = imageModels
    .map(model => (model.name && model.name !== model.id ? `"${model.id}" (${model.name})` : `"${model.id}"`))
    .join(', ');
  const tool = {
    name: 'generate_image', label: 'Generate Image', approval: 'write', loadMode: 'essential',
    description: `Generate one image via Stravia or edit ordered reference images. Returns a preview and temporary file path. Available image models: ${listed}.`,
    parameters: {
      type: 'object', additionalProperties: false, required: ['model', 'prompt'],
      properties: straviaImageProperties(ids),
    },
    execute: (_id, params, signal, _update, ctx) => generateStraviaImage(config, allowed, params, signal, ctx),
  };
  pi.registerTool(tool);
  return tool;
}
