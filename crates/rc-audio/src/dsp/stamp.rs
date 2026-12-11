//! Correction of process-loopback timestamps.
//!
//! Measured on this machine: Application Loopback packets are stamped at
//! exactly the nominal rate (480 frames every 10.000 ms) from wherever the
//! capture started, while the audio inside them follows the device clock
//! (23 ppm slow here). Left alone, the game stream drifts against QPC by
//! the device drift (13 ms in 10 minutes measured) and starts with an
//! offset that differs per capture. The model maps a raw stamp to
//!
//! `anchor + (t - anchor) / (1 + rate) + offset`
//!
//! where `rate` is the device drift learned by the system (endpoint)
//! aligner, whose timestamps do follow the device clock, and `offset` comes
//! from cross-correlating the game stream against the system stream.

/// See the module documentation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StampModel {
    /// A raw stamp and where it maps to (without `offset`). Moved to the
    /// latest stamp whenever the rate changes, so a rate update bends the
    /// mapping from that point on instead of moving everything since the
    /// capture started (which, after minutes, would be a jump of many
    /// frames for a change of a few ppm).
    anchor: Option<(f64, f64)>,
    last_raw: Option<f64>,
    rate_ppm: f64,
    offset: f64,
}

impl StampModel {
    /// Forgets the anchor (a new capture starts).
    pub fn reset(&mut self) {
        self.anchor = None;
        self.last_raw = None;
        self.offset = 0.0;
    }

    /// Device clock rate relative to QPC, ppm (negative: device slow).
    pub fn set_rate_ppm(&mut self, ppm: f64) {
        if ppm == self.rate_ppm {
            return;
        }
        if let Some(t) = self.last_raw {
            self.anchor = Some((t, self.stretch(t)));
        }
        self.rate_ppm = ppm;
    }

    /// Adds `delta` frames to the offset.
    pub fn adjust_offset(&mut self, delta: f64) {
        self.offset += delta;
    }

    #[must_use]
    pub fn offset(&self) -> f64 {
        self.offset
    }

    /// Maps a raw timestamp (timeline frames) to a corrected one.
    pub fn map(&mut self, t: f64) -> f64 {
        if self.anchor.is_none() {
            self.anchor = Some((t, t));
        }
        self.last_raw = Some(t);
        self.stretch(t) + self.offset
    }

    fn stretch(&self, t: f64) -> f64 {
        let (raw, mapped) = self.anchor.unwrap_or((t, t));
        mapped + (t - raw) / (1.0 + self.rate_ppm * 1e-6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretches_nominal_stamps_by_device_drift() {
        let mut m = StampModel::default();
        m.set_rate_ppm(-25.0);
        assert!((m.map(1000.0) - 1000.0).abs() < 1e-9);
        // 10 minutes of nominal stamps at a device 25 ppm slow take
        // 15 ms (720 frames) longer in real time.
        let t = 1000.0 + 600.0 * 48_000.0;
        assert!((m.map(t) - t - 720.0).abs() < 0.1);
    }

    #[test]
    fn offset_shifts_and_reset_clears() {
        let mut m = StampModel::default();
        m.adjust_offset(-960.0);
        assert!((m.map(5000.0) - 4040.0).abs() < 1e-9);
        m.reset();
        assert!((m.map(7000.0) - 7000.0).abs() < 1e-9);
    }

    #[test]
    fn rate_change_is_continuous() {
        let mut m = StampModel::default();
        m.set_rate_ppm(-25.0);
        m.map(0.0);
        // After 10 minutes, a 5 ppm update must not move the current stamp.
        let t = 600.0 * 48_000.0;
        let before = m.map(t);
        m.set_rate_ppm(-20.0);
        assert!((m.map(t) - before).abs() < 1e-6);
        // Further stamps advance at the new rate from there.
        let later = m.map(t + 48_000.0);
        assert!((later - before - 48_000.0 / (1.0 - 20e-6)).abs() < 1e-6);
    }
}
