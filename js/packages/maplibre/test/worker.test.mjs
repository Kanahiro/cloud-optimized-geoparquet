import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { cogpUrl } from '../dist/index.js';
import { parseTileUrl } from '../dist/url.js';

test('a replaced file is reopened for the failing tile without evicting others', async () => {
  const fixture = await readFile(new URL('../../../../test-data/refinement.parquet', import.meta.url));
  const etags = { a: '"v1"', b: '"v1"' };
  const opens = { a: 0, b: 0 };
  const originalFetch = globalThis.fetch;
  const originalSelf = globalThis.self;
  const waiting = new Map();
  let receive;
  globalThis.self = {
    addEventListener(_type, listener) { receive = listener; },
    postMessage(response) { waiting.get(response.id)(response); },
  };
  globalThis.fetch = async (url, init) => {
    const name = new URL(url).pathname.slice(1);
    const headers = { ETag: etags[name], 'Content-Length': String(fixture.length) };
    if (init.method === 'HEAD') { opens[name]++; return new Response(null, { headers }); }
    const range = /^bytes=(\d+)-(\d+)$/.exec(new Headers(init.headers).get('Range'));
    // Refuse the suffix range: this small file would fit in the tail.
    if (!range) return new Response(null, { status: 416 });
    const body = fixture.subarray(Number(range[1]), Number(range[2]) + 1);
    return new Response(body, { status: 206, headers: { ETag: etags[name] } });
  };
  try {
    await import('../dist/worker.js');
    let id = 0;
    const call = request => new Promise(resolve => {
      waiting.set(++id, resolve);
      receive({ data: { ...request, id } });
    });
    const config = parseTileUrl(cogpUrl({
      a: { url: 'https://example.test/a' }, b: { url: 'https://example.test/b' },
    }).replace('{z}/{x}/{y}', '0/0/0')).config;
    await call({ type: 'inspect', url: 'https://example.test/a' });
    await call({ type: 'inspect', url: 'https://example.test/b' });
    assert.deepEqual(opens, { a: 1, b: 1 });

    etags.a = '"v2"';
    const tiles = await Promise.all([0, 1].map(x => call({ type: 'tile', config, z: 1, x, y: 0 })));
    assert.deepEqual(tiles.map(tile => tile.error), [undefined, undefined]);
    assert.deepEqual(opens, { a: 2, b: 1 });
  } finally {
    globalThis.fetch = originalFetch;
    globalThis.self = originalSelf;
  }
});
