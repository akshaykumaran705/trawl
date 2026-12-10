//! Mercator-style two-level frontier.
//!
//! ```text
//!   push(url, score) ──► per-host priority queue ──► host enters `waiting`
//!                                                    (min-heap on next_allowed)
//!   pop(now): waiting hosts whose time has come ──► `ready`
//!             (max-heap on the host's best URL score)
//!             take best ready host ──► robots check ──► Lease
//!   complete(lease, outcome): politeness decides next_allowed ──► waiting
//! ```
//!
//! Invariants:
//! - at most one in-flight request per host (politeness is structural, not a
//!   sleep() sprinkled in a worker);
//! - a host is in at most one of {idle, waiting, ready, in-flight};
//! - among hosts that are allowed to be hit *now*, the one holding the most
//!   valuable URL goes first, so the scheduler is both polite and greedy on value.

use crate::Millis;
use crate::bloom::BloomFilter;
use crate::politeness::{HostPoliteness, Outcome, PolitenessConfig};
use crate::quality::{recrawl_value, score_key};
use crate::robots::RobotsState;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};

/// Score at which a host gets its full politeness-limited rate.
const DEMAND_FULL_AT: f64 = 0.6;
/// Never park a host longer than this because of low demand.
const MAX_DEMAND_DELAY: Millis = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Breadth-first by discovery order; the baseline most crawlers start with.
    Fifo,
    /// Expected-value ordering (see `quality`).
    Value,
}

#[derive(Debug, Clone)]
pub struct FrontierConfig {
    pub policy: Policy,
    pub per_host_queue_cap: usize,
    pub expected_urls: u64,
    pub robots_ttl_ms: Millis,
    pub robots_retry_ms: Millis,
    pub politeness: PolitenessConfig,
    /// How much a refresh is worth relative to discovering a page of the
    /// same quality. >1 says "a stale answer is worse than a missing one",
    /// which is the right default when agents act on what they retrieve.
    pub freshness_weight: f32,
}

