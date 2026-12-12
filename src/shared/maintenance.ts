import type { ChannelSpec } from './ipc';
import type { TransactionFilter, BackupArtifactView } from './entities';
import { isDenseArray, isPlainRecord, isUuidV4 } from './validation';
export interface CsvInput { filter: TransactionFilter; snapshotRevision: number | null }
export type ActivityInput = { jobId:string; event:'focus'|'interaction'|'blur'|'cancel' };
export type RestoreStatus =
  | { status: 'committed'; result: import('./entities').BackupRestoreResult }
  | { status: 'previously_committed' | 'failed' | 'interrupted' | 'unknown'; result: null };
export interface MaintenanceApi {
  exportCsv(input:CsvInput):Promise<import('./api').ApiResult<BackupArtifactView>>;
  backupArtifact(input:{backupId:string}):Promise<import('./api').ApiResult<BackupArtifactView>>;
  save(input:{artifactId:string}):Promise<import('./api').ApiResult<{saved:boolean}>>;
  selectBackup():Promise<import('./api').ApiResult<{selectionToken:string|null}>>;
  importBackup(input:{selectionToken:string;containsPrivateDataAcknowledged:true}):Promise<import('./api').ApiResult<{backupId:string}>>;
  restoreStatus(input:{restoreId:string}):Promise<import('./api').ApiResult<RestoreStatus>>;
  activity(input:ActivityInput):Promise<import('./api').ApiResult<{recorded:true}>>;
  reviewMetrics(input:{jobId:string|null}):Promise<import('./api').ApiResult<Record<string,unknown>>>;
}
export const MAINTENANCE_CHANNELS = {
  maintenanceCsv: 'transaction.exportCsv',
  maintenanceBackupArtifact: 'backup.artifact',
  maintenanceSave: 'artifact.save',
  maintenanceSelect: 'backup.select',
  maintenanceImport: 'backup.import',
  maintenanceStatus: 'backup.restoreStatus',
  maintenanceActivity: 'review.activity',
  maintenanceMetrics: 'review.metrics',
} as const;

type Payload = Record<string, unknown>;
type Channels = typeof MAINTENANCE_CHANNELS;

function validCsv({ filter, snapshotRevision }: Payload): boolean {
  return (snapshotRevision === null || (Number.isSafeInteger(snapshotRevision) && Number(snapshotRevision) >= 0))
    && isPlainRecord(filter)
    && Object.keys(filter).every(key => ['dateStart', 'dateEnd', 'nameQuery', 'categoryIds', 'deleted'].includes(key))
    && ['dateStart', 'dateEnd', 'nameQuery'].every(key =>
      filter[key] === null || (typeof filter[key] === 'string' && filter[key].length <= 100))
    && filter.deleted === 'active'
    && isDenseArray(filter.categoryIds) && filter.categoryIds.length <= 500
    && filter.categoryIds.every(id => typeof id === 'string' && /^[A-Za-z0-9_-]{1,64}$/.test(id));
}

function spec<K extends keyof Channels>(key: K, options: {
  permission: ChannelSpec['permission'];
  required: readonly string[];
  requireMutationId: boolean;
  valid: (payload: Payload) => boolean;
}) {
  return {
    channel: MAINTENANCE_CHANNELS[key],
    permission: options.permission,
    skeletonOnly: false,
    request: {
      required: options.required,
      optional: [],
      allowNullEpoch: false,
      requireMutationId: options.requireMutationId,
      validatePayload: (v: Payload) => options.valid(v) ? [] : [{ path: 'payload', code: 'INVALID_MAINTENANCE_INPUT' }],
      cast: (v: Payload) => v,
    },
  };
}

export const MAINTENANCE_SPECS = {
  maintenanceCsv: spec('maintenanceCsv', {
    permission: 'F', required: ['filter', 'snapshotRevision'], requireMutationId: true,
    valid: validCsv,
  }),
  maintenanceBackupArtifact: spec('maintenanceBackupArtifact', {
    permission: 'F', required: ['backupId'], requireMutationId: false,
    valid: v => isUuidV4(v.backupId),
  }),
  maintenanceSave: spec('maintenanceSave', {
    permission: 'F', required: ['artifactId'], requireMutationId: true,
    valid: v => isUuidV4(v.artifactId),
  }),
  maintenanceSelect: spec('maintenanceSelect', {
    permission: 'F', required: [], requireMutationId: false,
    valid: () => true,
  }),
  maintenanceImport: spec('maintenanceImport', {
    permission: 'F', required: ['selectionToken', 'containsPrivateDataAcknowledged'], requireMutationId: true,
    valid: v => isUuidV4(v.selectionToken) && v.containsPrivateDataAcknowledged === true,
  }),
  maintenanceStatus: spec('maintenanceStatus', {
    permission: 'R', required: ['restoreId'], requireMutationId: false,
    valid: v => isUuidV4(v.restoreId),
  }),
  maintenanceActivity: spec('maintenanceActivity', {
    permission: 'W', required: ['jobId', 'event'], requireMutationId: false,
    valid: v => isUuidV4(v.jobId) && ['focus', 'interaction', 'blur', 'cancel'].includes(String(v.event)),
  }),
  maintenanceMetrics: spec('maintenanceMetrics', {
    permission: 'R', required: ['jobId'], requireMutationId: false,
    valid: v => v.jobId === null || isUuidV4(v.jobId),
  }),
} satisfies { [K in keyof Channels]: ChannelSpec<Payload> & { channel: Channels[K] } };
