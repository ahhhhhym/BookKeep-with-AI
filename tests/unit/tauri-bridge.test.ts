import { afterEach, describe, expect, it, vi } from 'vitest';
import { getBridge, resetBridgeCache } from '../../src/renderer/lib/bridge';
import { reconcileRestore } from '../../src/renderer/lib/restore-status';
import {
  createTauriBookKeepApi,
  createTauriTransport,
  TAURI_BRIDGE_COMMAND,
  type TauriInternalsLike,
} from '../../src/renderer/lib/tauri-transport';
import { createBookKeepApi } from '../../src/shared/bridge-client';
import { CONTRACT_VERSION } from '../../src/shared/constants';
import { errorPayload } from '../../src/shared/errors';
import { IPC } from '../../src/shared/ipc';
import { isUuidV4 } from '../../src/shared/validation';

const validId = '12345678-1234-4234-8234-123456789abc';
const oldEpoch = '11111111-1111-4111-8111-111111111111';
const newEpoch = '22222222-2222-4222-8222-222222222222';
const intermediateEpoch = '33333333-3333-4333-8333-333333333333';
const restoredEpoch = '44444444-4444-4444-8444-444444444444';
const metadata = (requestId: unknown, dataEpoch: string | null) =>
  ({ requestId, contractVersion: CONTRACT_VERSION, dataEpoch, dataRevision: 7 });
const envelope = (dataEpoch: string | null, data: unknown = {}) => (requestId: unknown) =>
  ({ ...metadata(requestId, dataEpoch), ok: true, data });
const failure = (dataEpoch: string | null, code: 'STALE_EPOCH' | 'PAYLOAD_INVALID' | 'DB_BUSY') =>
  (requestId: unknown) => ({ ...metadata(requestId, dataEpoch), ok: false, error: errorPayload(code) });

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}

function runtime() {
  const callbacks = new Map<number, (raw: unknown) => void>();
  let callbackId = 10;
  const invoke = vi.fn<(cmd: string, args?: Record<string, unknown>) => Promise<unknown>>();
  invoke.mockResolvedValue(envelope(oldEpoch));
  const internals: TauriInternalsLike = {
    invoke: <T>(cmd: string, args?: Record<string, unknown>) => {
      const result = invoke(cmd, args);
      if (cmd !== TAURI_BRIDGE_COMMAND) return result as Promise<T>;
      const request = args!.request as Record<string, unknown>;
      return result.then(reply => typeof reply === 'function' ? reply(request.requestId) : reply) as Promise<T>;
    },
    transformCallback: vi.fn(callback => {
      callbacks.set(++callbackId, callback);
      return callbackId;
    }),
    unregisterCallback: vi.fn(id => { callbacks.delete(id); }),
  };
  const requests = () => invoke.mock.calls.filter(([cmd]) => cmd === TAURI_BRIDGE_COMMAND)
    .map(([, args]) => args!.request as Record<string, unknown>);
  return { api: createTauriBookKeepApi(internals), callbacks, internals, invoke, requests };
}

afterEach(() => {
  resetBridgeCache();
  vi.unstubAllGlobals();
});

