import assert from 'node:assert/strict';
import { once } from 'node:events';
import { copyFile, mkdir, mkdtemp, readFile, rm, symlink, truncate, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createServer } from 'node:http';
import test from 'node:test';
import {
  registerStraviaImageGeneration,
  registerStraviaWebSearch,
} from '../src/connect_client_apply/omp-tools.js';

// Exercise the same extension tool boundary as omp, including the call's signal and cwd.
async function gateway(t, options, handle) {
  const calls = [];
  const server = createServer(async (req, res) => {
    const request = new Request(`http://localhost${req.url}`, {
      method: req.method, headers: req.headers, body: req, duplex: 'half',
    });
    calls.push(request);
    const { status = 200, body, headers } = await handle(request);
    res.writeHead(status, { 'content-type': 'application/json', ...headers });
    res.end(JSON.stringify(body));
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => server.close());
  const tools = new Map();
  const { imageModels = [], ...rest } = options;
  const pi = { registerTool: tool => tools.set(tool.name, tool) };
  const config = {
    host: `http://127.0.0.1:${server.address().port}/prefix`, apiKey: 'test-only', ...rest,
  };
  registerStraviaWebSearch(pi, config);
  registerStraviaImageGeneration(pi, config, imageModels);
  return { calls, tools };
}

test('web_search presents the report in order, with only the supplied evidence and limitations', async t => {
  const input = { query: 'count', allowed_domains: ['example.org'] };
  const requests = [];
  const { tools } = await gateway(t, { webSearch: true }, async request => {
    requests.push([new URL(request.url).pathname, request.headers.get('authorization'), await request.json()]);
    return { body: requests.length === 1 ? {
      answer: '42 [2]', sources: [{ id: 1, url: 'https://example.org/a', title: 'One' },
        { id: 2, url: 'https://example.org/b' }], limitations: ['No census'],
    } : { answer: '42', sources: [], limitations: [] } };
  });
  assert.equal(tools.has('generate_image'), false);
  const search = tools.get('web_search');
  const result = await search.execute('1', input);
  assert.deepEqual(requests, [['/prefix/v1/web/search', 'Bearer test-only', input]]);
  assert.match(result.content[0].text, /^42 \[2\][\s\S]*\[1\].*One.*https:\/\/example.org\/a>\n\[2\].*https:\/\/example.org\/b[\s\S]*No census/);
  assert.equal((await search.execute('2', { query: 'count' })).content[0].text, '42');
});

test('a cancelled call and an invalid report never produce an empty successful search', async t => {
  const { tools, calls } = await gateway(t, { webSearch: true }, () => ({
    body: { answer: 'incomplete', sources: [] },
  }));
  const search = tools.get('web_search');
  await assert.rejects(search.execute('cancelled', { query: 'count' }, AbortSignal.abort()), { name: 'AbortError' });
  assert.equal(calls.length, 0);
  await assert.rejects(search.execute('malformed', { query: 'count' }), /report/);
  assert.equal(calls.length, 1);
});

const png = new URL('./fixtures/media/transparent.png', import.meta.url);

async function workspace(t) {
  const root = await mkdtemp(join(tmpdir(), 'omp-image-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const cwd = join(root, 'workspace');
  await mkdir(cwd);
  return { cwd, root };
}

test('generate_image requires available catalog models and rejects missing or unlisted model IDs', async t => {
  const { tools: emptyTools } = await gateway(t, { imageGeneration: true, imageModels: [] }, () => ({ status: 500 }));
  assert.equal(emptyTools.has('generate_image'), false);

  const { tools, calls } = await gateway(
    t,
    { imageGeneration: true, imageModels: [{ id: 'img', name: 'Studio' }] },
    () => ({ status: 500 }),
  );
  const generate = tools.get('generate_image');
  assert.deepEqual(generate.parameters.properties.model.enum, ['img']);
  await assert.rejects(generate.execute('missing', { prompt: 'blue' }), /Choose an available Stravia image model ID/);
  await assert.rejects(
    generate.execute('unlisted', { model: 'other', prompt: 'blue' }),
    /Choose an available Stravia image model ID/,
  );
  assert.equal(calls.length, 0);
});

test('a bad reference aborts the whole edit before any upload, including path and symlink escapes', async t => {
  const { cwd, root } = await workspace(t);
  const { tools, calls } = await gateway(
    t,
    { imageGeneration: true, imageModels: [{ id: 'img', name: 'Studio' }] },
    () => ({ status: 500 }),
  );
  assert.equal(tools.has('web_search'), false);
  await copyFile(png, join(cwd, 'a.png'));
  await copyFile(png, join(root, 'private.png'));
  await symlink(root, join(cwd, 'link'), 'junction');
  await writeFile(join(cwd, 'secret.png'), 'not image data');
  await copyFile(png, join(cwd, 'large.png'));
  await truncate(join(cwd, 'large.png'), 32 * 1024 * 1024 + 1);
  for (const bad of ['../private.png', join(root, 'private.png'), 'link/private.png', 'secret.png', 'large.png']) {
    await assert.rejects(tools.get('generate_image').execute('edit', {
      model: 'img', prompt: 'edit', reference_images: ['a.png', bad],
    }, undefined, undefined, { cwd }), /reference/i);
  }
  assert.equal(calls.length, 0);
});

test('a failed local save is not a generation success or a reason to bill twice', async t => {
  const { root } = await workspace(t);
  const image = await readFile(png, 'base64');
  const { tools, calls } = await gateway(
    t,
    { imageGeneration: true, imageModels: [{ id: 'img', name: 'Studio' }] },
    () => ({ body: { data: [{ b64_json: image }] } }),
  );
  // node --test runs this file in its own process. Point only this call at a non-directory.
  const key = process.platform === 'win32' ? 'TEMP' : 'TMPDIR';
  const previous = process.env[key];
  const blocked = join(root, 'blocked');
  await writeFile(blocked, 'keep');
  process.env[key] = blocked;
  try {
    await assert.rejects(tools.get('generate_image').execute('save', { model: 'img', prompt: 'blue' }), /save/i);
  } finally {
    if (previous === undefined) delete process.env[key];
    else process.env[key] = previous;
  }
  assert.equal(await readFile(blocked, 'utf8'), 'keep');
  assert.equal(calls.length, 1);
});

test('redirects cannot forward the prompt, and error bodies cannot echo credentials', async t => {
  const { tools, calls } = await gateway(
    t,
    { imageGeneration: true, imageModels: [{ id: 'img', name: 'Studio' }] },
    request => {
      if (calls.length === 1) return { status: 307, headers: { location: '/other' } };
      return { status: 403, body: { error: { code: 'forbidden', message: request.headers.get('authorization') } } };
    },
  );
  const generate = tools.get('generate_image');
  await assert.rejects(generate.execute('1', { model: 'img', prompt: 'blue' }));
  assert.equal(calls.length, 1);
  await assert.rejects(generate.execute('2', { model: 'img', prompt: 'blue' }), error => {
    assert.match(error.message, /403.*forbidden/);
    assert.doesNotMatch(error.message, /test-only/);
    return true;
  });
  assert.equal(calls.length, 2);
});
