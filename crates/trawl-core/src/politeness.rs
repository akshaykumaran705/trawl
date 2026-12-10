//! Per-host politeness controller.
//!
//! The crawler never has more than one request in flight per host, and the
//! gap between requests is decided here. We run AIMD on the request *rate*,
//! the same control law TCP uses for congestion:
//!
//! - success           -> rate += alpha            (additive increase)
//! - 429 / 503         -> rate *= beta, honour Retry-After (multiplicative decrease)
//! - timeouts / 5xx    -> rate *= beta, exponential host backoff after repeats
//! - challenge page    -> long backoff; we never try to defeat bot protection
//!
//! The effective delay is also floored by robots.txt `Crawl-delay` and by a
//! multiple of the server's observed latency (a slow server is a busy server).

use crate::Millis;

#[derive(Debug, Clone)]
pub struct PolitenessConfig {
    pub initial_rps: f64,
    pub min_rps: f64,
    pub max_rps: f64,
    pub alpha: f64,
    pub beta: f64,
    /// Delay is at least `latency_factor * latency_ewma`.
    pub latency_factor: f64,
    pub error_backoff_base_ms: Millis,
    pub challenge_backoff_ms: Millis,
}

impl Default for PolitenessConfig {
    fn default() -> Self {
        Self {
            initial_rps: 0.5,
            min_rps: 0.05,
            max_rps: 4.0,
            alpha: 0.25,
            beta: 0.5,
            latency_factor: 2.0,
            error_backoff_base_ms: 2_000,
            challenge_backoff_ms: 120_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 2xx/3xx/304/404: the server is healthy.
    Ok,
    /// 429 or 503: the server asked us to slow down.
    Throttled { retry_after_ms: Option<Millis> },
    /// Other 5xx, connect errors, timeouts.
    Error,
    /// An anti-bot challenge or block page.
    Challenge,
}

#[derive(Debug, Clone)]
pub struct HostPoliteness {
    rps: f64,
    /// Rate at which the host last pushed back (like TCP's ssthresh). Growth
    /// stops just below it and the ceiling is re-probed slowly.
    ceiling: Option<f64>,
    latency_ewma_ms: f64,
    crawl_delay_ms: Millis,
    consecutive_errors: u32,
    pub throttles: u32,
    pub challenges: u32,
}

impl HostPoliteness {
    pub fn new(cfg: &PolitenessConfig) -> Self {
        Self {
            rps: cfg.initial_rps,
            ceiling: None,
            latency_ewma_ms: 0.0,
            crawl_delay_ms: 0,
            consecutive_errors: 0,
            throttles: 0,
            challenges: 0,
        }
    }

    pub fn set_crawl_delay(&mut self, ms: Millis) {
        self.crawl_delay_ms = ms;
    }

    pub fn rps(&self) -> f64 {
        self.rps
    }

    /// Record the result of a request and return how long to wait before the
    /// next request to this host.
    pub fn on_outcome(
        &mut self,
        cfg: &PolitenessConfig,
        outcome: Outcome,
        latency_ms: Millis,
    ) -> Millis {
        let l = latency_ms as f64;
        self.latency_ewma_ms = if self.latency_ewma_ms == 0.0 {
            l
        } else {
            0.8 * self.latency_ewma_ms + 0.2 * l
        };
        let mut extra: Millis = 0;
        match outcome {
            Outcome::Ok => {
                self.consecutive_errors = 0;
                let cap = match self.ceiling.as_mut() {
                    Some(c) => {
                        *c *= 1.005; // slow re-probe of the limit
                        (*c * 0.85).min(cfg.max_rps)
                    }
                    None => cfg.max_rps,
                };
                self.rps = (self.rps + cfg.alpha).min(cap).max(self.rps.min(cap));
            }
            Outcome::Throttled { retry_after_ms } => {
                self.throttles += 1;
                self.ceiling = Some(self.rps);
                self.rps = (self.rps * cfg.beta).max(cfg.min_rps);
                extra = retry_after_ms.unwrap_or(0);
            }
            Outcome::Error => {
                self.consecutive_errors += 1;
                self.rps = (self.rps * cfg.beta).max(cfg.min_rps);
                if self.consecutive_errors >= 3 {
                    let exp = (self.consecutive_errors - 3).min(6);
                    extra = cfg.error_backoff_base_ms << exp;
                }
            }
            Outcome::Challenge => {
                self.challenges += 1;
                self.rps = cfg.min_rps;
                extra = cfg.challenge_backoff_ms << self.challenges.saturating_sub(1).min(5);
            }
        }
        self.delay_ms(cfg).max(extra)
    }

    /// Current inter-request delay.
    pub fn delay_ms(&self, cfg: &PolitenessConfig) -> Millis {
        let from_rate = (1000.0 / self.rps) as Millis;
        let from_latency = (cfg.latency_factor * self.latency_ewma_ms) as Millis;
        from_rate.max(from_latency).max(self.crawl_delay_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aimd_speeds_up_then_halves_on_429() {
        let cfg = PolitenessConfig::default();
        let mut p = HostPoliteness::new(&cfg);
        for _ in 0..20 {
            p.on_outcome(&cfg, Outcome::Ok, 10);
        }
        assert_eq!(p.rps(), cfg.max_rps);
        let d = p.on_outcome(
            &cfg,
            Outcome::Throttled {
                retry_after_ms: Some(5_000),
            },
            10,
        );
        assert_eq!(p.rps(), cfg.max_rps * cfg.beta);
        assert_eq!(d, 5_000, "Retry-After must win");
        // After a 429 at 4 rps, growth stops below the observed ceiling.
        for _ in 0..5 {
            p.on_outcome(&cfg, Outcome::Ok, 10);
        }
        assert!(p.rps() < cfg.max_rps * 0.95, "{}", p.rps());
    }

    #[test]
    fn crawl_delay_and_latency_are_floors() {
        let cfg = PolitenessConfig::default();
        let mut p = HostPoliteness::new(&cfg);
        p.set_crawl_delay(3_000);
        assert!(p.on_outcome(&cfg, Outcome::Ok, 10) >= 3_000);
        let mut q = HostPoliteness::new(&cfg);
        for _ in 0..20 {
            q.on_outcome(&cfg, Outcome::Ok, 900);
        }
        assert!(q.delay_ms(&cfg) >= 1_700, "slow server -> slower crawl");
    }

    #[test]
    fn repeated_errors_back_off_exponentially() {
        let cfg = PolitenessConfig::default();
        let mut p = HostPoliteness::new(&cfg);
        for _ in 0..20 {
            p.on_outcome(&cfg, Outcome::Ok, 10);
        }
        let d: Vec<_> = (0..5)
            .map(|_| p.on_outcome(&cfg, Outcome::Error, 10))
            .collect();
        assert!(d[3] > d[2] && d[4] > d[3]);
        let c1 = p.on_outcome(&cfg, Outcome::Challenge, 10);
        assert!(c1 >= cfg.challenge_backoff_ms);
    }
}
