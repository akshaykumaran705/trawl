//! trawl-node: one shard of the Trawl crawler.
//!
//! Each node owns a subset of hosts (rendezvous hashing), runs its own
//! frontier and politeness state, and forwards URLs for other hosts to their
//! owners over HTTP. There is no central coordinator.

mod crawler;
mod fetch;
mod metrics;
mod store;

use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use clap::Parser;
use crawler::{CrawlConfig, Discovered, Node, RecrawlMode};
use serde_json::json;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use trawl_core::frontier::{Frontier, FrontierConfig, Policy};
use trawl_core::politeness::PolitenessConfig;
use url::Url;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum PolicyArg {
    Fifo,
    Value,
}

#[derive(Parser, Debug)]
#[command(about = "Trawl crawl node")]
struct Args {
    /// Address for the peer/metrics API.
    #[arg(long, default_value = "127.0.0.1:9100")]
    listen: String,
    /// Index of this node in --peers.
    #[arg(long, default_value_t = 0)]
    node_id: usize,
    /// Comma-separated base URLs of all nodes, in the same order on every node.
    #[arg(long, value_delimiter = ',')]
    peers: Vec<String>,
    /// Seed URLs.
    #[arg(long, value_delimiter = ',')]
    seed: Vec<String>,
    /// Fetch seeds from a websim instance (`http://127.0.0.1:8800`).
    #[arg(long)]
    seeds_from_sim: Option<String>,
    #[arg(long, default_value_t = 50)]
    seed_count: usize,
    /// Resolve every `*.sim` host to this IP (synthetic web mode).
    #[arg(long)]
    sim_ip: Option<IpAddr>,
    #[arg(long, default_value_t = 256)]
    workers: usize,
    #[arg(long, value_enum, default_value_t = PolicyArg::Value)]
    policy: PolicyArg,
    #[arg(long, value_enum, default_value_t = RecrawlMode::Adaptive)]
    recrawl: RecrawlMode,
    /// Shadow price of a fetch in the optimal recrawl policy (seconds).
    /// Higher = fewer revisits.
    #[arg(long, default_value_t = 10.0)]
    mu: f64,
    #[arg(long, default_value_t = 60.0)]
    uniform_interval_s: f64,
    /// Value of a refresh relative to a discovery of equal quality.
    #[arg(long, default_value_t = 2.0)]
    freshness_weight: f32,
    /// Prior change rate (changes per second) before any evidence.
    #[arg(long, default_value_t = 1.0 / 300.0)]
    prior_change_rate: f64,
    /// Stop after this many page fetches on this node (0 = no limit).
    #[arg(long, default_value_t = 0)]
    max_fetches: u64,
    /// Stop after this many seconds (0 = no limit).
    #[arg(long, default_value_t = 0)]
    duration_s: u64,
    #[arg(long, default_value_t = 4.0)]
    max_rps_per_host: f64,
    #[arg(long, default_value_t = 0.5)]
    initial_rps_per_host: f64,
    /// Render worker base URL (TypeScript/Playwright service).
    #[arg(long)]
    render_url: Option<String>,
    #[arg(long, default_value_t = 4)]
    render_concurrency: usize,
    #[arg(long, default_value_t = 0.3)]
    render_min_score: f32,
    #[arg(long, default_value = "data")]
    out_dir: PathBuf,
    /// Write a final JSON report here.
    #[arg(long)]
    report: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let peers = if args.peers.is_empty() {
        vec![format!("http://{}", args.listen)]
    } else {
        args.peers.clone()
    };
    let fcfg = FrontierConfig {
        policy: match args.policy {
            PolicyArg::Fifo => Policy::Fifo,
            PolicyArg::Value => Policy::Value,
        },
        per_host_queue_cap: 5_000,
        expected_urls: 20_000_000,
        politeness: PolitenessConfig {
            max_rps: args.max_rps_per_host,
            initial_rps: args.initial_rps_per_host,
            ..Default::default()
        },
        freshness_weight: args.freshness_weight,
        ..Default::default()
    };
    let ccfg = CrawlConfig {
        node_id: args.node_id,
        peers: peers.clone(),
        recrawl: args.recrawl,
        mu: args.mu,
        uniform_interval_s: args.uniform_interval_s,
        prior_change_rate: args.prior_change_rate,
        max_fetches: args.max_fetches,
        render_url: args.render_url.clone(),
        render_min_score: args.render_min_score,
    };
    let client = fetch::client(args.sim_ip);
    let (store_tx, store_handle) =
        store::spawn_writer(args.out_dir.join(format!("node{}", args.node_id)), 20_000);
    let node = Node::new(ccfg, Frontier::new(fcfg), client.clone(), store_tx);

    // Peer + observability API.
    let app = Router::new()
        .route("/enqueue", post(enqueue))
        .route("/stats", get(stats))
        .route("/metrics", get(prom))
        .with_state(node.clone());
    let listener = tokio::net::TcpListener::bind(&args.listen).await?;
    tokio::spawn(async move { axum::serve(listener, app).await });

