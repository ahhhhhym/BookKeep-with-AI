import { describe, expect, it, vi } from 'vitest';
import { ipcMain, type IpcMainInvokeEvent } from 'electron';
import { createIpcRouter } from '../../src/main/ipc/registry';
import { evaluateSender, type SenderFacts } from '../../src/main/security/sender';
import { APP_ORIGIN, CONTRACT_VERSION } from '../../src/shared/constants';
import { AppError } from '../../src/shared/errors';
import { CHANNEL_SPECS } from '../../src/shared/ipc';

vi.mock('electron', () => ({ ipcMain: { handle: vi.fn() } }));

const BASE: SenderFacts = {
  frameUrl: `${APP_ORIGIN}/index.html`,
  parentFrameUrl: null,
  senderId: 7,
  expectedSenderId: 7,
  allowedOrigins: [APP_ORIGIN],
};

describe('IPC 发送方响应信封', () => {
  const dataEpoch = '9b2f8f6a-1c2d-4e3f-8a9b-0c1d2e3f4a5b';
  const requestId = '3f2504e0-4f89-41d3-9a0c-0305e82c3301';
  const raw = { contractVersion: CONTRACT_VERSION, requestId, dataEpoch, payload: {} };

  function setup(senderId: number) {
    const context = {
      expectedOrigins: BASE.allowedOrigins,
      getSenderWebContentsId: () => BASE.expectedSenderId,
      getDataEpoch: vi.fn(() => dataEpoch),
      getDataRevision: vi.fn(() => 42),
      onRejectedSender: vi.fn(),
    };
    const handler = vi.fn(() => ({ result: true }));
    const frame = { url: BASE.frameUrl, parent: null, processId: 1, routingId: 2 };
    const event = { senderFrame: frame, sender: { id: senderId, mainFrame: frame } } as IpcMainInvokeEvent;
    const registration = vi.mocked(ipcMain.handle);
    registration.mockClear();
    createIpcRouter(context).handle(CHANNEL_SPECS.settingsReadAi, handler);
    const invoke = registration.mock.calls[0]![1];
    return { context, handler, invoke: (request: unknown) => invoke(event, request) };
  }

  it('拒绝其他窗口时不读取账本代际', async () => {
    const { context, handler, invoke } = setup(8);
    expect(await invoke(raw)).toMatchObject({
      ok: false,
      requestId,
      dataEpoch: null,
      dataRevision: 0,
      error: { code: 'PERMISSION_DENIED', details: { reason: 'SENDER_NOT_MAIN_WINDOW' } },
    });
    expect(context.onRejectedSender).toHaveBeenCalledWith('SENDER_NOT_MAIN_WINDOW');
    expect(context.getDataEpoch).not.toHaveBeenCalled();
    expect(context.getDataRevision).not.toHaveBeenCalled();
    expect(handler).not.toHaveBeenCalled();
  });

  it('可信窗口的成功、请求校验错误和业务错误均携带当前账本代际', async () => {
    const { handler, invoke } = setup(BASE.senderId);
    expect(await invoke({ ...raw, payload: { unexpected: true } })).toMatchObject({
      ok: false, dataEpoch, dataRevision: 42, error: { code: 'PAYLOAD_INVALID' },
    });
    expect(handler).not.toHaveBeenCalled();
    expect(await invoke(raw)).toMatchObject({
      ok: true, dataEpoch, dataRevision: 42, data: { result: true },
    });
    handler.mockImplementationOnce(() => { throw new AppError('STORAGE_UNAVAILABLE'); });
    expect(await invoke(raw)).toMatchObject({
      ok: false, dataEpoch, dataRevision: 42, error: { code: 'STORAGE_UNAVAILABLE' },
    });
  });
});

describe('IPC 发送方校验', () => {
  it('接受主窗口顶层 frame', () => {
    expect(evaluateSender(BASE)).toEqual({ ok: true, origin: APP_ORIGIN });
  });

  it('拒绝其他窗口/其他 webContents', () => {
    expect(evaluateSender({ ...BASE, senderId: 8 })).toEqual({
      ok: false,
      reason: 'SENDER_NOT_MAIN_WINDOW',
    });
    expect(evaluateSender({ ...BASE, expectedSenderId: -1 })).toEqual({
      ok: false,
      reason: 'SENDER_NOT_MAIN_WINDOW',
    });
  });

  it('拒绝 iframe 等子 frame', () => {
    expect(evaluateSender({ ...BASE, parentFrameUrl: `${APP_ORIGIN}/index.html` })).toEqual({
      ok: false,
      reason: 'SENDER_IS_CHILD_FRAME',
    });
  });

  it('拒绝陌生来源、about:blank 与 data: 页面', () => {
    for (const url of ['https://evil.example/x', 'about:blank', 'data:text/html,<h1>x</h1>', 'file:///C:/x.html']) {
      expect(evaluateSender({ ...BASE, frameUrl: url })).toEqual({
        ok: false,
        reason: 'SENDER_ORIGIN_NOT_ALLOWED',
      });
    }
  });

  it('开发模式只允许 dev server 来源', () => {
    const devOrigin = 'http://127.0.0.1:5273';
    expect(
      evaluateSender({
        ...BASE,
        frameUrl: `${devOrigin}/`,
        allowedOrigins: [devOrigin],
      }),
    ).toEqual({ ok: true, origin: devOrigin });
    expect(
      evaluateSender({
        ...BASE,
        frameUrl: `${devOrigin}/`,
        allowedOrigins: [APP_ORIGIN],
      }).ok,
    ).toBe(false);
  });
});
