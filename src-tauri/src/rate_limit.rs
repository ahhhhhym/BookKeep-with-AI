use crate::envelope::AppError;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(crate) const SECRET_SUBMIT_RATE_LIMIT: usize = 5;
pub(crate) const PROBE_RATE_LIMIT: usize = 6;
const WINDOW: Duration = Duration::from_secs(60);

pub(crate) struct RateLimiter {
    limit: usize,
    timestamps: VecDeque<Instant>,
}

impl RateLimiter {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            timestamps: VecDeque::new(),
        }
    }

    pub(crate) fn consume(&mut self, code: &'static str) -> Result<(), AppError> {
        self.consume_at(Instant::now(), code)
    }

    fn consume_at(&mut self, now: Instant, code: &'static str) -> Result<(), AppError> {
        while self
            .timestamps
            .front()
            .is_some_and(|&time| now.saturating_duration_since(time) >= WINDOW)
        {
            self.timestamps.pop_front();
        }
        if let Some(&oldest) = self
            .timestamps
            .front()
            .filter(|_| self.timestamps.len() >= self.limit)
        {
            let remaining = WINDOW - now.saturating_duration_since(oldest);
            return Err(AppError::new(code)
                .with_retry_after(remaining.as_nanos().div_ceil(1_000_000) as u64));
        }
        self.timestamps.push_back(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_each_entry_at_the_sliding_boundary_and_rounds_up() {
        let now = Instant::now();
        let mut limiter = RateLimiter::new(2);
        let code = "PROVIDER_RATE_LIMIT";
        limiter.consume_at(now, code).unwrap();
        limiter
            .consume_at(now + Duration::from_secs(1), code)
            .unwrap();
        let near = now + WINDOW - Duration::from_micros(1);
        assert_eq!(
            limiter
                .consume_at(near, code)
                .unwrap_err()
                .to_payload()
                .retry_after_ms,
            Some(1)
        );
        limiter.consume_at(now + WINDOW, code).unwrap();
        assert_eq!(
            limiter
                .consume_at(now + WINDOW, code)
                .unwrap_err()
                .to_payload()
                .retry_after_ms,
            Some(1000)
        );
    }
}
