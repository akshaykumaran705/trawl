//! websim: a deterministic synthetic web for evaluating crawlers.
//!
//! One HTTP server pretends to be thousands of hosts (`site{N}.sim`, picked by
//! the Host header). Every host has a hidden "kind" and the server keeps the
//! ground truth, so after a crawl it can score the crawler on things you can
//! never measure on the real web:
//!
//! - quality-weighted coverage: how much of the *good* content was fetched
//! - waste: fetches spent on spam farms, calendar traps, mirrors, challenge pages
//! - freshness: fraction of changing pages whose latest fetched version is current
//! - politeness: requests that broke a host's rate limit, overlapped, or hit
//!   robots.txt-disallowed paths
//!
//! Host kinds: quality, news (fast-changing), thin, spam (link farms), trap
//! (infinite calendars), spa (content only after JS runs), challenge
//! (anti-bot interstitial on every page), mirror (near-duplicate copies).

mod world;

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Response, StatusCode, Uri},
};
use clap::Parser;
use std::sync::Arc;
use world::{Kind, Sim};

#[derive(Parser, Debug, Clone)]
struct Args {
    #[arg(long, default_value_t = 8800)]
    port: u16,
    #[arg(long, default_value_t = 2000)]
    hosts: u32,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// Multiply simulated server latency (0 disables it).
    #[arg(long, default_value_t = 1.0)]
    latency_scale: f64,
    /// Do not answer fast requests with 429 (for raw throughput tests).
    #[arg(long)]
    no_rate_limit: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let mut sim = Sim::new(args.hosts, args.seed, args.port, args.latency_scale);
    sim.enforce_rate_limit = !args.no_rate_limit;
    let sim = Arc::new(sim);
    eprintln!(
        "websim: {} hosts on :{} | good pages {} (quality mass {:.0}) | changing pages {}",
        args.hosts,
        args.port,
        sim.universe.good_pages,
        sim.universe.good_quality_mass,
        sim.universe.changing_pages
    );
    let app = Router::new().fallback(handle).with_state(sim);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", args.port)).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn handle(State(sim): State<Arc<Sim>>, headers: HeaderMap, uri: Uri) -> Response<Body> {
    let path = uri.path().to_string();
    let query = uri.query().unwrap_or("").to_string();
    if path == "/__truth" {
        return json(serde_json::to_string_pretty(&sim.truth()).unwrap());
    }
    if path == "/__seeds" {
        let n = query
            .strip_prefix("n=")
            .and_then(|v| v.parse().ok())
            .unwrap_or(50);
        return json(serde_json::to_string(&sim.seeds(n)).unwrap());
    }
    let host_hdr = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let Some(host) = sim.host_from_header(host_hdr) else {
        return status(StatusCode::NOT_FOUND, "unknown host");
    };

    // Politeness accounting happens on arrival, before latency is simulated.
    let rate_ok = sim.on_request_start(host, &path);
    let latency = sim.latency(host);
    if !latency.is_zero() {
        tokio::time::sleep(latency).await;
    }
    let resp = if !rate_ok {
        let mut r = status(StatusCode::TOO_MANY_REQUESTS, "slow down");
        r.headers_mut()
            .insert("retry-after", HeaderValue::from_static("2"));
        r
    } else {
        serve(&sim, host, &path, &query, &headers)
    };
    sim.on_request_end(host, resp.status().as_u16());
    resp
}

fn serve(sim: &Sim, host: u32, path: &str, query: &str, headers: &HeaderMap) -> Response<Body> {
    let spec = &sim.hosts[host as usize];
    if path == "/robots.txt" {
        return match sim.robots(host) {
            Some(txt) => text(StatusCode::OK, "text/plain", txt),
            None => status(StatusCode::NOT_FOUND, "no robots"),
        };
    }
    if spec.kind == Kind::Challenge {
        return text(
            StatusCode::SERVICE_UNAVAILABLE,
            "text/html",
            world::challenge_page(),
        );
    }
    let Some(page) = sim.resolve_page(host, path, query) else {
        return status(StatusCode::NOT_FOUND, "not found");
    };
    let version = sim.version(host, &page);
    let etag = format!("\"v{version}\"");
    if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
        sim.record_served(host, &page, version, true);
        let mut r = status(StatusCode::NOT_MODIFIED, "");
        r.headers_mut()
            .insert("etag", HeaderValue::from_str(&etag).unwrap());
        return r;
    }
    let html = sim.render(host, &page, version);
    sim.record_served(host, &page, version, false);
    let mut r = text(StatusCode::OK, "text/html; charset=utf-8", html);
    r.headers_mut()
        .insert("etag", HeaderValue::from_str(&etag).unwrap());
    r
}

fn text(code: StatusCode, ctype: &'static str, body: String) -> Response<Body> {
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = code;
    r.headers_mut()
        .insert("content-type", HeaderValue::from_static(ctype));
    r
}
fn status(code: StatusCode, msg: &'static str) -> Response<Body> {
    text(code, "text/plain", msg.to_string())
}
fn json(body: String) -> Response<Body> {
    text(StatusCode::OK, "application/json", body)
}
