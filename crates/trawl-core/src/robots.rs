//! robots.txt state per host, following RFC 9309 error handling:
//!
//! - 2xx           -> parse and obey
//! - 4xx           -> no restrictions ("unavailable" means allow)
//! - 5xx / network -> treat the whole site as disallowed and retry later
//!   ("unreachable" means disallow)

use crate::Millis;
use texting_robots::Robot;

pub const USER_AGENT: &str = "TrawlBot";

pub enum RobotsState {
    /// Not fetched yet; the next lease for this host fetches /robots.txt.
    Unknown,
    Ready {
        robot: Box<Robot>,
        fetched_at: Millis,
    },
    AllowAll {
        fetched_at: Millis,
    },
    /// Server error; disallow everything until `retry_at`.
    Unreachable {
        retry_at: Millis,
    },
}

impl RobotsState {
    pub fn from_response(status: u16, body: &[u8], now: Millis, retry_ms: Millis) -> Self {
        match status {
            200..=299 => match Robot::new(USER_AGENT, body) {
                Ok(robot) => RobotsState::Ready {
                    robot: Box::new(robot),
                    fetched_at: now,
                },
                Err(_) => RobotsState::AllowAll { fetched_at: now },
            },
            400..=499 => RobotsState::AllowAll { fetched_at: now },
            _ => RobotsState::Unreachable {
                retry_at: now + retry_ms,
            },
        }
    }

    /// `None` means "robots.txt must be (re)fetched before deciding".
    pub fn allowed(&self, url: &str, now: Millis, ttl: Millis) -> Option<bool> {
        match self {
            RobotsState::Unknown => None,
            RobotsState::Ready { robot, fetched_at } => {
                if now.saturating_sub(*fetched_at) > ttl {
                    None
                } else {
                    Some(robot.allowed(url))
                }
            }
            RobotsState::AllowAll { fetched_at } => {
                if now.saturating_sub(*fetched_at) > ttl {
                    None
                } else {
                    Some(true)
                }
            }
            RobotsState::Unreachable { retry_at } => {
                if now >= *retry_at {
                    None
                } else {
                    Some(false)
                }
            }
        }
    }

    pub fn crawl_delay_ms(&self) -> Option<Millis> {
        match self {
            RobotsState::Ready { robot, .. } => robot.delay.map(|d| (d * 1000.0) as Millis),
            _ => None,
        }
    }

    pub fn sitemaps(&self) -> &[String] {
        match self {
            RobotsState::Ready { robot, .. } => &robot.sitemaps,
            _ => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc9309_semantics() {
        let txt = b"User-agent: *\nDisallow: /private/\nCrawl-delay: 2\nSitemap: http://a.com/sitemap.xml\n";
        let r = RobotsState::from_response(200, txt, 0, 1000);
        assert_eq!(r.allowed("http://a.com/p/1", 0, 10), Some(true));
        assert_eq!(r.allowed("http://a.com/private/1", 0, 10), Some(false));
        assert_eq!(r.crawl_delay_ms(), Some(2000));
        assert_eq!(r.sitemaps().len(), 1);
        assert_eq!(
            r.allowed("http://a.com/p/1", 100, 10),
            None,
            "expired -> refetch"
        );

        let r = RobotsState::from_response(404, b"", 0, 1000);
        assert_eq!(r.allowed("http://a.com/private/1", 0, 10), Some(true));

        let r = RobotsState::from_response(503, b"", 0, 1000);
        assert_eq!(r.allowed("http://a.com/p/1", 500, 10_000), Some(false));
        assert_eq!(r.allowed("http://a.com/p/1", 1000, 10_000), None);
    }
}