    // Seeds: every node reads the same list and keeps the hosts it owns.
    let mut seeds = args.seed.clone();
    if let Some(sim) = &args.seeds_from_sim {
        let list: Vec<String> = client
            .get(format!("{sim}/__seeds?n={}", args.seed_count))
            .send()
            .await?
            .json()
            .await?;
        seeds.extend(list);
    }
    let local: Vec<(Url, Discovered)> = seeds
        .iter()
        .filter_map(|s| Url::parse(s).ok())
        .filter(|u| {
            peers.len() == 1
                || trawl_core::shard::owner(&trawl_core::urlnorm::host_key(u), peers.len())
                    == args.node_id
        })
        .map(|u| {
            let d = Discovered {
                url: u.to_string(),
                parent_quality: 0.8,
                anchor_words: 4,
                depth: 0,
                nofollow: false,
                same_host: false,
            };
            (u, d)
        })
        .collect();
    eprintln!(
        "node {}: {} seeds owned of {}",
        args.node_id,
        local.len(),
        seeds.len()
    );
    node.enqueue_local(local);

    let (tx, rx) = async_channel::bounded(args.workers);
    let mut handles = Vec::new();
    for _ in 0..args.workers {
        handles.push(tokio::spawn(node.clone().worker(rx.clone())));
    }
    for _ in 0..args.render_concurrency {
        tokio::spawn(node.clone().render_worker());
    }
    let dispatcher = tokio::spawn(node.clone().dispatch(tx));

    // Outbox flusher + progress log.
    {
        let node = node.clone();
        tokio::spawn(async move {
            let mut tick = 0u64;
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                node.flush_outbox().await;
                tick += 1;
                if tick.is_multiple_of(50) {
                    let s = node.metrics.snapshot();
                    let (pending, hosts) = {
                        let f = node.frontier.lock();
                        (f.pending(), f.hosts())
                    };
                    eprintln!(
                        "node {} t={:.0}s fetched={} ({:.0}/s) stored={} rendered={} pending={} hosts={}",
                        node.cfg.node_id,
                        node.elapsed_s(),
                        s.page_fetches,
                        s.page_fetches as f64 / node.elapsed_s(),
                        s.stored,
                        s.render_ok,
                        pending,
                        hosts
                    );
                }
            }
        });
    }

    let deadline = (args.duration_s > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(args.duration_s));
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if node.stop.load(Relaxed) || deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            node.stop.store(true, Relaxed);
            break;
        }
    }
    let _ = dispatcher.await;
    node.render_rx.close();
    // Let in-flight fetches finish (bounded).
    let _ = tokio::time::timeout(Duration::from_secs(20), futures::future::join_all(handles)).await;
    node.flush_outbox().await;
    let report = report_json(&node);
    if let Some(p) = &args.report {
        std::fs::write(p, serde_json::to_string_pretty(&report)?)?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    drop(node);
    let _ = tokio::time::timeout(Duration::from_secs(10), store_handle).await;
    std::process::exit(0);
}

fn report_json(node: &Node) -> serde_json::Value {
    let s = node.metrics.snapshot();
    let f = node.frontier.lock();
    let el = node.elapsed_s();
    json!({
        "node": node.cfg.node_id,
        "elapsed_s": el,
        "pages_per_s": s.page_fetches as f64 / el,
        "mean_parse_us": if s.s2xx > 0 { s.parse_us as f64 / s.s2xx as f64 } else { 0.0 },
        "metrics": s,
        "frontier": {
            "pending": f.pending(),
            "in_flight": f.in_flight(),
            "hosts": f.hosts(),
            "recrawl_timers": f.timers(),
            "stats": f.stats,
        },
    })
}

async fn enqueue(
    State(node): State<Arc<Node>>,
    Json(batch): Json<Vec<Discovered>>,
) -> &'static str {
    trawl_node_metrics_add(&node, batch.len() as u64);
    let local = batch
        .into_iter()
        .filter_map(|d| Url::parse(&d.url).ok().map(|u| (u, d)))
        .collect();
    node.enqueue_local(local);
    "ok"
}

fn trawl_node_metrics_add(node: &Node, n: u64) {
    metrics::Metrics::add(&node.metrics.received_in, n);
}

async fn stats(State(node): State<Arc<Node>>) -> Json<serde_json::Value> {
    Json(report_json(&node))
}

async fn prom(State(node): State<Arc<Node>>) -> String {
    let mut s = node.metrics.prometheus(node.cfg.node_id);
    let f = node.frontier.lock();
    s.push_str(&format!(
        "trawl_frontier_pending{{node=\"{}\"}} {}\n",
        node.cfg.node_id,
        f.pending()
    ));
    s.push_str(&format!(
        "trawl_frontier_hosts{{node=\"{}\"}} {}\n",
        node.cfg.node_id,
        f.hosts()
    ));
    s
}
