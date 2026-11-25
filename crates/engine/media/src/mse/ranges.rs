//! Time ranges in µs: sorted, disjoint `[start, end)` intervals, with the
//! union/intersection operations MSE's `buffered` attributes need.

/// A set of time ranges (µs, sorted and disjoint).
pub(crate) type Ranges = Vec<(i64, i64)>;

/// Builds ranges from intervals in any order: overlapping intervals and
/// intervals closer than their own `tolerance` (µs) merge.
pub(crate) fn from_intervals(mut items: Vec<(i64, i64, i64)>) -> Ranges {
    items.sort_unstable_by_key(|&(s, _, _)| s);
    let mut out: Ranges = Vec::new();
    for (start, end, tolerance) in items {
        let end = end.max(start);
        match out.last_mut() {
            Some(last) if start <= last.1.saturating_add(tolerance.max(0)) => {
                last.1 = last.1.max(end);
            }
            _ => out.push((start, end)),
        }
    }
    out
}

/// The intersection of two range sets.
pub(crate) fn intersect(a: &[(i64, i64)], b: &[(i64, i64)]) -> Ranges {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// The range containing `t`, allowing `t` to be up to `before` µs ahead of
/// a range's start.
pub(crate) fn containing(r: &[(i64, i64)], t: i64, before: i64) -> Option<(i64, i64)> {
    r.iter()
        .copied()
        .find(|&(s, e)| t >= s.saturating_sub(before) && t < e)
}

/// µs to seconds.
pub(crate) fn secs(us: i64) -> f64 {
    us as f64 / 1e6
}

/// Seconds to µs, rounded and saturated (NaN is 0).
pub(crate) fn micros(s: f64) -> i64 {
    if s.is_nan() {
        0
    } else {
        // `as` saturates for infinities and out-of-range values.
        (s * 1e6).round() as i64
    }
}

/// Ranges in seconds, at most `max` (later ones are dropped).
pub(crate) fn to_secs(r: &[(i64, i64)], max: usize) -> Vec<(f64, f64)> {
    r.iter()
        .take(max)
        .map(|&(s, e)| (secs(s).max(0.0), secs(e).max(0.0)))
        .filter(|(s, e)| s <= e)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_merge_within_tolerance() {
        let r = from_intervals(vec![(20, 30, 0), (0, 10, 0), (10, 15, 0), (16, 18, 1)]);
        assert_eq!(r, vec![(0, 18), (20, 30)]);
        let r = from_intervals(vec![(0, 10, 5), (14, 20, 5), (40, 50, 5)]);
        assert_eq!(r, vec![(0, 20), (40, 50)]);
        assert!(from_intervals(Vec::new()).is_empty());
    }

    #[test]
    fn intersection_and_lookup() {
        let a = vec![(0, 10), (20, 30)];
        let b = vec![(5, 25)];
        assert_eq!(intersect(&a, &b), vec![(5, 10), (20, 25)]);
        assert_eq!(intersect(&a, &[]), vec![]);
        assert_eq!(containing(&a, 20, 0), Some((20, 30)));
        assert_eq!(containing(&a, 18, 3), Some((20, 30)));
        assert_eq!(containing(&a, 10, 0), None);
        assert_eq!(micros(1.5), 1_500_000);
        assert_eq!(micros(f64::INFINITY), i64::MAX);
        assert_eq!(to_secs(&[(0, 500_000)], 4), vec![(0.0, 0.5)]);
    }
}
