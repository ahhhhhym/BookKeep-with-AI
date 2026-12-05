import { createHash, randomUUID, type Hash } from 'node:crypto';
import { closeSync, fstatSync, fsyncSync, linkSync, openSync, readSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { AppError } from '../../shared/errors';
import { isInsideDirectory } from '../paths';
import type { CsvInput } from '../../shared/maintenance';
import type { BackupArtifactView, TransactionView } from '../../shared/entities';
import { formatFenToYuan } from '../../shared/amount';
import { digest } from '../storage/backup-content';
import { MAX_BACKUP_BYTES, SMALL_BACKUP_BYTES, inspectBackupArchive, sha256File } from '../storage/backup-archive';
import { readBoundedFile, regularPath } from '../storage/safe-file';
import { atomicFile } from './image-service';
import { LATEST_SCHEMA_VERSION } from '../db/migrations';
import { CONTRACT_VERSION } from '../../shared/constants';
import { hashPayload } from './canonical';
import type { LedgerStore } from './ledger-store';
import {
  COMPLETION_VERSION, completionPath, inspectPortableTrailerFile, persistCompletion, portableCompletionFrame, readCompletion,
} from '../storage/backup-success';

const ARTIFACT_TTL_MS = 300_000;
const archiveOptions = { latestSchemaVersion: LATEST_SCHEMA_VERSION, contractVersion: CONTRACT_VERSION };

function removeOwnedFile(file: string): void {
  try { unlinkSync(file); }
  catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') console.warn('[bookkeep] backup temporary file cleanup failed');
  }
}

/** Copy exactly the observed size (or a validated transport prefix) to a new file. */
function copySnapshot(source: string, target: string, length?: number): { byteSize: number; hash: Hash } {
  const input = openSync(source, 'r');
  try {
    const stat = fstatSync(input);
    if (!stat.isFile() || stat.size > MAX_BACKUP_BYTES) throw new AppError('BACKUP_LIMIT');
    const byteSize = length ?? stat.size;
    if (byteSize < 0 || byteSize > stat.size) throw new AppError('BACKUP_INVALID');
    const chunk = Buffer.allocUnsafe(1024 * 1024);
    const hash = createHash('sha256');
    const output = openSync(target, 'wx');
    try {
      try {
        let remaining = byteSize;
        while (remaining > 0) {
          const n = readSync(input, chunk, 0, Math.min(remaining, chunk.length), null);
          if (!n) throw new AppError('HASH_MISMATCH');
          const bytes = chunk.subarray(0, n);
          hash.update(bytes);
          writeFileSync(output, bytes);
          remaining -= n;
        }
        if (fstatSync(input).size !== stat.size) throw new AppError('HASH_MISMATCH');
        fsyncSync(output);
      } finally { closeSync(output); }
    } catch (error) {
      removeOwnedFile(target);
      throw error;
    }
    return { byteSize, hash };
  } finally { closeSync(input); }
}

export function csvCell(value:string):string {
  const safe=/^[\s\uFEFF]*[=+\-@]/u.test(value)||/^[\t\r\n]/.test(value)?"'"+value:value;
  return '"'+safe.replaceAll('"','""')+'"';
}
export interface FileDialogs { save(name:string):Promise<string|null>; open():Promise<string|null> }
type ArtifactContent = { bytes: Buffer } | { tempPath: string };
type Artifact = ArtifactContent & { view: BackupArtifactView; epoch: string; ledgerId: string; owner: number | null; x: number };

export class MaintenanceService {
  private artifacts = new Map<string, Artifact>();
  private selections = new Map<string, Artifact>();
  private receipts = new Map<string, { hash: string; result: unknown }>();
  private receiptEpoch: string | null = null;
  private expiryTimer?: ReturnType<typeof setTimeout>;
  private disposed = false;

  constructor(private readonly store: LedgerStore, private readonly dialogs: FileDialogs,
    private readonly owner: () => number | null, private readonly clock = Date.now) {}

  private remove(map: Map<string, Artifact>, id: string, artifact: Artifact): void {
    map.delete(id);
    if ('tempPath' in artifact) removeOwnedFile(artifact.tempPath);
  }

