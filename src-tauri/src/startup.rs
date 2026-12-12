use crate::backup;
use crate::envelope::AppError;
use crate::ledger::{now_millis, store::LedgerStore};
use crate::paths::StorageLayout;

pub(crate) fn open_ledger(layout: &StorageLayout) -> Result<LedgerStore, AppError> {
    open_ledger_with_clock(layout, now_millis)
}

pub(crate) fn open_ledger_with_clock(
    layout: &StorageLayout,
    clock: fn() -> i64,
) -> Result<LedgerStore, AppError> {
    // Reconcile only after migration and integrity checks, before settling achievements.
    // A catalog failure must not prevent an otherwise healthy ledger from opening.
    LedgerStore::open(layout, clock, |store| {
        if let Err(error) = backup::reconcile_catalog(store, layout) {
            eprintln!(
                "[bookkeep] backup catalog reconciliation deferred {}",
                error.code()
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::tests::TestDir;

    #[test]
    fn unavailable_catalog_does_not_block_open_or_achievement_initialization() {
        let dir = TestDir::new();
        let layout = StorageLayout::at(dir.0.clone());
        std::fs::create_dir_all(layout.backups.join("catalog.json")).unwrap();
        let mut ledger = open_ledger(&layout).unwrap();
        let context = ledger.write_context().unwrap();
        let initialized: i64 = context
            .db
            .query_row(
                "SELECT count(*) FROM achievement_initialization WHERE ledger_id=?",
                [context.ledger_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(initialized, 1);
    }
}
