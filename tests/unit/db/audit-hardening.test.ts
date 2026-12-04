import { randomUUID } from 'node:crypto';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { collectBusinessViolations } from '../../../src/main/db/integrity';
import { MIGRATIONS, migrateDatabase } from '../../../src/main/db/migrations';
import { openSqlite } from '../../../src/main/db/sqlite';
import { queryTransactions } from '../../../src/main/db/transaction-query';
import {
  createManualTransaction,
  ensureDefaultLedger,
  listTransactions,
  type LedgerServiceContext,
} from '../../../src/main/services/ledger-service';
import { createTokenCodec } from '../../../src/main/services/signed-token';
import {
  checkedTotal, MAX_TOTAL_FEN, statisticsSummary, statisticsTopCategories,
} from '../../../src/main/services/statistics-service';
import { CONTRACT_VERSION } from '../../../src/shared/constants';
import type { TransactionListInput } from '../../../src/shared/entities';
import { AppError } from '../../../src/shared/errors';
import type { StatisticsInput } from '../../../src/shared/statistics';
import { cleanupLayout, createTestLayout, TEST_START, transactionInput } from './helpers';

const clock = () => TEST_START;
const migrationOptions = {
  contractVersion: CONTRACT_VERSION,
  appVersion: '0.2.1-test',
  clock,
  initialMeta: { generationId: randomUUID(), dataEpoch: randomUUID() },
};
const listInput: TransactionListInput = {
  filter: { dateStart: null, dateEnd: null, categoryIds: [], nameQuery: null, deleted: 'active' },
  page: { limit: 1, cursor: null },
};
const year: StatisticsInput = {
  period: 'year', anchorDate: '2026-09-08', categoryIds: [], snapshotRevision: null,
};

let layout: ReturnType<typeof createTestLayout>;
let databasePath: string;
let ctx: LedgerServiceContext;

beforeEach(() => {
  layout = createTestLayout();
  databasePath = path.join(layout.root, 'ledger.db');
  const db = openSqlite(databasePath);
  migrateDatabase(db, migrationOptions);
  const ledger = ensureDefaultLedger(db, clock).ledger!;
  ctx = {
    db, ledgerId: ledger.id, epoch: migrationOptions.initialMeta.dataEpoch, clock,
    cursorCodec: createTokenCodec(Buffer.alloc(32), clock),
  };
});

afterEach(() => {
  vi.restoreAllMocks();
  ctx.db.close();
  cleanupLayout(layout);
});

function expectError(fn: () => unknown, code: string, reason?: string) {
  try {
    fn();
  } catch (error) {
    expect(error).toBeInstanceOf(AppError);
    expect(error).toMatchObject({ code });
    if (reason !== undefined) expect(error).toMatchObject({ details: { reason } });
    return;
  }
  throw new Error('Expected AppError ' + code);
}

