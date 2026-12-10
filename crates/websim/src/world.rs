//! Deterministic generation of hosts, pages, links and ground truth.

use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use xxhash_rust::xxh3::xxh3_64_with_seed;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Quality,
    News,
    Thin,
    Spam,
    Trap,
    Spa,
    Challenge,
    Mirror,
}
pub const KINDS: [Kind; 8] = [
    Kind::Quality,
    Kind::News,
    Kind::Thin,
    Kind::Spam,
    Kind::Trap,
    Kind::Spa,
    Kind::Challenge,
    Kind::Mirror,
];

impl Kind {
    fn idx(self) -> usize {
        KINDS.iter().position(|&k| k == self).unwrap()
    }
    pub fn is_good(self) -> bool {
        matches!(self, Kind::Quality | Kind::News | Kind::Thin | Kind::Spa)
    }
    fn name(self) -> &'static str {
        match self {
            Kind::Quality => "quality",
            Kind::News => "news",
            Kind::Thin => "thin",
            Kind::Spam => "spam",
            Kind::Trap => "trap",
            Kind::Spa => "spa",
            Kind::Challenge => "challenge",
            Kind::Mirror => "mirror",
        }
    }
}

pub struct HostSpec {
    pub kind: Kind,
    pub pages: u32,
    pub min_interval_ms: u64,
    pub crawl_delay_s: Option<u32>,
    pub latency_ms: u64,
    pub has_robots: bool,
    pub mirror_of: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Index,
    Article(u32),
    Private(u32),
    Cal {
        y: u32,
        m: u32,
        d: u32,
        variant: u64,
    },
}

#[derive(Default)]
struct HostRt {
    last_req: Option<Instant>,
    in_flight: u32,
    /// article -> latest version served (200 or 304)
    served: HashMap<u32, u32>,
    /// other distinct pages served (index, calendar, private...)
    other: HashSet<u64>,
}

#[derive(Default)]
struct Counters {
    by_kind: [AtomicU64; 8],
    total: AtomicU64,
    s2xx: AtomicU64,
    s304: AtomicU64,
    s404: AtomicU64,
    s429: AtomicU64,
    s5xx: AtomicU64,
    rate_violations: AtomicU64,
    overlap_violations: AtomicU64,
    robots_violations: AtomicU64,
}

#[derive(Serialize, Clone)]
pub struct Universe {
    pub good_pages: u64,
    pub good_quality_mass: f64,
    pub changing_pages: u64,
}

pub struct Sim {
    pub hosts: Vec<HostSpec>,
    seed: u64,
    port: u16,
    latency_scale: f64,
    start: Instant,
    by_kind: HashMap<Kind, Vec<u32>>,
    rt: Vec<Mutex<HostRt>>,
    c: Counters,
    jitter: AtomicU64,
    vocab: Vec<String>,
    pub universe: Universe,
    pub enforce_rate_limit: bool,
}

const SPAM_WORDS: &[&str] = &[
    "cheap", "casino", "bonus", "free", "winner", "pills", "loan", "crypto", "jackpot", "bet",
    "discount", "click", "buy", "now", "best", "deal", "cash", "earn", "fast", "online", "replica",
    "top", "offer", "today", "win",
];

