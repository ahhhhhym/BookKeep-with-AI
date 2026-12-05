interface ReconciliationDependencies<R, D> {
  readonly store: { readonly currentEpoch: string; readonly currentLedgerId: string };
  resetClose(): void;
  notifyCloseCancelled(): void;
  resetImages(): void;
  resetMaintenance(): void;
  recognition: R | null;
  createRecognition(): R;
  dataset: D | null;
  createDataset(): D;
}

/** Restore already committed. Retry failed steps on replay without disturbing healthy services. */
export function createPostRestoreReconciler<
  R extends { shutdown(): void },
  D extends { readonly boundLedgerId: string; resetEpoch(): void; shutdown(): void },
>(deps: ReconciliationDependencies<R, D>): () => void {
  let ledgerId = deps.store.currentLedgerId;
  let epoch = deps.store.currentEpoch;
  const done = new Set(['close reset', 'close notification', 'image cleanup', 'artifact cleanup', 'recognition shutdown']);
  if (deps.recognition) done.add('recognition startup');
  if (deps.dataset?.boundLedgerId === ledgerId) done.add('dataset reconciliation');

  function attempt(step: string, action: () => void): void {
    if (done.has(step)) return;
    try {
      action();
      done.add(step);
    } catch {
      console.warn(`[bookkeep] post-restore ${step} failed`);
    }
  }

  return () => {
    const currentLedgerId = deps.store.currentLedgerId;
    const currentEpoch = deps.store.currentEpoch;
    if (ledgerId !== currentLedgerId || epoch !== currentEpoch) {
      ledgerId = currentLedgerId;
      epoch = currentEpoch;
      done.clear();
    }
    attempt('close reset', () => deps.resetClose());
    if (done.has('close reset')) attempt('close notification', () => deps.notifyCloseCancelled());
    attempt('image cleanup', () => deps.resetImages());
    attempt('artifact cleanup', () => deps.resetMaintenance());
    // Detach the stale service even if its shutdown fails. Creation is independent.
    attempt('recognition shutdown', () => {
      const old = deps.recognition;
      deps.recognition = null;
      try { old?.shutdown(); }
      catch { console.warn('[bookkeep] post-restore recognition shutdown failed'); }
    });
    attempt('recognition startup', () => { deps.recognition = deps.createRecognition(); });
    attempt('dataset reconciliation', () => {
      const old = deps.dataset;
      if (old?.boundLedgerId === currentLedgerId) {
        old.resetEpoch();
        return;
      }
      deps.dataset = null;
      try { old?.shutdown(); }
      catch { console.warn('[bookkeep] post-restore dataset shutdown failed'); }
      deps.dataset = deps.createDataset();
    });
  };
}
