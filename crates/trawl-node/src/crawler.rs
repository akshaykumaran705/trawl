//! The crawl loop: one dispatcher pops leases from the frontier, a pool of
//! async workers fetches, parses, scores and routes discovered URLs.

use crate::fetch::{self, MAX_BODY};
use crate::metrics::Metrics;
use crate::store::{Record, truncate_chars};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use trawl_core::detect::{detect_challenge, needs_render};
use trawl_core::frontier::{Frontier, Item, Lease, Pop, RecrawlInfo};
use trawl_core::parse::{Parsed, parse};
use trawl_core::politeness::Outcome;
use trawl_core::quality::{LinkContext, new_url_value, page_quality};
use trawl_core::recrawl::{ChangeEstimator, optimal_interval};
use trawl_core::simhash::{NearDupIndex, simhash};
use trawl_core::{Millis, shard, urlnorm};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
pub enum RecrawlMode {
    /// Never revisit.
    None,
    /// Revisit every page on a fixed interval (baseline).
    Uniform,
    /// Optimal-freshness intervals from per-page Poisson change estimates.
    Adaptive,
}

#[derive(Debug, Clone)]
pub struct CrawlConfig {
    pub node_id: usize,
    pub peers: Vec<String>,
    pub recrawl: RecrawlMode,
    pub mu: f64,
    pub uniform_interval_s: f64,
    pub prior_change_rate: f64,
    pub max_fetches: u64,
    pub render_url: Option<String>,
    /// Only pages at least this valuable are worth a browser.
    pub render_min_score: f32,
}

/// A page whose static HTML is an empty JS shell, waiting for a browser.
pub struct RenderJob {
    lease: Lease,
    item: Item,
    fp: u64,
    html: String,
    etag: Option<String>,
}

/// A discovered URL plus the context the *owning* node needs to score it.
/// Scoring happens on the owner because only the owner knows the target
/// host's track record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Discovered {
    pub url: String,
    pub parent_quality: f32,
    pub anchor_words: u16,
    pub depth: u16,
    pub nofollow: bool,
    pub same_host: bool,
}

#[derive(Default)]
struct PageMeta {
    content_hash: u64,
    etag: Option<String>,
    quality: f32,
    last_fetch: Millis,
    est: ChangeEstimator,
}

pub struct Node {
    pub cfg: CrawlConfig,
    pub frontier: Mutex<Frontier>,
    pub metrics: Metrics,
    wake: Notify,
    client: reqwest::Client,
    start: Instant,
    dedup: Mutex<NearDupIndex>,
    pages: Mutex<HashMap<u64, PageMeta>>,
    /// Host-level change statistics: the prior for pages we have not revisited yet.
    host_change: Mutex<HashMap<u32, ChangeEstimator>>,
    outbox: Mutex<Vec<Vec<Discovered>>>,
    store: mpsc::Sender<Record>,
    render_tx: async_channel::Sender<RenderJob>,
    pub render_rx: async_channel::Receiver<RenderJob>,
    pub stop: AtomicBool,
    budget_used: AtomicU64,
}

#[derive(Deserialize)]
struct RenderResponse {
    ok: bool,
    html: Option<String>,
}

impl Node {
    pub fn new(
        cfg: CrawlConfig,
        frontier: Frontier,
        client: reqwest::Client,
        store: mpsc::Sender<Record>,
    ) -> Arc<Self> {
        let npeers = cfg.peers.len().max(1);
        let (render_tx, render_rx) = async_channel::bounded(512);
        Arc::new(Node {
            render_tx,
            render_rx,
            cfg,
            frontier: Mutex::new(frontier),
            metrics: Metrics::default(),
            wake: Notify::new(),
            client,
            start: Instant::now(),
            dedup: Mutex::new(NearDupIndex::new(3)),
            pages: Mutex::new(HashMap::new()),
            host_change: Mutex::new(HashMap::new()),
            outbox: Mutex::new(vec![Vec::new(); npeers]),
            store,
            stop: AtomicBool::new(false),
            budget_used: AtomicU64::new(0),
        })
    }

    pub fn now(&self) -> Millis {
        self.start.elapsed().as_millis() as Millis
    }