  private clearArtifacts(): void {
    clearTimeout(this.expiryTimer);
    this.expiryTimer = undefined;
    for (const map of [this.artifacts, this.selections])
      for (const [id, artifact] of map) this.remove(map, id, artifact);
  }

  dispose(): void {
    this.disposed = true;
    this.clearArtifacts();
    this.receipts.clear();
  }

  syncGeneration(): void {
    const key = this.store.currentLedgerId + '/' + this.store.currentEpoch;
    if (this.receiptEpoch === key) return;
    this.clearArtifacts();
    this.receipts.clear();
    this.receiptEpoch = key;
  }

  private expire(): void {
    const now = this.clock();
    for (const map of [this.artifacts, this.selections])
      for (const [id, artifact] of map)
        if (artifact.x <= now) this.remove(map, id, artifact);
  }

  private scheduleExpiry(): void {
    clearTimeout(this.expiryTimer);
    this.expiryTimer = undefined;
    const artifacts = [...this.artifacts.values(), ...this.selections.values()];
    if (!artifacts.length) return;
    const next = Math.min(...artifacts.map(artifact => artifact.x));
    this.expiryTimer = setTimeout(() => {
      this.expire();
      this.scheduleExpiry();
    }, Math.max(1, next - this.clock()));
    this.expiryTimer.unref();
  }

  private clean(): void {
    if (this.disposed) throw new AppError('STATE_CONFLICT');
    this.syncGeneration();
    this.expire();
    this.scheduleExpiry();
  }

  private remember(content: ArtifactContent, name: string, byteSize: number, sha256: string,
    recordCount: number | null, map = this.artifacts): Artifact {
    this.clean();
    const artifacts = [...this.artifacts.values(), ...this.selections.values()];
    const aggregate = artifacts.reduce((n, a) => n + a.view.byteSize, byteSize);
    if (artifacts.length >= 20 || aggregate > MAX_BACKUP_BYTES) throw new AppError('BACKUP_LIMIT');
    const artifactId = randomUUID();
    const view = { artifactId, displayName: name, byteSize, sha256, recordCount, createdAt: new Date(this.clock()).toISOString() };
    const artifact = { ...content, view, epoch: this.store.currentEpoch, ledgerId: this.store.currentLedgerId,
      owner: this.owner(), x: this.clock() + ARTIFACT_TTL_MS };
    map.set(artifactId, artifact);
    this.scheduleExpiry();
    return artifact;
  }

  private check(artifact: Artifact | undefined): Artifact {
    this.clean();
    if (!artifact || artifact.epoch !== this.store.currentEpoch || artifact.ledgerId !== this.store.currentLedgerId ||
        artifact.owner !== this.owner() || artifact.x <= this.clock()) throw new AppError('TOKEN_EXPIRED');
    return artifact;
  }

  private tempPath(): string {
    const { root } = this.store.diagnostics();
    return regularPath(path.join(root, 'temp', randomUUID() + '.bkdb'), root, false);
  }

