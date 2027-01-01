//! Remembers how the CPU time of a process grew while it ran, in as few points as needed.
//!
//! Without this, only the total would be known, and a process that computes first and
//! sleeps later would look half busy all the time.

/// How far the recorded line may be away from a measured value. Windows counts CPU time
/// in ticks of 15.6 ms, so smaller steps carry no information.
const TOLERANCE_MS: f64 = 16.0;

/// Cumulative CPU time over time, thinned out while it is recorded ("swinging door"): a
/// point is only kept where the slope changes. Every dropped value is within
/// [`TOLERANCE_MS`] of the line between the points that were kept.
#[derive(Debug, Clone)]
pub struct CpuHistory {
    kept: Vec<(f64, f64)>,
    /// The latest value, not kept yet.
    latest: Option<(f64, f64)>,
    /// Slopes from the last kept point that come close enough to all values since.
    min_slope: f64,
    max_slope: f64,
}

impl CpuHistory {
    /// For a process that started at `start_ms`, with no CPU time used yet.
    pub fn new(start_ms: f64) -> Self {
        Self {
            kept: vec![(start_ms, 0.0)],
            latest: None,
            min_slope: f64::NEG_INFINITY,
            max_slope: f64::INFINITY,
        }
    }

    /// `cpu_ms` is the total since the process started. Values that go back in time are
    /// ignored, and the total never shrinks.
    pub fn record(&mut self, now_ms: f64, cpu_ms: f64) {
        let (before_ms, before_cpu) = self.latest.unwrap_or(self.anchor());
        if !(now_ms > before_ms && cpu_ms.is_finite()) {
            return;
        }
        let point = (now_ms, cpu_ms.max(before_cpu));
        if let Some(latest) = self.latest {
            let slope = self.slope_to(point, 0.0);
            if slope < self.min_slope || slope > self.max_slope {
                self.kept.push(latest);
                (self.min_slope, self.max_slope) = (f64::NEG_INFINITY, f64::INFINITY);
            }
        }
        self.min_slope = self.min_slope.max(self.slope_to(point, -TOLERANCE_MS));
        self.max_slope = self.max_slope.min(self.slope_to(point, TOLERANCE_MS));
        self.latest = Some(point);
    }

    fn anchor(&self) -> (f64, f64) {
        self.kept[self.kept.len() - 1]
    }

    fn slope_to(&self, (ms, cpu): (f64, f64), offset: f64) -> f64 {
        let (from_ms, from_cpu) = self.anchor();
        (cpu + offset - from_cpu) / (ms - from_ms)
    }

    /// The process, or the measurement, ended at `end_ms`. Returns the points for
    /// [`crate::model::ProcessSpan::cpu_samples`], which are none if the line from the
    /// start to the end of the process says it all. None of them is later than `end_ms`,
    /// although the end may only have been noticed after another value was recorded.
    pub fn finish(mut self, end_ms: f64, cpu_ms: f64) -> Vec<(f64, f64)> {
        self.record(end_ms, cpu_ms);
        let (_, total) = self.latest.unwrap_or(self.anchor());
        let mut points: Vec<_> =
            self.kept.into_iter().skip(1).filter(|&(ms, _)| ms < end_ms).collect();
        if points.is_empty() {
            return points;
        }
        points.push((end_ms, total));
        let tenths = |ms: f64| (ms * 10.0).round() / 10.0;
        points.into_iter().map(|(ms, cpu)| (tenths(ms), tenths(cpu))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value_at(points: &[(f64, f64)], ms: f64) -> f64 {
        let after = points.iter().position(|p| p.0 >= ms).unwrap();
        let (a, b) = (points[after.max(1) - 1], points[after.max(1)]);
        a.1 + (b.1 - a.1) * (ms - a.0) / (b.0 - a.0)
    }

    #[test]
    fn a_steady_process_needs_no_points() {
        let mut history = CpuHistory::new(100.0);
        for i in 1..=1000 {
            // Ticks of 15.6 ms, as on Windows.
            let cpu = (f64::from(i) * 50.0 / 15.6).floor() * 15.6;
            history.record(100.0 + f64::from(i) * 50.0, cpu);
        }
        assert!(history.finish(50_110.0, 50_000.0).is_empty());
        assert!(CpuHistory::new(0.0).finish(30.0, 20.0).is_empty());
    }

    #[test]
    fn the_last_point_is_the_end() {
        let mut history = CpuHistory::new(0.0);
        history.record(50.0, 50.0);
        history.record(100.0, 50.0);
        assert_eq!(history.finish(110.0, 50.0), [(50.0, 50.0), (110.0, 50.0)]);
    }

    #[test]
    fn work_and_sleep_are_kept_apart() {
        let mut history = CpuHistory::new(0.0);
        let truth = |ms: f64| ms.min(4_000.0) + (ms - 9_000.0).max(0.0);
        for i in 1..=200 {
            let ms = f64::from(i) * 50.0;
            history.record(ms, truth(ms));
        }
        let samples = history.finish(10_000.0, truth(10_000.0));
        assert!(samples.len() <= 5, "{samples:?}");
        let points: Vec<_> = std::iter::once((0.0, 0.0)).chain(samples).collect();
        for ms in (0..=200).map(|i| f64::from(i) * 50.0) {
            assert!((value_at(&points, ms) - truth(ms)).abs() <= TOLERANCE_MS + 0.2, "{ms}");
        }
    }

    #[test]
    fn an_irregular_process_stays_within_the_tolerance() {
        let mut state = 7u32;
        let mut values = vec![(0.0, 0.0)];
        let mut history = CpuHistory::new(0.0);
        for i in 1..5_000u32 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let busy = if (i / 40) % 3 == 0 { f64::from(state >> 24) / 256.0 } else { 0.05 };
            let point = (f64::from(i) * 5.0, values[values.len() - 1].1 + busy * 5.0);
            history.record(point.0, point.1);
            values.push(point);
        }
        let points: Vec<_> = std::iter::once((0.0, 0.0)).chain(history.finish(25e3, 0.0)).collect();
        assert!(points.len() < 500, "{}", points.len());
        for (ms, cpu) in values {
            assert!((value_at(&points, ms) - cpu).abs() <= TOLERANCE_MS + 0.2);
        }
    }

    #[test]
    fn nonsense_is_ignored() {
        let mut history = CpuHistory::new(50.0);
        history.record(40.0, 5.0);
        history.record(50.0, 5.0);
        history.record(f64::NAN, 5.0);
        history.record(60.0, f64::NAN);
        history.record(100.0, 30.0);
        history.record(150.0, 10.0);
        history.record(200.0, 5.0);
        // Nothing is later than the end.
        assert_eq!(history.clone().finish(190.0, 50.0), [(150.0, 30.0), (190.0, 30.0)]);
        assert!(history.finish(140.0, 50.0).is_empty());
    }
}