    pub fn elapsed_s(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn n_nodes(&self) -> usize {
        self.cfg.peers.len().max(1)
    }

    /// Route a discovered URL to its owner (possibly this node).
    pub fn route(&self, batch: Vec<Discovered>) {
        let n = self.n_nodes();
        let mut local = Vec::new();
        {
            let mut out = self.outbox.lock();
            for d in batch {
                let Ok(u) = Url::parse(&d.url) else { continue };
                let owner = if n == 1 {
                    0
                } else {
                    shard::owner(&urlnorm::host_key(&u), n)
                };
                if owner == self.cfg.node_id {
                    local.push((u, d));
                } else {
                    out[owner].push(d);
                }
            }
        }
        self.enqueue_local(local);
    }

    pub fn enqueue_local(&self, batch: Vec<(Url, Discovered)>) {
        if batch.is_empty() {
            return;
        }
        let now = self.now();
        let mut f = self.frontier.lock();
        let mut queued = 0;
        for (u, d) in batch {
            let host = urlnorm::host_key(&u);
            let ctx = LinkContext {
                parent_quality: d.parent_quality,
                host_quality: f.host_quality(&host),
                anchor_words: d.anchor_words as usize,
                trap_score: urlnorm::trap_score(&u),
                depth: d.depth,
                nofollow: d.nofollow,
                same_host: d.same_host,
            };
            let score = new_url_value(&ctx);
            let item = Item {
                url: u.into(),
                score,
                depth: d.depth,
                parent_quality: d.parent_quality,
                recrawl: None,
            };
            if f.push(&host, item, now) == trawl_core::frontier::PushResult::Queued {
                queued += 1;
            }
        }
        drop(f);
        Metrics::add(&self.metrics.enqueued_local, queued);
        self.wake.notify_one();
    }

    /// Ship queued cross-shard URLs to their owners.
    pub async fn flush_outbox(self: &Arc<Self>) {
        let batches: Vec<(usize, Vec<Discovered>)> = {
            let mut out = self.outbox.lock();
            out.iter_mut()
                .enumerate()
                .filter(|(_, v)| !v.is_empty())
                .map(|(i, v)| (i, std::mem::take(v)))
                .collect()
        };
        for (peer, batch) in batches {
            let n = batch.len() as u64;
            let url = format!("{}/enqueue", self.cfg.peers[peer]);
            match self.client.post(&url).json(&batch).send().await {
                Ok(r) if r.status().is_success() => Metrics::add(&self.metrics.forwarded_out, n),
                _ => {
                    // Peer down: keep the URLs and retry on the next flush.
                    self.outbox.lock()[peer].extend(batch);
                }
            }
        }
    }

    /// Single dispatcher: pops leases and hands them to workers. Politeness
    /// lives entirely in the frontier, so the dispatcher never sleeps per host.
    pub async fn dispatch(self: Arc<Self>, tx: async_channel::Sender<Lease>) {
        while !self.stop.load(Relaxed) {
            let pop = self.frontier.lock().pop(self.now());
            match pop {
                Pop::Lease(l) => {
                    if l.item.is_some() {
                        let used = self.budget_used.fetch_add(1, Relaxed) + 1;
                        if self.cfg.max_fetches > 0 && used > self.cfg.max_fetches {
                            self.stop.store(true, Relaxed);
                            break;
                        }
                    }
                    if tx.send(l).await.is_err() {
                        break;
                    }
                }
                Pop::Wait(next) => {
                    let now = self.now();
                    let ms = next
                        .map(|t| t.saturating_sub(now))
                        .unwrap_or(50)
                        .clamp(1, 50);
                    tokio::select! {
                        _ = self.wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                    }
                }
            }
        }
        tx.close();
    }

    pub async fn worker(self: Arc<Self>, rx: async_channel::Receiver<Lease>) {
        while let Ok(lease) = rx.recv().await {
            match lease.item.clone() {
                None => self.fetch_robots(&lease).await,
                Some(item) => self.fetch_page(&lease, item).await,
            }
            self.wake.notify_one();
        }
    }

    async fn fetch_robots(&self, lease: &Lease) {
        Metrics::inc(&self.metrics.robots_fetches);
        let url = format!("http://{}/robots.txt", lease.host_name);
        let t0 = Instant::now();
        let (status, body) = match self.client.get(&url).send().await {
            Ok(r) => {
                let s = r.status().as_u16();
                let b = fetch::read_capped(r, 512 * 1024)
                    .await
                    .map(|x| x.0)
                    .unwrap_or_default();
                (s, b)
            }
            Err(_) => (599, Vec::new()),
        };
        let lat = t0.elapsed().as_millis() as Millis;
        // A 429 on robots.txt is "slow down", not "site unreachable".
        let status = if status == 429 { 503 } else { status };
        self.frontier
            .lock()
            .robots_done(lease.host, status, &body, lat, self.now());
    }

    async fn fetch_page(&self, lease: &Lease, item: Item) {
        Metrics::inc(&self.metrics.page_fetches);
        let fp = urlnorm::fingerprint(&item.url);
        let etag = if item.recrawl.is_some() {
            self.pages.lock().get(&fp).and_then(|m| m.etag.clone())
        } else {
            None
        };
        let mut req = self.client.get(&item.url);
        if let Some(e) = &etag {
            req = req.header("if-none-match", e);
        }
        let t0 = Instant::now();
        let resp = req.send().await;
        let outcome = match resp {
            Err(_) => {
                Metrics::inc(&self.metrics.net_errors);
                Outcome::Error
            }
            Ok(resp) => self.handle_response(lease, &item, fp, resp).await,
        };
        let lat = t0.elapsed().as_millis() as Millis;
        self.frontier
            .lock()
            .complete(lease.host, outcome, lat, self.now());
    }

    async fn handle_response(
        &self,
        lease: &Lease,
        item: &Item,
        fp: u64,
        resp: reqwest::Response,
    ) -> Outcome {
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let m = &self.metrics;
        match status {
            304 => {
                Metrics::inc(&m.s304);
                self.after_recrawl_check(lease, item, fp, false, None, None);
                Outcome::Ok
            }
            300..=399 => {
                Metrics::inc(&m.s3xx);
                if let Some(loc) = headers.get("location").and_then(|v| v.to_str().ok()) {
                    let base = Url::parse(&item.url).ok();
                    if let Some(u) = base.as_ref().and_then(|b| urlnorm::normalize(b, loc)) {
                        let same = base.map(|b| b.host_str() == u.host_str()).unwrap_or(false);
                        self.route(vec![Discovered {
                            url: u.into(),
                            parent_quality: item.parent_quality,
                            anchor_words: 3,
                            depth: item.depth,
                            nofollow: false,
                            same_host: same,
                        }]);
                    }
                }
                Outcome::Ok
            }
            429 | 503 => {
                let body = fetch::read_capped(resp, 64 * 1024)
                    .await
                    .map(|x| x.0)
                    .unwrap_or_default();
                if detect_challenge(status, &String::from_utf8_lossy(&body)).is_some() {
                    Metrics::inc(&m.challenges);
                    return Outcome::Challenge;
                }
                if status == 429 {
                    Metrics::inc(&m.s429)
                } else {
                    Metrics::inc(&m.s5xx)
                }
                // Not our fault the server is busy: keep the URL.
                self.frontier
                    .lock()
                    .requeue(lease.host, item.clone(), self.now());
                Outcome::Throttled {
                    retry_after_ms: fetch::retry_after_ms(&headers),
                }
            }
            200..=299 => {
                Metrics::inc(&m.s2xx);
                let is_html = headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(|c| c.contains("html"))
                    .unwrap_or(true);
                let Ok((body, _trunc)) = fetch::read_capped(resp, MAX_BODY).await else {
                    Metrics::inc(&m.net_errors);
                    return Outcome::Error;
                };
                Metrics::add(&m.bytes, body.len() as u64);
                if !is_html {
                    return Outcome::Ok;
                }
                let html = String::from_utf8_lossy(&body).into_owned();
                if detect_challenge(200, &html).is_some() {
                    Metrics::inc(&m.challenges);
                    return Outcome::Challenge;
                }
                self.process_html(
                    lease,
                    item,
                    fp,
                    html,
                    headers
                        .get("etag")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from),
                )
                .await;
                Outcome::Ok
            }
            400..=499 => {
                Metrics::inc(&m.s4xx);
                if status == 403 {
                    let body = fetch::read_capped(resp, 64 * 1024)
                        .await
                        .map(|x| x.0)
                        .unwrap_or_default();
                    if detect_challenge(403, &String::from_utf8_lossy(&body)).is_some() {
                        Metrics::inc(&m.challenges);
                        return Outcome::Challenge;
                    }
                }
                Outcome::Ok
            }
            _ => {
                Metrics::inc(&m.s5xx);
                Outcome::Error
            }
        }
    }