  private freeze(file: string, name: string, map: Map<string, Artifact>, expectedHash?: string): Artifact {
    const tempPath = this.tempPath();
    let byteSize: number;
    let archiveHash: string;
    let streamedHash: Hash | undefined;
    try {
      if (statSync(file).size <= SMALL_BACKUP_BYTES) {
        const bytes = readBoundedFile(file, SMALL_BACKUP_BYTES);
        archiveHash = digest(bytes);
        if (expectedHash !== undefined && archiveHash !== expectedHash) throw new AppError('HASH_MISMATCH');
        atomicFile(tempPath, bytes);
        byteSize = bytes.length;
      } else {
        const snapshot = copySnapshot(file, tempPath);
        byteSize = snapshot.byteSize;
        streamedHash = snapshot.hash;
        archiveHash = streamedHash.copy().digest('hex');
        if (expectedHash !== undefined && archiveHash !== expectedHash) throw new AppError('HASH_MISMATCH');
      }

      let portableHash = archiveHash;
      if (!inspectPortableTrailerFile(tempPath).certificate) {
        let certificate: Buffer | null = null;
        try { certificate = readCompletion(file); } catch { /* standalone data core */ }
        if (certificate) {
          persistCompletion(tempPath, certificate);
          const inspection = inspectBackupArchive(tempPath, { ...archiveOptions, precomputedFileHash: archiveHash });
          if (inspection.ok && inspection.archive.success?.version === COMPLETION_VERSION) {
            const frame = portableCompletionFrame(certificate);
            if (byteSize + frame.length > MAX_BACKUP_BYTES) throw new AppError('BACKUP_LIMIT');
            const fd = openSync(tempPath, 'a');
            try { writeFileSync(fd, frame); fsyncSync(fd); }
            finally { closeSync(fd); }
            byteSize += frame.length;
            portableHash = streamedHash ? streamedHash.update(frame).digest('hex') : sha256File(tempPath);
          }
        }
      }
      return this.remember({ tempPath }, name, byteSize, portableHash, null, map);
    } catch (error) {
      removeOwnedFile(tempPath);
      throw error;
    } finally { removeOwnedFile(completionPath(tempPath)); }
  }

  private async once<T>(id:string,payload:unknown,fn:()=>Promise<T>|T):Promise<T>{
    this.clean();const epoch=this.store.currentEpoch,ledgerId=this.store.currentLedgerId;
    const hash=hashPayload(payload),old=this.receipts.get(id);if(old){if(old.hash!==hash)throw new AppError('IDEMPOTENCY_CONFLICT');return old.result as T;}
    if(this.receipts.size>=1000)throw new AppError('BACKUP_LIMIT');
    const pending=Promise.resolve().then(()=>{if(epoch!==this.store.currentEpoch||ledgerId!==this.store.currentLedgerId)throw new AppError('STALE_EPOCH');return fn();}).then(result=>{if(epoch!==this.store.currentEpoch||ledgerId!==this.store.currentLedgerId)throw new AppError('STALE_EPOCH');return result;});
    const receipt={hash,result:pending};this.receipts.set(id,receipt);
    try{return await pending;}catch(e){if(this.receipts.get(id)===receipt)this.receipts.delete(id);throw e;}
  }
  csv(input:CsvInput,mutationId:string){return this.once(mutationId,input,()=>{
    if(input.filter.deleted!=='active')throw new AppError('FIELD_INVALID');
    if(input.snapshotRevision!==null&&input.snapshotRevision!==this.store.currentRevision)throw new AppError('SNAPSHOT_STALE');
    const revision=this.store.currentRevision,categories=new Map(this.store.listCategories(true).categories.map(c=>[c.id,c.name]));
    const rows:TransactionView[]=[];let cursor:string|null=null;
    do {const page=this.store.listTransactions({filter:input.filter,page:{limit:100,cursor}});rows.push(...page.items);cursor=page.nextCursor;if(rows.length>100000)throw new AppError('BACKUP_LIMIT');}while(cursor);
    if(revision!==this.store.currentRevision)throw new AppError('SNAPSHOT_STALE');
    const lines=[['日期','时间','时间精度','名称','分类','支出金额（元）','币种','商户','备注','来源','交易ID'].map(csvCell).join(',')];
    for(const t of rows)lines.push([t.occurredDate,t.occurredTime??'',t.timePrecision,t.name,categories.get(t.categoryId)??'',formatFenToYuan(t.amountFen),t.currency,t.merchant??'',t.note??'',t.source,t.id].map(csvCell).join(','));
    const bytes = Buffer.from('\uFEFF'+lines.join('\r\n')+'\r\n','utf8');
    return this.remember({ bytes }, 'BookKeepAI-正式交易.csv', bytes.length, digest(bytes), rows.length).view;
  });}

  backup(backupId: string): BackupArtifactView {
    this.clean();
    const record = this.store.backupRecord(backupId);
    if (!record?.archiveHash) throw new AppError('NOT_FOUND');
    this.store.previewRestore(backupId);
    const { root, backupPathOf } = this.store.diagnostics();
    const file = regularPath(backupPathOf(backupId), root);
    return this.freeze(file, 'BookKeepAI-' + backupId + '.bkdb', this.artifacts, record.archiveHash).view;
  }