impl Default for FrontierConfig {
    fn default() -> Self {
        Self {
            policy: Policy::Value,
            per_host_queue_cap: 50_000,
            expected_urls: 10_000_000,
            robots_ttl_ms: 24 * 3600 * 1000,
            robots_retry_ms: 10 * 60 * 1000,
            politeness: PolitenessConfig::default(),
            freshness_weight: 2.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RecrawlInfo {
    pub quality: f32,
    pub lambda: f64,
    pub last_fetch: Millis,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub url: String,
    pub score: f32,
    pub depth: u16,
    pub parent_quality: f32,
    pub recrawl: Option<RecrawlInfo>,
}

struct Queued {
    key: u32,
    seq: u64,
    item: Item,
}
impl PartialEq for Queued {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key && self.seq == o.seq
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Queued {
    // Max-heap on key; FIFO (lower seq first) among equal keys.
    fn cmp(&self, o: &Self) -> Ordering {
        self.key.cmp(&o.key).then_with(|| o.seq.cmp(&self.seq))
    }
}

struct Timer {
    due: Millis,
    seq: u64,
    host: u32,
    item: Item,
}
impl PartialEq for Timer {
    fn eq(&self, o: &Self) -> bool {
        self.due == o.due && self.seq == o.seq
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Timer {
    // Min-heap on due time via reversed compare.
    fn cmp(&self, o: &Self) -> Ordering {
        o.due.cmp(&self.due).then_with(|| o.seq.cmp(&self.seq))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostState {
    Idle,
    Waiting,
    Ready,
    InFlight,
}

pub struct HostEntry {
    pub name: String,
    queue: BinaryHeap<Queued>,
    state: HostState,
    next_allowed: Millis,
    /// When the last request finished and the politeness-only delay after it.
    last_done: Millis,
    base_delay: Millis,
    pub politeness: HostPoliteness,
    pub robots: RobotsState,
    pub quality_sum: f64,
    pub pages: u32,
    pub dups: u32,
    pub fetches: u32,
}

impl HostEntry {
    pub fn mean_quality(&self) -> Option<f32> {
        // Count near-duplicates as zero-quality pages: mirrors should sink.
        let n = self.pages + self.dups;
        (n > 0).then(|| (self.quality_sum / n as f64) as f32)
    }
}

#[derive(Debug, Clone)]
pub struct Lease {
    pub host: u32,
    pub host_name: String,
    /// `None` means: fetch /robots.txt for this host and call `robots_done`.
    pub item: Option<Item>,
}

#[derive(Debug)]
pub enum Pop {
    Lease(Lease),
    /// Nothing is ready; the earliest time something might be.
    Wait(Option<Millis>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushResult {
    Queued,
    Seen,
    HostQueueFull,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct FrontierStats {
    pub queued: u64,
    pub dropped_seen: u64,
    pub dropped_cap: u64,
    pub robots_blocked: u64,
    pub recrawls_scheduled: u64,
    pub recrawls_fired: u64,
}

pub struct Frontier {
    pub cfg: FrontierConfig,
    hosts: Vec<HostEntry>,
    index: HashMap<String, u32>,
    waiting: BinaryHeap<Reverse<(Millis, u32)>>,
    ready: BinaryHeap<(u32, Reverse<u64>, u32)>,
    timers: BinaryHeap<Timer>,
    seen: BloomFilter,
    seq: u64,
    pending: usize,
    in_flight: usize,
    pub stats: FrontierStats,
}

impl Frontier {
    pub fn new(cfg: FrontierConfig) -> Self {
        let seen = BloomFilter::new(cfg.expected_urls, 0.01);
        Self {
            cfg,
            hosts: Vec::new(),
            index: HashMap::new(),
            waiting: BinaryHeap::new(),
            ready: BinaryHeap::new(),
            timers: BinaryHeap::new(),
            seen,
            seq: 0,
            pending: 0,
            in_flight: 0,
            stats: FrontierStats::default(),
        }
    }

    fn host_id(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.index.get(name) {
            return id;
        }
        let id = self.hosts.len() as u32;
        self.hosts.push(HostEntry {
            name: name.to_string(),
            queue: BinaryHeap::new(),
            state: HostState::Idle,
            next_allowed: 0,
            last_done: 0,
            base_delay: 0,
            politeness: HostPoliteness::new(&self.cfg.politeness),
            robots: RobotsState::Unknown,
            quality_sum: 0.0,
            pages: 0,
            dups: 0,
            fetches: 0,
        });
        self.index.insert(name.to_string(), id);
        id
    }

    pub fn host(&self, name: &str) -> Option<&HostEntry> {
        self.index.get(name).map(|&i| &self.hosts[i as usize])
    }
    pub fn host_mut(&mut self, id: u32) -> &mut HostEntry {
        &mut self.hosts[id as usize]
    }
    pub fn host_quality(&self, name: &str) -> Option<f32> {
        self.host(name).and_then(|h| h.mean_quality())
    }
    pub fn seen(&self, url: &str) -> bool {
        self.seen.contains(url.as_bytes())
    }

    /// Crawl demand in (0, 1]. Under the value policy a host whose best
    /// pending URL is worth little is visited less often than politeness
    /// would allow: crawl rate = min(capacity, demand).
    ///
    /// Queued URLs carry the score they got when discovered, which may predate
    /// what we have since learned about the host, so the host's observed
    /// quality caps demand once we have a couple of pages from it.
    fn demand(&self, top_score: Option<f32>, host: Option<&HostEntry>) -> f64 {
        let Some(s) = top_score else { return 1.0 };
        if self.cfg.policy != Policy::Value {
            return 1.0;
        }
        let mut v = s as f64;
        if let Some(h) = host.filter(|h| h.pages + h.dups >= 2) {
            v = v.min(h.mean_quality().unwrap_or(1.0) as f64 * 1.1);
        }
        (v / DEMAND_FULL_AT).clamp(0.02, 1.0)
    }

    fn key_for(&self, score: f32) -> u32 {
        match self.cfg.policy {
            Policy::Fifo => 0,
            Policy::Value => score_key(score),
        }
    }

    /// Add a newly discovered URL. Deduplicated against everything ever pushed.
    pub fn push(&mut self, host: &str, item: Item, now: Millis) -> PushResult {
        if self.seen.contains(item.url.as_bytes()) {
            self.stats.dropped_seen += 1;
            return PushResult::Seen;
        }
        let h = self.host_id(host);
        if self.hosts[h as usize].queue.len() >= self.cfg.per_host_queue_cap {
            self.stats.dropped_cap += 1;
            return PushResult::HostQueueFull;
        }
        self.seen.check_and_insert(item.url.as_bytes());
        self.enqueue(h, item, now);
        self.stats.queued += 1;
        PushResult::Queued
    }

    fn enqueue(&mut self, h: u32, item: Item, now: Millis) {
        let key = self.key_for(item.score);
        let new_demand = self.demand(Some(item.score), self.hosts.get(h as usize));
        self.seq += 1;
        let seq = self.seq;
        let host = &mut self.hosts[h as usize];
        let improves = host.queue.peek().is_none_or(|t| key > t.key);
        host.queue.push(Queued { key, seq, item });
        self.pending += 1;
        match host.state {
            HostState::Waiting if improves => {
                // A more valuable URL arrived: pull the next visit forward,
                // but never earlier than politeness allows.
                let cand = host.last_done + (host.base_delay as f64 / new_demand) as Millis;
                if cand < host.next_allowed {
                    host.next_allowed = cand.max(now);
                    self.waiting.push(Reverse((host.next_allowed, h)));
                }
            }
            HostState::Idle => {
                host.state = HostState::Waiting;
                self.waiting.push(Reverse((host.next_allowed.max(now), h)));
            }
            HostState::Ready => {
                // A better URL arrived for a host already in `ready`; add a
                // fresher entry (the stale one is skipped on pop).
                self.ready.push((key, Reverse(seq), h));
            }
            _ => {}
        }
    }

    /// Schedule a recrawl of an already-fetched URL at time `due`.
    pub fn schedule_recrawl(&mut self, host: &str, item: Item, due: Millis) {
        let h = self.host_id(host);
        self.seq += 1;
        self.timers.push(Timer {
            due,
            seq: self.seq,
            host: h,
            item,
        });
        self.stats.recrawls_scheduled += 1;
    }

    fn fire_timers(&mut self, now: Millis) {
        while self.timers.peek().is_some_and(|t| t.due <= now) {
            let mut t = self.timers.pop().unwrap();
            if let Some(r) = t.item.recrawl {
                let age_s = now.saturating_sub(r.last_fetch) as f64 / 1000.0;
                t.item.score = (self.cfg.freshness_weight
                    * recrawl_value(r.quality, r.lambda, age_s))
                .min(1.0);
            }
            self.stats.recrawls_fired += 1;
            self.enqueue(t.host, t.item, now);
        }
    }

    pub fn pop(&mut self, now: Millis) -> Pop {
        self.fire_timers(now);
        while let Some(&Reverse((t, h))) = self.waiting.peek() {
            if t > now {
                break;
            }
            self.waiting.pop();
            let host = &mut self.hosts[h as usize];
            // Stale entries (superseded by a reschedule) are skipped.
            if host.state != HostState::Waiting || now < host.next_allowed {
                continue;
            }
            match host.queue.peek() {
                Some(top) => {
                    host.state = HostState::Ready;
                    let (key, seq) = (top.key, top.seq);
                    self.ready.push((key, Reverse(seq), h));
                }
                None => host.state = HostState::Idle,
            }
        }

        while let Some((_, _, h)) = self.ready.pop() {
            let ttl = self.cfg.robots_ttl_ms;
            let host = &mut self.hosts[h as usize];
            if host.state != HostState::Ready {
                continue;
            }
            loop {
                let Some(top) = host.queue.peek() else {
                    host.state = HostState::Idle;
                    break;
                };
                if let RobotsState::Unreachable { retry_at } = host.robots
                    && now < retry_at
                {
                    host.state = HostState::Waiting;
                    self.waiting.push(Reverse((retry_at, h)));
                    break;
                }
                match host.robots.allowed(&top.item.url, now, ttl) {
                    None => {
                        host.state = HostState::InFlight;
                        self.in_flight += 1;
                        return Pop::Lease(Lease {
                            host: h,
                            host_name: host.name.clone(),
                            item: None,
                        });
                    }
                    Some(false) => {
                        host.queue.pop();
                        self.pending -= 1;
                        self.stats.robots_blocked += 1;
                    }
                    Some(true) => {
                        let q = host.queue.pop().unwrap();
                        self.pending -= 1;
                        host.state = HostState::InFlight;
                        host.fetches += 1;
                        self.in_flight += 1;
                        return Pop::Lease(Lease {
                            host: h,
                            host_name: host.name.clone(),
                            item: Some(q.item),
                        });
                    }
                }
            }
        }
        let next_wait = self.waiting.peek().map(|r| r.0.0);
        let next_timer = self.timers.peek().map(|t| t.due);
        Pop::Wait(match (next_wait, next_timer) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }

    /// Release a host after a page fetch.
    pub fn complete(&mut self, host: u32, outcome: Outcome, latency_ms: Millis, now: Millis) {
        let cfg = self.cfg.politeness.clone();
        let top = self.hosts[host as usize].queue.peek().map(|q| q.item.score);
        let demand = self.demand(top, self.hosts.get(host as usize));
        let h = &mut self.hosts[host as usize];
        debug_assert_eq!(h.state, HostState::InFlight);
        let delay = h.politeness.on_outcome(&cfg, outcome, latency_ms);
        h.last_done = now;
        h.base_delay = delay;
        let scaled = ((delay as f64 / demand) as Millis).min(MAX_DEMAND_DELAY.max(delay));
        h.next_allowed = now + scaled;
        self.in_flight -= 1;
        if h.queue.is_empty() {
            h.state = HostState::Idle;
        } else {
            h.state = HostState::Waiting;
            self.waiting.push(Reverse((h.next_allowed, host)));
        }
    }

    /// Release a host after its robots.txt fetch.
    pub fn robots_done(
        &mut self,
        host: u32,
        status: u16,
        body: &[u8],
        latency_ms: Millis,
        now: Millis,
    ) {
        let retry = self.cfg.robots_retry_ms;
        let h = &mut self.hosts[host as usize];
        h.robots = RobotsState::from_response(status, body, now, retry);
        if let Some(d) = h.robots.crawl_delay_ms() {
            h.politeness.set_crawl_delay(d.min(60_000));
        }
        let outcome = if status >= 500 {
            Outcome::Error
        } else {
            Outcome::Ok
        };
        self.complete(host, outcome, latency_ms, now);
    }

    /// Put a leased item back (e.g. render pool saturated).
    pub fn requeue(&mut self, host: u32, item: Item, now: Millis) {
        self.enqueue(host, item, now);
    }

    pub fn record_page(&mut self, host: u32, quality: f32, duplicate: bool) {
        let h = &mut self.hosts[host as usize];
        if duplicate {
            h.dups += 1;
        } else {
            h.pages += 1;
            h.quality_sum += quality as f64;
        }
    }

    pub fn pending(&self) -> usize {
        self.pending
    }
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }
    pub fn hosts(&self) -> usize {
        self.hosts.len()
    }
    pub fn timers(&self) -> usize {
        self.timers.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(url: &str, score: f32) -> Item {
        Item {
            url: url.into(),
            score,
            depth: 0,
            parent_quality: 0.5,
            recrawl: None,
        }
    }

    fn lease(f: &mut Frontier, now: Millis) -> Option<Lease> {
        match f.pop(now) {
            Pop::Lease(l) => Some(l),
            Pop::Wait(_) => None,
        }
    }

    fn open_robots(f: &mut Frontier, now: Millis) {
        // Drain robots leases so page leases follow.
        while let Some(l) = lease(f, now) {
            assert!(l.item.is_none());
            f.robots_done(l.host, 404, b"", 1, now);
        }
    }

    #[test]
    fn one_request_per_host_and_delay_enforced() {
        let mut f = Frontier::new(FrontierConfig::default());
        f.push("a", item("http://a/1", 0.9), 0);
        f.push("a", item("http://a/2", 0.9), 0);
        let l = lease(&mut f, 0).unwrap();
        assert!(l.item.is_none(), "robots first");
        assert!(lease(&mut f, 0).is_none(), "host busy");
        f.robots_done(l.host, 404, b"", 1, 0);
        assert!(lease(&mut f, 0).is_none(), "politeness delay after robots");
        let d = f.cfg.politeness.initial_rps;
        let t = (1000.0 / (d + f.cfg.politeness.alpha)) as Millis;
        assert!(lease(&mut f, t).unwrap().item.is_some());
    }

    #[test]
    fn value_policy_picks_best_url_and_best_host() {
        let mut f = Frontier::new(FrontierConfig::default());
        f.push("a", item("http://a/low", 0.1), 0);
        f.push("a", item("http://a/high", 0.9), 0);
        f.push("b", item("http://b/mid", 0.5), 0);
        open_robots(&mut f, 0);
        let t = 10_000;
        let first = lease(&mut f, t).unwrap();
        assert_eq!(first.item.unwrap().url, "http://a/high");
        let second = lease(&mut f, t).unwrap();
        assert_eq!(second.item.unwrap().url, "http://b/mid");
        assert!(lease(&mut f, t).is_none(), "a is in flight");
    }

    #[test]
    fn low_value_hosts_are_visited_less_often_until_a_good_url_arrives() {
        let mut f = Frontier::new(FrontierConfig::default());
        for i in 0..3 {
            f.push("spam", item(&format!("http://spam/{i}"), 0.06), 0);
        }
        open_robots(&mut f, 0);
        let t = 20_000;
        let l = lease(&mut f, t).unwrap();
        f.complete(l.host, Outcome::Ok, 1, t);
        // Politeness alone would allow ~1.3 s; demand 0.1 stretches it ~10x.
        assert!(lease(&mut f, t + 5_000).is_none());
        // A valuable URL pulls the next visit back to the politeness limit.
        f.push("spam", item("http://spam/gem", 0.9), t + 5_000);
        assert_eq!(
            lease(&mut f, t + 5_000).unwrap().item.unwrap().url,
            "http://spam/gem"
        );
    }

    #[test]
    fn fifo_policy_ignores_scores() {
        let cfg = FrontierConfig {
            policy: Policy::Fifo,
            ..Default::default()
        };
        let mut f = Frontier::new(cfg);
        f.push("a", item("http://a/first", 0.1), 0);
        f.push("a", item("http://a/second", 0.9), 0);
        open_robots(&mut f, 0);
        assert_eq!(
            lease(&mut f, 10_000).unwrap().item.unwrap().url,
            "http://a/first"
        );
    }

    #[test]
    fn dedup_and_robots_blocking() {
        let mut f = Frontier::new(FrontierConfig::default());
        assert_eq!(f.push("a", item("http://a/x", 0.5), 0), PushResult::Queued);
        assert_eq!(f.push("a", item("http://a/x", 0.5), 0), PushResult::Seen);
        f.push("a", item("http://a/private/1", 0.9), 0);
        let l = lease(&mut f, 0).unwrap();
        f.robots_done(l.host, 200, b"User-agent: *\nDisallow: /private/\n", 1, 0);
        let got = lease(&mut f, 10_000).unwrap();
        assert_eq!(got.item.unwrap().url, "http://a/x");
        assert_eq!(f.stats.robots_blocked, 1);
    }

    #[test]
    fn unreachable_robots_holds_host_without_dropping() {
        let mut f = Frontier::new(FrontierConfig::default());
        f.push("a", item("http://a/x", 0.5), 0);
        let l = lease(&mut f, 0).unwrap();
        f.robots_done(l.host, 503, b"", 1, 0);
        assert!(lease(&mut f, 60_000).is_none());
        assert_eq!(f.pending(), 1, "URL kept, not dropped");
        let retry = f.cfg.robots_retry_ms;
        let l = lease(&mut f, retry + 1).unwrap();
        assert!(l.item.is_none(), "refetch robots after retry window");
    }

    #[test]
    fn recrawl_timer_fires_with_value_score() {
        let mut f = Frontier::new(FrontierConfig::default());
        f.push("a", item("http://a/x", 0.5), 0);
        open_robots(&mut f, 0);
        let l = lease(&mut f, 10_000).unwrap();
        f.complete(l.host, Outcome::Ok, 5, 10_000);
        let mut it = l.item.unwrap();
        it.recrawl = Some(RecrawlInfo {
            quality: 0.8,
            lambda: 0.01,
            last_fetch: 10_000,
        });
        f.schedule_recrawl("a", it, 70_000);
        assert!(lease(&mut f, 60_000).is_none());
        let r = lease(&mut f, 70_000).unwrap().item.unwrap();
        assert!(
            r.score > 0.7 && r.score < 1.0,
            "2 * 0.8*(1-e^-0.6) = {}",
            r.score
        );
        assert_eq!(f.stats.recrawls_fired, 1);
    }
}
