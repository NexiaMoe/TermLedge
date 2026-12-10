use std::time::Duration;

const SCHEDULE_SECS: [u64; 6] = [1, 2, 4, 8, 16, 30];

#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    attempt: usize,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl ReconnectBackoff {
    pub fn new() -> Self {
        Self { attempt: 0 }
    }

    /// Returns `(attempt_number_1_based, delay)` following `1, 2, 4, 8, 16, 30 s` capped at 30s.
    pub fn next_delay(&mut self) -> (u32, Duration) {
        let secs = SCHEDULE_SECS[self.attempt.min(SCHEDULE_SECS.len() - 1)];
        self.attempt += 1;
        (self.attempt as u32, Duration::from_secs(secs))
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_schedule_caps_at_30s() {
        let mut b = ReconnectBackoff::new();
        let got: Vec<u64> = (0..8).map(|_| b.next_delay().1.as_secs()).collect();
        assert_eq!(got, vec![1, 2, 4, 8, 16, 30, 30, 30]);
        b.reset();
        assert_eq!(b.next_delay(), (1, Duration::from_secs(1)));
    }
}
