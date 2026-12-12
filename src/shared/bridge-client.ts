/** Tauri IPC 请求、响应校验与客户端账本代次。 */

import type { ApiResult, BookKeepApi } from './api';
import { CONTRACT_VERSION } from './constants';
import type { Envelope } from './envelope';
import { isErrorCode, sanitizeDetails, type AppErrorPayload } from './errors';
import { IPC } from './ipc';
import type { ProbeInput, ProbeReport } from './probe';
import type { CategoryListInput, ProviderCapabilitiesInput, SaveSecretInput } from './ipc';
import type { AiSettingsView, MockRecognitionInput, MockRecognitionView, ProviderCapabilitiesView, SecretSaveResult, SecretStatusView } from './dto';
import type {
  BackupCreateInput,
  BackupCreateResult,
  BackupListResult,
  BackupRestoreInput,
  BackupRestorePreviewResult,
  BackupRestoreResult,
  CategoryCreateInput,
  CategoryDisableInput,
  CategoryListResult,
  CategoryMutationResult,
  CategoryUpdateInput,
  LedgerEnsureDefaultView,
  MutationOptions,
  TransactionInput,
  TransactionListInput,
  TransactionListResult,
  TransactionMutationResult,
  TransactionUpdateInput,
  TransactionVersionedInput,
} from './entities';
import { isDenseArray, isPlainRecord, isSafeIntegerInRange, isUuidV4 } from './validation';
import { newUuidV4 } from './uuid';

function validError(value: unknown): value is AppErrorPayload {
  if (!isPlainRecord(value) || !isErrorCode(value.code) || value.message !== value.code ||
      typeof value.retryable !== 'boolean' ||
      !(value.retryAfterMs === null || isSafeIntegerInRange(value.retryAfterMs, 0, Number.MAX_SAFE_INTEGER)) ||
      !isPlainRecord(value.details) || !isDenseArray(value.fieldErrors)) return false;
  return Object.keys(value).length === 6 &&
    Object.keys(sanitizeDetails(value.details)).length === Object.keys(value.details).length &&
    value.fieldErrors.every(issue => isPlainRecord(issue) && Object.keys(issue).length === 2 &&
      typeof issue.path === 'string' && typeof issue.code === 'string');
}

function validEnvelope(value: unknown, requestId: string): value is Envelope<unknown> {
  if (!isPlainRecord(value) || value.requestId !== requestId || value.contractVersion !== CONTRACT_VERSION ||
      !(value.dataEpoch === null || isUuidV4(value.dataEpoch)) ||
      !isSafeIntegerInRange(value.dataRevision, 0, Number.MAX_SAFE_INTEGER) ||
      Object.keys(value).length !== 6) return false;
  if (value.ok === true) return Object.hasOwn(value, 'data') && value.data !== undefined;
  return value.ok === false && Object.hasOwn(value, 'error') && validError(value.error);
}

const FALLBACK_ERROR: AppErrorPayload = {
  code: 'INTERNAL_ERROR',
  message: 'INTERNAL_ERROR',
  fieldErrors: [],
  details: {},
  retryable: false,
  retryAfterMs: null,
};

function invalidMutationId(): AppErrorPayload {
  return {
    code: 'PAYLOAD_INVALID',
    message: 'PAYLOAD_INVALID',
    fieldErrors: [{ path: 'mutationId', code: 'EXPECTED_UUID_V4' }],
    details: {},
    retryable: false,
    retryAfterMs: null,
  };
}

/** 启动读取允许 null epoch 的通道（CONTRACTS §1）。 */
const EPOCH_OPTIONAL_CHANNELS: ReadonlySet<string> = new Set([
  IPC.settingsReadAi,
  IPC.appearanceRead,
  IPC.settingsReadStatus,
  IPC.providerCapabilities,
  IPC.skeletonMockRecognition,
  IPC.ledgerEnsureDefault,
]);

export type BridgeLifecycleEvent = 'window.closeRequested' | 'window.closeCancelled' | 'window.runtimeResumed';

export interface BridgeTransport {
  invoke(channel: string, request: Record<string, unknown>): Promise<unknown>;
  subscribe(event: BridgeLifecycleEvent, handler: (payload: unknown) => void): () => void;
  resolveDroppedFilePaths?(files: readonly unknown[]): readonly string[] | Promise<readonly string[]>;
  subscribeNativeDrop?: NonNullable<BookKeepApi['image']['onNativeDrop']>;
}

