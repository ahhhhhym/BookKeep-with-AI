/** 会话内滑动窗口限流（settings.saveSecret 专用；重启即清零，不持久化）。 */

export interface RateDecision {
  readonly ok: boolean;
  readonly retryAfterMs: number;
}

export interface RateLimiter {
  tryConsume(now?: number): RateDecision;
  reset(): void;
}

export function createRateLimiter(limit: number, windowMs: number, clock = () => performance.now()): RateLimiter {
  if (!Number.isInteger(limit) || limit <= 0) throw new Error('limit must be a positive integer');
  if (!Number.isFinite(windowMs) || windowMs < 1) throw new Error('windowMs must be at least 1 ms');
  const maxRetryAfterMs = Math.floor(windowMs);
  let timestamps: number[] = [];
  return {
    tryConsume(now: number = clock()): RateDecision {
      if (!Number.isFinite(now)) return { ok: false, retryAfterMs: maxRetryAfterMs };
      timestamps = timestamps.filter((timestamp) => now - timestamp < windowMs);
      if (timestamps.length >= limit) {
        const oldest = timestamps.reduce((earliest, timestamp) => Math.min(earliest, timestamp), now);
        const remaining = windowMs - (now - oldest);
        return { ok: false, retryAfterMs: Math.min(maxRetryAfterMs, Math.max(1, Math.ceil(remaining))) };
      }
      timestamps.push(now);
      return { ok: true, retryAfterMs: 0 };
    },
    reset(): void {
      timestamps = [];
    },
  };
}