impl Sim {
    pub fn new(n: u32, seed: u64, port: u16, latency_scale: f64) -> Self {
        let mut hosts = Vec::with_capacity(n as usize);
        let mut by_kind: HashMap<Kind, Vec<u32>> = HashMap::new();
        for i in 0..n {
            let r = |salt: u64| xxh3_64_with_seed(&i.to_le_bytes(), seed ^ salt);
            let kind = match r(1) % 100 {
                0..=37 => Kind::Quality,
                38..=47 => Kind::News,
                48..=55 => Kind::Thin,
                56..=67 => Kind::Spam,
                68..=74 => Kind::Trap,
                75..=82 => Kind::Spa,
                83..=86 => Kind::Challenge,
                _ => Kind::Mirror,
            };
            let pages = match kind {
                Kind::Quality => 40 + (r(2) % 160) as u32,
                Kind::News => 30 + (r(2) % 50) as u32,
                Kind::Thin => 50 + (r(2) % 100) as u32,
                Kind::Spam => 1000,
                Kind::Trap => 10,
                Kind::Spa => 30 + (r(2) % 70) as u32,
                Kind::Challenge => 50,
                Kind::Mirror => 0, // filled below
            };
            let crawl_delay_s = (r(3) % 100 < 15 && kind.is_good()).then_some(2);
            hosts.push(HostSpec {
                kind,
                pages,
                min_interval_ms: 250 + r(4) % 750,
                crawl_delay_s,
                latency_ms: 10 + r(5) % 110,
                has_robots: r(6) % 100 >= 10,
                mirror_of: 0,
            });
            by_kind.entry(kind).or_default().push(i);
        }
        let quality_hosts = by_kind.get(&Kind::Quality).cloned().unwrap_or_default();
        for (i, h) in hosts.iter_mut().enumerate() {
            if h.kind == Kind::Mirror && !quality_hosts.is_empty() {
                let src = quality_hosts[(xxh3_64_with_seed(&(i as u32).to_le_bytes(), seed ^ 7)
                    as usize)
                    % quality_hosts.len()];
                h.mirror_of = src;
            }
        }
        for i in 0..hosts.len() {
            if hosts[i].kind == Kind::Mirror {
                hosts[i].pages = hosts[hosts[i].mirror_of as usize].pages;
            }
        }
        let vocab = build_vocab(seed, 4000);
        let rt = (0..n).map(|_| Mutex::new(HostRt::default())).collect();
        let mut sim = Sim {
            hosts,
            seed,
            port,
            latency_scale,
            start: Instant::now(),
            by_kind,
            rt,
            c: Counters::default(),
            jitter: AtomicU64::new(1),
            vocab,
            universe: Universe {
                good_pages: 0,
                good_quality_mass: 0.0,
                changing_pages: 0,
            },
            enforce_rate_limit: true,
        };
        let mut u = Universe {
            good_pages: 0,
            good_quality_mass: 0.0,
            changing_pages: 0,
        };
        for h in 0..n {
            let spec = &sim.hosts[h as usize];
            if !spec.kind.is_good() {
                continue;
            }
            for k in 0..spec.pages {
                u.good_pages += 1;
                u.good_quality_mass += sim.true_quality(h, k) as f64;
                if sim.change_period(h, &Page::Article(k)).is_some() {
                    u.changing_pages += 1;
                }
            }
        }
        sim.universe = u;
        sim
    }

