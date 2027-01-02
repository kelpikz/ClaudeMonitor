//! Pure time axis of the usage chart: it maps times to pixels and folds long gaps.

use chrono::{DateTime, Utc};
use claudemonitor_core::models::AllowanceFold;

/// The largest part of the axis that all folds together can use.
const MAX_FOLDED_PART: f32 = 0.5;

/// Horizontal time scale that all lanes share. Each fold has the same small width.
#[derive(Debug, Clone)]
pub(crate) struct TimeAxis {
    pub left: f32,
    pub right: f32,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    folds: Vec<AllowanceFold>,
    fold_width: f32,
    px_per_second: f64,
}

/// Return the seconds from `start` to `end`.
fn seconds_between(start: DateTime<Utc>, end: DateTime<Utc>) -> f64 {
    (end - start).num_milliseconds() as f64 / 1000.0
}

impl TimeAxis {
    /// Create the axis from `left` to `right` for the times from `start` to `end`.
    ///
    /// `folds` must be sorted and inside the range. `fold_width` is the wanted width of one.
    pub fn new(
        (left, right): (f32, f32),
        (start, end): (DateTime<Utc>, DateTime<Utc>),
        folds: &[AllowanceFold],
        fold_width: f32,
    ) -> Self {
        let width = right - left;
        let fold_count = folds.len() as f32;
        let fold_width = fold_width.min(width * MAX_FOLDED_PART / fold_count.max(1.0));
        let folded: f64 = folds.iter().map(|f| seconds_between(f.start, f.end)).sum();
        let shown = (seconds_between(start, end) - folded).max(1.0);
        Self {
            left,
            right,
            start,
            end,
            folds: folds.to_vec(),
            fold_width,
            px_per_second: f64::from(width - fold_count * fold_width) / shown,
        }
    }

    /// Return the first and the last time of the axis.
    pub fn range(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        (self.start, self.end)
    }

    /// Return the horizontal position of `at`.
    pub fn x(&self, at: DateTime<Utc>) -> f32 {
        let at = at.clamp(self.start, self.end);
        let mut x = f64::from(self.left);
        let mut from = self.start;
        for fold in self.folds.iter().take_while(|fold| fold.start < at) {
            x += seconds_between(from, fold.start) * self.px_per_second;
            let passed = seconds_between(fold.start, at.min(fold.end));
            x += f64::from(self.fold_width) * passed / seconds_between(fold.start, fold.end);
            from = fold.end;
        }
        if at > from {
            x += seconds_between(from, at) * self.px_per_second;
        }
        (x as f32).min(self.right)
    }

    /// Tell whether `at` is inside a fold.
    pub fn is_folded(&self, at: DateTime<Utc>) -> bool {
        self.folds
            .iter()
            .any(|fold| fold.start < at && at < fold.end)
    }

    /// Return each fold with the position of its middle.
    pub fn fold_middles(&self) -> impl Iterator<Item = (&AllowanceFold, f32)> {
        self.folds
            .iter()
            .zip(self.folded_parts())
            .map(|(fold, (left, right))| (fold, (left + right) * 0.5))
    }

    /// Return the `(left, right)` of each fold.
    pub fn folded_parts(&self) -> impl Iterator<Item = (f32, f32)> {
        self.folds
            .iter()
            .map(|fold| (self.x(fold.start), self.x(fold.end)))
    }

    /// Return the `(left, right)` of each part of the axis between the folds.
    pub fn open_parts(&self) -> Vec<(f32, f32)> {
        let mut parts = Vec::with_capacity(self.folds.len() + 1);
        let mut left = self.left;
        for fold in &self.folds {
            parts.push((left, self.x(fold.start)));
            left = self.x(fold.end);
        }
        parts.push((left, self.right));
        parts
    }

    /// Return how many pixel columns the full range would have at this scale without folds.
    pub fn columns(&self) -> usize {
        let columns = seconds_between(self.start, self.end) * self.px_per_second;
        columns.ceil().max(1.0) as usize
    }
}

