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
  return {
    invoke: (channel, request) => internals.invoke(TAURI_BRIDGE_COMMAND, { channel, request }),
    subscribe: (event, handler) => {
      if (typeof internals.transformCallback !== 'function') return () => {};

      // Tauri v2 的原生事件名不允许点号，斜杠映射仅用于 Tauri 传输。
      const eventName = event.replace('.', '/');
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
    },
    // M1-B 通过原生 tauri://drag-drop 接入受控路径。浏览器 File 无法提供可信路径。
  };
}

export function createTauriBookKeepApi(internals: TauriInternalsLike): BookKeepApi {
  return createBookKeepApi(createTauriTransport(internals));
}
