//! Hot-path microbenchmarks. Run with:
//!   cargo run --release -p trawl-core --example microbench
use std::time::Instant;
use trawl_core::bloom::BloomFilter;
use trawl_core::frontier::{Frontier, FrontierConfig, Item, Pop};
use trawl_core::politeness::Outcome;
use trawl_core::simhash::{NearDupIndex, simhash};
use trawl_core::urlnorm;
use url::Url;

fn main() {
    // --- URL normalisation
    let base = Url::parse("http://example.com/blog/2026/post").unwrap();
    let hrefs: Vec<String> = (0..200_000)
        .map(|i| format!("../p/{i}?utm_source=x&b=2&a=1#frag"))
        .collect();
    let t = Instant::now();
    let mut n = 0;
    for h in &hrefs {
        n += urlnorm::normalize(&base, h).is_some() as usize;
    }
    report("urlnorm::normalize", n, t);

    // --- Bloom filter
    let mut bf = BloomFilter::new(10_000_000, 0.01);
    let keys: Vec<String> = (0..2_000_000)
        .map(|i| format!("http://site{}.com/p/{i}", i % 50_000))
        .collect();
    let t = Instant::now();
    for k in &keys {
        bf.check_and_insert(k.as_bytes());
    }
    report(
        "bloom check_and_insert (10M-capacity filter)",
        keys.len(),
        t,
    );
    println!(
        "  bloom memory for 10M URLs at 1% fp: {:.1} MB",
        bf.memory_bytes() as f64 / 1e6
    );

    // --- Frontier: push 2M URLs across 50k hosts, then pop/complete them all.
    let mut f = Frontier::new(FrontierConfig {
        expected_urls: 4_000_000,
        ..Default::default()
    });
    let t = Instant::now();
    for (i, k) in keys.iter().enumerate() {
        let host = format!("site{}.com", i % 50_000);
        f.push(
            &host,
            Item {
                url: k.clone(),
                score: (i % 997) as f32 / 997.0,
                depth: 1,
                parent_quality: 0.5,
                recrawl: None,
            },
            0,
        );
    }
    report("frontier push", keys.len(), t);
    let t = Instant::now();
    let mut now = 0u64;
    let mut ops = 0usize;
    while f.pending() > 0 {
        match f.pop(now) {
            Pop::Lease(l) => {
                if l.item.is_none() {
                    f.robots_done(l.host, 404, b"", 1, now);
                } else {
                    f.complete(l.host, Outcome::Ok, 1, now);
                }
                ops += 1;
            }
            Pop::Wait(next) => now = next.unwrap_or(now + 1),
        }
    }
    report("frontier pop+complete (politeness enforced)", ops, t);

    // --- SimHash + near-dup index
    let doc: String = (0..600)
        .map(|i| format!("word{} ", (i * 7919) % 1500))
        .collect();
    let t = Instant::now();
    let mut idx = NearDupIndex::new(3);
    for i in 0..20_000 {
        let h = simhash(&doc) ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        idx.check_and_insert(h);
    }
    report("simhash(600 words) + near-dup lookup", 20_000, t);
}

fn report(name: &str, n: usize, t: Instant) {
    let s = t.elapsed().as_secs_f64();
    println!(
        "{name:<48} {n:>9} ops  {:>9.0} ops/s  {:>7.2} µs/op",
        n as f64 / s,
        s * 1e6 / n as f64
    );
}
