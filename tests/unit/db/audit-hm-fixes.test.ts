import { randomUUID } from 'node:crypto';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { normalizeCandidateOutput, type CandidateOutput, type Proposal } from '../../../src/shared/candidate';
import { IMPORT_PROMPT, NOTICE_VERSION, type Job, type StartInput } from '../../../src/shared/imports';
import { CHANNEL_SPECS } from '../../../src/shared/ipc';
import type { EditableFields, ReviewCandidate, ReviewUpdate } from '../../../src/shared/review';
import { LedgerStore } from '../../../src/main/services/ledger-store';
import type { ImageService } from '../../../src/main/services/image-service';
import { RecognitionService, type RecognitionOptions } from '../../../src/main/services/recognition-service';
import type { ReviewService } from '../../../src/main/services/review-service';
import { SecretStore } from '../../../src/main/services/settings/ai-settings';
import { cleanupLayout, createTestLayout, storeOptions, transactionInput } from './helpers';
import { approve, clock, confirmed, page, proposal, source } from './review-fixture';

let store: LedgerStore;
let layout: ReturnType<typeof createTestLayout>;
let queue: RecognitionService | undefined;
beforeEach(() => {
  layout = createTestLayout();
  store = LedgerStore.open(storeOptions(layout, clock));
});
afterEach(() => {
  queue?.shutdown();
  queue = undefined;
  store.close();
  cleanupLayout(layout);
});

const output = (...candidates: Proposal[]): CandidateOutput => ({ schemaVersion: 'bk-candidate.v1', candidates, warnings: [] });
const evidence = (field: string, text: string | null): Proposal['evidence'][number] => ({
  field, text, source: 'image', region: text === null ? { x: 0, y: 0, width: 1, height: 1 } : null,
});
const edit = (review: ReviewService, c: ReviewCandidate, patch: Partial<EditableFields>) =>
  review.update({ id: c.id, expectedVersion: c.version, action: 'edit', patch, reason: '人工核对原始付款' }, randomUUID());
const distinct = (review: ReviewService, c: ReviewCandidate) =>
  review.update({ id: c.id, expectedVersion: c.version, action: 'resolve_duplicate', duplicateResolution: 'distinct', reviewDigest: c.reviewDigest, reason: '确认是独立付款' }, randomUUID());
const resolveWarning = (review: ReviewService, c: ReviewCandidate, warningCode: string, field: string | null) =>
  review.update({ id: c.id, expectedVersion: c.version, action: 'resolve_warning', warningCode, field, reviewDigest: c.reviewDigest, reason: '核对了付款证据' }, randomUUID());
const createQueue = (images: ImageService, execute?: RecognitionOptions['execute']) => {
  const secrets = new SecretStore(layout.secrets, {
    isEncryptionAvailable: () => false, encryptString: () => Buffer.alloc(0), decryptString: () => '',
  });
  queue = new RecognitionService(store, images, secrets, { clock, execute });
  return queue;
};
const status = (q: RecognitionService, id: string) => q.status({ jobId: id, statusFilter: [], page }) as Job;
const startInput = (imageAssetId: string, preparedHash: string, forceNew = false): StartInput => ({
  images: [{ imageAssetId, preparedHash }], uploadConsent: [{ preparedHash, confirmed: true, noticeVersion: NOTICE_VERSION }],
  provider: 'mock', promptVersion: IMPORT_PROMPT, forceNew, reason: forceNew ? '重测同一来源' : null,
});

it('H1 blocks every same-job companion of a total across group keys and allows audited correction', async () => {
  const { review, candidates } = await source(store, [
    proposal({ name: '合计', amountBasis: 'paid_total', groupKey: 'total' }),
    proposal({ name: '明细', groupKey: 'detail' }),
  ]);
  for (const c of candidates) {
    expect(c.blocking).toBe(true);
    expect(c.warnings).toContainEqual(expect.objectContaining({ code: 'TOTAL_DETAIL_AMBIGUOUS' }));
    expect(review.get(c.id).blockingReasons).toContain('TOTAL_DETAIL_AMBIGUOUS');
    expect(() => approve(review, c.id)).toThrow('REVIEW_INCOMPLETE');
  }
  edit(review, review.get(candidates[0]!.id), { amountBasis: 'line_payment' });
  for (const c of candidates) {
    const v = review.get(c.id);
    expect(v.blockingReasons).not.toContain('TOTAL_DETAIL_AMBIGUOUS');
    expect(resolveWarning(review, v, 'TOTAL_DETAIL_AMBIGUOUS', 'amountBasis').blocking).toBe(false);
  }
  const audit = store.withImports(false, c => c.db.prepare<{ reason: string }>("SELECT reason FROM review_event WHERE action='edit'").get());
  expect(audit?.reason).toBe('人工核对原始付款');
});