    async fn process_html(
        &self,
        lease: &Lease,
        item: &Item,
        fp: u64,
        html: String,
        etag: Option<String>,
    ) {
        let m = &self.metrics;
        let Ok(base) = Url::parse(&item.url) else {
            return;
        };
        let t0 = Instant::now();
        let parsed = parse(&html, &base);
        Metrics::add(&m.parse_us, t0.elapsed().as_micros() as u64);

        if self.cfg.render_url.is_some() && needs_render(&parsed.features, &html).render {
            // Rendering is decoupled from fetching: the host lease is released
            // as soon as the bytes are in, and the page waits in a bounded
            // render queue. If the queue is full or the page is not worth a
            // browser, we keep the static version.
            if item.score >= self.cfg.render_min_score {
                let job = RenderJob {
                    lease: lease.clone(),
                    item: item.clone(),
                    fp,
                    html,
                    etag: etag.clone(),
                };
                match self.render_tx.try_send(job) {
                    Ok(()) => return,
                    Err(_) => Metrics::inc(&m.render_skipped),
                }
            } else {
                Metrics::inc(&m.render_skipped);
            }
        }
        self.finish_page(lease, item, fp, parsed, false, etag);
    }

    /// Render workers: pull jobs, call the TypeScript/Playwright service,
    /// then finish the page exactly like a static one.
    pub async fn render_worker(self: Arc<Self>) {
        let Some(render_url) = self.cfg.render_url.clone() else {
            return;
        };
        while let Ok(job) = self.render_rx.recv().await {
            if self.stop.load(Relaxed) {
                break;
            }
            let Ok(base) = Url::parse(&job.item.url) else {
                continue;
            };
            match self
                .render(&render_url, &job.item.url, &job.html, &base)
                .await
            {
                Some(parsed) => {
                    self.finish_page(&job.lease, &job.item, job.fp, parsed, true, job.etag)
                }
                None => {
                    let parsed = parse(&job.html, &base);
                    self.finish_page(&job.lease, &job.item, job.fp, parsed, false, job.etag);
                }
            }
        }
    }