    fn h(&self, host: u32, k: u64, salt: u64) -> u64 {
        let mut b = [0u8; 12];
        b[..4].copy_from_slice(&host.to_le_bytes());
        b[4..].copy_from_slice(&k.to_le_bytes());
        xxh3_64_with_seed(&b, self.seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }
    fn unit(&self, host: u32, k: u64, salt: u64) -> f32 {
        (self.h(host, k, salt) % 10_000) as f32 / 10_000.0
    }

    pub fn true_quality(&self, host: u32, k: u32) -> f32 {
        let u = self.unit(host, k as u64, 11);
        match self.hosts[host as usize].kind {
            Kind::Quality => 0.7 + 0.25 * u,
            Kind::News => 0.6 + 0.25 * u,
            Kind::Spa => 0.7 + 0.2 * u,
            Kind::Thin => 0.15 + 0.15 * u,
            _ => 0.0,
        }
    }

    /// Seconds between content changes, if the page changes at all.
    pub fn change_period(&self, host: u32, page: &Page) -> Option<u64> {
        let kind = self.hosts[host as usize].kind;
        match (kind, page) {
            (Kind::News, Page::Index) => Some(10),
            (Kind::News, Page::Article(k)) => Some(20 + self.h(host, *k as u64, 12) % 70),
            (Kind::Quality, Page::Index) => Some(300),
            (Kind::Quality, Page::Article(k)) if self.h(host, *k as u64, 13) % 100 < 25 => {
                Some(120 + self.h(host, *k as u64, 14) % 480)
            }
            (Kind::Spa, Page::Article(k)) if self.h(host, *k as u64, 13) % 100 < 10 => Some(300),
            _ => None,
        }
    }

    pub fn version(&self, host: u32, page: &Page) -> u32 {
        let Some(period) = self.change_period(host, page) else {
            return 0;
        };
        let key = match page {
            Page::Article(k) => *k as u64,
            _ => u64::MAX,
        };
        let phase = self.h(host, key, 15) % period;
        ((self.start.elapsed().as_secs() + phase) / period) as u32
    }

    pub fn host_from_header(&self, h: &str) -> Option<u32> {
        let name = h.split(':').next()?;
        let id: u32 = name
            .strip_prefix("site")?
            .strip_suffix(".sim")?
            .parse()
            .ok()?;
        ((id as usize) < self.hosts.len()).then_some(id)
    }

    fn url(&self, host: u32, path: &str) -> String {
        format!("http://site{host}.sim:{}{path}", self.port)
    }

    pub fn seeds(&self, n: usize) -> Vec<String> {
        let total = self.hosts.len() as u64;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut i = 0u64;
        while out.len() < n.min(self.hosts.len()) {
            let host = (self.h(u32::MAX, i, 21) % total) as u32;
            i += 1;
            if seen.insert(host) {
                out.push(self.url(host, "/"));
            }
        }
        out
    }

    pub fn latency(&self, host: u32) -> Duration {
        if self.latency_scale == 0.0 {
            return Duration::ZERO;
        }
        let j = self.jitter.fetch_add(1, Relaxed);
        let base = self.hosts[host as usize].latency_ms as f64;
        let factor = 0.7 + 0.6 * ((xxh3_64_with_seed(&j.to_le_bytes(), 3) % 1000) as f64 / 1000.0);
        Duration::from_micros((base * factor * self.latency_scale * 1000.0) as u64)
    }

    pub fn on_request_start(&self, host: u32, path: &str) -> bool {
        let spec = &self.hosts[host as usize];
        self.c.total.fetch_add(1, Relaxed);
        self.c.by_kind[spec.kind.idx()].fetch_add(1, Relaxed);
        if path.starts_with("/private/") && spec.has_robots && spec.kind != Kind::Spam {
            self.c.robots_violations.fetch_add(1, Relaxed);
        }
        let min_ms = spec
            .min_interval_ms
            .max(spec.crawl_delay_s.unwrap_or(0) as u64 * 1000);
        let now = Instant::now();
        let mut rt = self.rt[host as usize].lock();
        let mut ok = true;
        if rt.in_flight > 0 {
            self.c.overlap_violations.fetch_add(1, Relaxed);
            ok = false;
        }
        if let Some(last) = rt.last_req.filter(|_| self.enforce_rate_limit)
            && now.duration_since(last) < Duration::from_millis(min_ms * 9 / 10)
        {
            self.c.rate_violations.fetch_add(1, Relaxed);
            ok = false;
        }
        rt.last_req = Some(now);
        rt.in_flight += 1;
        ok
    }

    pub fn on_request_end(&self, host: u32, status: u16) {
        self.rt[host as usize].lock().in_flight -= 1;
        let c = match status {
            304 => &self.c.s304,
            200..=399 => &self.c.s2xx,
            429 => &self.c.s429,
            400..=499 => &self.c.s404,
            _ => &self.c.s5xx,
        };
        c.fetch_add(1, Relaxed);
    }

    pub fn robots(&self, host: u32) -> Option<String> {
        let spec = &self.hosts[host as usize];
        if !spec.has_robots || spec.kind == Kind::Spam {
            return None;
        }
        let mut s = String::from("User-agent: *\nDisallow: /private/\n");
        if let Some(d) = spec.crawl_delay_s {
            let _ = writeln!(s, "Crawl-delay: {d}");
        }
        let _ = writeln!(s, "Sitemap: {}", self.url(host, "/sitemap.xml"));
        Some(s)
    }

    pub fn resolve_page(&self, host: u32, path: &str, query: &str) -> Option<Page> {
        let spec = &self.hosts[host as usize];
        if path == "/" {
            return Some(Page::Index);
        }
        if let Some(k) = path.strip_prefix("/p/").and_then(|k| k.parse::<u32>().ok()) {
            return (k < spec.pages).then_some(Page::Article(k));
        }
        if let Some(k) = path
            .strip_prefix("/private/")
            .and_then(|k| k.parse::<u32>().ok())
        {
            return Some(Page::Private(k));
        }
        if spec.kind == Kind::Trap {
            let segs: Vec<u32> = path
                .strip_prefix("/cal/")?
                .split('/')
                .filter(|s| !s.is_empty())
                .map(|s| s.parse().ok())
                .collect::<Option<_>>()?;
            let variant = xxh3_64_with_seed(query.as_bytes(), 0);
            return match segs.as_slice() {
                [y, m] => Some(Page::Cal {
                    y: *y,
                    m: *m,
                    d: 0,
                    variant,
                }),
                [y, m, d] => Some(Page::Cal {
                    y: *y,
                    m: *m,
                    d: *d,
                    variant,
                }),
                _ => None,
            };
        }
        None
    }

    pub fn record_served(&self, host: u32, page: &Page, version: u32, _not_modified: bool) {
        let mut rt = self.rt[host as usize].lock();
        match page {
            Page::Article(k) => {
                rt.served.insert(*k, version);
            }
            other => {
                let key = match other {
                    Page::Index => 0,
                    Page::Private(k) => 1 + *k as u64,
                    Page::Cal { y, m, d, variant } => {
                        (*y as u64) << 40 ^ (*m as u64) << 32 ^ (*d as u64) << 24 ^ variant
                    }
                    Page::Article(_) => unreachable!(),
                };
                rt.other.insert(key);
            }
        }
    }

    // ---------------------------------------------------------------- content

    fn words(&self, out: &mut String, host: u32, key: u64, salt: u64, n: usize, spam: bool) {
        let mut x = self.h(host, key, salt) | 1;
        let mut sentence_left = 0;
        for i in 0..n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let w: &str = if spam {
                if x % 10 < 8 {
                    SPAM_WORDS[(x >> 8) as usize % SPAM_WORDS.len()]
                } else {
                    &self.vocab[(x >> 8) as usize % 40]
                }
            } else {
                // Zipf-like: square a uniform draw so common words repeat.
                let u = ((x >> 11) % 10_000) as f64 / 10_000.0;
                &self.vocab[((u * u) * self.vocab.len() as f64) as usize]
            };
            if sentence_left == 0 {
                if i > 0 {
                    out.push_str(". ");
                }
                sentence_left = 8 + (x % 9) as usize;
                let mut c = w.chars();
                if let Some(f) = c.next() {
                    out.extend(f.to_uppercase());
                    out.push_str(c.as_str());
                }
            } else {
                out.push(' ');
                out.push_str(w);
            }
            sentence_left -= 1;
        }
        out.push('.');
    }

