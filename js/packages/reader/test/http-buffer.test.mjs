import assert from 'node:assert/strict';
import test from 'node:test';

import { abortableAsyncBufferFromUrl } from '../dist/http-buffer.js';

test('propagates a slice AbortSignal to the Range fetch', async () => {
  let receivedSignal;
  const fetch = async (_input, init) => {
    receivedSignal = init.signal;
    return new Promise((_resolve, reject) => {
      init.signal.addEventListener('abort', () => reject(init.signal.reason), { once: true });
    });
  };
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', {
    byteLength: 1024,
    fetch,
  });
  const controller = new AbortController();
  const read = file.slice(10, 20, controller.signal);

  assert.equal(receivedSignal, controller.signal);
  controller.abort();
  await assert.rejects(read, error => error.name === 'AbortError');
});

test('retries a transient network failure on a Range fetch', async () => {
  let calls = 0;
  const fetch = async () => {
    calls += 1;
    if (calls === 1) throw new TypeError('Failed to fetch');
    return new Response(new Uint8Array(10), { status: 206 });
  };
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', {
    byteLength: 1024,
    fetch,
  });
  const bytes = await file.slice(10, 20);
  assert.equal(bytes.byteLength, 10);
  assert.equal(calls, 2);
});

test('gives up after repeated overload responses', async () => {
  let calls = 0;
  const fetch = async () => {
    calls += 1;
    return new Response('busy', { status: 503 });
  };
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', {
    byteLength: 1024,
    fetch,
  });
  await assert.rejects(file.slice(10, 20), /fetch failed 503/);
  assert.equal(calls, 3);
});

test('does not retry after the caller aborts', async () => {
  let calls = 0;
  const controller = new AbortController();
  const fetch = async () => {
    calls += 1;
    controller.abort();
    throw new TypeError('Failed to fetch');
  };
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', {
    byteLength: 1024,
    fetch,
  });
  await assert.rejects(file.slice(10, 20, controller.signal), error => error.name === 'AbortError');
  assert.equal(calls, 1);
});

/** A 100 KiB origin that counts requests and can swap its ETag. */
function origin({ suffixRanges = true } = {}) {
  const bytes = Uint8Array.from({ length: 100 * 1024 }, (_, i) => i % 251);
  const state = { etag: '"v1"', ranges: [] };
  state.fetch = async (_input, init) => {
    if (init.method === 'HEAD') {
      return new Response(null, { headers: { 'Content-Length': String(bytes.length) } });
    }
    const range = new Headers(init.headers).get('Range');
    state.ranges.push(range);
    const suffix = /^bytes=-(\d+)$/.exec(range);
    if (suffix && !suffixRanges) return new Response(null, { status: 416 });
    const [start, end] = suffix
      ? [bytes.length - Number(suffix[1]), bytes.length]
      : (([, a, b]) => [Number(a), Number(b) + 1])(/^bytes=(\d+)-(\d+)$/.exec(range));
    return new Response(bytes.slice(start, end), { status: 206, headers: { ETag: state.etag } });
  };
  return { bytes, state };
}

test('open prefetches the file tail and serves it without further requests', async () => {
  const { bytes, state } = origin();
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', { fetch: state.fetch });
  assert.equal(file.byteLength, bytes.length);
  assert.equal(file.tailByteLength, 64 * 1024);
  assert.deepEqual(state.ranges, ['bytes=-65536']);

  const tail = new Uint8Array(await file.slice(bytes.length - 1000, bytes.length - 8));
  assert.deepEqual(tail, bytes.slice(bytes.length - 1000, bytes.length - 8));
  assert.deepEqual(state.ranges, ['bytes=-65536']);

  const head = new Uint8Array(await file.slice(10, 20));
  assert.deepEqual(head, bytes.slice(10, 20));
  assert.deepEqual(state.ranges, ['bytes=-65536', 'bytes=10-19']);
});