it('H1 also blocks two totals and releases the live conflict when one is deleted', async () => {
  const { review, candidates } = await source(store, [
    proposal({ name: '甲合计', amountBasis: 'paid_total' }),
    proposal({ name: '乙合计', amountBasis: 'paid_total' }),
  ]);
  const [a, b] = candidates;
  expect(review.get(a!.id).blockingReasons).toContain('TOTAL_DETAIL_AMBIGUOUS');
  review.deleteCandidate({ id: b!.id, expectedVersion: b!.version }, randomUUID());
  expect(resolveWarning(review, review.get(a!.id), 'TOTAL_DETAIL_AMBIGUOUS', 'amountBasis').blocking).toBe(false);
});

it('H1/M4 recognizes the same original with a different prepared hash and enforces single approval', async () => {
  const { images, job, review } = await source(store, [proposal({ name: '原图消费' })]);
  const image = await images.prepare({
    imageAssetId: job.imageAssetId, expectedVersion: 1, crop: { x: 0, y: 0, width: 90, height: 90 }, masks: [], retainOriginal: true,
  }, randomUUID());
  expect(image.preparedHash).not.toBe(job.preparedHash);
  const q = createQueue(images, async () => output(proposal({ name: '重新裁切消费' })));
  const recropped = q.start(startInput(image.id, image.preparedHash!), randomUUID()).jobs[0]!;
  await vi.waitFor(() => expect(status(q, recropped.id).status).toBe('completed'));
  const imported = q.candidates({ jobId: recropped.id, page }).items[0]!;
  const v = review.get(imported.id);
  expect(imported.duplicateMatches).toEqual(v.duplicateMatches);
  expect(v.duplicateMatches).toEqual([expect.objectContaining({ targetId: job.id, basis: 'exact_hash' })]);
  expect(v.highRisk).toBe(true);
  expect(v.blockingReasons).toContain('DUPLICATE_UNRESOLVED');
  const resolved = distinct(review, v);
  expect(resolved.blocking).toBe(false);
  expect(review.preview([confirmed(resolved)]).count).toBe(0);
  expect(approve(review, v.id).count).toBe(1);
});

it('H2 rejects array-coerced enum values through each IPC payload validator', () => {
  const id = randomUUID();
  const editInput = { id, expectedVersion: 1, action: 'edit', reason: '核对' };
  for (const [field, valid] of Object.entries({ timePrecision: 'date', transactionKind: 'expense', amountBasis: 'line_payment' })) {
    const validate = CHANNEL_SPECS.candidateUpdate.request.validatePayload!;
    expect(validate({ ...editInput, patch: { [field]: valid } })).toEqual([]);
    expect(validate({ ...editInput, patch: { [field]: [valid] } })).not.toEqual([]);
  }
  const duplicateInput = { ...editInput, action: 'resolve_duplicate', reviewDigest: 'a'.repeat(64) };
  const start = startInput(id, 'a'.repeat(64));
  const cases = [
    [CHANNEL_SPECS.candidateUpdate, duplicateInput, 'duplicateResolution', 'distinct', ['distinct']],
    [CHANNEL_SPECS.imageImport, { selectionTokens: [id] }, 'retention', 'keep_original', ['keep_original']],
    [CHANNEL_SPECS.imageResource, { imageAssetId: id }, 'variant', 'prepared', ['prepared']],
    [CHANNEL_SPECS.recognitionStart, start, 'provider', 'mock', ['mock']],
    [CHANNEL_SPECS.recognitionStatus, { jobId: null, page }, 'statusFilter', ['completed'], [['completed']]],
    [CHANNEL_SPECS.candidateList, { jobId: null, page }, 'reviewStates', ['pending_review'], [['pending_review']]],
  ] as const;
  for (const [spec, base, field, valid, invalid] of cases) {
    expect(spec.request.validatePayload!({ ...base, [field]: valid })).toEqual([]);
    expect(spec.request.validatePayload!({ ...base, [field]: invalid })).not.toEqual([]);
  }
});