    pub fn title(&self, host: u32, k: u32) -> String {
        let spec = &self.hosts[host as usize];
        if spec.kind == Kind::Mirror {
            return self.title(spec.mirror_of, k);
        }
        if spec.kind == Kind::Spam {
            return "Best cheap deals online now".into();
        }
        let mut t = String::new();
        let n = 3 + (self.h(host, k as u64, 31) % 4) as usize;
        self.words(&mut t, host, k as u64, 32, n, false);
        t.trim_end_matches('.').to_string()
    }

    fn pick_host(&self, host: u32, k: u64, salt: u64, weights: &[(Kind, u64)]) -> Option<u32> {
        let total: u64 = weights.iter().map(|w| w.1).sum();
        let mut r = self.h(host, k, salt) % total;
        for (kind, w) in weights {
            if r < *w {
                let list = self.by_kind.get(kind)?;
                return Some(list[(self.h(host, k, salt + 1) as usize) % list.len()]);
            }
            r -= w;
        }
        None
    }

    /// (absolute URL, anchor text) for a page's outlinks.
    fn links(&self, host: u32, page: &Page, version: u32) -> Vec<(String, String)> {
        let spec = &self.hosts[host as usize];
        let mut out = Vec::new();
        let key = match page {
            Page::Index => 1_000_000 + version as u64,
            Page::Article(k) => *k as u64,
            Page::Private(k) => 2_000_000 + *k as u64,
            Page::Cal { .. } => 0,
        };
        match spec.kind {
            Kind::Spam => {
                let n = 40 + self.h(host, key, 41) % 40;
                for i in 0..n {
                    let salt = 100 + i * 3;
                    let (target, path) = if self.h(host, key, salt) % 100 < 70 {
                        (
                            host,
                            format!("/p/{}", self.h(host, key, salt + 1) % spec.pages as u64),
                        )
                    } else {
                        let t = self
                            .pick_host(host, key, salt + 2, &[(Kind::Spam, 95), (Kind::Quality, 5)])
                            .unwrap_or(host);
                        (t, format!("/p/{}", self.h(host, key, salt + 1) % 40))
                    };
                    out.push((self.url(target, &path), "click here best deal".into()));
                }
            }
            Kind::Trap => {
                if let Page::Cal { y, m, .. } = page {
                    let (ny, nm) = if *m >= 12 { (y + 1, 1) } else { (*y, m + 1) };
                    out.push((
                        self.url(host, &format!("/cal/{ny}/{nm}/")),
                        "Next month".into(),
                    ));
                    out.push((
                        self.url(host, &format!("/cal/{}/{m}/", y + 1)),
                        "Next year".into(),
                    ));
                    for d in 1..=4 {
                        out.push((
                            self.url(host, &format!("/cal/{y}/{m}/{d}/")),
                            format!("Day {d}"),
                        ));
                    }
                    let p = self.h(host, *y as u64 * 100 + *m as u64, 42) % 1000;
                    out.push((
                        self.url(
                            host,
                            &format!("/cal/{y}/{m}/?view=list&sort=asc&lang=en&page={p}&ref2=x"),
                        ),
                        "List view".into(),
                    ));
                    out.push((
                        self.url(host, &format!("/cal/{y}/{m}/?sessionid={p}")),
                        "Refresh".into(),
                    ));
                } else {
                    out.push((self.url(host, "/cal/2026/1/"), "Events calendar".into()));
                    for k in 0..spec.pages {
                        out.push((self.url(host, &format!("/p/{k}")), self.title(host, k)));
                    }
                }
            }
            Kind::Mirror => {
                for (u, a) in self.links(spec.mirror_of, page, 0) {
                    let src = format!("site{}.sim", spec.mirror_of);
                    out.push((u.replace(&src, &format!("site{host}.sim")), a));
                }
            }
            _ => {
                let pages = spec.pages as u64;
                match page {
                    Page::Index => {
                        let start = if spec.kind == Kind::News {
                            (version as u64 * 3) % pages
                        } else {
                            0
                        };
                        for i in 0..pages.min(25) {
                            let k = ((start + i) % pages) as u32;
                            out.push((self.url(host, &format!("/p/{k}")), self.title(host, k)));
                        }
                    }
                    _ => {
                        let n = 3 + self.h(host, key, 43) % 6;
                        for i in 0..n {
                            let k = (self.h(host, key, 200 + i) % pages) as u32;
                            out.push((self.url(host, &format!("/p/{k}")), self.title(host, k)));
                        }
                    }
                }
                let ncross = 1 + self.h(host, key, 44) % 3;
                let w = [
                    (Kind::Quality, 45),
                    (Kind::News, 12),
                    (Kind::Thin, 10),
                    (Kind::Spa, 10),
                    (Kind::Spam, 8),
                    (Kind::Mirror, 6),
                    (Kind::Trap, 5),
                    (Kind::Challenge, 4),
                ];
                for i in 0..ncross {
                    if let Some(t) = self.pick_host(host, key, 300 + i * 5, &w) {
                        let tk = (self.h(host, key, 302 + i * 5)
                            % self.hosts[t as usize].pages.max(1) as u64)
                            as u32;
                        let anchor = if self.hosts[t as usize].kind == Kind::Spam {
                            "great offer".to_string()
                        } else {
                            self.title(t, tk)
                        };
                        out.push((self.url(t, &format!("/p/{tk}")), anchor));
                    }
                }
                if self.h(host, key, 45) % 100 < 15 {
                    out.push((
                        self.url(host, &format!("/private/{}", key % 1000)),
                        "Members area".into(),
                    ));
                }
            }
        }
        out
    }

