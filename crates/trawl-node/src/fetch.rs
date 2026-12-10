//! HTTP client setup, DNS override for the synthetic web, capped body reads.

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

pub const USER_AGENT: &str = "TrawlBot/0.1 (+https://github.com/akshaykumaran705/trawl)";
pub const MAX_BODY: usize = 2 * 1024 * 1024;

/// Resolves `*.sim` to a fixed address (the websim server) and everything
/// else through the system resolver.
struct SimResolver {
    sim_ip: Option<IpAddr>,
}

impl Resolve for SimResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let sim_ip = self.sim_ip;
        Box::pin(async move {
            if let (Some(ip), true) = (sim_ip, host.ends_with(".sim")) {
                let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let addrs: Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

pub fn client(sim_ip: Option<IpAddr>) -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .dns_resolver(Arc::new(SimResolver { sim_ip }))
        .redirect(reqwest::redirect::Policy::none()) // redirects go back through the frontier
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_nodelay(true)
        .build()
        .expect("http client")
}

/// Read at most `cap` bytes of the body; returns (bytes, truncated).
pub async fn read_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> reqwest::Result<(Vec<u8>, bool)> {
    let mut buf =
        Vec::with_capacity(resp.content_length().unwrap_or(16 * 1024).min(cap as u64) as usize);
    while let Some(chunk) = resp.chunk().await? {
        if buf.len() + chunk.len() > cap {
            buf.extend_from_slice(&chunk[..cap - buf.len()]);
            return Ok((buf, true));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, false))
}

pub fn retry_after_ms(h: &reqwest::header::HeaderMap) -> Option<u64> {
    let v = h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    v.trim().parse::<u64>().ok().map(|s| s.min(3600) * 1000)
}