export function createBookKeepApi(transport: BridgeTransport): BookKeepApi {
  let currentEpoch: string | null = null;
  let epochBootstrap: Promise<ApiResult<AiSettingsView>> | null = null;

  /** 仅共享进行中的冷启动读取。失败后由下一次操作重新发起，不自动重发业务写入。 */
  function readAi(): Promise<ApiResult<AiSettingsView>> {
    if (currentEpoch !== null) return invoke(IPC.settingsReadAi, {}, { mutation: false });
    epochBootstrap ??= invoke<AiSettingsView>(IPC.settingsReadAi, {}, { mutation: false })
      .finally(() => { epochBootstrap = null; });
    return epochBootstrap;
  }

  async function invoke<T>(
    channel: string,
    payload: unknown,
    options: { readonly mutation: boolean; readonly mutationId?: string; readonly dataEpoch?: string; readonly observeOnly?: boolean },
  ): Promise<ApiResult<T>> {
    if (options.mutation && options.mutationId !== undefined && !isUuidV4(options.mutationId)) {
      return { ok: false, error: invalidMutationId() };
    }
    if (currentEpoch === null && !EPOCH_OPTIONAL_CHANNELS.has(channel)) {
      const bootstrap = await readAi();
      if (!bootstrap.ok) return bootstrap;
      if (currentEpoch === null) return { ok: false, error: FALLBACK_ERROR };
    }
    const requestId = newUuidV4();
    const requestEpoch = options.dataEpoch ?? currentEpoch;
    const request: Record<string, unknown> = {
      contractVersion: CONTRACT_VERSION,
      requestId,
      dataEpoch: requestEpoch,
      payload,
    };
    if (options.mutation) {
      request.mutationId = options.mutationId ?? newUuidV4();
    }

    let envelope: Envelope<unknown>;
    try {
      const response = await transport.invoke(channel, request);
      if (!validEnvelope(response, requestId) ||
          (response.ok && response.dataEpoch === null &&
            (currentEpoch !== null || !EPOCH_OPTIONAL_CHANNELS.has(channel)))) {
        return { ok: false, error: FALLBACK_ERROR };
      }
      envelope = response;
    } catch {
      // 通道未注册或进程已退出：不回显内部细节。
      return { ok: false, error: FALLBACK_ERROR };
    }

    // Background observers must not steal epoch synchronization from an in-flight restore reconciliation.
    // They still receive the exact same stale-envelope fence; only an owning/foreground call advances it.
    if (!options.observeOnly && envelope.dataEpoch !== null && currentEpoch === requestEpoch &&
        (envelope.ok || envelope.error.code === 'STALE_EPOCH')) currentEpoch = envelope.dataEpoch;
    // 缓存已进入新世代时，迟到旧信封也不能把旧成功数据交给页面。
    if (envelope.dataEpoch !== null && envelope.dataEpoch !== currentEpoch &&
        (currentEpoch !== null || options.observeOnly)) {
      return { ok: false, error: { ...FALLBACK_ERROR, code: 'STALE_EPOCH', message: 'STALE_EPOCH' }, dataEpoch: currentEpoch };
    }
    const metadata = { dataEpoch: envelope.dataEpoch, dataRevision: envelope.dataRevision };
    if (envelope.ok) return { ok: true, data: envelope.data as T, ...metadata };
    return { ok: false, error: envelope.error, ...metadata };
  }

  function mutationOptions(options?: MutationOptions): { readonly mutation: true; readonly mutationId?: string; readonly dataEpoch?: string } {
    return { mutation: true, mutationId: options?.mutationId, dataEpoch: options?.dataEpoch };
  }

  const api: BookKeepApi = {
    achievement: {
      watch: () => invoke(IPC.achievementList, {}, {mutation:false,observeOnly:true}),
      readPreferences: () => invoke(IPC.achievementPreferencesRead, {}, {mutation:false}),
      applyPreferences: (input, options) => invoke(IPC.achievementPreferencesApply, input, mutationOptions(options)),
      presentation: () => invoke(IPC.achievementPresentation, {}, {mutation:false,observeOnly:true}),
      present: (input, options) => invoke(IPC.achievementPresent, input, {...mutationOptions(options),observeOnly:true}),
      list: () => invoke(IPC.achievementList, {}, { mutation: false }),
      consume: (input, options) => invoke(IPC.achievementConsume, input, {...mutationOptions(options),observeOnly:true}),
    },
    appearance: {
      read: () => invoke(IPC.appearanceRead, {}, { mutation: false }),
      apply: source => invoke(IPC.appearanceApply, { source }, { mutation: false }),
    },
    maintenance: {
      exportCsv:input=>invoke(IPC.maintenanceCsv,input,mutationOptions()),
      backupArtifact:input=>invoke(IPC.maintenanceBackupArtifact,input,{mutation:false}),
      save:input=>invoke(IPC.maintenanceSave,input,mutationOptions()),
      selectBackup:()=>invoke(IPC.maintenanceSelect,{}, {mutation:false}),
      importBackup:input=>invoke(IPC.maintenanceImport,input,mutationOptions()),
      restoreStatus:input=>invoke(IPC.maintenanceStatus,input,{mutation:false}),
      activity:input=>invoke(IPC.maintenanceActivity,input,{mutation:false}),
      reviewMetrics:input=>invoke(IPC.maintenanceMetrics,input,{mutation:false}),
    },
    dataset:{
      read:input=>invoke(IPC.datasetRead,input,{mutation:false}),
      command:(command,options)=>invoke(IPC.datasetCommand,{command},mutationOptions(options)),
      save:(input,options)=>invoke(IPC.datasetSave,input,mutationOptions(options)),
    },
    image: {
      select: () => invoke(IPC.imageSelect, {}, {mutation:false}),
      ...(transport.subscribeNativeDrop && { onNativeDrop: transport.subscribeNativeDrop }),
      drop: async (files) => {
        if (!Array.isArray(files) || files.length < 1 || files.length > 20) {
          return { ok: false, error: { ...FALLBACK_ERROR, code: 'BATCH_LIMIT', message: 'BATCH_LIMIT' } };
        }
        const invalid = { ok: false, error: { ...FALLBACK_ERROR, code: 'PAYLOAD_INVALID', message: 'PAYLOAD_INVALID' } } as const;
        let paths: readonly string[];
        try {
          if (typeof transport.resolveDroppedFilePaths !== 'function') return invalid;
          paths = await transport.resolveDroppedFilePaths(files);
          if (!isDenseArray(paths) || paths.length !== files.length || paths.some(path => typeof path !== 'string' || path.length === 0)) {
            return invalid;
          }
        } catch {
          return invalid;
        }
        return invoke(IPC.imageDrop, { paths }, { mutation: false });
      },
      import:(input,options)=>invoke(IPC.imageImport,input,mutationOptions(options)),
      prepare:(input,options)=>invoke(IPC.imagePrepare,input,mutationOptions(options)),
      resource:input=>invoke(IPC.imageResource,input,{mutation:false}),
      delete:(input,options)=>invoke(IPC.imageDelete,input,mutationOptions(options)),
    },
    recognition: {
      start:(input,options)=>invoke(IPC.recognitionStart,input,mutationOptions(options)),
      status:input=>invoke(IPC.recognitionStatus,input,{mutation:false}),
      cancel:(input,options)=>invoke(IPC.recognitionCancel,input,mutationOptions(options)),
      retry:(input,options)=>invoke(IPC.recognitionRetry,input,mutationOptions(options)),
      resume:(input,options)=>invoke(IPC.recognitionResume,input,mutationOptions(options)),
    },
    privacy:{copy:()=>invoke(IPC.privacyCopy,{},{mutation:false})},
    windowLifecycle:{
      ready:input=>invoke(IPC.windowCloseReady,input,{mutation:false}),
      resolveClose:input=>invoke(IPC.windowResolveClose,input,{mutation:false}),
      openBillingDocs:()=>invoke(IPC.windowBillingDocs,{},{mutation:false}),
      onCloseRequested: listener => {
        let disposed = false;
        const unsubscribe = transport.subscribe('window.closeRequested', async payload => {
          if (disposed || !isPlainRecord(payload)) return;
          const { requestId, dataEpoch } = payload;
          if (!isUuidV4(requestId) || typeof dataEpoch !== 'string') return;
          if (dataEpoch !== currentEpoch) await readAi();
          if (!disposed && dataEpoch === currentEpoch) listener({ requestId, dataEpoch });
        });
        return () => {
          disposed = true;
          unsubscribe();
        };
      },
      onCloseCancelled: listener => transport.subscribe('window.closeCancelled', payload => {
        if (!isPlainRecord(payload)) return;
        const { requestId, dataEpoch } = payload;
        if ((requestId === null || isUuidV4(requestId)) && typeof dataEpoch === 'string' && dataEpoch === currentEpoch) {
          listener({ requestId, dataEpoch });
        }
      }),
      onRuntimeResumed: listener => transport.subscribe('window.runtimeResumed', () => listener()),
    },
    candidate:{
      delete:(input,options)=>invoke(IPC.candidateDelete,input,mutationOptions(options)),
      restore:(input,options)=>invoke(IPC.candidateRestore,input,mutationOptions(options)),
      list:input=>invoke(IPC.candidateList,input,{mutation:false}),
      update:(input,options)=>invoke(IPC.candidateUpdate,input,mutationOptions(options)),
      reject:(input,options)=>invoke(IPC.candidateReject,input,mutationOptions(options)),
      approve:(input,options)=>invoke(IPC.candidateApprove,input,input.mode==='preview'?{mutation:false}:mutationOptions(options)),
    },
    contractVersion: CONTRACT_VERSION,
    skeletonStage: 'S05',
    settings: {
      readAi,
      readStatus: (): Promise<ApiResult<SecretStatusView>> =>
        invoke(IPC.settingsReadStatus, {}, { mutation: false }),
      saveSecret: (input: SaveSecretInput): Promise<ApiResult<SecretSaveResult>> =>
        invoke(IPC.settingsSaveSecret, input, mutationOptions()),
    },
    provider: {
      probe: (input: ProbeInput): Promise<ApiResult<ProbeReport>> => invoke(IPC.providerProbe, input, mutationOptions()),
      capabilities: (input: ProviderCapabilitiesInput): Promise<ApiResult<ProviderCapabilitiesView>> =>
        invoke(IPC.providerCapabilities, input, { mutation: false }),
    },
    ledger: {
      ensureDefault: (options?: MutationOptions): Promise<ApiResult<LedgerEnsureDefaultView>> =>
        invoke(IPC.ledgerEnsureDefault, {}, mutationOptions(options)),
    },
    category: {
      list: (input?: CategoryListInput): Promise<ApiResult<CategoryListResult>> =>
        invoke(IPC.categoryList, input ?? {}, { mutation: false }),
      create: (input: CategoryCreateInput, options?: MutationOptions): Promise<ApiResult<CategoryMutationResult>> =>
        invoke(IPC.categoryCreate, input, mutationOptions(options)),
      update: (input: CategoryUpdateInput, options?: MutationOptions): Promise<ApiResult<CategoryMutationResult>> =>
        invoke(IPC.categoryUpdate, input, mutationOptions(options)),
      disable: (
        input: CategoryDisableInput,
        options?: MutationOptions,
      ): Promise<ApiResult<CategoryMutationResult>> =>
        invoke(IPC.categoryDisable, input, mutationOptions(options)),
    },
    transaction: {
      create: (input: TransactionInput, options?: MutationOptions): Promise<ApiResult<TransactionMutationResult>> =>
        invoke(IPC.transactionCreate, input, mutationOptions(options)),
      update: (
        input: TransactionUpdateInput,
        options?: MutationOptions,
      ): Promise<ApiResult<TransactionMutationResult>> =>
        invoke(IPC.transactionUpdate, input, mutationOptions(options)),
      softDelete: (
        input: TransactionVersionedInput,
        options?: MutationOptions,
      ): Promise<ApiResult<TransactionMutationResult>> =>
        invoke(IPC.transactionSoftDelete, input, mutationOptions(options)),
      restore: (
        input: TransactionVersionedInput,
        options?: MutationOptions,
      ): Promise<ApiResult<TransactionMutationResult>> =>
        invoke(IPC.transactionRestore, input, mutationOptions(options)),
      list: (input: TransactionListInput): Promise<ApiResult<TransactionListResult>> =>
        invoke(IPC.transactionList, input, { mutation: false }),
    },
    statistics: {
      series: (input) => invoke(IPC.statisticsSeries, input, { mutation: false }),
      summary: (input) => invoke(IPC.statisticsSummary, input, { mutation: false }),
      topTransactions: (input) => invoke(IPC.statisticsTopTransactions, input, { mutation: false }),
      topCategories: (input) => invoke(IPC.statisticsTopCategories, input, { mutation: false }),
    },
    backup: {
      create: (input: BackupCreateInput, options?: MutationOptions): Promise<ApiResult<BackupCreateResult>> =>
        invoke(IPC.backupCreate, input, mutationOptions(options)),
      list: (input={}): Promise<ApiResult<BackupListResult>> => invoke(IPC.backupList, input, { mutation: false }),
      restore: (
        input: BackupRestoreInput,
        options?: MutationOptions,
      ): Promise<ApiResult<BackupRestorePreviewResult | BackupRestoreResult>> =>
        invoke(IPC.backupRestore, input, mutationOptions(options)),
    },
    skeleton: {
      mockRecognition: (input: MockRecognitionInput): Promise<ApiResult<MockRecognitionView>> =>
        invoke(IPC.skeletonMockRecognition, input, { mutation: false }),
    },
  };

  return Object.freeze(api);
}