    fn body_text(&self, host: u32, page: &Page, version: u32) -> (String, String) {
        let spec = &self.hosts[host as usize];
        if spec.kind == Kind::Mirror {
            let (t, mut b) = self.body_text(spec.mirror_of, page, 0);
            b.push_str(" Archived mirror copy.");
            return (t, b);
        }
        let mut body = String::new();
        let (title, key) = match page {
            Page::Index => (format!("Site {host} home"), 1_000_000 + version as u64),
            Page::Article(k) => (self.title(host, *k), *k as u64),
            Page::Private(k) => ("Members only".into(), 2_000_000 + *k as u64),
            Page::Cal { y, m, d, .. } => {
                return (
                    format!("Calendar {y}-{m}"),
                    format!("Events for {y}-{m}-{d}. No events scheduled."),
                );
            }
        };
        let words = match (spec.kind, page) {
            (_, Page::Index) => 80,
            (Kind::Quality, _) => 300 + (self.h(host, key, 51) % 600) as usize,
            (Kind::News, _) => 300 + (self.h(host, key, 51) % 300) as usize,
            (Kind::Spa, _) => 250 + (self.h(host, key, 51) % 400) as usize,
            (Kind::Spam, _) => 150 + (self.h(host, key, 51) % 150) as usize,
            _ => 30 + (self.h(host, key, 51) % 50) as usize,
        };
        let spam = spec.kind == Kind::Spam;
        // The first ~80 words carry the version so changes are visible.
        let head = words.min(80);
        self.words(
            &mut body,
            host,
            key ^ ((version as u64) << 32),
            52,
            head,
            spam,
        );
        body.push('\n');
        if words > head {
            self.words(&mut body, host, key, 53, words - head, spam);
        }
        (title, body)
    }

