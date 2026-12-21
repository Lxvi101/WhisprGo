//! Coalesced, monotonic progress reporting.
//!
//! Network progress can arrive for every response chunk. Publishing at that
//! rate only creates needless view work, so values are capped at ten per
//! second, while the first value and completion are always delivered at once.

use std::time::{Duration, Instant};

use parking_lot::Mutex;

pub(crate) const MIN_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct ProgressRelay<F> {
    output: F,
    state: Mutex<RelayState>,
}

#[derive(Default)]
struct RelayState {
    last_emission: Option<Instant>,
    highest: f64,
    completed: bool,
}

impl<F: Fn(f64)> ProgressRelay<F> {
    pub fn new(output: F) -> Self {
        Self {
            output,
            state: Mutex::new(RelayState::default()),
        }
    }

    pub fn send(&self, value: f64) {
        self.send_at(value, Instant::now());
    }

    /// Never goes backwards: a restarted file keeps the bar where it was
    /// until the download catches up again.
    pub fn send_at(&self, value: f64, now: Instant) {
        let value = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let emit = {
            let mut state = self.state.lock();
            let value = value.max(state.highest);
            state.highest = value;
            let is_new_completion = value >= 1.0 && !state.completed;
            let due = state
                .last_emission
                .is_none_or(|last| now.saturating_duration_since(last) >= MIN_INTERVAL);
            if is_new_completion {
                state.completed = true;
            }
            if due || is_new_completion {
                state.last_emission = Some(now);
                Some(value)
            } else {
                None
            }
        };
        if let Some(value) = emit {
            (self.output)(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn relay() -> (ProgressRelay<impl Fn(f64)>, Arc<Mutex<Vec<f64>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        (ProgressRelay::new(move |v| sink.lock().push(v)), seen)
    }

    #[test]
    fn caps_rate_at_ten_per_second() {
        let (relay, seen) = relay();
        let start = Instant::now();
        // 1,000 updates over one second.
        for i in 0..1_000 {
            relay.send_at(i as f64 / 2_000.0, start + Duration::from_millis(i));
        }
        let seen = seen.lock();
        assert!(seen.len() <= 11, "{} emissions", seen.len());
        assert!(seen.len() >= 9, "{} emissions", seen.len());
        assert_eq!(seen[0], 0.0);
    }

    #[test]
    fn completion_is_immediate_and_once() {
        let (relay, seen) = relay();
        let start = Instant::now();
        relay.send_at(0.5, start);
        relay.send_at(1.0, start + Duration::from_millis(1));
        relay.send_at(1.0, start + Duration::from_millis(2));
        relay.send_at(1.0, start + Duration::from_millis(3));
        assert_eq!(*seen.lock(), vec![0.5, 1.0]);
    }

    #[test]
    fn is_monotonic_and_clamped() {
        let (relay, seen) = relay();
        let start = Instant::now();
        relay.send_at(0.4, start);
        relay.send_at(0.2, start + Duration::from_millis(200));
        relay.send_at(-3.0, start + Duration::from_millis(400));
        relay.send_at(f64::NAN, start + Duration::from_millis(600));
        relay.send_at(7.0, start + Duration::from_millis(800));
        assert_eq!(*seen.lock(), vec![0.4, 0.4, 0.4, 0.4, 1.0]);
    }
}