/// Keep the texts that are at least `min_distance` apart. The first texts win.
pub(crate) fn without_overlaps<T>(labels: Vec<(f32, T)>, min_distance: f32) -> Vec<(f32, T)> {
    let mut kept: Vec<(f32, T)> = Vec::with_capacity(labels.len());
    for (x, text) in labels {
        if kept
            .iter()
            .all(|(other, _)| (other - x).abs() >= min_distance)
        {
            kept.push((x, text));
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    /// Return the time `hours` after the start of the axis.
    fn hour(hours: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 31, 0, 0, 0).unwrap() + Duration::hours(hours)
    }

    /// Create a 24-hour axis from pixel 100 to pixel 300 with folds of 20 pixels.
    fn axis(folds: &[(i64, i64)]) -> TimeAxis {
        let folds: Vec<_> = folds
            .iter()
            .map(|&(start, end)| AllowanceFold {
                start: hour(start),
                end: hour(end),
            })
            .collect();
        TimeAxis::new((100.0, 300.0), (hour(0), hour(24)), &folds, 20.0)
    }

    #[test]
    fn an_axis_without_folds_is_even() {
        let axis = axis(&[]);
        for (hours, x) in [(0, 100.0), (6, 150.0), (12, 200.0), (24, 300.0)] {
            assert!((axis.x(hour(hours)) - x).abs() < 0.01, "hour {hours}");
        }
        assert_eq!(axis.open_parts(), [(100.0, 300.0)]);
        assert_eq!(axis.columns(), 200);
    }

    #[test]
    fn a_fold_is_narrow_and_the_other_hours_get_its_space() {
        // 18 open hours share 180 pixels, so one hour has 10 pixels.
        let axis = axis(&[(8, 14)]);
        for (hours, x) in [
            (0, 100.0),
            (8, 180.0),
            (11, 190.0),
            (14, 200.0),
            (24, 300.0),
        ] {
            assert!((axis.x(hour(hours)) - x).abs() < 0.01, "hour {hours}");
        }
        let middles: Vec<f32> = axis.fold_middles().map(|(_, x)| x.round()).collect();
        assert_eq!(middles, [190.0]);
        let folded: Vec<_> = axis
            .folded_parts()
            .map(|(left, right)| (left.round(), right.round()))
            .collect();
        assert_eq!(folded, [(180.0, 200.0)]);
        let parts: Vec<_> = axis
            .open_parts()
            .iter()
            .map(|(left, right)| (left.round(), right.round()))
            .collect();
        assert_eq!(parts, [(100.0, 180.0), (200.0, 300.0)]);
        assert_eq!(axis.columns(), 240);
    }

    #[test]
    fn only_times_inside_a_fold_are_folded() {
        let axis = axis(&[(8, 14)]);
        assert!(axis.is_folded(hour(9)));
        for hours in [0, 8, 14, 24] {
            assert!(!axis.is_folded(hour(hours)), "hour {hours}");
        }
    }

    #[test]
    fn many_folds_leave_half_of_the_axis_and_never_go_back() {
        let folds: Vec<_> = (0..11).map(|i| (i * 2 + 1, i * 2 + 2)).collect();
        let axis = axis(&folds);
        let open: f32 = axis
            .open_parts()
            .iter()
            .map(|(left, right)| right - left)
            .sum();
        assert!((open - 100.0).abs() < 0.1, "{open} px open");
        let positions: Vec<f32> = (0..=24).map(|hours| axis.x(hour(hours))).collect();
        assert!(positions.is_sorted(), "{positions:?}");
    }

    #[test]
    fn times_outside_the_range_stay_on_the_axis() {
        let axis = axis(&[(8, 14)]);
        assert_eq!(axis.x(hour(-5)), 100.0);
        assert!((axis.x(hour(30)) - 300.0).abs() < 0.01);
    }

    #[test]
    fn a_text_too_near_to_an_earlier_one_is_left_out() {
        let labels = vec![(50.0, "fold"), (20.0, "a"), (45.0, "b"), (90.0, "c")];
        assert_eq!(
            without_overlaps(labels, 30.0),
            [(50.0, "fold"), (20.0, "a"), (90.0, "c")]
        );
    }
}