    pub fn render(&self, host: u32, page: &Page, version: u32) -> String {
        let spec = &self.hosts[host as usize];
        let (title, body) = self.body_text(host, page, version);
        let links = self.links(host, page, version);
        if spec.kind == Kind::Spa {
            return spa_shell(&title, &body, &links);
        }
        let mut s = String::with_capacity(body.len() + links.len() * 80 + 512);
        let _ = write!(
            s,
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title></head><body>\
             <header><nav><a href=\"/\">Home</a></nav></header>"
        );
        let article = matches!(spec.kind, Kind::Quality | Kind::News | Kind::Mirror)
            && matches!(page, Page::Article(_));
        s.push_str(if article {
            "<article>"
        } else {
            "<div class=\"content\">"
        });
        let _ = write!(s, "<h1>{title}</h1>");
        for para in body.split('\n') {
            let _ = write!(s, "<p>{para}</p>");
        }
        s.push_str(if article { "</article>" } else { "</div>" });
        s.push_str("<aside><ul>");
        for (u, a) in &links {
            let _ = write!(s, "<li><a href=\"{u}\">{a}</a></li>");
        }
        s.push_str("</ul></aside><footer>Powered by websim</footer></body></html>");
        s
    }

    // ----------------------------------------------------------------- truth

    pub fn truth(&self) -> serde_json::Value {
        let mut good_unique = 0u64;
        let mut good_mass = 0f64;
        let mut changing_seen = 0u64;
        let mut fresh = 0u64;
        let mut unique_by_kind: HashMap<&str, u64> = HashMap::new();
        let mut fresh_by_kind: HashMap<&str, (u64, u64)> = HashMap::new();
        for (h, m) in self.rt.iter().enumerate() {
            let h = h as u32;
            let spec = &self.hosts[h as usize];
            let rt = m.lock();
            *unique_by_kind.entry(spec.kind.name()).or_default() +=
                rt.served.len() as u64 + rt.other.len() as u64;
            if !spec.kind.is_good() {
                continue;
            }
            for (&k, &v) in &rt.served {
                good_unique += 1;
                good_mass += self.true_quality(h, k) as f64;
                let page = Page::Article(k);
                if self.change_period(h, &page).is_some() {
                    changing_seen += 1;
                    let e = fresh_by_kind.entry(spec.kind.name()).or_default();
                    e.0 += 1;
                    if self.version(h, &page) == v {
                        fresh += 1;
                        e.1 += 1;
                    }
                }
            }
        }
        let req: HashMap<&str, u64> = KINDS
            .iter()
            .map(|k| (k.name(), self.c.by_kind[k.idx()].load(Relaxed)))
            .collect();
        let total = self.c.total.load(Relaxed).max(1);
        let wasted: u64 = [Kind::Spam, Kind::Trap, Kind::Challenge, Kind::Mirror]
            .iter()
            .map(|k| self.c.by_kind[k.idx()].load(Relaxed))
            .sum();
        serde_json::json!({
            "elapsed_s": self.start.elapsed().as_secs_f64(),
            "requests_total": self.c.total.load(Relaxed),
            "requests_by_kind": req,
            "unique_urls_by_kind": unique_by_kind,
            "status": {
                "2xx": self.c.s2xx.load(Relaxed), "304": self.c.s304.load(Relaxed),
                "4xx": self.c.s404.load(Relaxed), "429": self.c.s429.load(Relaxed),
                "5xx": self.c.s5xx.load(Relaxed),
            },
            "politeness": {
                "rate_limit_hits": self.c.rate_violations.load(Relaxed),
                "rate_limit_hit_pct": 100.0 * self.c.rate_violations.load(Relaxed) as f64 / total as f64,
                "concurrent_requests_same_host": self.c.overlap_violations.load(Relaxed),
                "robots_disallowed_fetches": self.c.robots_violations.load(Relaxed),
            },
            "coverage": {
                "good_pages_universe": self.universe.good_pages,
                "good_pages_fetched": good_unique,
                "good_page_coverage_pct": 100.0 * good_unique as f64 / self.universe.good_pages as f64,
                "quality_weighted_coverage_pct": 100.0 * good_mass / self.universe.good_quality_mass,
                "spa_pages_fetched": self.rt.iter().enumerate()
                    .filter(|(h, _)| self.hosts[*h].kind == Kind::Spa)
                    .map(|(_, m)| m.lock().served.len() as u64).sum::<u64>(),
            },
            "waste": {
                "requests_to_spam_trap_mirror_challenge": wasted,
                "waste_pct": 100.0 * wasted as f64 / total as f64,
            },
            "freshness": {
                "changing_pages_fetched": changing_seen,
                "fresh_now": fresh,
                "freshness_pct": if changing_seen > 0 { 100.0 * fresh as f64 / changing_seen as f64 } else { 0.0 },
                "by_kind": fresh_by_kind.iter().map(|(k, (n, f))| (k.to_string(), 100.0 * *f as f64 / (*n).max(1) as f64)).collect::<HashMap<_, _>>(),
            },
        })
    }
}