    fn finish_page(
        &self,
        lease: &Lease,
        item: &Item,
        fp: u64,
        parsed: Parsed,
        rendered: bool,
        etag: Option<String>,
    ) {
        let m = &self.metrics;
        let Ok(base) = Url::parse(&item.url) else {
            return;
        };
        let quality = page_quality(&parsed.features);
        let text_hash = urlnorm::fingerprint(&parsed.text);
        let sh = simhash(&parsed.text);

        if item.recrawl.is_some() {
            let changed = self
                .pages
                .lock()
                .get(&fp)
                .map(|p| p.content_hash != text_hash)
                .unwrap_or(true);
            self.after_recrawl_check(
                lease,
                item,
                fp,
                changed,
                Some((text_hash, quality)),
                etag.clone(),
            );
            if !changed {
                return;
            }
        } else {
            let dup = self.dedup.lock().check_and_insert(sh).is_some();
            self.frontier.lock().record_page(lease.host, quality, dup);
            if dup {
                Metrics::inc(&m.near_dups);
                return; // don't index mirrors and don't follow their links
            }
            let now = self.now();
            self.pages.lock().insert(
                fp,
                PageMeta {
                    content_hash: text_hash,
                    etag,
                    quality,
                    last_fetch: now,
                    est: ChangeEstimator::default(),
                },
            );
            let prior = self.host_prior(lease.host);
            self.schedule_recrawl(lease, item, quality, prior, now);
        }

        if !parsed.nofollow {
            self.follow_links(&parsed, &base, quality, item.depth);
        }
        if parsed.noindex {
            Metrics::inc(&m.noindex);
            return;
        }
        Metrics::inc(&m.stored);
        let rec = Record {
            url: item.url.clone(),
            status: 200,
            fetched_ms: self.now(),
            quality,
            simhash: format!("{sh:016x}"),
            title: parsed.title.clone(),
            text: truncate_chars(&parsed.text, 4000),
            rendered,
            links: parsed.links.len(),
            recrawl: item.recrawl.is_some(),
            changed: item.recrawl.map(|_| true),
        };
        let _ = self.store.try_send(rec);
    }

