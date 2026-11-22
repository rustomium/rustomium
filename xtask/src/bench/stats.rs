//! Summary statistics for benchmark samples.

use serde_json::{Value, json};

/// Median, p90 and range of a set of samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Summary {
    pub(crate) n: usize,
    pub(crate) median: f64,
    pub(crate) p90: f64,
    pub(crate) min: f64,
    pub(crate) max: f64,
    pub(crate) mean: f64,
}

/// The `p`-th percentile (`0.0..=100.0`) with linear interpolation between
/// closest ranks (NumPy's default). `None` for no (finite) samples.
pub(crate) fn percentile(samples: &[f64], p: f64) -> Option<f64> {
    let mut v: Vec<f64> = samples.iter().copied().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let rank = (p.clamp(0.0, 100.0) / 100.0) * (v.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    Some(v[lo] + (v[hi] - v[lo]) * (rank - lo as f64))
}

/// The median (50th percentile).
pub(crate) fn median(samples: &[f64]) -> Option<f64> {
    percentile(samples, 50.0)
}

/// Summarizes `samples`; `None` if there are no finite samples.
pub(crate) fn summarize(samples: &[f64]) -> Option<Summary> {
    let finite: Vec<f64> = samples.iter().copied().filter(|x| x.is_finite()).collect();
    if finite.is_empty() {
        return None;
    }
    Some(Summary {
        n: finite.len(),
        median: median(&finite)?,
        p90: percentile(&finite, 90.0)?,
        min: finite.iter().copied().fold(f64::INFINITY, f64::min),
        max: finite.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        mean: finite.iter().sum::<f64>() / finite.len() as f64,
    })
}

/// JSON form of [`summarize`] including the raw samples (`null` if empty).
pub(crate) fn summary_json(samples: &[f64]) -> Value {
    match summarize(samples) {
        None => Value::Null,
        Some(s) => json!({
            "n": s.n,
            "median": round(s.median),
            "p90": round(s.p90),
            "min": round(s.min),
            "max": round(s.max),
            "mean": round(s.mean),
            "samples": samples.iter().map(|x| round(*x)).collect::<Vec<_>>(),
        }),
    }
}

/// Rounds to 0.1 (milliseconds and megabytes do not need more).
pub(crate) fn round(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_odd_and_even() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[f64::NAN]), None);
    }

    #[test]
    fn p90_interpolates() {
        let v = [10.0, 20.0, 30.0, 40.0, 50.0];
        // rank = 0.9 * 4 = 3.6 → 40 + 0.6 * 10
        assert!((percentile(&v, 90.0).unwrap() - 46.0).abs() < 1e-9);
        assert_eq!(percentile(&v, 0.0), Some(10.0));
        assert_eq!(percentile(&v, 100.0), Some(50.0));
        assert_eq!(percentile(&[7.0], 90.0), Some(7.0));
    }

    #[test]
    fn summary_ignores_non_finite() {
        let s = summarize(&[1.0, f64::INFINITY, 3.0]).unwrap();
        assert_eq!(s.n, 2);
        assert_eq!((s.min, s.max, s.mean, s.median), (1.0, 3.0, 2.0, 2.0));
        assert_eq!(summary_json(&[]), Value::Null);
        assert_eq!(summary_json(&[1.24])["median"], json!(1.2));
    }
}
