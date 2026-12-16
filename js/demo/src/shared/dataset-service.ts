import type {
  ArrowResult,
  BudgetRequest,
  BudgetResult,
  OpenResult,
  ViewRequest,
  WorkerEnvelope,
  WorkerResponse,
} from './cogp-types';

export type { ArrowResult, BudgetResult, OpenResult } from './cogp-types';

const worker = new Worker(new URL('./cogp-worker.ts', import.meta.url), { type: 'module' });

let nextId = 0;
const pending = new Map<
  number,
  {
    resolve: (value: unknown) => void;
    reject: (error: Error) => void;
    cleanup: () => void;
  }
>();

worker.addEventListener('message', (e: MessageEvent<WorkerResponse>) => {
  const msg = e.data;
  const p = pending.get(msg.id);
  if (!p) return;
  pending.delete(msg.id);
  p.cleanup();
  if (msg.ok) p.resolve(msg.result);
  else {
    const error = new Error(msg.error);
    error.name = msg.name;
    p.reject(error);
  }
});

const rejectAll = (reason: Error) => {
  for (const [id, p] of pending) {
    pending.delete(id);
    p.cleanup();
    p.reject(reason);
  }
};
worker.addEventListener('error', (e) => {
  rejectAll(new Error(e.message || 'COGP worker failed'));
});
worker.addEventListener('messageerror', () => {
  rejectAll(new Error('COGP worker returned an unreadable message'));
});

function call<T>(payload: WorkerEnvelope['payload'], signal?: AbortSignal): Promise<T> {
  const id = ++nextId;
  return new Promise<T>((resolve, reject) => {
    if (signal?.aborted) {
      reject(new DOMException('COGP request aborted', 'AbortError'));
      return;
    }
    const onAbort = () => {
      if (!pending.delete(id)) return;
      worker.postMessage({ type: 'cancel', id });
      reject(new DOMException('COGP request aborted', 'AbortError'));
    };
    signal?.addEventListener('abort', onAbort, { once: true });
    pending.set(id, {
      resolve: resolve as (v: unknown) => void,
      reject,
      cleanup: () => signal?.removeEventListener('abort', onAbort),
    });
    const envelope: WorkerEnvelope = { id, payload };
    worker.postMessage(envelope);
  });
}

export function openDataset(url: string, signal?: AbortSignal): Promise<OpenResult> {
  return call<OpenResult>({ type: 'open', url }, signal);
}

/** Read the rows intersecting a view at the level for its resolution, as GeoArrow IPC. */
export function readArrow(request: ViewRequest, signal?: AbortSignal): Promise<ArrowResult> {
  return call<ArrowResult>({ type: 'readArrow', ...request }, signal);
}

/** Read every level within a bbox up to a row budget, as GeoArrow IPC. */
export function readBudget(request: BudgetRequest, signal?: AbortSignal): Promise<BudgetResult> {
  return call<BudgetResult>({ type: 'readBudget', ...request }, signal);
}