describe('M1 交易列表快照', () => {
  it('分页过程中另一连接提交后，游标、明细和聚合仍读取同一旧快照', () => {
    const earlier = createManualTransaction(ctx, transactionInput({ occurredDate: '2026-09-07' }), randomUUID());
    createManualTransaction(ctx, transactionInput(), randomUUID());
    const first = listTransactions(ctx, listInput);
    expect(first.nextCursor).not.toBeNull();

    const writer = openSqlite(databasePath);
    try {
      const verify = ctx.cursorCodec.verify;
      vi.spyOn(ctx.cursorCodec, 'verify').mockImplementationOnce((token, maxLength) => {
        expect(ctx.db.inTransaction).toBe(true);
        createManualTransaction({ ...ctx, db: writer }, transactionInput({ amountFen: 500 }), randomUUID());
        return verify(token, maxLength);
      });
      const page = { ...listInput.page, cursor: first.nextCursor };
      const second = listTransactions(ctx, { ...listInput, page });
      expect(second.items.map((item) => item.id)).toEqual([earlier.data.transaction.id]);
      expect(second).toMatchObject({
        totalCount: 2, filteredTotalFen: '3600', snapshotRevision: first.snapshotRevision,
        dateGroups: [{ date: '2026-09-07', count: 1, totalFen: '1800' }], nextCursor: null,
      });
      expect(ctx.db.inTransaction).toBe(false);
      expectError(() => listTransactions(ctx, { ...listInput, page }), 'SNAPSHOT_STALE', 'CURSOR_SCOPE_MISMATCH');
      expect(ctx.db.inTransaction).toBe(false);
      expect(listTransactions(ctx, listInput)).toMatchObject({ totalCount: 3, filteredTotalFen: '4100' });
    } finally {
      writer.close();
    }
  });

  it('先校验筛选和页参数，成功和失败都保留调用方事务', () => {
    const exec = vi.spyOn(ctx.db, 'exec');
    expectError(() => listTransactions(ctx, {
      ...listInput, filter: { ...listInput.filter, dateStart: 'invalid' },
    }), 'DATE_INVALID');
    expectError(() => listTransactions(ctx, { ...listInput, page: { limit: 0, cursor: null } }), 'FIELD_INVALID');
    expect(exec).not.toHaveBeenCalled();

    ctx.db.exec('BEGIN');
    try {
      expect(listTransactions(ctx, listInput)).toMatchObject({ totalCount: 0, filteredTotalFen: '0' });
      expectError(() => listTransactions(ctx, {
        ...listInput, page: { ...listInput.page, cursor: 'bad' },
      }), 'SNAPSHOT_STALE', 'CURSOR_INVALID');
      expect(exec.mock.calls).toEqual([['BEGIN']]);
      expect(ctx.db.inTransaction).toBe(true);
    } finally {
      ctx.db.exec('ROLLBACK');
    }
  });

  it('启动快照失败时翻译 SQLite 错误', () => {
    vi.spyOn(ctx.db, 'exec').mockImplementationOnce(() => {
      throw Object.assign(new Error('database is locked'), { code: 'SQLITE_BUSY' });
    });
    expectError(() => listTransactions(ctx, listInput), 'DB_BUSY', 'SQLITE_BUSY');
    expect(ctx.db.inTransaction).toBe(false);
  });
});

describe('M2 分类聚合对账', () => {
  it('保留停用分类和空月份，只拒绝包含孤立分类交易的统计范围', () => {
    createManualTransaction(ctx, transactionInput({ amountFen: 200, occurredDate: '2026-08-15' }), randomUUID());
    const september = createManualTransaction(ctx, transactionInput({ amountFen: 300 }), randomUUID());
    ctx.db.prepare("UPDATE category SET enabled = 0 WHERE id = 'cat_food'").run();

    const august = { ...year, pointMonth: '2026-08' };
    expect(statisticsTopCategories(ctx, august)).toMatchObject({
      totalFen: '200', items: [{ categoryId: 'cat_food', totalFen: '200', ratioPercent: '100.00' }],
    });
    expect(statisticsSummary(ctx, year)).toMatchObject({
      totalFen: '500', categoryTotals: [{ categoryId: 'cat_food', totalFen: '500' }],
    });
    expect(statisticsTopCategories(ctx, { ...year, pointMonth: '2026-07' })).toMatchObject({
      totalFen: '0', items: [],
    });

    ctx.db.pragma('foreign_keys = OFF');
    ctx.db.prepare('UPDATE "transaction" SET category_id = ? WHERE id = ?')
      .run('missing', september.data.transaction.id);

    expect(statisticsTopCategories(ctx, august).totalFen).toBe('200');
    for (const read of [
      () => statisticsSummary(ctx, year),
      () => statisticsTopCategories(ctx, { ...year, pointMonth: null }),
      () => statisticsTopCategories(ctx, { ...year, pointMonth: '2026-09' }),
    ]) {
      expectError(read, 'INTEGRITY_ERROR', 'CATEGORY_TOTAL_MISMATCH');
    }
  });
});