describe('Tauri command transport', () => {
  it('encodes read and write requests and preserves response metadata', async () => {
    const { api, invoke, requests } = runtime();
    invoke.mockResolvedValueOnce(envelope(oldEpoch, { configured: true }));
    expect(await api.settings.readAi()).toEqual({ ok: true, data: { configured: true }, dataEpoch: oldEpoch, dataRevision: 7 });
    await api.ledger.ensureDefault();
    await api.ledger.ensureDefault({ mutationId: validId });
    const [read, generated, explicit] = requests();
    expect(invoke.mock.calls).toEqual([
      ['bookkeep_ipc', { channel: IPC.settingsReadAi, request: read }],
      ['bookkeep_ipc', { channel: IPC.ledgerEnsureDefault, request: generated }],
      ['bookkeep_ipc', { channel: IPC.ledgerEnsureDefault, request: explicit }],
    ]);
    expect(read).toEqual({ contractVersion: CONTRACT_VERSION, requestId: expect.any(String), dataEpoch: null, payload: {} });
    expect(generated).toEqual({ contractVersion: CONTRACT_VERSION, requestId: expect.any(String), dataEpoch: oldEpoch, payload: {}, mutationId: expect.any(String) });
    expect(explicit).toEqual({ ...generated, requestId: expect.any(String), mutationId: validId });
    expect(requests().every(request => isUuidV4(request.requestId))).toBe(true);
    expect(new Set(requests().map(request => request.requestId)).size).toBe(3);
    expect(isUuidV4(generated?.mutationId)).toBe(true);
    expect(Object.isFrozen(api)).toBe(true);
  });

  it('rejects invalid explicit mutation IDs before any cold-start request', async () => {
    const { api, invoke } = runtime();
    expect(await api.category.create({ name: '测试', iconKey: 'other' }, { mutationId: 'invalid' })).toMatchObject({
      ok: false, error: { code: 'PAYLOAD_INVALID', fieldErrors: [{ path: 'mutationId', code: 'EXPECTED_UUID_V4' }] },
    });
    expect(invoke).not.toHaveBeenCalled();
  });

  it('shares one in-flight bootstrap and keeps epoch state local to each client', async () => {
    const { api, internals, invoke, requests } = runtime();
    const bootstrap = deferred<unknown>();
    invoke.mockImplementationOnce(() => bootstrap.promise);
    const pending = [api.backup.list(), api.category.list(), api.image.select()];
    expect(invoke).toHaveBeenCalledExactlyOnceWith('bookkeep_ipc', { channel: IPC.settingsReadAi, request: expect.objectContaining({ dataEpoch: null }) });
    bootstrap.resolve(envelope(oldEpoch));
    expect((await Promise.all(pending)).every(reply => reply.ok)).toBe(true);
    await createTauriBookKeepApi(internals).settings.readAi();
    expect(requests().map(request => request.dataEpoch)).toEqual([null, oldEpoch, oldEpoch, oldEpoch, null]);
  });

  it('shares a failed cold read, stops dependent writes and retries only on a new operation', async () => {
    const { api, invoke, requests } = runtime();
    invoke.mockRejectedValueOnce(new Error('offline'));
    const pending = [
      api.settings.readAi(),
      api.category.list(),
      api.category.create({ name: '测试', iconKey: 'other' }, { mutationId: validId }),
    ];
    expect(invoke).toHaveBeenCalledTimes(1);
    for (const result of await Promise.all(pending)) {
      expect(result).toMatchObject({ ok: false, error: { code: 'INTERNAL_ERROR' } });
    }
    expect(invoke).toHaveBeenCalledTimes(1);
    expect((await api.category.list()).ok).toBe(true);
    expect(invoke.mock.calls.map(([, args]) => args?.channel)).toEqual([
      IPC.settingsReadAi, IPC.settingsReadAi, IPC.categoryList,
    ]);
    expect(requests().map(request => request.dataEpoch)).toEqual([null, null, oldEpoch]);
  });

  it('propagates a bootstrap error and retries after a success with no ledger epoch', async () => {
    const { api, invoke, requests } = runtime();
    invoke.mockResolvedValueOnce(failure(newEpoch, 'DB_BUSY')).mockResolvedValueOnce(envelope(null));
    expect(await api.category.list()).toMatchObject({ ok: false, error: { code: 'DB_BUSY', retryable: true } });
    expect(await api.category.list()).toMatchObject({ ok: false, error: { code: 'INTERNAL_ERROR' } });
    expect(invoke).toHaveBeenCalledTimes(2);
    expect((await api.category.list()).ok).toBe(true);
    expect(requests().map(request => request.dataEpoch)).toEqual([null, null, null, oldEpoch]);
  });

  it('accepts explicit null data and preserves a complete field error', async () => {
    const { api, invoke } = runtime();
    await api.settings.readAi();
    invoke.mockResolvedValueOnce(envelope(oldEpoch, null));
    expect(await api.windowLifecycle.ready({ ready: true })).toEqual({
      ok: true, data: null, dataEpoch: oldEpoch, dataRevision: 7,
    });
    const error = errorPayload('FIELD_INVALID', {
      fieldErrors: [{ path: 'name', code: 'EMPTY' }], details: { affectedIds: [validId] },
    });
    invoke.mockResolvedValueOnce((id: unknown) => ({ ...metadata(id, oldEpoch), ok: false, error }));
    expect(await api.category.list()).toEqual({ ok: false, error, dataEpoch: oldEpoch, dataRevision: 7 });
  });

  it.each([
    ['wrong request', { requestId: validId }],
    ['wrong contract', { contractVersion: 'bookkeep.v0' }],
    ['invalid epoch', { dataEpoch: 'bogus' }],
    ['null epoch on a ledger read', { dataEpoch: null }],
    ['negative revision', { dataRevision: -1 }],
    ['fractional revision', { dataRevision: 1.5 }],
    ['unsafe revision', { dataRevision: Number.MAX_SAFE_INTEGER + 1 }],
    ['missing revision', { dataRevision: undefined }],
    ['non-boolean discriminator', { ok: 1 }],
    ['undefined data', { data: undefined }],
    ['conflicting branches', { error: errorPayload('STALE_EPOCH') }],
  ] as const)('rejects %s without advancing the cached epoch', async (_, patch) => {
    const { api, invoke, requests } = runtime();
    await api.settings.readAi();
    invoke.mockResolvedValueOnce((id: unknown) => ({ ...envelope(newEpoch)(id), ...patch }));
    expect(await api.category.list()).toEqual({ ok: false, error: errorPayload('INTERNAL_ERROR') });
    await api.category.list();
    expect(requests().at(-1)?.dataEpoch).toBe(oldEpoch);
  });

  it('rejects malformed replies before bootstrap can release a dependent request', async () => {
    const { api, invoke } = runtime();
    const stale = errorPayload('STALE_EPOCH');
    const replies = [
      null, [], { ok: true, dataEpoch: 'bogus', requestId: 'wrong' },
      (id: string) => ({ ...metadata(id, newEpoch), ok: true }),
      (id: string) => ({ ...metadata(id, newEpoch), ok: false }),
      ...[
        null, { code: 'STALE_EPOCH' }, { ...stale, code: 'OTHER', message: 'OTHER' },
        { ...stale, message: 'raw text' }, { ...stale, fieldErrors: [{ path: 'name' }] },
        { ...stale, details: { unexpected: 'raw text' } }, { ...stale, retryable: 1 },
        { ...stale, retryAfterMs: -1 },
      ].map(error => (id: string) => ({ ...metadata(id, newEpoch), ok: false, error })),
    ];
    for (const reply of replies) {
      invoke.mockResolvedValueOnce(reply);
      expect(await api.backup.list()).toEqual({ ok: false, error: errorPayload('INTERNAL_ERROR') });
    }
    expect(invoke.mock.calls.map(([, args]) => args?.channel)).toEqual(replies.map(() => IPC.settingsReadAi));
    expect((await api.backup.list()).ok).toBe(true);
  });

  it.each(['watch', 'presentation', 'present', 'consume'] as const)('fences observe-only %s and reconciles restoration using read-only status', async method => {
    const { api, invoke, requests } = runtime();
    await api.settings.readAi();
    invoke.mockResolvedValueOnce(envelope(intermediateEpoch));
    const observation = method === 'present' ? api.achievement.present({ noticeIds: [validId] })
      : method === 'consume' ? api.achievement.consume({ noticeId: validId, state: 'closed' }) : api.achievement[method]();
    expect(await observation).toMatchObject({ ok: false, error: { code: 'STALE_EPOCH' }, dataEpoch: oldEpoch });

    const status = { status: 'committed', result: { newDataEpoch: restoredEpoch } };
    invoke.mockResolvedValueOnce(failure(restoredEpoch, 'STALE_EPOCH')).mockResolvedValueOnce(envelope(restoredEpoch, status));
    expect(await reconcileRestore(api, validId)).toEqual(status);
    expect(invoke.mock.calls.slice(-2).map(([, args]) => args?.channel)).toEqual([IPC.maintenanceStatus, IPC.maintenanceStatus]);
    expect(requests().slice(-2)).toEqual([oldEpoch, restoredEpoch].map(dataEpoch => ({
      contractVersion: CONTRACT_VERSION, requestId: expect.any(String), dataEpoch, payload: { restoreId: validId },
    })));

    invoke.mockResolvedValueOnce(failure(restoredEpoch, 'STALE_EPOCH'));
    await api.ledger.ensureDefault({ dataEpoch: oldEpoch, mutationId: validId });
    expect(requests().at(-1)).toMatchObject({ dataEpoch: oldEpoch, mutationId: validId });
  });

  it.each([true, false])('discards a late old envelope (ok=%s) and retains the latest epoch', async ok => {
    const { api, invoke, requests } = runtime();
    await api.settings.readAi();
    const delayed = deferred<unknown>();
    invoke.mockImplementationOnce(() => delayed.promise).mockResolvedValue(envelope(newEpoch));
    const pending = api.backup.list();
    await api.settings.readAi();
    delayed.resolve(ok ? envelope(oldEpoch, { obsolete: true }) : failure(oldEpoch, 'PAYLOAD_INVALID'));
    expect(await pending).toEqual({
      ok: false, dataEpoch: newEpoch,
      error: { code: 'STALE_EPOCH', message: 'STALE_EPOCH', fieldErrors: [], details: {}, retryable: false, retryAfterMs: null },
    });
    await api.backup.list();
    expect(requests().at(-1)?.dataEpoch).toBe(newEpoch);
  });

  it('sanitizes transport failures and rejects empty epochs', async () => {
    const { api, invoke, requests } = runtime();
    invoke.mockRejectedValueOnce(new Error('private transport details'));
    expect(await api.settings.readAi()).toEqual({
      ok: false, error: { code: 'INTERNAL_ERROR', message: 'INTERNAL_ERROR', fieldErrors: [], details: {}, retryable: false, retryAfterMs: null },
    });
    invoke.mockResolvedValueOnce(envelope(''));
    expect(await api.settings.readAi()).toMatchObject({ ok: false, error: { code: 'INTERNAL_ERROR' } });
    await api.settings.readAi();
    expect(requests().map(request => request.dataEpoch)).toEqual([null, null, null]);
  });
});

