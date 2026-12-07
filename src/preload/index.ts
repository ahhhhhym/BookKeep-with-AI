/** 受限 preload：只向渲染层暴露 BookKeepApi。 */

import { contextBridge, ipcRenderer, webUtils } from 'electron';
import { createBookKeepApi, type BridgeTransport } from '../shared/bridge-client';

const electronTransport: BridgeTransport = {
  invoke: (channel, request) => ipcRenderer.invoke(channel, request),
  subscribe: (event, handler) => {
    const wrapped = (_event: unknown, payload: unknown) => handler(payload);
    ipcRenderer.on(event, wrapped);
    return () => { ipcRenderer.removeListener(event, wrapped); };
  },
  resolveDroppedFilePaths: files => files.map(file =>
    webUtils.getPathForFile(file as Parameters<typeof webUtils.getPathForFile>[0])),
};

const api = createBookKeepApi(electronTransport);
contextBridge.exposeInMainWorld('bookkeep', api);