describe('M4 schema 实物与版本元数据', () => {
  it('拒绝 user_version 不一致，并保留两个 SCHEMA_TOO_NEW 的优先顺序', () => {
    expect(collectBusinessViolations(ctx.db)).toEqual([]);
    ctx.db.pragma('user_version = 4');
    expect(collectBusinessViolations(ctx.db)).toEqual(['USER_VERSION_MISMATCH']);
    expectError(() => migrateDatabase(ctx.db, migrationOptions), 'INTEGRITY_ERROR', 'USER_VERSION_MISMATCH');

    ctx.db.pragma('user_version = 6');
    expectError(() => migrateDatabase(ctx.db, migrationOptions), 'SCHEMA_TOO_NEW', 'USER_VERSION_TOO_NEW');
    ctx.db.prepare('UPDATE app_meta SET db_schema_version = 7').run();
    expectError(() => migrateDatabase(ctx.db, migrationOptions), 'SCHEMA_TOO_NEW', 'DB_SCHEMA_7');
  });

  it('允许更高版本的失败记录，拒绝已完成记录', () => {
    const insert = ctx.db.prepare(
      'INSERT INTO migration_record (id, from_version, to_version, app_version, checksum, status, created_at) ' +
      'VALUES (?, 5, 6, ?, ?, ?, ?)',
    );
    const add = (status: string) =>
      insert.run(randomUUID(), migrationOptions.appVersion, '0'.repeat(64), status, new Date(clock()).toISOString());
    add('failed');
    expect(migrateDatabase(ctx.db, migrationOptions).state).toBe('clean');
    add('completed');
    expectError(() => migrateDatabase(ctx.db, migrationOptions), 'INTEGRITY_ERROR', 'MIGRATION_RECORD_AHEAD');
  });

  it.each(['app_meta', 'ledger', 'category', 'transaction', 'audit_event', 'mutation_receipt', 'backup_record', 'migration_record'])(
    '缺少 v1 基础表 %s 时直接返回违规码',
    (table) => {
      ctx.db.pragma('foreign_keys = OFF');
      ctx.db.exec('DROP TABLE "' + table + '"');
      expect(collectBusinessViolations(ctx.db)).toEqual(['SCHEMA_TABLES_MISSING']);
      if (table === 'migration_record') {
        expectError(() => migrateDatabase(ctx.db, migrationOptions), 'INTEGRITY_ERROR', 'SCHEMA_TABLES_MISSING');
      }
    },
  );

  it.each([
    [2, 'image_asset'], [2, 'import_job'], [2, 'candidate'],
    [3, 'review_posting'], [3, 'review_event'],
    [4, 'achievement_initialization'], [4, 'achievement_fact'], [4, 'achievement_activity_day'],
    [4, 'achievement_unlock'], [4, 'achievement_notice'], [4, 'achievement_notice_item'],
    [4, 'achievement_diagnostic'], [5, 'candidate_lifecycle_event'],
  ] as const)('内建 v%i 应用后发现 %s 缺失', (version, table) => {
    ctx.db.pragma('foreign_keys = OFF');
    ctx.db.exec('DROP TABLE ' + table);
    expect(collectBusinessViolations(ctx.db)).toContain('SCHEMA_TABLES_MISSING:v' + version);
  });

  it('接受没有导入表的自定义 v2，但发现 AI 交易缺少审批表时报告违规', () => {
    const db = openSqlite(':memory:');
    try {
      const options = {
        ...migrationOptions,
        migrations: [MIGRATIONS[0], {
          version: 2, name: 'test-upgrade-flag', sql: 'ALTER TABLE ledger ADD COLUMN test_flag INTEGER DEFAULT 0;',
        }],
      };
      migrateDatabase(db, options);
      const ledger = ensureDefaultLedger(db, clock).ledger!;
      expect(migrateDatabase(db, options).state).toBe('clean');
      expect(collectBusinessViolations(db)).toEqual([]);

      createManualTransaction({ ...ctx, db, ledgerId: ledger.id }, transactionInput(), randomUUID());
      db.prepare('UPDATE "transaction" SET source = ?, source_candidate_id = ?').run('ai', randomUUID());
      expect(collectBusinessViolations(db)).toEqual(['AI_REVIEW_TABLES_MISSING']);
    } finally {
      db.close();
    }
  });
});

