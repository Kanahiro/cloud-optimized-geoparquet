import { byteLengthFromUrl } from '../vendor/hyparquet/src/index.js';

import { abortReason, throwIfAborted } from './abort.js';
import type { AsyncBufferLike } from './coalescing-buffer.js';

export interface HttpBufferOptions {
  fetch?: typeof fetch;
  byteLength?: number;
  requestInit?: Omit<RequestInit, 'cache' | 'signal'>;
  signal?: AbortSignal;
}

/** The file at the URL is no longer the one this buffer was opened on. */
export class FileChangedError extends Error {
  override name = 'FileChangedError';
}

/** Bytes requested from the end of the file while its length is looked up. */
const TAIL_BYTES = 64 * 1024;

/** An HTTP AsyncBuffer and the size of the file tail it already holds. */
export type HttpBuffer = AsyncBufferLike & { tailByteLength: number };

/**
 * HTTP AsyncBuffer whose individual Range requests remain abortable.
 *
 * Opening asks for the file length and its last `TAIL_BYTES` at once, so a
 * Parquet footer that fits in the tail needs no further round trip.
 */
export async function abortableAsyncBufferFromUrl(
  url: string,
  options: HttpBufferOptions,
): Promise<HttpBuffer> {
  const fetchFn = options.fetch ?? globalThis.fetch;
  const requestInit: RequestInit = { ...options.requestInit, cache: 'no-store' };
  throwIfAborted(options.signal);

  // Retain a completed full response for origins that ignore Range. Never
  // share an in-flight full response because it belongs to one caller's signal.
  let wholeBuffer: ArrayBuffer | undefined;
  // First ETag and Last-Modified seen. Later responses are compared with
  // them instead of sending If-Match: a conditional request header needs CORS
  // preflight approval that existing hosts do not grant.
  const validators = new Map<string, string>();
  const get = async (range: string, signal?: AbortSignal, retry = true): Promise<ArrayBuffer> => {
    const headers = new Headers(requestInit.headers);
    headers.set('Range', range);
    const init = { ...requestInit, headers, signal };
    const response = await (retry ? fetchWithRetry(fetchFn, url, init, signal) : fetchFn(url, init));
    if (!response.ok || !response.body) throw new Error(`fetch failed ${response.status}`);
    if (response.status !== 200 && response.status !== 206) {
      throw new Error(`fetch received unexpected status code ${response.status}`);
    }
    for (const name of ['ETag', 'Last-Modified']) {
      // A cache may serve the same entity with a weak ETag, or omit a header.
      const value = response.headers.get(name)?.replace(/^W\//, '');
      if (value === undefined) continue;
      if (!validators.has(name)) validators.set(name, value);
      if (validators.get(name) !== value) {
        throw new FileChangedError(`${url} changed while it was being read; open it again`);
      }
    }
    const bytes = await response.arrayBuffer();
    if (response.status === 200) wholeBuffer = bytes;
    return bytes;
  };

  // Not every origin serves a suffix range; the absolute ranges below still
  // work there, so a failed tail is dropped at once instead of retried.
  const tailRequest = options.byteLength === undefined
    ? get(`bytes=-${TAIL_BYTES}`, options.signal, false).catch(error => {
      if (error instanceof FileChangedError) throw error;
      throwIfAborted(options.signal);
      return undefined;
    })
    : undefined;
  const [length, tailBytes] = await Promise.all([
    options.byteLength ?? byteLengthFromUrl(url, { ...requestInit, signal: options.signal }, fetchFn),
    tailRequest,
  ]);
  throwIfAborted(options.signal);
  const byteLength = wholeBuffer?.byteLength ?? length;
  const tail = wholeBuffer ? undefined : tailBytes;
  const tailStart = byteLength - (tail?.byteLength ?? 0);

  return {
    byteLength,
    tailByteLength: tail?.byteLength ?? 0,
    async slice(start: number, end = byteLength, signal?: AbortSignal): Promise<ArrayBuffer> {
      throwIfAborted(signal);
      if (start >= end) return new ArrayBuffer(0);
      if (wholeBuffer) return wholeBuffer.slice(start, end);
      if (tail && start >= tailStart) return tail.slice(start - tailStart, end - tailStart);
      const bytes = await get(`bytes=${start}-${end - 1}`, signal);
      return wholeBuffer ? bytes.slice(start, end) : bytes;
    },
  };
}

const RETRY_DELAYS_MS = [200, 800];
const RETRY_STATUSES = new Set([429, 502, 503, 504]);

/** Retry transient network errors and overload responses. A tile renderer
 * never re-requests a failed tile, so one dropped Range request would
 * otherwise leave a permanent hole. */
async function fetchWithRetry(
  fetchFn: typeof fetch,
  url: string,
  init: RequestInit,
  signal?: AbortSignal,
): Promise<Response> {
  for (let attempt = 0; ; attempt++) {
    let response: Response | undefined;
    try {
      response = await fetchFn(url, init);
    } catch (error) {
      throwIfAborted(signal);
      // fetch rejects with TypeError for network and CORS failures.
      if (!(error instanceof TypeError) || attempt >= RETRY_DELAYS_MS.length) throw error;
    }
    if (response && (!RETRY_STATUSES.has(response.status) || attempt >= RETRY_DELAYS_MS.length)) {
      return response;
    }
    await delay(RETRY_DELAYS_MS[attempt]!, signal);
  }
}

function delay(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const onAbort = (): void => {
      clearTimeout(timer);
      reject(abortReason(signal!));
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}
