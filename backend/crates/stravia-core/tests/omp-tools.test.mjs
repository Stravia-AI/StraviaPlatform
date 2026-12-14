import assert from 'node:assert/strict';
import { once } from 'node:events';
import { copyFile, mkdir, mkdtemp, readFile, rm, symlink, truncate, unlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createServer } from 'node:http';
import test from 'node:test';

// 客户端加载器把每个导出都当成插件入口；只在测试模块中导出工具注册函数。
const source = await readFile(new URL('../src/connect_client_apply/omp-tools.js', import.meta.url), 'utf8');
const { registerStraviaImageGeneration, registerStraviaWebSearch } = await import(
  'data:text/javascript;charset=utf-8,' + encodeURIComponent(source + '\nexport { registerStraviaImageGeneration, registerStraviaWebSearch };')
);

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

test('generate_image forwards optional aspect_ratio, resolution, and background to generate and edit endpoints', async t => {
  const { cwd } = await workspace(t);
  await copyFile(png, join(cwd, 'ref.png'));
  const image = await readFile(png, 'base64');
  const seen = [];
  const { tools, calls } = await gateway(
    t,
    { imageGeneration: true, imageModels: [{ id: 'img', name: 'Studio' }] },
    async request => {
      const path = new URL(request.url).pathname;
      const contentType = request.headers.get('content-type') ?? '';
      if (contentType.includes('application/json')) {
        seen.push([path, await request.json()]);
      } else {
        const form = await request.formData();
        seen.push([
          path,
          Object.fromEntries(
            [...form.entries()].map(([k, v]) => [k, typeof v === 'string' ? v : `file:${v.name}:${v.type}`]),
          ),
        ]);
      }
      return { body: { data: [{ b64_json: image }] } };
    },
  );
  const generate = tools.get('generate_image');
  assert.deepEqual(generate.parameters.properties.aspect_ratio.enum, ['1:1', '2:3', '3:2', '3:4', '4:3', '9:16', '16:9']);
  assert.deepEqual(generate.parameters.properties.resolution.enum, ['1K', '2K', '4K']);
  assert.deepEqual(generate.parameters.properties.background.enum, ['auto', 'opaque', 'transparent']);

  await assert.rejects(generate.execute('bad-ratio', { model: 'img', prompt: 'x', aspect_ratio: '21:9' }), /aspect_ratio/);
  await assert.rejects(generate.execute('bad-res', { model: 'img', prompt: 'x', resolution: '8K' }), /resolution/);
  await assert.rejects(generate.execute('bad-bg', { model: 'img', prompt: 'x', background: 'clear' }), /background/);
  assert.equal(calls.length, 0);

  const genResult = await generate.execute('gen', {
    model: 'img', prompt: 'sticker', aspect_ratio: '2:3', resolution: '2K', background: 'transparent',
  });
  await unlink(genResult.details.imagePaths[0]);
  const editResult = await generate.execute('edit', {
    model: 'img', prompt: 'remove bg', aspect_ratio: '3:2', background: 'transparent', reference_images: ['ref.png'],
  }, undefined, undefined, { cwd });
  await unlink(editResult.details.imagePaths[0]);

  assert.deepEqual(seen, [
    ['/prefix/v1/images/generations', {
      model: 'img', prompt: 'sticker', n: 1, response_format: 'b64_json',
      aspect_ratio: '2:3', resolution: '2K', background: 'transparent',
    }],
    ['/prefix/v1/images/edits', {
      model: 'img', prompt: 'remove bg', n: '1', response_format: 'b64_json',
      aspect_ratio: '3:2', background: 'transparent', 'image[]': 'file:reference-1.png:image/png',
    }],
  ]);
});
