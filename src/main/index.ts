/** 主进程入口：单实例、硬化、受限 IPC、账本存储启动、窗口与自检。 */

import { app, BrowserWindow, dialog, safeStorage, session, powerMonitor, shell } from 'electron';
import {randomUUID} from 'node:crypto';
import { CloseHandshake, type CloseRequest } from './services/window-close-guard';
import { createPostRestoreReconciler } from './services/post-restore';
import { APP_DISPLAY_NAME } from '../shared/constants';
import { AppError } from '../shared/errors';
import { capturePages } from './capture';
import { createIpcRouter } from './ipc/registry';
import { registerIpcHandlers } from './ipc/handlers';
import { resolveStorageLayout } from './paths';
import { registerAppScheme, serveRendererAssets } from './protocol';
import { runSelfTest, writeSelfTestReport } from './selftest';
import { ImageService } from './services/image-service';
import { RecognitionService } from './services/recognition-service';
import { LedgerStore } from './services/ledger-store';
import { SecretStore } from './services/settings/ai-settings';
import { ProbeService } from './services/providers/probe';
import { MaintenanceService } from './services/maintenance-service';
import { ReviewActivityService } from './services/review-activity';
import { createDatasetService } from './services/dataset/integration';
import type { DatasetService } from './services/dataset/store';
import path from 'node:path';
import { allowedRendererOrigins, attachNavigationGuards, resolveDevServerUrl } from './security/window-options';
import {
  createMainWindow,
  hardenSession,
  resolvePreloadPath,
  resolveRendererDir,
} from './window';

const SELF_TEST_FLAG = '--self-test';
const SELF_TEST_REPORT_PREFIX = '--self-test-report=';
const CAPTURE_UI_PREFIX = '--capture-ui=';

const selfTestMode = process.argv.includes(SELF_TEST_FLAG);
const reportArgument = process.argv.find((argument) => argument.startsWith(SELF_TEST_REPORT_PREFIX));
const reportPath = reportArgument ? reportArgument.slice(SELF_TEST_REPORT_PREFIX.length) : null;
const captureArgument = process.argv.find((argument) => argument.startsWith(CAPTURE_UI_PREFIX));
const captureDir = captureArgument ? captureArgument.slice(CAPTURE_UI_PREFIX.length) : null;

if (captureDir) {
  // 截图模式禁用硬件加速，避免无显示环境下 GPU 进程异常影响退出码。
  app.disableHardwareAcceleration();
}
const devServerUrl = resolveDevServerUrl(process.env.BOOKKEEP_DEV_SERVER_URL, app.isPackaged);
const allowedOrigins = allowedRendererOrigins(devServerUrl);
const storage = resolveStorageLayout(process.env);

let mainWindow: BrowserWindow | null = null;
let store: LedgerStore | null = null;
let secrets: SecretStore | null = null;
let dataset: DatasetService | null = null;
let rendererStartupFailed = false;

app.setAppUserModelId('ai.bookkeep.desktop');
if (storage.ok) {
  app.setPath('userData', storage.layout.shell);
}

registerAppScheme();

function hardenWebContents(contents: Electron.WebContents): void {
  attachNavigationGuards(contents, allowedOrigins);
}

function dialogParent(): BrowserWindow {
  if (!mainWindow || mainWindow.isDestroyed()) throw new AppError('STATE_CONFLICT');
  return mainWindow;
}