it('H2 validates direct service edits, protects non-editable fields and blocks malformed historical basis', async () => {
  const { review, candidates } = await source(store, [proposal({ warnings: [{ code: 'OTHER', message: '核对', field: null }] })]);
  const c = review.get(candidates[0]!.id);
  const invalid = [
    [{ timePrecision: ['date'] }, 'DATE_INVALID'],
    [{ timePrecision: null }, 'DATE_INVALID'],
    [{ transactionKind: ['expense'] }, 'FIELD_INVALID'],
    [{ amountBasis: ['line_payment'] }, 'FIELD_INVALID'],
    [{ amountBasis: 'unknown' }, 'FIELD_INVALID'],
    [{ groupKey: ['x'] }, 'FIELD_INVALID'],
    [{ groupKey: 'contains space' }, 'FIELD_INVALID'],
  ] as const;
  for (const [patch, error] of invalid) expect(() => edit(review, c, patch as unknown as EditableFields)).toThrow(error);
  const clean = edit(review, c, { name: '人工更正', groupKey: 'x'.repeat(64), evidence: [] } as Partial<EditableFields>);
  expect(clean.current.evidence).toEqual(c.current.evidence);
  expect(clean.version).toBe(c.version + 1);
  expect(() => review.update({
    id: clean.id, expectedVersion: clean.version, action: 'resolve_duplicate', reviewDigest: clean.reviewDigest,
    duplicateResolution: ['distinct'], reason: '测试运行时值',
  } as unknown as ReviewUpdate, randomUUID())).toThrow('FIELD_INVALID');
  store.withImports(true, ctx => ctx.db.prepare('UPDATE candidate SET current_json=? WHERE id=?')
    .run(JSON.stringify({ ...clean.current, amountBasis: ['line_payment'] }), clean.id));
  const malformed = review.get(c.id);
  expect(malformed.blockingReasons).toContain('TOTAL_DETAIL_AMBIGUOUS');
  expect(() => resolveWarning(review, malformed, 'OTHER', null)).toThrow('REVIEW_INCOMPLETE');
  expect(edit(review, malformed, { amountBasis: 'line_payment', groupKey: null }).blockingReasons).not.toContain('TOTAL_DETAIL_AMBIGUOUS');
});

it('M1 requires text evidence and clears guessed core fields while preserving the original proposal', async () => {
  const noText = { ...proposal({ occurredTime: '09:05', timePrecision: 'minute' }), evidence: [
    evidence('occurredDate', '订单号 2026 / 交易日 9月9日'), evidence('name', '   '),
    evidence('amountFen', null), evidence('categoryId', null),
  ] };
  const normalized = normalizeCandidateOutput(output(noText)).candidates[0]!;
  expect(normalized.blocking).toBe(true);
  expect(normalized.warnings.filter(w => w.code === 'EVIDENCE_MISSING').map(w => w.field))
    .toEqual(['amountFen', 'name', 'categoryId', 'occurredTime']);
  const { candidates } = await source(store, [noText]);
  const c = candidates[0]!;
  expect(c.proposal).toEqual(noText);
  expect(c.current).toMatchObject({ amountFen: null, name: null, occurredDate: null, occurredTime: null, timePrecision: 'unknown' });
  expect(c.warnings.map(w => w.code)).toEqual(expect.arrayContaining(['DATE_UNCERTAIN', 'AMOUNT_AMBIGUOUS', 'NAME_UNKNOWN', 'EVIDENCE_MISSING']));
  expect(c.blocking).toBe(true);
});

