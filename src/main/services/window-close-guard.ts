import { AppError } from '../../shared/errors';

export interface CloseRequest { requestId: string; dataEpoch: string }

/** One outstanding request per owner, and a one-use permit; no timeout ever grants it. */
export class CloseHandshake {
  private ready = false;
  private acknowledged = false;
  private pending: CloseRequest | null = null;

  constructor(
    private readonly epoch: () => string,
    private readonly send: (request: CloseRequest) => void,
    private readonly close: () => void,
    private readonly uuid: () => string,
    private readonly hooks: { onCleared?: (request: CloseRequest) => void } = {},
  ) {}

  setReady(ready: boolean): CloseRequest | null {
    this.ready = ready;
    if (!ready) {
      const interrupted = this.pending;
      this.reset();
      return interrupted;
    }
    if (this.pending) this.acknowledged = true;
    return null;
  }

  request(): boolean {
    const epoch = this.epoch();
    if (this.pending && this.pending.dataEpoch !== epoch) this.reset();
    if (this.pending) return true;
    if (!this.ready) return false;
    this.pending = { requestId: this.uuid(), dataEpoch: epoch };
    this.send(this.pending);
    return true;
  }

  resolve(requestId: string, epoch: string, decision: 'allow' | 'cancel'): void {
    if (!this.pending || this.pending.requestId !== requestId || this.pending.dataEpoch !== epoch || epoch !== this.epoch())
      throw new AppError('STATE_CONFLICT');
    this.reset();
    if (decision === 'allow') this.close();
  }

  reset(): void {
    const request = this.pending;
    this.pending = null;
    this.acknowledged = false;
    if (request) this.hooks.onCleared?.(request);
  }

  get currentRequest(): CloseRequest | null { return this.pending; }
  get awaitingResponse(): boolean { return this.pending !== null && !this.acknowledged; }
  get outstanding(): boolean { return this.pending !== null; }
}