test('open works without a tail when the origin refuses suffix ranges', async () => {
  const { bytes, state } = origin({ suffixRanges: false });
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', { fetch: state.fetch });
  assert.equal(file.tailByteLength, 0);
  const tail = new Uint8Array(await file.slice(bytes.length - 8, bytes.length));
  assert.deepEqual(tail, bytes.slice(bytes.length - 8));
});

test('rejects a range from a file replaced after open', async () => {
  const { state } = origin();
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', { fetch: state.fetch });
  // A cache may weaken the ETag of the same entity.
  state.etag = 'W/"v1"';
  await file.slice(0, 10);
  state.etag = '"v2"';
  await assert.rejects(file.slice(10, 20), error => error.name === 'FileChangedError');
});

test('does not download a file whose origin answers the suffix range with 200', async () => {
  const bytes = new Uint8Array(100 * 1024).fill(7);
  let cancelled = false;
  const fetch = async (_input, init) => {
    const headers = { 'Content-Length': String(bytes.length) };
    if (init.method === 'HEAD') return new Response(null, { headers });
    const range = /^bytes=(\d+)-(\d+)$/.exec(new Headers(init.headers).get('Range'));
    if (range) return new Response(bytes.slice(Number(range[1]), Number(range[2]) + 1), { status: 206 });
    return new Response(new ReadableStream({ cancel() { cancelled = true; } }), { headers });
  };
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', { fetch });
  assert.ok(cancelled);
  assert.equal(file.tailByteLength, 0);
  assert.equal((await file.slice(bytes.length - 8, bytes.length)).byteLength, 8);
});

test('a concurrent full response does not cut a partial one again', async () => {
  const bytes = Uint8Array.from({ length: 1000 }, (_, i) => i % 251);
  let finishPartial;
  const fetch = async (_input, init) => {
    if (new Headers(init.headers).get('Range') === 'bytes=0-9') return new Response(bytes);
    const body = new ReadableStream({
      start(controller) {
        finishPartial = () => { controller.enqueue(bytes.slice(500, 510)); controller.close(); };
      },
    });
    return new Response(body, { status: 206 });
  };
  const file = await abortableAsyncBufferFromUrl('https://example.test/data.parquet', { byteLength: 1000, fetch });
  const partial = file.slice(500, 510);
  await file.slice(0, 10);
  finishPartial();
  assert.deepEqual(new Uint8Array(await partial), bytes.slice(500, 510));
});

/** Open a 100 KiB file whose HEAD and tail responses carry the given headers. */
function openWith(headHeaders, tailHeaders, tailBytes = 64 * 1024) {
  return abortableAsyncBufferFromUrl('https://example.test/data.parquet', {
    fetch: async (_input, init) => init.method === 'HEAD'
      ? new Response(null, { headers: { 'Content-Length': '102400', ...headHeaders } })
      : new Response(new Uint8Array(tailBytes), { status: 206, headers: tailHeaders }),
  });
}

test('open rejects a length and a tail from different files', async () => {
  const changed = error => error.name === 'FileChangedError';
  await assert.rejects(openWith({ ETag: '"v1"' }, { ETag: '"v2"' }), changed);
  await assert.rejects(openWith({}, { 'Content-Range': 'bytes 40000-105535/105536' }), changed);
});

test('open drops a partial response that is not the tail', async () => {
  assert.equal((await openWith({}, {}, 64 * 1024 + 1)).tailByteLength, 0);
  assert.equal((await openWith({}, { 'Content-Range': 'bytes 0-65535/102400' })).tailByteLength, 0);
  assert.equal((await openWith({}, { 'Content-Range': 'bytes 36864-102399/102400' })).tailByteLength, 64 * 1024);
});

test('Last-Modified is compared only without an ETag', async () => {
  const monday = 'Mon, 01 Jan 2024 00:00:00 GMT';
  const tuesday = 'Tue, 02 Jan 2024 00:00:00 GMT';
  await openWith({ ETag: '"v1"', 'Last-Modified': monday }, { ETag: '"v1"', 'Last-Modified': tuesday });
  await assert.rejects(
    openWith({ 'Last-Modified': monday }, { 'Last-Modified': tuesday }),
    error => error.name === 'FileChangedError',
  );
});