it('M1 accepts common receipt formats and drops only unsupported minute precision or amount', async () => {
  const validFormats = [
    ['2026-09-09 09:05', '¥44.26', 4426],
    ['2026/9/9 9:05', '¥1,234.56', 123456],
    ['2026.9.9 09：05', '实付20元', 2000],
    ['2026年9月9日9时05分', '实付20.0元', 2000],
    ['20260909 9点05分', '实付20.00元', 2000],
    ['2026/9/9 09:05:15', '9900', 9900],
    ['2026-09-09 09:05', '-44.26', 4426],
    ['2026-09-09 09:05', '-¥18.00', 1800],
  ] as const;
  const proposals = validFormats.map(([date, amount, amountFen], i) => {
    const p = proposal({ name: '消费' + i, amountFen, occurredTime: '09:05', timePrecision: 'minute' });
    p.evidence = [...p.evidence.filter(e => e.field !== 'occurredDate' && e.field !== 'amountFen'), evidence('occurredDate', date), evidence('amountFen', amount)];
    return p;
  });
  const wrong = proposal({ name: '时分不匹配', occurredTime: '09:05', timePrecision: 'minute', amountFen: 4426 });
  wrong.evidence = [...wrong.evidence.filter(e => e.field !== 'amountFen'), evidence('amountFen', '144.26'), evidence('occurredTime', '19:05')];
  const discountOnly = proposal({ name: '优惠误充金额', occurredTime: '09:05', timePrecision: 'minute', amountFen: 500 });
  discountOnly.evidence = [...discountOnly.evidence.filter(e => e.field !== 'amountFen'), evidence('amountFen', '优惠-5.00'), evidence('occurredTime', '09:05')];
  const { candidates } = await source(store, [...proposals, wrong, discountOnly]);
  for (const [i, c] of candidates.slice(0, proposals.length).entries()) {
    expect(c.current).toEqual(proposals[i]);
    expect(c.blocking).toBe(false);
  }
  const invalid = candidates.at(-2)!;
  expect(invalid.current).toMatchObject({ occurredDate: wrong.occurredDate, occurredTime: null, timePrecision: 'date', amountFen: null });
  expect(invalid.warnings).toContainEqual(expect.objectContaining({ code: 'DATE_UNCERTAIN', field: 'occurredTime' }));
  const discount = candidates.at(-1)!;
  expect(discount.current.amountFen).toBeNull();
  expect(discount.warnings).toContainEqual(expect.objectContaining({ code: 'AMOUNT_AMBIGUOUS', field: 'amountFen' }));
});

it('M2 replaying a committed cancellation does not abort a later retry generation', async () => {
  const { images, job } = await source(store, []);
  const attempts: { signal: AbortSignal; finish: (result: CandidateOutput) => void }[] = [];
  const q = createQueue(images, request => new Promise(finish => attempts.push({ signal: request.signal, finish })));
  const input = startInput(job.imageAssetId, job.preparedHash, true);
  const id = q.start(input, randomUUID()).jobs[0]!.id;
  const processing = status(q, id);
  const cancelInput = { jobId: id, expectedVersion: processing.version };
  const key = randomUUID();
  const cancelled = q.cancel(cancelInput, key);
  expect(attempts[0]?.signal.aborted).toBe(true);
  q.retry({ jobId: id, expectedVersion: cancelled.version, uploadConsent: input.uploadConsent[0]!, possibleChargeAccepted: true }, randomUUID());
  await vi.waitFor(() => expect(attempts).toHaveLength(2));
  const retry = status(q, id);
  expect(retry.generation).toBeGreaterThan(cancelled.generation);
  expect(q.cancel(cancelInput, key)).toEqual(cancelled);
  expect(status(q, id)).toEqual(retry);
  expect(attempts[1]?.signal.aborted).toBe(false);
  attempts[0]!.finish(output(proposal({ name: '过期结果' })));
  attempts[1]!.finish(output(proposal({ name: '重试结果' })));
  await vi.waitFor(() => expect(status(q, id).status).toBe('completed'));
  expect(q.candidates({ jobId: id, page }).items.map(c => c.current.name)).toEqual(['重试结果']);
});