    fn follow_links(&self, parsed: &Parsed, base: &Url, quality: f32, depth: u16) {
        Metrics::add(&self.metrics.links_found, parsed.links.len() as u64);
        let batch = parsed
            .links
            .iter()
            .map(|l| Discovered {
                url: l.url.to_string(),
                parent_quality: quality,
                anchor_words: l.anchor.split_whitespace().count().min(64) as u16,
                depth: depth + 1,
                nofollow: l.nofollow,
                same_host: l.url.host_str() == base.host_str() && l.url.port() == base.port(),
            })
            .collect();
        self.route(batch);
    }

    /// Update the change estimator after revisiting a page and schedule the next visit.
    fn after_recrawl_check(
        &self,
        lease: &Lease,
        item: &Item,
        fp: u64,
        changed: bool,
        new: Option<(u64, f32)>,
        etag: Option<String>,
    ) {
        Metrics::inc(&self.metrics.recrawls);
        if changed {
            Metrics::inc(&self.metrics.recrawl_changed);
        }
        let now = self.now();
        let (quality, lambda) = {
            let mut pages = self.pages.lock();
            let Some(meta) = pages.get_mut(&fp) else {
                return;
            };
            let interval_s = now.saturating_sub(meta.last_fetch) as f64 / 1000.0;
            meta.est.observe(interval_s, changed);
            self.host_change
                .lock()
                .entry(lease.host)
                .or_default()
                .observe(interval_s, changed);
            meta.last_fetch = now;
            if let Some((h, q)) = new {
                meta.content_hash = h;
                meta.quality = q;
            }
            if etag.is_some() {
                meta.etag = etag;
            }
            let prior = self.host_prior(lease.host);
            (meta.quality, meta.est.lambda(prior))
        };
        self.schedule_recrawl(lease, item, quality, lambda, now);
    }

    /// Change-rate prior for a page: what we have learned about its host,
    /// falling back to the global prior.
    fn host_prior(&self, host: u32) -> f64 {
        self.host_change
            .lock()
            .get(&host)
            .map(|e| e.lambda(self.cfg.prior_change_rate))
            .unwrap_or(self.cfg.prior_change_rate)
    }

    fn schedule_recrawl(&self, lease: &Lease, item: &Item, quality: f32, lambda: f64, now: Millis) {
        let due_s = match self.cfg.recrawl {
            RecrawlMode::None => return,
            RecrawlMode::Uniform => {
                if quality <= 0.05 {
                    return;
                }
                Some(self.cfg.uniform_interval_s)
            }
            RecrawlMode::Adaptive => optimal_interval(quality, lambda, self.cfg.mu, 5.0, 3600.0),
        };
        let Some(due_s) = due_s else { return };
        let mut it = item.clone();
        it.recrawl = Some(RecrawlInfo {
            quality,
            lambda,
            last_fetch: now,
        });
        self.frontier.lock().schedule_recrawl(
            &lease.host_name,
            it,
            now + (due_s * 1000.0) as Millis,
        );
    }

    async fn render(&self, render_url: &str, url: &str, html: &str, base: &Url) -> Option<Parsed> {
        Metrics::inc(&self.metrics.render_requests);
        let body = serde_json::json!({ "url": url, "html": html, "timeoutMs": 8000 });
        let resp = self
            .client
            .post(format!("{render_url}/render"))
            .json(&body)
            .timeout(Duration::from_secs(20))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => match r.json::<RenderResponse>().await {
                Ok(RenderResponse {
                    ok: true,
                    html: Some(h),
                }) => {
                    Metrics::inc(&self.metrics.render_ok);
                    Some(parse(&h, base))
                }
                _ => {
                    Metrics::inc(&self.metrics.render_failed);
                    None
                }
            },
            _ => {
                Metrics::inc(&self.metrics.render_failed);
                None
            }
        }
    }
}
