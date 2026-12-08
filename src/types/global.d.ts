import type { TauriInternalsLike } from '../renderer/lib/tauri-transport';

declare global {
  interface Window {
    readonly __TAURI_INTERNALS__?: TauriInternalsLike;
  }
}

export {};
