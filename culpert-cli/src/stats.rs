//! Statistical variance and noise modeling for geometric-sampled profiles.
//!
//! Under geometric sampling with rate `R` (bytes), an allocation of size `b`
//! is sampled with probability `p = 1 - exp(-b / R)` and recorded with
//! Bernstein weight `w = b / p`. The Horvitz-Thompson variance estimator for
//! a single sampled allocation is:
//!
//! ```text
//! Var(w) = b^2 * (1 - p) / p^2 = w^2 * (1 - p)
//! ```
//!
//! For each `(span, callsite)` bucket in a pprof profile we observe `k`
//! samples summing to `W` Bernstein-weighted bytes, so average weight
//! `w_bar = W / k`. Inverting `w(b) = w_bar` recovers `p` (via 8 iterations
//! of Newton-Raphson) and yields an accurate per-bucket variance estimate
//! that works retroactively on every archived `.pb.gz` profile.
//!
//! When `rate_bytes == 0` (exact mode), sampling variance is identically `0`.

/// Estimate the Horvitz-Thompson variance (in `bytes^2`) for one `(span,
/// callsite)` sample bucket with `samples` observations totaling
/// `bytes_total` Bernstein-weighted bytes at sampling `rate_bytes`.
pub fn bucket_variance(samples: u64, bytes_total: u64, rate_bytes: u64) -> f64 {
    if rate_bytes == 0 || samples == 0 || bytes_total == 0 {
        return 0.0;
    }

    let r = rate_bytes as f64;
    let k = samples as f64;
    let w_total = bytes_total as f64;
    let w_bar = w_total / k;

    // Small-allocation regime (b << R): w(b) -> R, p -> b/R, 1-p -> 1,
    // so Var(bucket) = k * R^2 ≈ R * W_total.
    if w_bar <= r {
        return r * w_total;
    }

    // Invert y = w_bar / R = x / (1 - e^-x) for x = b / R > 0.
    // f(x) = x - y * (1 - e^-x) = 0, f'(x) = 1 - y * e^-x.
    let y = w_bar / r;
    let mut x = if y > 2.0 { y } else { 2.0 * (y - 1.0) }.max(1e-9);
    for _ in 0..10 {
        let exp_neg_x = (-x).exp();
        let f = x - y * (1.0 - exp_neg_x);
        let fp = 1.0 - y * exp_neg_x;
        if fp.abs() < 1e-12 {
            break;
        }
        let next = (x - f / fp).max(1e-12);
        if (next - x).abs() < 1e-10 * next {
            x = next;
            break;
        }
        x = next;
    }

    let one_minus_p = (-x).exp();
    k * w_bar * w_bar * one_minus_p
}

/// Summary of one or more baseline observations for a single span.
#[derive(Clone, Copy, Debug)]
pub struct BaselineEstimate {
    /// Point estimate of baseline bytes (exact value for 1 baseline; median
    /// across baselines when N >= 2).
    pub bytes: u64,
    /// Effective variance of the baseline estimate (`bytes^2`), combining
    /// sampling variance and empirical run-to-run jitter (when N >= 2).
    pub baseline_variance: f64,
    /// Empirical run-to-run variance (`bytes^2`) observed across multiple
    /// baselines (`0.0` when only a single baseline is provided). Also added
    /// to the candidate's variance since a single candidate run experiences
    /// the same workload jitter.
    pub empirical_variance: f64,
}

