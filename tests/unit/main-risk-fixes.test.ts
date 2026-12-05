import { EventEmitter } from 'node:events';
import { openSqlite, type SqliteDb } from '../../src/main/db/sqlite';
import { mkdirSync, readFileSync, renameSync, rmdirSync } from 'node:fs';
import path from 'node:path';
import type { BrowserWindow } from 'electron';
import { afterEach, expect, it, vi } from 'vitest';
import { AppError } from '../../src/shared/errors';
import { CHANNEL_SPECS } from '../../src/shared/ipc';
import { registerIpcHandlers, type HandlerDependencies } from '../../src/main/ipc/handlers';
import type { IpcRouter } from '../../src/main/ipc/registry';
import { ImageService } from '../../src/main/services/image-service';
import type { LedgerStore } from '../../src/main/services/ledger-store';
import { RecognitionService } from '../../src/main/services/recognition-service';
import type { SecretStore } from '../../src/main/services/settings/ai-settings';
import { cleanupLayout, createTestLayout } from './db/helpers';
import { EPOCH, LEDGER, harness } from '../fixtures/s13';

vi.mock('electron', () => ({
  BrowserWindow: vi.fn(),
  nativeTheme: { shouldUseDarkColors: false },
  clipboard: {},
  session: {},
}));
vi.mock('../../src/main/appearance', () => ({
  initializeAppearance: vi.fn(), followWindowAppearance: vi.fn(), titlebarPalette: vi.fn(),
}));

afterEach(() => { vi.restoreAllMocks(); vi.useRealTimers(); });

it.each([true, false])('H1 skips SQLite entirely in recovery, import_job exists=%s', (tableExists) => {
  const db = openSqlite(':memory:', { configure: false });
  try {
    if (tableExists) db.exec("CREATE TABLE import_job (id, ledger_id, status); INSERT INTO import_job VALUES (1,'ledger','queued'),(2,'ledger','processing')");
    const withImports = vi.fn((write: boolean, fn: (ctx: { db: SqliteDb; ledgerId: string }) => unknown) => {
      if (write) throw new AppError('RECOVERY_REQUIRED');
      return fn({ db, ledgerId: 'ledger' });
    });
    const store = { currentEpoch: 'epoch', snapshot: () => ({ recoveryRequired: true }), withImports,
      assertWritable: () => { throw new AppError('RECOVERY_REQUIRED'); } } as unknown as LedgerStore;
    expect(() => new RecognitionService(store, {} as ImageService, {} as SecretStore)).not.toThrow();
    expect(withImports).not.toHaveBeenCalled();
  } finally { db.close(); }
});

it('H1 tolerates a writable store with a missing import_job table', () => {
  const db = openSqlite(':memory:', { configure: false });
  try {
    const store = { currentEpoch: 'epoch', snapshot: () => ({ recoveryRequired: false }),
      withImports: (_write: boolean, fn: (ctx: { db: SqliteDb; ledgerId: string }) => unknown) =>
        fn({ db, ledgerId: 'ledger' }) } as unknown as LedgerStore;
    expect(() => new RecognitionService(store, {} as ImageService, {} as SecretStore)).not.toThrow();
  } finally { db.close(); }
});

function bindHandlers(deps: Partial<HandlerDependencies>) {
  const callbacks = new Map<string, (request?: unknown) => unknown>();
  const router = { handle: vi.fn((spec, callback) => callbacks.set(spec.channel, callback)) } as unknown as IpcRouter;
  registerIpcHandlers(router, deps as HandlerDependencies);
  return callbacks;
}

it('M2 returns a replayed committed restore even if reconciliation throws', () => {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const committed = { newDataEpoch: 'new', ledgerId: 'ledger', replayed: true };
  const onRestored = vi.fn(() => { throw new Error('private path'); });
  const callbacks = bindHandlers({ store: { restoreBackup: () => committed } as unknown as LedgerStore, onRestored });
  expect(callbacks.get(CHANNEL_SPECS.backupRestore.channel)!({ payload: { mode: 'commit' }, mutationId: 'id' })).toBe(committed);
  expect(onRestored).toHaveBeenCalledOnce();
  expect(console.warn).toHaveBeenCalledWith('[bookkeep] post-restore reconciliation failed');
});

it('M3 retries persistence of the same epoch after a failed atomic write', () => {
  const layout = createTestLayout();
  try {
    let epoch = EPOCH;
    const { service } = harness(layout.root, { epoch: () => epoch });
    const state = path.join(layout.root, 'datasets', LEDGER, 'state.json');
    const previous = state + '.previous';
    renameSync(state, previous);
    mkdirSync(state);
    epoch = 'next-epoch';
    expect(() => service.resetEpoch()).toThrow();
    expect(JSON.parse(readFileSync(previous, 'utf8')).epoch).toBe(EPOCH);
    rmdirSync(state);
    service.resetEpoch();
    expect(JSON.parse(readFileSync(state, 'utf8')).epoch).toBe(epoch);
  } finally { cleanupLayout(layout); }
});

