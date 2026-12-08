import type { BookKeepApi } from '../../shared/api';
import { createBookKeepApi, type BridgeTransport } from '../../shared/bridge-client';

export const TAURI_BRIDGE_COMMAND = 'bookkeep_ipc';

export interface TauriInternalsLike {
  readonly invoke: <T = unknown>(cmd: string, args?: Record<string, unknown>) => Promise<T>;
  readonly transformCallback?: (callback: (payload: unknown) => void, once?: boolean) => number;
  readonly unregisterCallback?: (id: number) => void;
}

export function isTauriRuntime(target?: unknown): target is { readonly __TAURI_INTERNALS__: TauriInternalsLike } {
  if (typeof target !== 'object' || target === null || !('__TAURI_INTERNALS__' in target)) return false;
  const internals = target.__TAURI_INTERNALS__;
  return typeof internals === 'object' && internals !== null && 'invoke' in internals && typeof internals.invoke === 'function';
}

function unwrapTauriEventPayload(raw: unknown): unknown {
  return typeof raw === 'object' && raw !== null && 'payload' in raw ? raw.payload : raw;
}

export function createTauriTransport(internals: TauriInternalsLike): BridgeTransport {
  const dropPaths = new WeakMap<object, string>();
  const listen = (eventName: string, handler: (payload: unknown) => void): (() => void) => {
      if (typeof internals.transformCallback !== 'function') return () => {};

      let disposed = false;
      let eventId: number | null = null;
      const callbackId = internals.transformCallback(raw => {
        if (!disposed) handler(unwrapTauriEventPayload(raw));
      });

      const unlisten = async (id: number): Promise<void> => {
        try {
          await internals.invoke('plugin:event|unlisten', { event: eventName, eventId: id });
        } catch {
          // WebView 可能已关闭。回调已在本地停用。
        }
      };

      const dispose = () => {
        if (disposed) return;
        disposed = true;
        if (eventId !== null) void unlisten(eventId);
        try {
          if (typeof internals.unregisterCallback === 'function') internals.unregisterCallback(callbackId);
        } catch {
          // 运行时清理失败时仍保持退订幂等。
        }
      };

      void (async () => {
        try {
          const id = await internals.invoke<number>('plugin:event|listen', { event: eventName, target: { kind: 'Any' }, handler: callbackId });
          if (typeof id !== 'number') dispose();
          else if (disposed) void unlisten(id);
          else eventId = id;
        } catch {
          dispose();
        }
      })();

      return dispose;
  };

  return {
    invoke: (channel, request) => internals.invoke(TAURI_BRIDGE_COMMAND, { channel, request }),
    subscribe: (event, handler) => listen(event.replace('.', '/'), handler),
    subscribeNativeDrop(listener) {
      const stopEnter = listen('tauri://drag-enter', () => listener({ kind: 'enter' }));
      const stopLeave = listen('tauri://drag-leave', () => listener({ kind: 'leave' }));
      const stopDrop = listen('tauri://drag-drop', payload => {
        if (typeof payload !== 'object' || payload === null || !('paths' in payload) || !Array.isArray(payload.paths)) return;
        const paths = Array.from(payload.paths);
        if (paths.length === 0 || paths.some(path => typeof path !== 'string' || !path.length)) return;
        const files = paths.map(path => {
          const handle = Object.freeze({});
          dropPaths.set(handle, path);
          return handle;
        });
        listener({ kind: 'drop', files: Object.freeze(files) });
      });
      return () => { stopEnter(); stopLeave(); stopDrop(); };
    },
    resolveDroppedFilePaths(files) {
      const handles = new Set<object>();
      const paths = Array.from(files, file => {
        if (typeof file !== 'object' || file === null || handles.has(file)) throw new TypeError('Invalid drop handle');
        const path = dropPaths.get(file);
        if (path === undefined) throw new TypeError('Invalid drop handle');
        handles.add(file);
        return path;
      });
      for (const handle of handles) dropPaths.delete(handle);
      return paths;
    },
  };
}

export function createTauriBookKeepApi(internals: TauriInternalsLike): BookKeepApi {
  return createBookKeepApi(createTauriTransport(internals));
}