/// Combine `N >= 1` baseline observations `(bytes, sampling_variance, rate)`
/// for a single span into a robust [`BaselineEstimate`].
pub fn summarize_baseline(observations: &[(u64, f64, u64)]) -> BaselineEstimate {
    match observations {
        [] => BaselineEstimate {
            bytes: 0,
            baseline_variance: 0.0,
            empirical_variance: 0.0,
        },
        &[(bytes, var, rate)] => {
            // If the span was unobserved (0 bytes) under sampling (rate > 0),
            // there is ~1-sample Poisson uncertainty (~rate bytes).
            let effective_var = if bytes == 0 && rate > 0 {
                (rate as f64).powi(2)
            } else {
                var
            };
            BaselineEstimate {
                bytes,
                baseline_variance: effective_var,
                empirical_variance: 0.0,
            }
        }
        many => {
            let n = many.len() as f64;
            let mut vals: Vec<u64> = many.iter().map(|&(b, _, _)| b).collect();
            vals.sort_unstable();
            let median = if vals.len().is_multiple_of(2) {
                let mid = vals.len() / 2;
                ((vals[mid - 1] as u128 + vals[mid] as u128) / 2) as u64
            } else {
                vals[vals.len() / 2]
            };

            // Robust scale via MAD (Median Absolute Deviation) scaled for
            // Gaussian consistency (1.4826). Fall back to sample std-dev if
            // >= 50% of runs tied identically while others varied.
            let mut abs_devs: Vec<f64> = vals
                .iter()
                .map(|&v| (v as f64 - median as f64).abs())
                .collect();
            abs_devs.sort_by(|a, b| a.total_cmp(b));
            let mad = if abs_devs.len().is_multiple_of(2) {
                let mid = abs_devs.len() / 2;
                0.5 * (abs_devs[mid - 1] + abs_devs[mid])
            } else {
                abs_devs[abs_devs.len() / 2]
            };

            let empirical_std = if mad > 0.0 {
                1.4826 * mad
            } else {
                let mean = vals.iter().map(|&v| v as f64).sum::<f64>() / n;
                let sample_var = vals
                    .iter()
                    .map(|&v| {
                        let d = v as f64 - mean;
                        d * d
                    })
                    .sum::<f64>()
                    / (n - 1.0).max(1.0);
                sample_var.sqrt()
            };
            let empirical_variance = empirical_std * empirical_std;

            let mean_sampling_var: f64 = many
                .iter()
                .map(|&(b, var, rate)| {
                    if b == 0 && rate > 0 {
                        (rate as f64).powi(2)
                    } else {
                        var
                    }
                })
                .sum::<f64>()
                / n;

            // Median of N runs shrinks sampling noise by ~1/N; empirical
            // variance of the baseline median itself scales by ~(pi/2)/N.
            let baseline_variance =
                (mean_sampling_var + std::f64::consts::FRAC_PI_2 * empirical_variance) / n;

            BaselineEstimate {
                bytes: median,
                baseline_variance,
                empirical_variance,
            }
        }
    }
}

/// Combined standard error (in bytes) of `after - before`.
pub fn diff_standard_error(
    baseline: BaselineEstimate,
    after_bytes: u64,
    after_sampling_var: f64,
    after_rate: u64,
) -> f64 {
    let after_var = if after_bytes == 0 && after_rate > 0 {
        (after_rate as f64).powi(2)
    } else {
        after_sampling_var
    };
    // The candidate is a single run, so it incurs its own sampling variance
    // plus the empirical run-to-run variance learned from multiple baselines.
    (baseline.baseline_variance + after_var + baseline.empirical_variance).sqrt()
}

/// Compute z-score `delta / se`.
///
/// Returns `None` when `se == 0` and `delta != 0` (exact mode: deterministic
/// change with infinite statistical significance). Returns `Some(0.0)` when
/// `delta == 0`.
pub fn z_score(delta: i128, se: f64) -> Option<f64> {
    if delta == 0 {
        return Some(0.0);
    }
    if se <= 0.0 {
        return None;
    }
    Some(delta as f64 / se)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_mode_has_zero_variance() {
        assert_eq!(bucket_variance(100, 1_000_000, 0), 0.0);
        let b = summarize_baseline(&[(1_000_000, 0.0, 0)]);
        assert_eq!(diff_standard_error(b, 1_100_000, 0.0, 0), 0.0);
        assert_eq!(z_score(100_000, 0.0), None);
    }

    #[test]
    fn small_allocs_match_poisson_variance() {
        let rate = 65_536;
        // 16 samples of small allocs -> each weight ~ rate, total = 1 MiB.
        let var = bucket_variance(16, 16 * rate, rate);
        let se = var.sqrt();
        // sqrt(16) * 64 KiB = 256 KiB.
        assert!((se - (4.0 * rate as f64)).abs() < 1.0);
    }

    #[test]
    fn huge_allocs_have_near_zero_variance() {
        let rate = 65_536;
        // 1 sample of a 10 MiB allocation (160 * rate) is virtually guaranteed
        // to be sampled (p = 1 - e^-160 ≈ 1), so variance is ~0.
        let var = bucket_variance(1, 10 * 1024 * 1024, rate);
        assert!(var < 1.0, "expected near-zero variance, got {var}");
    }

    #[test]
    fn multi_baseline_captures_empirical_jitter() {
        // Three exact-mode runs with real workload jitter (10M, 11M, 12M).
        let est = summarize_baseline(&[
            (10_000_000, 0.0, 0),
            (11_000_000, 0.0, 0),
            (12_000_000, 0.0, 0),
        ]);
        assert_eq!(est.bytes, 11_000_000);
        assert!(est.empirical_variance > 0.0);
        let se = diff_standard_error(est, 11_500_000, 0.0, 0);
        assert!(se > 1_000_000.0);
        // +500K delta is well inside the ~1.7M empirical noise band.
        let z = z_score(500_000, se).unwrap();
        assert!(z.abs() < 1.0, "expected low z-score, got {z}");
    }
}