describe('Tauri lifecycle events', () => {
  it('forwards native drag events and consumes registered drop handles once', async () => {
    const { api, invoke, callbacks } = runtime();
    const listener = vi.fn();
    invoke.mockResolvedValueOnce(101).mockResolvedValueOnce(102).mockResolvedValueOnce(103);
    const stop = api.image.onNativeDrop?.(listener);
    const names = ['tauri://drag-enter', 'tauri://drag-leave', 'tauri://drag-drop'];
    expect(invoke.mock.calls.map(([, args]) => args?.event)).toEqual(names);
    await Promise.resolve();
    callbacks.get(11)!({ payload: {} });
    callbacks.get(12)!({ payload: null });
    callbacks.get(13)!({ payload: { paths: [''] } });
    expect(listener.mock.calls).toEqual([[{ kind: 'enter' }], [{ kind: 'leave' }]]);
    const paths = ['C:/trusted.jpg'];
    callbacks.get(13)!({ payload: { paths } });
    const { kind, files } = listener.mock.calls[2]![0];
    expect({ kind, files }).toEqual({ kind: 'drop', files: [{}] });
    invoke.mockClear();
    for (const invalid of [[{ path: paths[0] }], paths, [files[0], files[0]], [files[0], {}]]) {
      expect(await api.image.drop(invalid)).toMatchObject({ ok: false, error: { code: 'PAYLOAD_INVALID' } });
    }
    expect(invoke).not.toHaveBeenCalled();
    expect((await api.image.drop(files)).ok).toBe(true);
    expect(invoke).toHaveBeenLastCalledWith(TAURI_BRIDGE_COMMAND, {
      channel: IPC.imageDrop, request: expect.objectContaining({ dataEpoch: oldEpoch, payload: { paths } }),
    });
    invoke.mockClear();
    expect(await api.image.drop(files)).toMatchObject({ ok: false, error: { code: 'PAYLOAD_INVALID' } });
    expect(invoke).not.toHaveBeenCalled();
    stop?.();
    expect(invoke.mock.calls).toEqual(names.map((event, index) => ['plugin:event|unlisten', { event, eventId: 101 + index }]));
  });

  it('unwraps events, verifies close epochs and filters malformed or stale events', async () => {
    const { api, invoke, callbacks } = runtime();
    await api.settings.readAi();
    invoke.mockResolvedValueOnce(101).mockResolvedValueOnce(102).mockResolvedValueOnce(103);
    const requested = vi.fn(), cancelled = vi.fn(), resumed = vi.fn();
    const stops = [api.windowLifecycle.onCloseRequested(requested), api.windowLifecycle.onCloseCancelled(cancelled), api.windowLifecycle.onRuntimeResumed(resumed)];
    const events = ['window/closeRequested', 'window/closeCancelled', 'window/runtimeResumed'];
    for (const [index, event] of events.entries()) {
      expect(invoke).toHaveBeenCalledWith('plugin:event|listen', { event, target: { kind: 'Any' }, handler: 11 + index });
    }
    const emitClose = (payload: unknown) => callbacks.get(11)!({ event: events[0], id: 101, payload });
    for (const payload of [null, 'bad', { requestId: 'bad', dataEpoch: newEpoch }, { requestId: validId, dataEpoch: 7 }]) emitClose(payload);
    expect(invoke).toHaveBeenCalledTimes(4);
    const current = { requestId: validId, dataEpoch: newEpoch };
    invoke.mockResolvedValue(envelope(newEpoch));
    emitClose(current);
    expect(requested).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(requested).toHaveBeenCalledExactlyOnceWith(current));
    emitClose({ ...current, dataEpoch: oldEpoch });
    await Promise.resolve();
    await Promise.resolve();
    expect(requested).toHaveBeenCalledTimes(1);
    expect(invoke.mock.calls.slice(-2).map(([, args]) => args?.channel)).toEqual([IPC.settingsReadAi, IPC.settingsReadAi]);

    const cancel = callbacks.get(12)!;
    cancel({ requestId: validId, dataEpoch: oldEpoch });
    cancel({ requestId: 'bad', dataEpoch: newEpoch });
    cancel({ requestId: null, dataEpoch: null });
    cancel({ requestId: null, dataEpoch: newEpoch });
    expect(cancelled).toHaveBeenCalledExactlyOnceWith({ requestId: null, dataEpoch: newEpoch });
    callbacks.get(13)!(undefined);
    expect(resumed).toHaveBeenCalledExactlyOnceWith();

    for (const stop of stops) { stop(); stop(); }
    expect(invoke.mock.calls.filter(([cmd]) => cmd === 'plugin:event|unlisten')).toEqual(events.map((event, index) => [
      'plugin:event|unlisten', { event, eventId: 101 + index },
    ]));
    expect(callbacks.size).toBe(0);
  });

  it('unlistens exactly once if registration completes after disposal', async () => {
    const { api, internals, invoke, callbacks } = runtime();
    const registration = deferred<number>();
    invoke.mockImplementationOnce(() => registration.promise);
    const listener = vi.fn();
    const stop = api.windowLifecycle.onRuntimeResumed(listener);
    const queuedCallback = callbacks.get(11)!;
    stop();
    stop();
    queuedCallback(null);
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(internals.unregisterCallback).toHaveBeenCalledExactlyOnceWith(11);
    registration.resolve(201);
    await registration.promise;
    stop();
    queuedCallback(null);
    expect(listener).not.toHaveBeenCalled();
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(invoke).toHaveBeenLastCalledWith('plugin:event|unlisten', { event: 'window/runtimeResumed', eventId: 201 });
  });

  it('suppresses an already-started close verification callback after teardown', async () => {
    const { api, invoke, callbacks } = runtime();
    await api.settings.readAi();
    invoke.mockResolvedValueOnce(301);
    const verification = deferred<unknown>();
    invoke.mockImplementationOnce(() => verification.promise);
    const listener = vi.fn();
    const stop = api.windowLifecycle.onCloseRequested(listener);
    callbacks.get(11)!({ requestId: validId, dataEpoch: newEpoch });
    stop();
    verification.resolve(envelope(newEpoch));
    await verification.promise;
    await Promise.resolve();
    expect(listener).not.toHaveBeenCalled();
  });

  it('frees the callback on a failed registration and supports missing event primitives', async () => {
    const { api, internals, invoke, callbacks } = runtime();
    invoke.mockImplementationOnce(() => { throw new Error('runtime shut down'); });
    const stop = api.windowLifecycle.onRuntimeResumed(vi.fn());
    stop();
    expect(callbacks.size).toBe(0);
    expect(internals.unregisterCallback).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledTimes(1);

    const withoutEvents = createTauriTransport({ invoke: internals.invoke });
    const noop = withoutEvents.subscribe('window.runtimeResumed', vi.fn());
    noop();
    noop();
    expect(invoke).toHaveBeenCalledTimes(1);
  });
});