  save(id: string, mutationId: string) {
    return this.once(mutationId, { id }, async () => {
      const artifact = this.check(this.artifacts.get(id));
      const target = await this.dialogs.save(artifact.view.displayName);
      if (artifact.epoch !== this.store.currentEpoch || artifact.ledgerId !== this.store.currentLedgerId)
        throw new AppError('STALE_EPOCH');
      if (!target) return { saved: false };
      this.check(artifact);
      const { root } = this.store.diagnostics();
      const absolute = path.resolve(target);
      if (isInsideDirectory(absolute, root)) throw new AppError('PERMISSION_DENIED');
      regularPath(absolute, path.parse(absolute).root, false);
      if ('bytes' in artifact) atomicFile(absolute, artifact.bytes);
      else {
        const sibling = regularPath(absolute + '.' + randomUUID() + '.tmp', path.dirname(absolute), false);
        let copied = false;
        try {
          const source = regularPath(artifact.tempPath, root);
          const copy = copySnapshot(source, sibling);
          copied = true;
          if (copy.hash.digest('hex') !== artifact.view.sha256) throw new AppError('HASH_MISMATCH');
          regularPath(absolute, path.parse(absolute).root, false);
          renameSync(sibling, absolute);
        } catch (error) {
          if (copied) removeOwnedFile(sibling);
          throw error instanceof AppError ? error : new AppError('STORAGE_UNAVAILABLE');
        }
      }
      return { saved: true };
    });
  }

  async select() {
    this.clean();
    const epoch = this.store.currentEpoch;
    const ledgerId = this.store.currentLedgerId;
    const file = await this.dialogs.open();
    if (epoch !== this.store.currentEpoch || ledgerId !== this.store.currentLedgerId) throw new AppError('STALE_EPOCH');
    if (!file) return { selectionToken: null };
    this.clean();
    const artifact = this.freeze(regularPath(file, path.parse(file).root), 'selected.bkdb', this.selections);
    return { selectionToken: artifact.view.artifactId };
  }

  import(token: string, mutationId: string) {
    return this.once(mutationId, { token }, () => {
      const artifact = this.check(this.selections.get(token));
      if (!('tempPath' in artifact)) throw new AppError('BACKUP_INVALID');
      const { root, backupPathOf } = this.store.diagnostics();
      const source = regularPath(artifact.tempPath, root);
      const { payloadSize, certificate } = inspectPortableTrailerFile(source);
      const temp = this.tempPath();
      try {
        const snapshot = copySnapshot(source, temp, payloadSize);
        const hash = snapshot.hash.copy().digest('hex');
        if (certificate) snapshot.hash.update(portableCompletionFrame(certificate));
        if (snapshot.hash.digest('hex') !== artifact.view.sha256) throw new AppError('HASH_MISMATCH');
        if (certificate) persistCompletion(temp, certificate);
        const inspection = inspectBackupArchive(temp, { ...archiveOptions, precomputedFileHash: hash });
        if (!inspection.ok) throw new AppError(inspection.code);
        if (certificate && inspection.archive.success?.version !== COMPLETION_VERSION) throw new AppError('BACKUP_INVALID');

        const id = inspection.archive.manifest.backupId;
        if (!/^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/.test(id)) throw new AppError('BACKUP_INVALID');
        const known = this.store.backupRecord(id);
        if (known && known.archiveHash !== hash) throw new AppError('HASH_MISMATCH');
        const target = regularPath(backupPathOf(id), root, false);
        try { linkSync(temp, target); }
        catch (error) {
          if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error;
          if (sha256File(regularPath(target, root)) !== hash) throw new AppError('HASH_MISMATCH');
        }
        if (certificate) persistCompletion(target, certificate);
        this.store.refreshBackupCatalog();
        this.store.previewRestore(id);
        return { backupId: id };
      } finally {
        removeOwnedFile(temp);
        removeOwnedFile(completionPath(temp));
      }
    });
  }
}