it.each(['currentEpoch', 'currentLedgerId'] as const)('M4 refuses an image dialog result after %s changes', async (field) => {
  const generation = { currentEpoch: 'epoch', currentLedgerId: 'ledger' };
  let finish!: (files: string[]) => void;
  const images = { select: vi.fn() };
  const callbacks = bindHandlers({ store: generation as LedgerStore, images: images as unknown as ImageService,
    selectImages: () => new Promise(resolve => { finish = resolve; }) });
  const result = callbacks.get(CHANNEL_SPECS.imageSelect.channel)!();
  generation[field] = 'changed';
  finish(['receipt.png']);
  await expect(result).rejects.toMatchObject({ code: 'STALE_EPOCH' });
  expect(images.select).not.toHaveBeenCalled();
});

it('M4 checks expected epoch before touching staging state', () => {
  const withImports = vi.fn(() => { throw new Error('stage directory touched'); });
  const store = { currentEpoch: 'new', snapshot: () => ({ recoveryRequired: true }), withImports } as unknown as LedgerStore;
  const images = new ImageService(store, () => 1);
  expect(() => images.select(['receipt.png'], 'selection', 'old')).toThrow(expect.objectContaining({ code: 'STALE_EPOCH' }));
  expect(withImports).not.toHaveBeenCalled();
});

it.each(['did-finish-load', 'did-fail-load', 'closed', 'timeout'] as const)('M5 cleans load listeners and timer on %s', async (event) => {
  vi.useFakeTimers();
  const { waitForRenderer } = await import('../../src/main/window');
  const contents = new EventEmitter();
  const window = Object.assign(new EventEmitter(), { webContents: contents, isDestroyed: () => false });
  const loaded = waitForRenderer(window as unknown as BrowserWindow, 100);
  if (event === 'timeout') await vi.advanceTimersByTimeAsync(100);
  else if (event === 'closed') window.emit(event);
  else contents.emit(event, {}, -1, '', '', true);
  await expect(loaded).resolves.toBe(event === 'did-finish-load');
  expect(contents.eventNames()).toEqual([]);
  expect(window.eventNames()).toEqual([]);
  expect(vi.getTimerCount()).toBe(0);
});


it('M2/M3 retry only unfinished steps and expose the replacement dataset to existing IPC handlers', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const { createPostRestoreReconciler } = await import('../../src/main/services/post-restore');
  const generation = { currentEpoch: 'initial', currentLedgerId: 'old-ledger' };
  const store = generation as LedgerStore;
  const oldDataset = { boundLedgerId: 'old-ledger', shutdown: vi.fn(() => { throw new Error('old dataset path'); }) };
  const newDataset = { boundLedgerId: 'new-ledger', shutdown: vi.fn(), resetEpoch: vi.fn(), read: vi.fn(() => 'new result') };
  let dataset: typeof oldDataset | typeof newDataset | null = oldDataset;
  const oldRecognition = { shutdown: vi.fn(() => { throw new Error('old recognition path'); }) };
  const newRecognition = { shutdown: vi.fn() };
  let recognition: { shutdown(): void } | null = oldRecognition;
  const resetClose = vi.fn();
  const notifyCloseCancelled = vi.fn().mockImplementationOnce(() => { throw new Error('window send failed'); });
  const resetImages = vi.fn();
  const createRecognition = vi.fn(() => newRecognition).mockImplementationOnce(() => { throw new Error('recognition unavailable'); });
  const createDataset = vi.fn(() => newDataset).mockImplementationOnce(() => { throw new Error('dataset unavailable'); });
  const reconcile = createPostRestoreReconciler({
    store, resetClose, notifyCloseCancelled, resetImages, resetMaintenance: () => {},
    get recognition() { return recognition; }, set recognition(value) { recognition = value; }, createRecognition,
    get dataset() { return dataset as typeof newDataset | null; }, set dataset(value) { dataset = value; }, createDataset,
  });
  reconcile();
  expect(recognition).toBe(oldRecognition);
  expect(resetImages).not.toHaveBeenCalled();
  expect(createRecognition).not.toHaveBeenCalled();
  generation.currentEpoch = 'restored';
  generation.currentLedgerId = 'new-ledger';
  const callbacks = bindHandlers({ store, get dataset() { return dataset as unknown as HandlerDependencies['dataset']; } });
  const read = callbacks.get(CHANNEL_SPECS.datasetRead.channel)!;
  expect(() => reconcile()).not.toThrow();
  expect(recognition).toBeNull();
  expect(() => read({ payload: {} })).toThrow(expect.objectContaining({ code: 'RECOVERY_REQUIRED' }));
  reconcile();
  reconcile();
  expect(recognition).toBe(newRecognition);
  expect(read({ payload: {} })).toBe('new result');
  expect(oldRecognition.shutdown).toHaveBeenCalledOnce();
  expect(oldDataset.shutdown).toHaveBeenCalledOnce();
  expect(resetImages).toHaveBeenCalledOnce();
  expect(resetClose).toHaveBeenCalledOnce();
  expect(notifyCloseCancelled).toHaveBeenCalledTimes(2);
  expect(createRecognition).toHaveBeenCalledTimes(2);
  expect(createDataset).toHaveBeenCalledTimes(2);
});

it('M5 handles loadURL rejection even when Electron emits no failure event', async () => {
  const { waitForRenderer } = await import('../../src/main/window');
  const contents = new EventEmitter();
  const window = Object.assign(new EventEmitter(), { webContents: contents, isDestroyed: () => false });
  await expect(waitForRenderer(window as unknown as BrowserWindow, 100, () => Promise.reject(new Error('loadURL')))).resolves.toBe(false);
  expect(contents.eventNames()).toEqual([]);
  expect(window.eventNames()).toEqual([]);
});
