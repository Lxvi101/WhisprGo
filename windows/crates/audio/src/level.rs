use std::sync::atomic::{AtomicU32, Ordering};

/// The newest microphone level, written by the capture thread with one relaxed
/// atomic store per buffer and read by the overlay at display rate.
///
/// The stored value is already mapped for display with
/// [`AudioLevel::meter_from_rms`] (the Mac overlay's `sqrt(rms) * 2.8`
/// curve). The overlay only needs to add its own floor and attack/release
/// smoothing.
#[derive(Debug, Default)]
pub struct AudioLevel {
    bits: AtomicU32,
}

impl AudioLevel {
    /// Normalized level in `0.0..=1.0`, suitable for a meter.
    pub fn get(&self) -> f32 {
        f32::from_bits(self.bits.load(Ordering::Relaxed))
    }

    pub fn set(&self, value: f32) {
        self.bits
            .store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Maps a linear RMS level (0..1) to the meter scale. Normal speech at
    /// RMS 0.01–0.1 lands at 0.28–0.88; full scale saturates.
    pub fn meter_from_rms(rms: f32) -> f32 {
        if rms.is_finite() && rms > 0.0 {
            (rms.sqrt() * 2.8).min(1.0)
        } else {
            0.0
        }
    }

    pub(crate) fn store_rms(&self, rms: f32) {
        // NaN-safe and clamped, still a single relaxed store.
        self.bits
            .store(Self::meter_from_rms(rms).to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn reset(&self) {
        self.bits.store(0f32.to_bits(), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_mapping_matches_mac_overlay_curve() {
        assert_eq!(AudioLevel::meter_from_rms(0.0), 0.0);
        assert_eq!(AudioLevel::meter_from_rms(f32::NAN), 0.0);
        assert!((AudioLevel::meter_from_rms(0.01) - 0.28).abs() < 1e-6);
        assert_eq!(AudioLevel::meter_from_rms(0.5), 1.0);
        let level = AudioLevel::default();
        level.store_rms(0.04);
        assert!((level.get() - 0.56).abs() < 1e-6);
        level.set(3.0);
        assert_eq!(level.get(), 1.0);
    }
}
