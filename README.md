# Trawl

**A polite, quality-first distributed web crawler.** Rust crawl nodes decide
what to fetch, how fast and when to come back. A TypeScript render pool drives
headless Chromium through Playwright and raw CDP for JavaScript-only pages.
A synthetic web (`websim`) grades the crawler against ground truth, so every
claim below is a measured number.

[![ci](https://github.com/akshaykumaran705/trawl/actions/workflows/ci.yml/badge.svg)](https://github.com/akshaykumaran705/trawl/actions/workflows/ci.yml)

## Why this exists

Fetching a page is easy. The hard part of crawling for AI search is
**spending a fixed crawl budget well**: find the good pages before the spam,
never hurt the sites you depend on, keep the index fresh, and still get the
content that only exists after JavaScript runs. Trawl treats all of these as
one scheduling problem with one currency, the *expected value of the next fetch*:

```
new URL : value = predicted page quality x (1 - P(crawler trap))
revisit : value = 2 x quality x P(page changed since last visit)
host    : crawl rate = min(politeness capacity, demand from its best pending URL)
```

## Results (synthetic web, 2,000 hosts, 2 vCPU VM)

Full tables and the commands to reproduce them: [`bench/RESULTS.md`](bench/RESULTS.md).

| Question | Baseline | Trawl | |
|---|---|---|---|
| Good content found with the same 40k-fetch budget (quality-weighted coverage) | FIFO: 17.9% | **22.8%** | +27% relative |
| Fetches wasted on spam farms, traps, mirrors, bot walls | FIFO: 35.6% | **24.9%** | spam fetches 7,238 to 771 (-89%) |
| Revisit fetches needed for the same index freshness | every page / 60 s: 29,143 revisits, 51.4% fresh | **21,888 revisits, 53.3% fresh** | 25% fewer revisits |
| JS-only (SPA) pages fetched in 90 s | static only: 776 | **with render pool: 4,375** | 5.6x, 500 rendered |
| Two requests in flight to one host / robots.txt violations | | **0 / 0 in every run** | structural, verified by websim |
| Pages per second, one node (CPU-bound run) | | **6,055 pages/s** | ~6 KB synthetic pages, sim shares the CPU |
| Frontier lease + release (one core, 50k hosts) | | **~1M ops/s** | 100M pages/day needs ~1.2k/s |

Honest caveats: this is a synthetic web, pages are small, and the crawler
and simulator share two vCPUs. The point of websim is *relative* comparison
against ground truth, which the real web cannot give you. See
[DESIGN.md §12](DESIGN.md#12-capacity-model-for-100m-pagesday) for the
assumption-by-assumption capacity model for 100M+ pages/day, and
[§13](DESIGN.md#13-known-limitations-and-next-steps) for what is not built yet.

## Architecture

```mermaid
flowchart LR
  subgraph node["trawl-node (one per shard, Rust + tokio)"]
    F["Frontier<br/>per-host priority queues<br/>waiting heap: next allowed time<br/>ready heap: best value"]
    D[dispatcher] --> W["fetch workers<br/>reqwest, conditional GET,<br/>redirects back to frontier"]
    F -- "lease (1 per host)" --> D
    W -- "complete(): AIMD politeness" --> F
    W --> P["parse, quality, SimHash,<br/>challenge + SPA detection"]
    P -- "links (scored on owner)" --> R{rendezvous<br/>hash}
    R -- "own hosts" --> F
    P -- "JS shells" --> Q[bounded render queue]
    P --> S[(zstd JSONL segments)]
  end
  R -- "POST /enqueue (batched)" --> O[other nodes]
  Q -- "POST /render (HTML bytes)" --> RW["render-worker (TypeScript)<br/>Playwright + raw CDP<br/>N isolated contexts"]
  W <--> SIM["websim: 2,000 fake hosts<br/>with ground truth"]
```

| Part | Language | What it does |
|---|---|---|
| [`crates/trawl-core`](crates/trawl-core/src) | Rust | Frontier, politeness (AIMD + RFC 9309 robots), value scoring, Poisson change estimation and optimal recrawl intervals, blocked Bloom filter, SimHash near-dup index, trap/SPA/challenge detection, rendezvous sharding. No I/O, 30 unit tests. |
| [`crates/trawl-node`](crates/trawl-node/src) | Rust | The crawl service: dispatcher + async workers, cross-shard routing, render queue, `/stats` and Prometheus `/metrics`, document segments. |
| [`render-worker`](render-worker/src) | TypeScript | Chromium pool. Renders from the crawler's bytes (never re-fetches), blocks heavy resources with `Network.setBlockedURLs`, waits for network *and* DOM quiet, snapshots with `DOM.getOuterHTML`, recycles contexts. |
| [`crates/websim`](crates/websim/src) | Rust | One server impersonating thousands of hosts: quality sites, news (changes every 20 to 90 s), link farms, infinite calendars, SPAs, bot walls, mirrors, rate limits, robots rules. Reports ground truth at `/__truth`. |

## How it maps to the role

| Exa is looking for | Where it is in Trawl |
|---|---|
| Distributed crawler for 100M+ pages/day | Shared-nothing shards via rendezvous hashing, batched cross-shard URL routing, 3-node run with 0 politeness overlaps, measured per-node throughput and a written capacity model. |
| Politeness and rate limiting across thousands of domains | Mercator-style frontier where one-request-per-host is structural; AIMD with a learned ceiling, `Retry-After`, `Crawl-delay`, latency floor; RFC 9309 robots semantics (5xx means disallow). |
| Dynamic content, JS rendering, anti-bot | Render classifier + decoupled render queue + Playwright/CDP pool; challenge-page detection with exponential host backoff (detect and back off, never evade). |
| Intelligent scheduling for coverage efficiency | Expected-value scoring for discovery and revisits in one priority space; crawl rate = min(capacity, demand); Cho and Garcia-Molina change estimator and optimal-freshness revisit intervals. |
| High-performance language, optimise to an exceptional degree | Rust core with microbenchmarks; cache-line-blocked Bloom filter (1.3 bytes/URL); SimHash cut from 52.6 to 31.5 µs/page; ~1M frontier ops/s. |
| TypeScript, Playwright, CDP | `render-worker/` uses Playwright for lifecycle and raw CDP sessions for blocking, request accounting, DOM snapshots and heap metrics. |
| Caring about high-quality knowledge | The whole scheduler optimises quality-weighted coverage and freshness, measured against ground truth rather than page counts. |

## Quick start

```bash
# Rust parts
cargo build --release
cargo test --release

# Synthetic web + one crawl node for 30 s
./target/release/websim --port 8800 --hosts 2000 &
./target/release/trawl-node --sim-ip 127.0.0.1 --seeds-from-sim http://127.0.0.1:8800 \
  --duration-s 30 --report /tmp/report.json
curl -s http://127.0.0.1:8800/__truth | python3 -m json.tool   # ground-truth scorecard

# Render worker (needs Chromium: `npx playwright-core install chromium`)
cd render-worker && npm ci && npm test && npm start            # listens on :3100
# then add: --render-url http://127.0.0.1:3100 to trawl-node

# Reproduce every number in bench/RESULTS.md (~20 minutes)
for e in policy throughput distributed render freshness; do python3 bench/run.py $e; done
python3 bench/run.py report

# Hot-path microbenchmarks
cargo run --release -p trawl-core --example microbench
```

Useful `trawl-node` flags: `--policy fifo|value`, `--recrawl none|uniform|adaptive`,
`--mu` (revisit budget), `--peers` + `--node-id` for multi-node runs,
`--max-rps-per-host`, `--render-url`, `--render-min-score`.

## Read next

- [DESIGN.md](DESIGN.md): every design decision, the maths behind scheduling
  and recrawl, the render pipeline, the anti-bot stance, the 100M/day capacity
  model, and known limitations.
- [bench/RESULTS.md](bench/RESULTS.md): raw experiment results.

Built by [Akshay Kumaran Venkatesan](https://github.com/akshaykumaran705). MIT licensed.
