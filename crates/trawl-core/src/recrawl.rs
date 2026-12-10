//! Change-rate estimation and recrawl timing.
//!
//! We model each page as changing according to a Poisson process with rate
//! lambda. We only observe whether it changed *between* two fetches, so the
//! naive estimate (changes / time) is biased low for fast pages. We use the
//! Cho & Garcia-Molina estimator (ACM TOIT 2003):
//!
//!   lambda_hat = -ln((n - X + 0.5) / (n + 0.5)) / I
//!
//! where n = number of revisits, X = revisits that saw a change, and I = mean
//! revisit interval.
//!
//! Recrawl timing uses the optimal freshness policy from the same paper
//! (Cho & Garcia-Molina, "Effective page refresh policies", ICDE 2003).
//! The time-averaged freshness of a page revisited every I seconds is
//! F(x) = (1 - e^-x) / x with x = lambda * I. Maximising
//! sum(quality_i * F_i) under a fixed fetch budget gives, per page,
//!
//!   quality * (1 - e^-x * (1 + x)) / lambda = mu
//!
//! where mu is the budget's shadow price. Two consequences that surprise
//! people: slow pages are revisited ~ 1/sqrt(lambda) (not 1/lambda), and
//! pages that change faster than mu allows are *not chased at all*, because
//! every fetch spent on them buys almost no freshness.

#[derive(Debug, Clone, Default)]
pub struct ChangeEstimator {
    pub revisits: u32,
    pub changes: u32,
    pub total_interval_s: f64,
}

impl ChangeEstimator {
    pub fn observe(&mut self, interval_s: f64, changed: bool) {
        self.revisits += 1;
        self.changes += changed as u32;
        self.total_interval_s += interval_s.max(0.001);
    }

    /// Estimated changes per second. `prior` is used until we have data.
    pub fn lambda(&self, prior: f64) -> f64 {
        if self.revisits == 0 {
            return prior;
        }
        let n = self.revisits as f64;
        let x = self.changes as f64;
        let mean_i = self.total_interval_s / n;
        let est = -((n - x + 0.5) / (n + 0.5)).ln() / mean_i;
        // Blend with the prior while evidence is thin.
        let w = (n / 4.0).min(1.0);
        w * est + (1.0 - w) * prior
    }
}

/// Seconds until a recrawl becomes worth `theta`. `None` = never worth it.
pub fn time_to_value(quality: f32, lambda: f64, theta: f32, min_s: f64, max_s: f64) -> Option<f64> {
    if quality <= theta || lambda <= 0.0 {
        return None;
    }
    let t = -(1.0 - (theta / quality) as f64).ln() / lambda;
    if t > max_s {
        return None;
    }
    Some(t.max(min_s))
}

/// Optimal revisit interval in seconds, or `None` if the page changes too
/// fast to be worth keeping fresh at shadow price `mu` (seconds).
pub fn optimal_interval(quality: f32, lambda: f64, mu: f64, min_s: f64, max_s: f64) -> Option<f64> {
    let q = quality as f64;
    if q <= 0.0 {
        return None;
    }
    if lambda <= 1e-9 {
        return Some(max_s);
    }
    let target = mu * lambda / q;
    if target >= 1.0 {
        return None;
    }
    // g(x) = 1 - e^-x (1 + x) is increasing on (0, inf) with range (0, 1).
    let g = |x: f64| 1.0 - (-x).exp() * (1.0 + x);
    let (mut lo, mut hi) = (0.0f64, 60.0f64);
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        if g(mid) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some((hi / lambda).clamp(min_s, max_s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimator_recovers_rate_and_corrects_bias() {
        // Page changes every ~10 s on average, we revisit every 10 s.
        // True P(change in interval) = 1 - e^-1 = 0.632.
        let mut e = ChangeEstimator::default();
        for i in 0..1000 {
            e.observe(10.0, i % 1000 < 632);
        }
        let l = e.lambda(0.0);
        assert!((l - 0.1).abs() < 0.01, "lambda {l}");
        // Naive changes/time would say 0.0632.
        assert!(l > 0.0632 * 1.4);
    }

    #[test]
    fn never_changing_page_drifts_to_zero() {
        let mut e = ChangeEstimator::default();
        for _ in 0..20 {
            e.observe(60.0, false);
        }
        assert!(e.lambda(0.01) < 0.002);
    }

    #[test]
    fn optimal_policy_shape() {
        let mu = 10.0;
        let slow = optimal_interval(0.8, 1.0 / 4000.0, mu, 1.0, 1e9).unwrap();
        let slower = optimal_interval(0.8, 1.0 / 16000.0, mu, 1.0, 1e9).unwrap();
        // 4x slower change -> ~2x longer interval (sqrt law), not 4x.
        assert!((slower / slow - 2.0).abs() < 0.15, "{}", slower / slow);
        // Better pages are revisited more often.
        assert!(
            optimal_interval(0.9, 1.0 / 300.0, mu, 1.0, 1e9).unwrap()
                < optimal_interval(0.3, 1.0 / 300.0, mu, 1.0, 1e9).unwrap()
        );
        // A page changing every 5 s is not worth chasing at this budget.
        assert!(optimal_interval(0.8, 1.0 / 5.0, mu, 1.0, 1e9).is_none());
        // The interval satisfies the first-order condition.
        let (q, l) = (0.7, 1.0 / 55.0);
        let x = optimal_interval(q, l, mu, 0.0, 1e9).unwrap() * l;
        let lhs = q as f64 * (1.0 - (-x).exp() * (1.0 + x)) / l;
        assert!((lhs - mu).abs() < 1e-6);
    }

    #[test]
    fn recrawl_time_scales_inversely_with_rate() {
        let fast = time_to_value(0.9, 1.0 / 30.0, 0.3, 1.0, 1e6).unwrap();
        let slow = time_to_value(0.9, 1.0 / 3000.0, 0.3, 1.0, 1e6).unwrap();
        assert!((slow / fast - 100.0).abs() < 1.0);
        assert!(
            time_to_value(0.2, 1.0, 0.3, 1.0, 1e6).is_none(),
            "low quality never recrawled"
        );
    }
}