describe('L2 聚合金额', () => {
  it.each(['', '-1', '300.5', '1e2', ' 2', '2\n', '乱码'])('拒绝异常聚合文本 %j', (amount) => {
    expectError(() => checkedTotal(['10', amount]), 'INTEGRITY_ERROR', 'AMOUNT_AGGREGATE_INVALID');
  });

  it('允许整数上界与零，拒绝单值和累计超界', () => {
    expect(checkedTotal(['00', MAX_TOTAL_FEN.toString()])).toBe(MAX_TOTAL_FEN);
    expectError(() => checkedTotal([(MAX_TOTAL_FEN + 1n).toString()]), 'AMOUNT_TOTAL_OVERFLOW');
    expectError(() => checkedTotal([MAX_TOTAL_FEN.toString(), '1']), 'AMOUNT_TOTAL_OVERFLOW');
  });

  it.each([[300.5], [-1]])('拒绝交易列表和统计中的非整数金额 %s', (amount) => {
    createManualTransaction(ctx, transactionInput(), randomUUID());
    // 用宽松的临时表模拟损坏数据，正式 schema 的 STRICT 约束仍在。
    ctx.db.exec('CREATE TEMP TABLE "transaction" AS SELECT * FROM main."transaction"');
    ctx.db.prepare('UPDATE "transaction" SET amount_fen = ?').run(amount);
    expectError(() => listTransactions(ctx, listInput), 'INTEGRITY_ERROR', 'AMOUNT_AGGREGATE_INVALID');
    expectError(() => statisticsSummary(ctx, year), 'INTEGRITY_ERROR', 'AMOUNT_AGGREGATE_INVALID');
  });

  it('列表查询、服务入口与统计一致翻译 SQLite SUM 整数溢出', () => {
    const first = createManualTransaction(ctx, transactionInput(), randomUUID());
    createManualTransaction(ctx, transactionInput({ amountFen: 1 }), randomUUID());
    ctx.db.exec('PRAGMA ignore_check_constraints = ON');
    ctx.db.prepare('UPDATE "transaction" SET amount_fen = ? WHERE id = ?')
      .run(MAX_TOTAL_FEN, first.data.transaction.id);
    expectError(() => queryTransactions(ctx.db, ctx.ledgerId, listInput.filter, { offset: 0, limit: 1 }),
      'AMOUNT_TOTAL_OVERFLOW');
    expectError(() => listTransactions(ctx, listInput), 'AMOUNT_TOTAL_OVERFLOW');
    expectError(() => statisticsSummary(ctx, year), 'AMOUNT_TOTAL_OVERFLOW');
    expect(ctx.db.inTransaction).toBe(false);
  });
});

describe('L4 修订号与收据回放', () => {
  it('精确区分安全上界、超界、负数与非整数修订号', () => {
    ctx.db.pragma('ignore_check_constraints = ON');
    const update = ctx.db.prepare('UPDATE ledger SET data_revision = ?');
    update.run(BigInt(Number.MAX_SAFE_INTEGER));
    expect(collectBusinessViolations(ctx.db)).toEqual([]);
    update.run(BigInt(Number.MAX_SAFE_INTEGER) + 1n);
    expect(collectBusinessViolations(ctx.db)).toContain('REVISION_OUT_OF_RANGE');
    update.run(-1n);
    expect(collectBusinessViolations(ctx.db)).toContain('REVISION_NEGATIVE');
    ctx.db.exec('CREATE TEMP TABLE ledger AS SELECT * FROM main.ledger');
    ctx.db.prepare('UPDATE ledger SET data_revision = ?').run('1.5');
    expect(collectBusinessViolations(ctx.db)).toContain('REVISION_INVALID');
  });

  it('保留原提交修订号，兼容旧快照，拒绝损坏 JSON 和不一致的修订号', () => {
    const id = randomUUID();
    const replay = () => createManualTransaction(ctx, transactionInput(), id);
    const first = replay();
    createManualTransaction(ctx, transactionInput({ amountFen: 301 }), randomUUID());
    expect(replay()).toEqual({
      ...first, replayed: true, data: { ...first.data, replayed: true },
    });

    ctx.db.exec('DROP TRIGGER trg_receipt_no_update');
    const update = ctx.db.prepare(
      'UPDATE mutation_receipt SET result_snapshot_json = ?, revision_at_commit = ? WHERE mutation_id = ?',
    );
    const { committedRevision, ...legacy } = first.data;
    const legacyJson = JSON.stringify(legacy);
    update.run(legacyJson, committedRevision, id);
    expect(replay()).toMatchObject({
      data: { replayed: true, committedRevision }, revision: committedRevision, replayed: true,
    });

    for (const invalid of ['{', 'null', '[]', '1', '"text"']) {
      update.run(invalid, committedRevision, id);
      expectError(replay, 'INTEGRITY_ERROR', 'RECEIPT_SNAPSHOT_INVALID');
    }
    for (const invalid of [null, -1, 1.5, '1', 2, Number.MAX_SAFE_INTEGER + 1]) {
      update.run(JSON.stringify({ ...legacy, committedRevision: invalid }), committedRevision, id);
      expectError(replay, 'INTEGRITY_ERROR', 'RECEIPT_REVISION_INVALID');
    }

    ctx.db.pragma('ignore_check_constraints = ON');
    for (const invalid of [-1n, BigInt(Number.MAX_SAFE_INTEGER) + 1n]) {
      update.run(legacyJson, invalid, id);
      expectError(replay, 'INTEGRITY_ERROR', 'RECEIPT_REVISION_INVALID');
    }
    expect(listTransactions(ctx, listInput)).toMatchObject({ totalCount: 2, snapshotRevision: 2 });
  });
});