function startupErrorText(error: unknown): string {
  const code = error instanceof AppError ? error.code : 'INTERNAL_ERROR';
  switch (code) {
    case 'SCHEMA_TOO_NEW':
      return '账本数据库版本比当前应用新。请使用更新版本的应用，或先备份后从备份恢复；不会创建空账本覆盖现有数据。';
    case 'SCHEMA_UNSUPPORTED':
      return '账本数据库版本不受当前应用支持。请确认应用版本；现有数据未被修改。';
    case 'RECOVERY_REQUIRED':
      return '检测到需要恢复的账本状态（数据库指针/迁移/完整性）。业务写入已停止，请使用备份恢复；不会覆盖或重建账本。';
    case 'INTEGRITY_ERROR':
      return '账本数据库完整性检查失败。请先保留数据目录并从备份恢复，不要删除或重建账本。';
    case 'MIGRATION_FAILED':
      return '数据库迁移失败，旧数据未被覆盖。请从迁移前备份恢复后重试。';
    case 'BACKUP_FAILED':
      return '迁移前备份失败，因此没有执行数据库迁移。请检查磁盘空间/权限后重试。';
    case 'STORAGE_UNAVAILABLE':
      return '无法访问本地数据目录（%LOCALAPPDATA%\\BookKeepAI）。请检查系统环境后重试。';
    default:
      return '账本初始化失败，现有数据未被删除。请查看本地日志或从备份恢复。';
  }
}

function reportStartupFailure(error: unknown): void {
  const code = error instanceof AppError ? error.code : 'INTERNAL_ERROR';
  console.error(`[bookkeep] startup database failure: ${code}`);
  if (selfTestMode) {
    const report = {
      ok: false,
      generatedAt: new Date().toISOString(),
      environment: {},
      checks: [{ id: 'startup.database', ok: false, detail: { code } }],
    };
    if (reportPath) writeSelfTestReport(report, reportPath);
    app.exit(1);
    return;
  }
  dialog.showErrorBox(`${APP_DISPLAY_NAME} 账本无法打开`, startupErrorText(error));
  app.exit(1);
}