fn spa_shell(title: &str, body: &str, links: &[(String, String)]) -> String {
    let data = serde_json::json!({
        "title": title,
        "paras": body.split('\n').collect::<Vec<_>>(),
        "links": links,
    });
    // `</` must not appear inside a <script> block.
    let data = data.to_string().replace("</", "<\\/");
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Loading...</title></head><body>\
<div id=\"root\"></div><noscript>You need to enable JavaScript to run this app.</noscript>\
<script>window.__DATA__={data};</script>\
<script>(function(){{var d=window.__DATA__;document.title=d.title;var r=document.getElementById('root');\
var a=document.createElement('article');var h=document.createElement('h1');h.textContent=d.title;a.appendChild(h);\
d.paras.forEach(function(p){{var e=document.createElement('p');e.textContent=p;a.appendChild(e);}});\
var ul=document.createElement('ul');d.links.forEach(function(l){{var li=document.createElement('li');\
var e=document.createElement('a');e.href=l[0];e.textContent=l[1];li.appendChild(e);ul.appendChild(li);}});\
a.appendChild(ul);r.appendChild(a);}})();</script></body></html>"
    )
}

pub fn challenge_page() -> String {
    "<!doctype html><html><head><title>Just a moment...</title></head><body>\
<div id=\"challenge-platform\"><noscript>Enable JavaScript and cookies to continue</noscript></div>\
<p>Checking your browser before accessing the site.</p></body></html>"
        .to_string()
}

fn build_vocab(seed: u64, n: usize) -> Vec<String> {
    const ON: &[&str] = &[
        "b", "c", "d", "f", "g", "h", "k", "l", "m", "n", "p", "r", "s", "t", "v", "w", "st", "tr",
        "pl", "gr", "ch", "sh",
    ];
    const NU: &[&str] = &["a", "e", "i", "o", "u", "ai", "ea", "ou", "io"];
    const CO: &[&str] = &["", "n", "r", "s", "t", "l", "m", "nd", "rk", "st"];
    let mut set = HashSet::new();
    let mut out = Vec::with_capacity(n);
    let mut i = 0u64;
    while out.len() < n {
        let x = xxh3_64_with_seed(&i.to_le_bytes(), seed ^ 0xABCD);
        i += 1;
        let syl = 1 + (x % 3) as usize;
        let mut w = String::new();
        for s in 0..syl {
            let y = x >> (8 + s * 12);
            w.push_str(ON[(y % ON.len() as u64) as usize]);
            w.push_str(NU[((y >> 4) % NU.len() as u64) as usize]);
            w.push_str(CO[((y >> 8) % CO.len() as u64) as usize]);
        }
        if set.insert(w.clone()) {
            out.push(w);
        }
    }
    out
}
