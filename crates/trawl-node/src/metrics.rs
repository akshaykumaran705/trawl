//! Lock-free counters exposed as JSON (/stats) and Prometheus text (/metrics).

use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        #[derive(Default)]
        pub struct Metrics { $(pub $name: AtomicU64,)* }

        #[derive(Serialize, Clone, Default)]
        pub struct Snapshot { $(pub $name: u64,)* }

        impl Metrics {
            pub fn snapshot(&self) -> Snapshot {
                Snapshot { $($name: self.$name.load(Relaxed),)* }
            }
            pub fn prometheus(&self, node: usize) -> String {
                let mut s = String::new();
                $(
                    s.push_str(&format!("trawl_{}_total{{node=\"{}\"}} {}\n", stringify!($name), node, self.$name.load(Relaxed)));
                )*
                s
            }
        }
    };
}

counters!(
    page_fetches,
    robots_fetches,
    bytes,
    s2xx,
    s3xx,
    s304,
    s4xx,
    s429,
    s5xx,
    net_errors,
    challenges,
    render_requests,
    render_ok,
    render_failed,
    render_skipped,
    near_dups,
    noindex,
    stored,
    links_found,
    enqueued_local,
    forwarded_out,
    received_in,
    recrawls,
    recrawl_changed,
    parse_us,
);

impl Metrics {
    #[inline]
    pub fn inc(c: &AtomicU64) {
        c.fetch_add(1, Relaxed);
    }
    #[inline]
    pub fn add(c: &AtomicU64, v: u64) {
        c.fetch_add(v, Relaxed);
    }
}