let recognition: RecognitionService | null = null;
async function bootstrap(): Promise<void> {
  hardenSession(session.defaultSession);

  if (!storage.ok) {
    if (selfTestMode) {
      const report = {
        ok: false,
        generatedAt: new Date().toISOString(),
        environment: {},
        checks: [{ id: 'storage.localAppDataRoot', ok: false, detail: { reason: storage.reason } }],
      };
      if (reportPath) writeSelfTestReport(report, reportPath);
    } else {
      dialog.showErrorBox(
        `${APP_DISPLAY_NAME} 无法启动`,
        '无法确定本地数据目录（%LOCALAPPDATA%\\BookKeepAI）。请检查系统环境后重试。',
      );
    }
    app.exit(1);
    return;
  }

  try {
    store = LedgerStore.open({ layout: storage.layout, appVersion: app.getVersion() });
    // 启动幂等兜底：不同启动次数/不同 mutationId 都不会产生第二个默认账本或重复分类。
    if (!store.snapshot().recoveryRequired) store.ensureDefault();
  } catch (error) {
    reportStartupFailure(error);
    return;
  }

  const images=new ImageService(store,()=>mainWindow?.webContents.id??null);
  if (!devServerUrl) {
    serveRendererAssets(resolveRendererDir(__dirname),token=>images.readResource(token));
  }

  const router = createIpcRouter({
    expectedOrigins: allowedOrigins,
    getSenderWebContentsId: () => mainWindow?.webContents.id ?? null,
    getDataEpoch: () => store?.currentEpoch ?? null,
    getDataRevision: () => store?.currentRevision ?? 0,
    onRejectedSender: (reason) => {
      console.warn(`[bookkeep] rejected IPC sender: ${reason}`);
    },
    onInternalError: (_error) => {
      console.error('[bookkeep] unexpected IPC failure');
    },
  });
  secrets = new SecretStore(storage.layout.secrets, safeStorage);
  const probe = new ProbeService(secrets, path.join(__dirname, 'probe/s09-receipt-v1.png'), storage.layout.logs);
  const activeStore = store;
  const activeSecrets = secrets;
  const createRecognition = () => new RecognitionService(activeStore, images, activeSecrets);
  const createDataset = () => createDatasetService(activeStore, images, activeSecrets);
  recognition = createRecognition();
  if (!activeStore.snapshot().recoveryRequired) {
    try { dataset = createDataset(); }
    catch { console.warn('[bookkeep] dataset recovery required'); }
  }
  const activeMaintenance = new MaintenanceService(activeStore, {
    save: async name => {
      const result = await dialog.showSaveDialog(dialogParent(), { title: '选择保存位置', defaultPath: name });
      return result.canceled ? null : result.filePath ?? null;
    },
    open: async () => {
      const result = await dialog.showOpenDialog(dialogParent(), {
        title: '选择BookKeepAI备份（不含数据集）', properties: ['openFile'],
        filters: [{ name: 'BookKeepAI备份', extensions: ['bkdb'] }],
      });
      return result.canceled ? null : result.filePaths[0] ?? null;
    },
  }, () => mainWindow?.webContents.id ?? null);
  app.prependOnceListener('will-quit', () => {
    try { activeMaintenance.dispose(); }
    catch { console.warn('[bookkeep] backup artifact cleanup failed'); }
  });
  const activity = new ReviewActivityService(activeStore);
  let closePermit = false;
  let fallbackTimer: ReturnType<typeof setTimeout> | undefined;
  let fallbackDialog: { requestId: string | null; epoch: string } | null = null;

  function clearFallbackTimer(): void {
    clearTimeout(fallbackTimer);
    fallbackTimer = undefined;
  }
  function scheduleFallback(action: () => void): void {
    clearFallbackTimer();
    fallbackTimer = setTimeout(() => {
      fallbackTimer = undefined;
      action();
    }, 10_000);
  }
  function sendCloseCancelled(requestId: string | null, dataEpoch: string): void {
    const window = mainWindow;
    if (window && !window.isDestroyed() && !window.webContents.isDestroyed())
      window.webContents.send('window.closeCancelled', { requestId, dataEpoch });
  }
  const closeGuard = new CloseHandshake(
    () => activeStore.currentEpoch,
    request => {
      try { dialogParent().webContents.send('window.closeRequested', request); }
      catch {
        if (closeGuard.setReady(false)) closeInterrupted();
        return;
      }
      scheduleFallback(() => {
        if (closeGuard.currentRequest === request && closeGuard.awaitingResponse)
          void fallbackClose(request.requestId);
      });
    },
    () => {
      closePermit = true;
      setImmediate(() => {
        if (mainWindow && !mainWindow.isDestroyed()) mainWindow.close();
      });
    },
    randomUUID,
    { onCleared: clearFallbackTimer },
  );
  function closeInterrupted(): void {
    if (fallbackDialog?.epoch === activeStore.currentEpoch) fallbackDialog.requestId = null;
    void fallbackClose(null);
  }
  async function fallbackClose(requestId: string | null = null): Promise<void> {
    const window = mainWindow;
    if (fallbackDialog || !window || window.isDestroyed() || closePermit) return;
    if (requestId !== null && closeGuard.currentRequest?.requestId !== requestId) return;
    clearFallbackTimer();
    const attempt = { requestId, epoch: activeStore.currentEpoch };
    fallbackDialog = attempt;
    try {
      const result = await dialog.showMessageBox(window, {
        type: 'warning', message: '窗口尚未完成保存检查', detail: '强制关闭可能丢失未保存的修改。',
        buttons: ['继续等待', '取消关闭', '强制关闭'], defaultId: 0, cancelId: 1,
      });
      if (fallbackDialog !== attempt || window.isDestroyed() || closePermit || activeStore.currentEpoch !== attempt.epoch)
        return;
      if (attempt.requestId !== null && closeGuard.currentRequest?.requestId !== attempt.requestId) return;
      if (result.response === 2) {
        closeGuard.reset();
        closePermit = true;
        window.close();
      } else if (result.response === 1) {
        const request = closeGuard.currentRequest;
        closeGuard.reset();
        sendCloseCancelled(request?.requestId ?? null, attempt.epoch);
      } else {
        scheduleFallback(() => void fallbackClose(attempt.requestId));
      }
    } catch {
      console.warn('[bookkeep] close confirmation failed');
    } finally {
      if (fallbackDialog === attempt) fallbackDialog = null;
    }
  }
  let interruptedClose: CloseRequest | null = null;
  const reconcileAfterRestore = createPostRestoreReconciler({
    store: activeStore,
    resetClose: () => {
      interruptedClose = closeGuard.currentRequest;
      closeGuard.reset();
      clearFallbackTimer();
      fallbackDialog = null;
    },
    notifyCloseCancelled: () => {
      if (interruptedClose) {
        sendCloseCancelled(interruptedClose.requestId, interruptedClose.dataEpoch);
        interruptedClose = null;
      }
    },
    resetImages: () => images.clearStaleEpochResources(),
    resetMaintenance: () => activeMaintenance.syncGeneration(),
    get recognition() { return recognition; },
    set recognition(value) { recognition = value; },
    createRecognition,
    get dataset() { return dataset; },
    set dataset(value) { dataset = value; },
    createDataset,
  });
  registerIpcHandlers(router, {
    closeGuard, onCloseInterrupted: closeInterrupted,
    openBillingDocs: () => shell.openExternal('https://api-docs.deepseek.com/zh-cn/quick_start/pricing/'),
    maintenance: activeMaintenance, activity,
    get dataset() { return dataset ?? undefined; },
    saveDataset: async (artifactId, mutationId) => {
      if (!dataset) throw new AppError('RECOVERY_REQUIRED');
      const expectedEpoch = activeStore.currentEpoch;
      const expectedLedgerId = activeStore.currentLedgerId;
      return dataset.saveArtifact(artifactId, async () => {
        const result = await dialog.showOpenDialog(dialogParent(), {
          title: '选择数据集保存目录（将在其中建立独立导出文件夹）',
          properties: ['openDirectory', 'createDirectory'],
        });
        if (activeStore.currentEpoch !== expectedEpoch || activeStore.currentLedgerId !== expectedLedgerId)
          throw new AppError('STALE_EPOCH');
        return result.canceled ? null : result.filePaths[0] ?? null;
      }, mutationId);
    },
    store: activeStore,
    reviewOwner: () => mainWindow?.webContents.id ?? null,
    secrets: activeSecrets, probe, images,
    get recognition() {
      if (!recognition) throw new AppError('RECOVERY_REQUIRED');
      return recognition;
    },
    onRestored: () => {
      if (!activeStore.snapshot().recoveryRequired) reconcileAfterRestore();
    },
    selectImages: async () => {
      const result = await dialog.showOpenDialog(dialogParent(), {
        title: '选择消费图片', properties: ['openFile', 'multiSelections'],
        filters: [{ name: 'JPEG / PNG / WebP', extensions: ['jpg', 'jpeg', 'png', 'webp'] }],
      });
      return result.canceled ? [] : result.filePaths;
    },
  });

  const created = createMainWindow({
    preloadPath: resolvePreloadPath(__dirname),
    devServerUrl,
    allowedOrigins,
    show: false,
  });
  mainWindow = created.window;

  const window = created.window;
  window.on('close', event => {
    if (selfTestMode || captureDir || closePermit) return;
    event.preventDefault();
    if (!fallbackDialog && !closeGuard.request()) void fallbackClose();
  });
  window.webContents.on('will-prevent-unload', event => { if (closePermit) event.preventDefault(); });
  const resumed = () => { if (!window.isDestroyed()) window.webContents.send('window.runtimeResumed'); };
  const unresponsive = () => {
    if (closeGuard.outstanding) void fallbackClose(closeGuard.currentRequest?.requestId ?? null);
  };
  powerMonitor.on('resume', resumed);
  window.on('unresponsive', unresponsive);
  window.webContents.on('render-process-gone', () => {
    if (closeGuard.setReady(false)) closeInterrupted();
  });
  window.once('closed', () => {
    window.removeListener('unresponsive', unresponsive);
    powerMonitor.removeListener('resume', resumed);
    closeGuard.reset();
    clearFallbackTimer();
    fallbackDialog = null;
    if (mainWindow === window) mainWindow = null;
  });
  const loaded = await created.loaded;

  if (captureDir) {
    if (!loaded) {
      console.error('[bookkeep] capture aborted: renderer did not load');
      app.exit(1);
      return;
    }
    if (!selfTestMode && !window.isDestroyed()) window.show();
    const files = await capturePages(window, captureDir);
    console.log(`[bookkeep] captured ${files.length} pages -> ${captureDir}`);
    router.dispose();
    app.exit(0);
    return;
  }

  if (!selfTestMode) {
    if (!loaded || window.isDestroyed()) {
      rendererStartupFailed = true;
      console.error('[bookkeep] renderer failed to load');
      try {
        dialog.showErrorBox(`${APP_DISPLAY_NAME} 界面加载失败`, '应用界面未能正常加载，请重试启动或重新安装应用。现有账本数据未被修改。');
      } finally {
        try { router.dispose(); } catch { console.warn('[bookkeep] startup cleanup failed'); }
        try { activeMaintenance.dispose(); } catch { console.warn('[bookkeep] startup cleanup failed'); }
        try { activeStore.close(); } catch { console.warn('[bookkeep] startup cleanup failed'); }
        store = null;
        if (!window.isDestroyed()) window.destroy();
        app.exit(1);
      }
      return;
    }
    window.show();
    if (activeStore.snapshot().recoveryRequired) {
      void dialog.showMessageBox(window, {
        type: 'warning',
        title: `${APP_DISPLAY_NAME} 恢复模式`,
        message: '账本当前处于恢复模式',
        detail: '检测到迁移或完整性状态需要处理，业务写入已停止。可在“数据管理”中从备份恢复；现有数据不会被自动覆盖。',
        buttons: ['知道了'],
      });
    }
    return;
  }

  const report = await runSelfTest({
    window,
    webPreferences: created.preferences,
    appVersion: app.getVersion(),
    storageOk: storage.ok,
    storageRoot: storage.layout.root,
    storageReason: null,
    singleInstanceLocked: true,
    allowedOrigins,
    registeredChannels: router.registeredChannels(),
    devServerUrl,
    database: store.snapshot(),
    programPath: app.getAppPath(),
  });
  if (reportPath) writeSelfTestReport(report, reportPath);
  console.log(
    `[bookkeep] self-test ${report.ok ? 'PASSED' : 'FAILED'} (${report.checks.filter((c) => c.ok).length}/${report.checks.length})`,
  );
  for (const entry of report.checks) {
    if (!entry.ok) console.error(`[bookkeep] self-test check failed: ${entry.id} ${JSON.stringify(entry.detail ?? {})}`);
  }
  router.dispose();
  store.close();
  app.exit(report.ok ? 0 : 1);
}

