import { describe, expect, it } from 'vitest';
import { createBookKeepApi } from '../../src/shared/bridge-client';
import { CHANNEL_SPECS, IPC } from '../../src/shared/ipc';
import { MAINTENANCE_SPECS } from '../../src/shared/maintenance';
import { isUuidV4 } from '../../src/shared/validation';
import cases from '../fixtures/review-inputs.json';

const id = '12345678-1234-4234-8234-123456789abc';
const filter = { dateStart: null, dateEnd: null, nameQuery: null, categoryIds: ['cat_other'], deleted: 'active' };
const channels = [
  ['maintenanceCsv', 'transaction.exportCsv', 'F', true,
    { filter, snapshotRevision: 0 }, { filter, snapshotRevision: -1 }],
  ['maintenanceBackupArtifact', 'backup.artifact', 'F', false, { backupId: id }, { backupId: '' }],
  ['maintenanceSave', 'artifact.save', 'F', true, { artifactId: id }, { artifactId: null }],
  ['maintenanceSelect', 'backup.select', 'F', false, {}, null],
  ['maintenanceImport', 'backup.import', 'F', true,
    { selectionToken: id, containsPrivateDataAcknowledged: true },
    { selectionToken: id, containsPrivateDataAcknowledged: false }],
  ['maintenanceStatus', 'backup.restoreStatus', 'R', false, { restoreId: id }, { restoreId: 'bad' }],
  ['maintenanceActivity', 'review.activity', 'W', false, { jobId: id, event: 'focus' }, { jobId: id, event: 'bad' }],
  ['maintenanceMetrics', 'review.metrics', 'R', false, { jobId: null }, { jobId: false }],
] as const;

describe('维护通道契约', () => {
  it('按名称覆盖全部通道', () => {
    expect(Object.keys(MAINTENANCE_SPECS).sort()).toEqual(channels.map(([key]) => key).sort());
  });

  it.each(channels)('%s 保留字段、权限和写入标识要求', (key, channel, permission, mutation, valid, invalid) => {
    const spec = CHANNEL_SPECS[key];
    expect(IPC[key]).toBe(channel);
    expect(spec).toMatchObject({
      channel, permission, skeletonOnly: false,
      request: { required: Object.keys(valid), optional: [], allowNullEpoch: false, requireMutationId: mutation },
    });
    expect(spec.request.validatePayload(valid)).toEqual([]);
    expect(spec.request.cast(valid)).toEqual(valid);
    if (invalid) expect(spec.request.validatePayload(invalid)).toEqual([
      { path: 'payload', code: 'INVALID_MAINTENANCE_INPUT' },
    ]);
  });
});

describe('与 Rust 共用的识别和审核输入', () => {
  it.each(cases)('$channel 用例 %#', async ({ channel, payload, error, mutation }) => {
    const spec = Object.values(CHANNEL_SPECS).find(entry => entry.channel === channel);
    if (!spec) throw new Error(channel);
    expect(spec.request.allowNullEpoch).toBe(false);
    const keys = Object.keys(payload);
    const { required, optional = [] } = spec.request;
    expect(required.every(key => keys.includes(key))).toBe(true);
    expect(keys.every(key => [...required, ...optional].includes(key))).toBe(true);
    expect(spec.request.validatePayload?.(payload)).toEqual(error ? [{ path: 'payload', code: error }] : []);
    if (channel !== IPC.candidateApprove) {
      expect(spec.request.requireMutationId).toBe(mutation);
      return;
    }
    // 批准的写入标识由桥接层根据 mode 决定。仅将通过校验的用例送入模拟通道。
    if (error) return;
    const requests: Record<string, unknown>[] = [];
    const api = createBookKeepApi({
      subscribe: () => () => {},
      invoke: async (name, request) => {
        if (name === channel) requests.push(request);
        return { requestId: request.requestId, contractVersion: request.contractVersion,
          dataEpoch: id, dataRevision: 0, ok: true, data: {} };
      },
    });
    const { cast } = CHANNEL_SPECS.candidateApprove.request;
    if (!cast) throw new Error('候选批准通道缺少载荷转换函数');
    await api.candidate.approve(cast(payload));
    expect(requests).toHaveLength(1);
    expect(isUuidV4(requests[0]?.mutationId)).toBe(mutation);
  });
});