it('M3 mutually matching line payments retain both confirmations and can batch commit', async () => {
  const { review, candidates } = await source(store, [proposal(), proposal()]);
  const [a, b] = candidates;
  expect(a!.warnings).toEqual([]);
  expect(b!.warnings).toEqual([]);
  expect(a!.duplicateMatches[0]).toMatchObject({ targetId: b!.id, targetVersion: 1 });
  expect(b!.duplicateMatches[0]).toMatchObject({ targetId: a!.id, targetVersion: 1 });
  const left = distinct(review, review.get(a!.id));
  const right = distinct(review, review.get(b!.id));
  const refreshed = review.get(left.id);
  expect(refreshed.reviewDigest).toBe(left.reviewDigest);
  expect(refreshed.duplicateResolution).toBe('distinct');
  expect(refreshed.duplicateMatches[0]?.targetVersion).toBe(right.version);
  const preview = review.preview([confirmed(left), confirmed(right)]);
  expect(preview).toMatchObject({ count: 2, excluded: [], totalFen: '19800' });
  expect(review.approve({ mode: 'commit', previewToken: preview.previewToken! }, randomUUID())).toMatchObject({ count: 2, totalFen: '19800' });
});

it('M3 preserves warning confirmation across version-only changes and invalidates it on a relevant edit', async () => {
  const { review, candidates } = await source(store, [
    proposal({ merchant: '甲', warnings: [{ code: 'OTHER', message: '需复核', field: null }] }),
    proposal({ merchant: '乙' }),
  ]);
  const id = candidates[0]!.id;
  const warningResolved = resolveWarning(review, review.get(id), 'OTHER', null);
  const left = distinct(review, warningResolved);
  const right = distinct(review, review.get(candidates[1]!.id));
  expect(review.get(id)).toMatchObject({ reviewDigest: left.reviewDigest, resolvedWarnings: ['OTHER:'], duplicateResolution: 'distinct' });
  edit(review, right, { merchant: '丙' }); // Still matches on name.
  expect(review.get(id)).toMatchObject({ resolvedWarnings: [], duplicateResolution: null });
});

it('M4 uses normalized names for both target types, preserves historical rows and drops deleted matches', async () => {
  const existing = await source(store, [proposal({ name: 'Lunch' })]);
  const old = existing.candidates[0]!;
  const row = () => store.withImports(false, c => c.db.prepare('SELECT version,duplicates_json,blocking,updated_at FROM candidate WHERE id=?').get(old.id));
  const before = row();
  const tx = store.createTransaction(transactionInput({ amountFen: 9900, occurredDate: '2026-09-09', name: 'lunch' }), randomUUID()).transaction;
  const recent = await source(store, [proposal({ name: ' LUNCH ' })]);
  const fresh = recent.candidates[0]!;
  const q = createQueue(recent.images);
  expect(row()).toEqual(before);
  const read = (id: string) => q.candidates({ jobId: null, page }).items.find(c => c.id === id)!;
  expect(read(old.id).duplicateMatches).toEqual(existing.review.get(old.id).duplicateMatches);
  expect(read(fresh.id).duplicateMatches).toEqual(fresh.duplicateMatches);
  expect(fresh.duplicateMatches).toEqual([
    { targetId: tx.id, targetType: 'transaction', basis: 'amount_date_name_or_merchant', targetVersion: tx.version },
    { targetId: old.id, targetType: 'candidate', basis: 'amount_date_name_or_merchant', targetVersion: old.version },
  ]);
  expect(read(old.id).blocking).toBe(true);
  const resolved = distinct(recent.review, recent.review.get(fresh.id));
  store.softDeleteTransaction({ id: tx.id, expectedVersion: tx.version }, randomUUID());
  expect(recent.review.get(fresh.id).reviewDigest).not.toBe(resolved.reviewDigest);
  expect(read(fresh.id).duplicateMatches.map(m => m.targetId)).toEqual([old.id]);
  existing.review.deleteCandidate({ id: old.id, expectedVersion: old.version }, randomUUID());
  expect(recent.review.list({ jobId: fresh.jobId, page }, q).items[0]?.duplicateMatches).toEqual([]);
  expect(read(fresh.id)).toMatchObject({ duplicateMatches: [], blocking: false });
  const posted = approve(recent.review, fresh.id).transactions[0]!;
  expect(posted.sourceCandidateId).toBe(fresh.id);
  expect(read(fresh.id).duplicateMatches).toEqual([]);
});