app.on('second-instance', () => {
  if (!mainWindow || mainWindow.isDestroyed() || !mainWindow.isVisible()) return;
  if (mainWindow.isMinimized()) mainWindow.restore();
  mainWindow.show();
  mainWindow.focus();
});

app.on('will-quit', () => {
  try { dataset?.shutdown(); } catch { console.warn('[bookkeep] quit cleanup step failed'); }
  try { recognition?.shutdown(); } catch { console.warn('[bookkeep] quit cleanup step failed'); }
  try { secrets?.clearSession(); } catch { console.warn('[bookkeep] quit cleanup step failed'); }
  try {
    store?.close();
    store = null;
  } catch { console.warn('[bookkeep] quit cleanup step failed'); }
});

const singleInstanceLocked = app.requestSingleInstanceLock();
if (!singleInstanceLocked) {
  // 同一账本只允许一个可写实例（ARCHITECTURE §7）：第二个进程直接退出，由已有窗口继续。
  app.quit();
} else {
  app.on('web-contents-created', (_event, contents) => hardenWebContents(contents));
  app.on('window-all-closed', () => {
    if (!selfTestMode && !rendererStartupFailed) app.quit();
  });
  app
    .whenReady()
    .then(bootstrap)
    .catch((_error: unknown) => {
      console.error('[bookkeep] bootstrap failed');
      app.exit(1);
    });
}
