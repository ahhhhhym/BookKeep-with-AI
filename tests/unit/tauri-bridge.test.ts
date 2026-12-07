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
import { IPC } from '../../src/shared/ipc';
import { isUuidV4 } from '../../src/shared/validation';

const validId = '12345678-1234-4234-8234-123456789abc';
const envelope = (dataEpoch: string, data: unknown = {}) => ({ ok: true, dataEpoch, dataRevision: 7, data });
const staleEnvelope = (dataEpoch: string) => ({ ...envelope(dataEpoch), ok: false, error: { code: 'STALE_EPOCH' } });

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}

function runtime() {
  const callbacks = new Map<number, (raw: unknown) => void>();
  let callbackId = 10;
  const invoke = vi.fn<(cmd: string, args?: Record<string, unknown>) => Promise<unknown>>();
  invoke.mockResolvedValue(envelope('old'));
  const internals: TauriInternalsLike = {
    invoke: <T>(cmd: string, args?: Record<string, unknown>) => invoke(cmd, args) as Promise<T>,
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
    invoke.mockResolvedValueOnce(envelope('old', { configured: true }));
    expect(await api.settings.readAi()).toEqual({ ok: true, data: { configured: true }, dataEpoch: 'old', dataRevision: 7 });
    await api.ledger.ensureDefault();
    await api.ledger.ensureDefault({ mutationId: validId });
    const [read, generated, explicit] = requests();
    expect(invoke.mock.calls).toEqual([
      ['bookkeep_ipc', { channel: IPC.settingsReadAi, request: read }],
      ['bookkeep_ipc', { channel: IPC.ledgerEnsureDefault, request: generated }],
      ['bookkeep_ipc', { channel: IPC.ledgerEnsureDefault, request: explicit }],
    ]);
    expect(read).toEqual({ contractVersion: CONTRACT_VERSION, requestId: expect.any(String), dataEpoch: null, payload: {} });
    expect(generated).toEqual({ contractVersion: CONTRACT_VERSION, requestId: expect.any(String), dataEpoch: 'old', payload: {}, mutationId: expect.any(String) });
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
    bootstrap.resolve(envelope('old'));
    expect((await Promise.all(pending)).every(reply => reply.ok)).toBe(true);
    await createTauriBookKeepApi(internals).settings.readAi();
    expect(requests().map(request => request.dataEpoch)).toEqual([null, 'old', 'old', 'old', null]);
  });

  it.each(['watch', 'presentation', 'present', 'consume'] as const)('fences observe-only %s and reconciles restoration using read-only status', async method => {
    const { api, invoke, requests } = runtime();
    await api.settings.readAi();
    invoke.mockResolvedValueOnce(envelope('intermediate'));
    const observation = method === 'present' ? api.achievement.present({ noticeIds: [validId] })
      : method === 'consume' ? api.achievement.consume({ noticeId: validId, state: 'closed' }) : api.achievement[method]();
    expect(await observation).toMatchObject({ ok: false, error: { code: 'STALE_EPOCH' }, dataEpoch: 'old' });

    const status = { status: 'committed', result: { newDataEpoch: 'restored' } };
    invoke.mockResolvedValueOnce(staleEnvelope('restored')).mockResolvedValueOnce(envelope('restored', status));
    expect(await reconcileRestore(api, validId)).toEqual(status);
    expect(invoke.mock.calls.slice(-2).map(([, args]) => args?.channel)).toEqual([IPC.maintenanceStatus, IPC.maintenanceStatus]);
    expect(requests().slice(-2)).toEqual(['old', 'restored'].map(dataEpoch => ({
      contractVersion: CONTRACT_VERSION, requestId: expect.any(String), dataEpoch, payload: { restoreId: validId },
    })));

    invoke.mockResolvedValueOnce(staleEnvelope('restored'));
    await api.ledger.ensureDefault({ dataEpoch: 'old', mutationId: validId });
    expect(requests().at(-1)).toMatchObject({ dataEpoch: 'old', mutationId: validId });
  });

  it.each([true, false])('discards a late old envelope (ok=%s) and retains the latest epoch', async ok => {
    const { api, invoke, requests } = runtime();
    await api.settings.readAi();
    const delayed = deferred<unknown>();
    invoke.mockImplementationOnce(() => delayed.promise).mockResolvedValue(envelope('new'));
    const pending = api.backup.list();
    await api.settings.readAi();
    delayed.resolve({ ...envelope('old', { obsolete: true }), ok, error: { code: 'PAYLOAD_INVALID' } });
    expect(await pending).toEqual({
      ok: false, dataEpoch: 'new',
      error: { code: 'STALE_EPOCH', message: 'STALE_EPOCH', fieldErrors: [], details: {}, retryable: false, retryAfterMs: null },
    });
    await api.backup.list();
    expect(requests().at(-1)?.dataEpoch).toBe('new');
  });

  it('sanitizes transport failures and ignores empty epochs', async () => {
    const { api, invoke, requests } = runtime();
    invoke.mockRejectedValueOnce(new Error('private transport details'));
    expect(await api.settings.readAi()).toEqual({
      ok: false, error: { code: 'INTERNAL_ERROR', message: 'INTERNAL_ERROR', fieldErrors: [], details: {}, retryable: false, retryAfterMs: null },
    });
    invoke.mockResolvedValueOnce(envelope(''));
    expect(await api.settings.readAi()).toMatchObject({ ok: false, error: { code: 'STALE_EPOCH' }, dataEpoch: null });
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
      channel: IPC.imageDrop, request: expect.objectContaining({ dataEpoch: 'old', payload: { paths } }),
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
    for (const payload of [null, 'bad', { requestId: 'bad', dataEpoch: 'new' }, { requestId: validId, dataEpoch: 7 }]) emitClose(payload);
    expect(invoke).toHaveBeenCalledTimes(4);
    const current = { requestId: validId, dataEpoch: 'new' };
    invoke.mockResolvedValue(envelope('new'));
    emitClose(current);
    expect(requested).not.toHaveBeenCalled();
    await vi.waitFor(() => expect(requested).toHaveBeenCalledExactlyOnceWith(current));
    emitClose({ ...current, dataEpoch: 'old' });
    await Promise.resolve();
    await Promise.resolve();
    expect(requested).toHaveBeenCalledTimes(1);
    expect(invoke.mock.calls.slice(-2).map(([, args]) => args?.channel)).toEqual([IPC.settingsReadAi, IPC.settingsReadAi]);

    const cancel = callbacks.get(12)!;
    cancel({ requestId: validId, dataEpoch: 'old' });
    cancel({ requestId: 'bad', dataEpoch: 'new' });
    cancel({ requestId: null, dataEpoch: null });
    cancel({ requestId: null, dataEpoch: 'new' });
    expect(cancelled).toHaveBeenCalledExactlyOnceWith({ requestId: null, dataEpoch: 'new' });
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
    callbacks.get(11)!({ requestId: validId, dataEpoch: 'new' });
    stop();
    verification.resolve(envelope('new'));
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

it('routes through a cached Tauri API with Electron priority and browser-safe fallback', () => {
  const first = runtime();
  const second = runtime();
  const browser: { bookkeep?: typeof first.api; __TAURI_INTERNALS__?: unknown } = {};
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
  browser.bookkeep = first.api;
  expect(getBridge()).toBe(first.api);
  delete browser.bookkeep;
  expect(getBridge()).toBe(replaced);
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
    const invoke = vi.fn().mockResolvedValue(envelope('old'));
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
    expect(invoke).toHaveBeenLastCalledWith(IPC.imageDrop, expect.objectContaining({ dataEpoch: 'old', payload: { paths } }));
  });
});