it('uses a cached Tauri API and handles browsers without the desktop runtime', () => {
  const first = runtime();
  const second = runtime();
  const browser: { __TAURI_INTERNALS__?: unknown } = {};
  vi.stubGlobal('window', undefined);
  expect(getBridge()).toBeNull();
  vi.stubGlobal('window', browser);
  expect(getBridge()).toBeNull();
  browser.__TAURI_INTERNALS__ = { invoke: null };
  expect(getBridge()).toBeNull();
  browser.__TAURI_INTERNALS__ = first.internals;
  const cached = getBridge();
  expect(cached).not.toBeNull();
  expect(getBridge()).toBe(cached);
  browser.__TAURI_INTERNALS__ = second.internals;
  const replaced = getBridge();
  expect(replaced).not.toBeNull();
  expect(replaced).not.toBe(cached);
  resetBridgeCache();
  expect(getBridge()).not.toBe(replaced);
});

describe('image drop path boundary', () => {
  it('rejects out-of-range batches and untrusted Tauri paths before any IPC', async () => {
    const { api, invoke } = runtime();
    for (const files of [[], Array.from({ length: 21 }, () => ({}))]) {
      expect(await api.image.drop(files)).toMatchObject({ ok: false, error: { code: 'BATCH_LIMIT' } });
    }
    for (const file of [{ path: 'C:/private.jpg' }, 'C:/private.jpg']) {
      expect(await api.image.drop([file])).toMatchObject({ ok: false, error: { code: 'PAYLOAD_INVALID' } });
    }
    expect(invoke).not.toHaveBeenCalled();
  });

  it('accepts complete asynchronous trusted paths and rejects invalid resolver results', async () => {
    const invoke = vi.fn(async (_channel: string, request: Record<string, unknown>) =>
      envelope(oldEpoch)(request.requestId));
    const resolveDroppedFilePaths = vi.fn<(files: readonly unknown[]) => Promise<readonly string[]>>();
    const api = createBookKeepApi({ invoke, subscribe: () => () => {}, resolveDroppedFilePaths });
    for (const paths of [[], [''], new Array<string>(1)]) {
      resolveDroppedFilePaths.mockResolvedValueOnce(paths);
      expect(await api.image.drop([{}])).toMatchObject({ ok: false, error: { code: 'PAYLOAD_INVALID' } });
    }
    resolveDroppedFilePaths.mockRejectedValueOnce(new Error('private path details'));
    expect(await api.image.drop([{}])).toMatchObject({ ok: false, error: { code: 'PAYLOAD_INVALID', message: 'PAYLOAD_INVALID' } });
    expect(invoke).not.toHaveBeenCalled();
    const paths = ['C:/trusted.jpg'];
    resolveDroppedFilePaths.mockResolvedValueOnce(paths);
    expect((await api.image.drop([{}])).ok).toBe(true);
    expect(invoke).toHaveBeenLastCalledWith(IPC.imageDrop, expect.objectContaining({ dataEpoch: oldEpoch, payload: { paths } }));
  });
});
