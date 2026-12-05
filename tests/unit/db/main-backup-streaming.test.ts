import { createHash, randomUUID } from 'node:crypto';
import { readdirSync, statSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { expect, it, vi } from 'vitest';
import { sha256File } from '../../../src/main/storage/backup-archive';
import * as witness from '../../../src/main/storage/backup-success';
import { MaintenanceService } from '../../../src/main/services/maintenance-service';
import { LedgerStore } from '../../../src/main/services/ledger-store';
import { cleanupLayout, createTestLayout, openWritable, storeOptions } from './helpers';
import { RecognitionService } from '../../../src/main/services/recognition-service';
import { SecretStore } from '../../../src/main/services/settings/ai-settings';
import * as content from '../../../src/main/storage/backup-content';
import { clock, source } from './review-fixture';

it('M6 verifies legacy, signed, prepared, portable and tampered archives from disk', () => {
  const layout = createTestLayout();
  try {
    const file = path.join(layout.root, 'test.bkdb');
    const payload = Buffer.alloc(2 * 1024 * 1024 + 123, 17);
    const createdAt = '2026-10-10T00:00:00.000Z';
    const fact = { backupId: randomUUID(), ledgerId: randomUUID(), kind: 'manual' as const, mutationId: randomUUID() };
    const keys = witness.backupSigningKey();
    const manifest = { backupId: fact.backupId, ledgerId: fact.ledgerId, createdAt };
    const signed = { ...manifest, backupKind: 'manual', verificationKey: keys.publicKey };
    const legacyManifest = { ...signed, successVersion: witness.SUCCESS_VERSION };
    const preparedManifest = { ...signed, successVersion: witness.PREPARED_VERSION };
    const sealed = witness.sealBackup(payload, { ...fact, succeededAt: createdAt }, keys.privateKey);
    const prepared = witness.sealPreparedBackup(payload, { ...fact, preparedAt: createdAt }, keys.privateKey);
    const cert = witness.completionCertificate(prepared, preparedManifest, createdAt, keys.privateKey);
    for (const [bytes, m] of [[payload, manifest], [sealed, legacyManifest], [prepared, preparedManifest]] as const) {
      writeFileSync(file, bytes);
      expect(sha256File(file)).toBe(createHash('sha256').update(bytes).digest('hex'));
      expect(witness.backupPayloadSizeFile(file)).toBe(witness.backupPayloadSize(bytes));
      expect(witness.verifyBackupSuccessFile(file, m)).toEqual(witness.verifyBackupSuccess(bytes, m));
    }
    witness.persistCompletion(file, cert);
    const expected = witness.readVerifiedCompletion(file, prepared, preparedManifest);
    expect(expected?.version).toBe(witness.COMPLETION_VERSION);
    expect(witness.readVerifiedCompletionFile(file, preparedManifest)).toEqual(expected);
    expect(witness.readVerifiedCompletionFile(file, preparedManifest, sha256File(file))).toEqual(expected);
    const portable = witness.portableBackupBytes(prepared, cert);
    writeFileSync(file, portable);
    expect(witness.inspectPortableTrailerFile(file)).toEqual({ payloadSize: prepared.length, certificate: cert });
    writeFileSync(file, Buffer.from(prepared).fill(0, 2000, 2001));
    expect(() => witness.verifyBackupSuccessFile(file, preparedManifest)).toThrow('BACKUP_INVALID');
    expect(witness.readVerifiedCompletionFile(file, preparedManifest, sha256File(file))).toBeNull();
    expect(witness.inspectPortableTrailerFile(file)).toEqual({ payloadSize: prepared.length, certificate: null });
  } finally { cleanupLayout(layout); }
});

it('M6 expiry, epoch changes and disposal remove frozen backup and selection files', async () => {
  const layout = createTestLayout();
  let now = Date.parse('2026-10-10T00:00:00.000Z');
  const store = LedgerStore.open(storeOptions(layout, () => now));
  try {
    const backup = store.createBackup({ kind: 'manual', containsPrivateDataAcknowledged: true }, randomUUID());
    const file = store.diagnostics().backupPathOf(backup.record.id);
    const service = new MaintenanceService(store, { open: async () => file, save: async () => null }, () => 1, () => now);
    const frozen = () => readdirSync(layout.temp).filter(name => name.endsWith('.bkdb'));
    service.backup(backup.record.id);
    expect(frozen()).toHaveLength(1);
    now += 300_001;
    await service.select();
    expect(frozen()).toHaveLength(1);
    store.restoreBackup({ mode: 'commit', restoreToken: store.previewRestore(backup.record.id).restoreToken,
      currentDataWillBeReplaced: true }, randomUUID());
    service.backup(backup.record.id);
    expect(frozen()).toHaveLength(1);
    service.dispose();
    expect(frozen()).toEqual([]);
  } finally { store.close(); cleanupLayout(layout); }
});


it('H1 leaves real recovery jobs untouched, then recovers them against the restored ledger', async () => {
  const layout = createTestLayout();
  const options = storeOptions(layout, clock);
  let store = LedgerStore.open(options);
  try {
    const queued = await source(store, []);
    const processing = await source(store, []);
    const dbPath = store.diagnostics().databasePath;
    store.withImports(true, ({ db }) => {
      db.prepare("UPDATE import_job SET status='queued',finished_at=NULL,needs_consent=0 WHERE id=?").run(queued.job.id);
      db.prepare("UPDATE import_job SET status='processing',finished_at=NULL,request_id=?,needs_consent=0 WHERE id=?")
        .run(randomUUID(), processing.job.id);
    });
    const backup = store.createBackup({ kind: 'manual', containsPrivateDataAcknowledged: true }, randomUUID());
    store.close();
    openWritable(dbPath, db => db.prepare("UPDATE app_meta SET migration_state='recovery_required'").run());
    store = LedgerStore.open(options);
    expect(store.snapshot().recoveryRequired).toBe(true);
    const secrets = new SecretStore(layout.secrets, {
      isEncryptionAvailable: () => false, encryptString: () => Buffer.alloc(0), decryptString: () => '',
    });
    const { ImageService } = await import('../../../src/main/services/image-service');
    const images = new ImageService(store, () => 1);
    const optionsForQueue = { clock, execute: vi.fn() };
    const first = new RecognitionService(store, images, secrets, optionsForQueue);
    const jobs = () => store.withImports(false, ({ db }) =>
      db.prepare('SELECT id,status,error_code,needs_consent FROM import_job ORDER BY id').all());
    const before = jobs();
    expect(before).toEqual(expect.arrayContaining([
      { id: queued.job.id, status: 'queued', error_code: null, needs_consent: 0 },
      { id: processing.job.id, status: 'processing', error_code: null, needs_consent: 0 },
    ]));
    expect(store.snapshot().recoveryRequired).toBe(true);
    store.restoreBackup({ mode: 'commit', restoreToken: store.previewRestore(backup.record.id).restoreToken,
      currentDataWillBeReplaced: true }, randomUUID());
    expect(store.snapshot().recoveryRequired).toBe(false);
    first.shutdown();
    const resumed = new RecognitionService(store, images, secrets, optionsForQueue);
    expect(jobs()).toEqual(expect.arrayContaining([
      { id: queued.job.id, status: 'queued', error_code: null, needs_consent: 1 },
      { id: processing.job.id, status: 'failed', error_code: 'INTERRUPTED', needs_consent: 1 },
    ]));
    expect(optionsForQueue.execute).not.toHaveBeenCalled();
    resumed.shutdown();
  } finally { store.close(); cleanupLayout(layout); }
});

it('M6 streams a large backup through export, save, selection and import', async () => {
  const layout = createTestLayout();
  const destination = createTestLayout();
  const from = LedgerStore.open(storeOptions(layout, clock));
  const to = LedgerStore.open(storeOptions(destination, clock));
  const transferLayout = createTestLayout();
  const portable = path.join(transferLayout.root, 'transfer.bkdb');
  const exporter = new MaintenanceService(from, { open: async () => null, save: async () => portable }, () => 1, clock);
  const importer = new MaintenanceService(to, { open: async () => portable, save: async () => null }, () => 1, clock);
  const digest = vi.spyOn(content, 'digest');
  try {
    // Grow the synthetic SQLite payload using rows small enough for the logical digest.
    from.withImports(true, ({ db }) => db.exec(
      'CREATE TABLE stream_fixture (id INTEGER PRIMARY KEY, body TEXT); ' +
      "WITH RECURSIVE rows(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM rows WHERE i<1280) " +
      "INSERT INTO stream_fixture SELECT i, hex(zeroblob(4096)) FROM rows;",
    ));
    const backup = from.createBackup({ kind: 'manual', containsPrivateDataAcknowledged: true }, randomUUID());
    const original = from.diagnostics().backupPathOf(backup.record.id);
    expect(statSync(original).size).toBeGreaterThan(8 * 1024 * 1024);
    const view = exporter.backup(backup.record.id);
    expect(await exporter.save(view.artifactId, randomUUID())).toEqual({ saved: true });
    expect(sha256File(portable)).toBe(view.sha256);
    const selected = await importer.select();
    expect(await importer.import(selected.selectionToken!, randomUUID())).toEqual({ backupId: backup.record.id });
    expect(sha256File(to.diagnostics().backupPathOf(backup.record.id))).toBe(backup.record.archiveHash);
    expect(digest.mock.calls.some(([bytes]) => Buffer.isBuffer(bytes) && bytes.length > 8 * 1024 * 1024)).toBe(false);
  } finally {
    digest.mockRestore();
    exporter.dispose();
    importer.dispose();
    from.close();
    to.close();
    for (const item of [layout, destination, transferLayout]) cleanupLayout(item);
  }
}, 15_000);
