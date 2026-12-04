import type { Proposal } from '../../shared/candidate';
import { isPossibleDuplicate } from '../../shared/duplicate';
import type { Candidate } from '../../shared/imports';
import type { ImportContext } from './import-context';

type Fields = Pick<Proposal, 'amountFen' | 'occurredDate' | 'name' | 'merchant'>;
type Match = Candidate['duplicateMatches'][number];
type Target = { status: string } | (Fields & { deletedAt: string | null; reviewState?: string });

export function findDuplicateMatches(c: ImportContext, r: { id: string; job_id: string; prepared_hash: string; image_asset_id: string; deleted_at?: string | null }, p: Fields) {
    const matches: Match[] = [];
    const fingerprint: (Omit<Match, 'targetVersion'> & { target: Target })[] = [];
    const add = (targetType: Match['targetType'], targetId: string, targetVersion: number, basis: Match['basis'], target: Target) => {
        matches.push({ targetType, targetId, targetVersion, basis });
        fingerprint.push({ targetType, targetId, basis, target });
    };
    for (const j of c.db.prepare<{ id: string; version: number; status: string }>(`SELECT j.id,j.version,j.status FROM import_job j JOIN image_asset a ON a.id=j.image_asset_id
      WHERE j.ledger_id=? AND j.id<>? AND (j.prepared_hash=? OR a.original_hash=(SELECT original_hash FROM image_asset WHERE id=?)) ORDER BY j.id`).all(c.ledgerId, r.job_id, r.prepared_hash, r.image_asset_id)) {
        add('job', j.id, j.version, 'exact_hash', { status: j.status });
    }
    if (p.amountFen === null || p.occurredDate === null || !(p.name || p.merchant)) return { matches, fingerprint };

    for (const t of c.db.prepare<Fields & { id: string; version: number; deletedAt: string | null }>(`SELECT id,version,amount_fen AS amountFen,occurred_date AS occurredDate,name,merchant,deleted_at AS deletedAt
      FROM "transaction" WHERE ledger_id=? AND amount_fen=? AND occurred_date=? AND deleted_at IS NULL AND source_candidate_id IS NOT ? ORDER BY id`).all(c.ledgerId, p.amountFen, p.occurredDate, r.id)) {
        const { id, version, ...target } = t;
        if (isPossibleDuplicate(p, target)) add('transaction', id, version, 'amount_date_name_or_merchant', target);
    }
    // Before v5, the candidate table has no soft-deletion column.
    const undeleted = 'deleted_at' in r ? 'AND deleted_at IS NULL' : '';
    const deletionColumn = undeleted ? 'deleted_at' : 'NULL AS deleted_at';
    for (const o of c.db.prepare<{ id: string; version: number; current_json: string; review_state: string; deleted_at?: string | null }>(`SELECT id,version,current_json,review_state,${deletionColumn} FROM candidate
      WHERE ledger_id=? AND id<>? AND review_state='pending_review' ${undeleted} ORDER BY id`).all(c.ledgerId, r.id)) {
        const { amountFen, occurredDate, name, merchant } = JSON.parse(o.current_json) as Proposal;
        const target = { amountFen, occurredDate, name, merchant, reviewState: o.review_state, deletedAt: o.deleted_at ?? null };
        if (isPossibleDuplicate(p, target)) add('candidate', o.id, o.version, 'amount_date_name_or_merchant', target);
    }
    return { matches, fingerprint };
}
