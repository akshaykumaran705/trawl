# Trawl design notes

This document explains the decisions behind Trawl, the trade-offs, and what
it would take to run it at 100M+ pages per day. Measured numbers live in
[`bench/RESULTS.md`](bench/RESULTS.md).

## 1. The problem being solved

A web crawler for an AI search engine is not judged by how many pages it
fetches. It is judged by how much *useful, current* content ends up in the
index per unit of crawl budget, without hurting the sites it visits. That
splits into four sub-problems:

1. **Politeness**: never overload a host, obey robots.txt, back off when asked.
2. **Prioritisation**: spend fetches on pages that add the most value.
3. **Freshness**: revisit pages at the rate that keeps the index current.
4. **Coverage of hard pages**: JS-only pages, duplicates, traps, bot walls.

Trawl treats all four as one scheduling problem with one currency: the
expected value of the next fetch.

## 2. Architecture

```
                 ┌───────────────────────── trawl-node (one per shard) ─────────────────────────┐
 seeds ─► route ─┤ Frontier (trawl-core)                                                         │
   ▲      by     │  per-host priority queues ─► waiting heap (next_allowed) ─► ready heap (value) │
   │   rendezvous│        ▲                                                         │            │
   │    hash     │        │ push(url, value)                              lease (1 per host)     │
   │             │        │                                                         ▼            │
   │             │  score on owner  ◄── links ◄── parse/quality/simhash ◄── fetch (reqwest)      │
   │             │                                     │                           │ complete()  │
   │             │                                     ▼                           ▼ politeness  │
   │             │                              render queue ──► render workers ──► POST /render │
   │             │                              (bounded)                                         │
   │             └───────────────┬────────────────────────────────────────────────────────────────┘
   │  /enqueue (batched URLs     │ segments: zstd JSONL docs        render-worker (TypeScript)
   └── for hosts owned by peers) ▼                                  Playwright + raw CDP, N contexts
```

- `crates/trawl-core`: pure, synchronous scheduling logic. No I/O, fully unit tested.
- `crates/trawl-node`: tokio service. A single dispatcher pops leases from the
  frontier and hands them to an async worker pool over a bounded channel.
- `render-worker/`: TypeScript service that owns a headless Chromium pool.
- `crates/websim`: the synthetic web used for evaluation (section 11).

## 3. Frontier

The frontier is the Mercator design (Heydon and Najork, 1999) with one
change: the "front queues" are replaced by a value-ordered ready heap.

- Every host has a priority queue of URLs (max-heap on value, FIFO on ties).
- A host with pending URLs is in exactly one place: `waiting` (min-heap on
  the time it may next be contacted), `ready` (max-heap on the value of its
  best URL), or in flight.
- `pop(now)` moves due hosts from `waiting` to `ready`, then leases the best
  ready host. `complete()` asks the politeness controller for the next
  allowed time and puts the host back in `waiting`.

Consequences:

- **One request per host at a time is structural.** It is impossible for two
  workers to hit the same host, because the host is not in any heap while a
  lease is out. websim confirms 0 overlapping requests in every run.
- **No worker ever sleeps for politeness.** Workers only see hosts that are
  allowed now, so concurrency goes to hosts that can use it.
- **Cost**: push is O(log n), pop and complete are O(log h). The microbenchmark
  does about 1M pop+complete pairs per second on one core with 50k hosts, so
  the frontier is never the bottleneck (100M pages/day is ~1.2k/s).

Stale heap entries are handled lazily: a host carries its own `state` and
`next_allowed`, and any heap entry that disagrees is skipped on pop. This is
what makes rescheduling (section 5) safe without a decrease-key operation.

URL dedup uses a blocked Bloom filter (all k probes in one 64-byte block, so
one cache miss per lookup). At 1% false positives it costs ~1.3 bytes per
URL: 13 MB per 10M URLs instead of ~160 MB for a `HashSet<u64>`. A false
positive skips a URL we never fetched; for a value-ordered crawler that is a
cheap error.

## 4. Politeness

**robots.txt** follows RFC 9309 error semantics, which many crawlers get wrong:

| robots.txt response | meaning | Trawl behaviour |
|---|---|---|
| 2xx | rules exist | parse and obey (incl. `Crawl-delay`) |
| 4xx | no rules | allow everything |
| 5xx / network error | site unreachable | disallow everything, keep queued URLs, retry later |

A 429 on robots.txt is treated as 5xx (hold, do not assume "allow").

**Rate control** is AIMD on the per-host request rate, like TCP congestion
control:

- success: rate += 0.25 req/s, up to a cap;
- 429/503: rate halves and `Retry-After` is honoured;
- the rate at which the host pushed back becomes a ceiling (TCP's ssthresh).
  Growth stops at 85% of it and the ceiling is re-probed very slowly. Without
  this the controller keeps hitting the same limit; with it the 429 rate in
  websim dropped from ~13% to under 5% of requests, mostly first-contact probes;
- the delay is also floored by `Crawl-delay` and by 2x the host's observed
  latency (a slow server is a busy server);
- repeated errors trigger exponential host backoff.

New hosts start at 0.5 req/s and earn speed. Redirects are not followed
inline: the `Location` goes back through the frontier, so the target host's
politeness rules apply to it.

## 5. Value-based scheduling

Every fetch, new or revisit, gets an expected value in [0, 1]:

```
new URL : v = (0.6 * host_quality + 0.4 * parent_quality) * (0.8 + 0.2 * anchor) * 0.985^depth * (1 - P(trap))
revisit : v = w * quality * P(changed since last fetch)       (w = 2: stale answers hurt agents)
```

- `host_quality` is the running mean quality of pages fetched from the host,
  where near-duplicates count as zero. Unknown hosts get an optimistic prior
  (0.55) so the crawler keeps exploring.
- Scoring happens on the node that **owns** the target host, because only it
  knows the host's track record. Peers send the raw context, not a score.

Ordering URLs inside a host is not enough. When the crawl is politeness-bound
(the normal case), every host is visited as fast as politeness allows, so a
link farm gets the same fetch rate as a good site. Trawl therefore applies
**crawl rate = min(capacity, demand)**: the delay between visits to a host is
divided by `demand = min(best pending value, 1.1 * host_quality) / 0.6`,
clamped to [0.02, 1]. A spam host gets visited up to 50x less often than
politeness alone would allow. If a valuable URL later appears on that host,
its next visit is pulled forward to the politeness limit.

Page quality is an explainable heuristic over observable features: length
(saturating), lexical variety, link density, spam-term density, and structure
(`<title>`, `<article>/<main>`). It is deliberately simple; in production it
would be replaced by a learned model (for Exa, likely an embedding-based
classifier), and the scheduler would not change.

## 6. Recrawl

**Change detection** uses conditional GET (`If-None-Match`), so an unchanged
page costs a 304 with no body, plus a content hash for servers without ETags.

**Change-rate estimation**: each page is modelled as a Poisson process with
rate lambda. We only see "changed / not changed" between visits, so the naive
estimate (changes / time) is biased low for fast pages. Trawl uses the Cho
and Garcia-Molina estimator:

```
lambda_hat = -ln((n - X + 0.5) / (n + 0.5)) / mean_interval
```

The prior for a page with no history is the estimate for its host (a
hierarchical prior), so pages on a news site start with a news-like rate.

**Revisit interval**: the time-averaged freshness of a page revisited every I
seconds is F(x) = (1 - e^-x) / x with x = lambda * I. Maximising
sum(quality * F) under a fixed fetch budget gives one equation per page:

```
quality * (1 - e^-x (1 + x)) / lambda = mu        (mu = shadow price of a fetch)
```

solved by bisection. Two properties matter in practice: slow pages are
revisited roughly in proportion to 1/sqrt(lambda), not 1/lambda, and pages
that change faster than the budget can follow are not chased at all. In the
websim experiment this gave the same freshness as revisiting every page every
60 s with about a quarter fewer revisit fetches (see RESULTS.md).

## 7. Duplicates and traps

- **URL canonicalisation**: fragments, tracking parameters (`utm_*`,
  `gclid`, `fbclid`...) and session ids (`sid`, `jsessionid`, `;jsessionid=`)
  are stripped, query parameters are sorted.
- **Trap heuristics**: deep paths, repeated path segments, calendar patterns
  (year/month runs, especially years outside a plausible range), many query
  parameters, very long URLs. The trap probability multiplies the URL value.
- **Near-duplicates**: 64-bit SimHash over word 3-shingles with a 4-band
  index, which finds any stored hash within Hamming distance 3 with four
  hash probes (pigeonhole). Words are hashed once and shingle hashes are
  combined from word hashes, and bit accumulation is branch-free; this took
  SimHash from 52.6 to 31.5 µs for a 600-word page. Duplicates are not
  indexed, their links are not followed, and they lower their host's quality.

## 8. JavaScript rendering

Rendering costs 50 to 100x a plain fetch, so it is a budget, not a default.

1. **Classifier**: after the static parse, `needs_render` scores the page:
   empty SPA mount point (`#root`, `#__next`, ...), `<noscript>` asking for
   JavaScript, little visible text, scripts present, hydration payloads
   (`__NEXT_DATA__`). Pages with lots of server-rendered text never render.
2. **Decoupled queue**: the host lease is released as soon as the bytes are
   in. Shells wait in a bounded render queue; if it is full, or the page's
   value is below `render_min_score`, the static version is kept. An earlier
   version held the lease while rendering; that serialised every SPA host
   behind the browser and *reduced* SPA coverage. Decoupling fixed it.
3. **Render from the crawler's bytes**: the render worker fulfils the main
   document from the HTML the crawler already fetched (Playwright request
   interception). The page is never fetched twice and rendering cannot bypass
   the politeness controller.
4. **CDP control**: `Network.setBlockedURLs` drops images, fonts, media and
   trackers at the network layer; the worker counts requests through
   `Network.requestWillBeSent`, snapshots the live DOM with
   `DOM.getDocument` + `DOM.getOuterHTML`, and reads heap size through
   `Performance.getMetrics`.
5. **"Done" means quiet**: no requests in flight and visible text unchanged
   for 250 ms, under a hard deadline. `networkidle` alone waits too long on
   chatty pages and returns too early on pages that render after a timer.
6. **Isolation and hygiene**: one context per slot, service workers blocked,
   downloads off, contexts recycled every 50 pages to bound memory leaks,
   and a full queue returns 503 so the crawler degrades instead of queueing.

## 9. Anti-bot pages

Trawl detects challenge and block pages (interstitial markers, WAF block
pages, status plus body signatures) and treats them as a strong "slow down":
the page is not indexed, the host is backed off exponentially (2 min, 4 min,
...), and the event is counted. It does not solve CAPTCHAs, rotate
identities, or spoof browsers. For a company whose product depends on the
web's goodwill, the right response to a bot wall is to stop, measure how much
valuable content sits behind walls, and solve it with the site (allowlists,
partnerships, official feeds), not around it.

## 10. Distribution

- Hosts are assigned to nodes with rendezvous hashing. All per-host state
  (queue, politeness, robots, quality, change stats) lives on exactly one
  node, so there is no cross-node locking. Adding a node moves only ~1/N of
  hosts (tested).
- A node that discovers a URL for a foreign host batches it in an outbox and
  POSTs it to the owner every 100 ms. If the owner is down, the batch is kept
  and retried.
- Every node reads the same seed list and keeps the hosts it owns.

What a production version adds: membership and failure detection (so hosts
of a dead node are reassigned), a durable frontier per shard (RocksDB or
similar) with checkpoints, and a shared DNS cache.

## 11. Evaluation: websim

You cannot measure coverage, waste or freshness on the real web because you
do not know the ground truth. websim is one HTTP server that impersonates
thousands of hosts (`siteN.sim`, chosen by the Host header) with hidden
kinds:

| kind | what it tests |
|---|---|
| quality, news, thin | real content of different value; news changes every 20 to 90 s |
| spam | 1,000-page link farms that link mostly to each other |
| trap | infinite calendars plus session-id and query-parameter explosions |
| spa | content and links exist only after JavaScript runs |
| challenge | every page is an anti-bot interstitial |
| mirror | near-duplicate copies of quality sites |

Each host also has a rate limit (429 if contacted too fast), simulated
latency, optional `Crawl-delay`, and `/private/` paths disallowed by
robots.txt. Pages carry ETags and change on deterministic schedules.
`/__truth` reports quality-weighted coverage, waste, freshness and politeness
violations. Everything is seeded, so runs are comparable.

## 12. Capacity model for 100M pages/day

100M pages/day is 1,157 pages/s on average; plan for ~2,300/s at peak.
The figures below are estimates built on stated assumptions, not
measurements of a production deployment.

- **CPU**: on websim with latency and rate limits off, one node fetched and
  processed ~6k pages/s on 2 vCPUs while also running the simulator
  (average page ~6 KB, parse ~175 µs). Assume real HTML is ~8x larger and
  costs ~8x more to parse: ~1.3 ms per page per core, so ~3 to 4 cores of
  parsing at peak, plus TLS and decompression. A handful of 16-vCPU nodes
  gives large headroom.
- **Politeness**: at ~1 request/s per host, peak needs ~2,300 hosts active at
  any moment. The frontier already holds millions of hosts per node; this is
  a queue-depth question, not a scaling one.
- **Bandwidth**: assuming ~50 KB per page on the wire, 5 TB/day or ~460 Mbit/s
  average.
- **Rendering**: if 5% of pages need a browser at ~0.5 s each (the measured
  mean on websim), that is ~58 renders/s or ~30 busy browser pages at all
  times, i.e. a small dedicated render fleet.
- **Memory**: Bloom filter ~1.3 bytes per URL (13 GB per 10B URLs across all
  shards); per-host queues must move to disk past a few hundred million
  pending URLs per node.

## 13. Known limitations and next steps

- Frontier is in memory with no checkpointing; a crash loses the queue.
- Politeness is per host, not per IP. Many small sites share one IP on shared
  hosting; production needs an IP-level limit on top.
- Canonical choice between a page and its mirror is first-seen. A host
  authority signal (link graph) should decide which copy is canonical.
- Sitemaps are parsed from robots.txt but not yet used for discovery or as a
  freshness signal (`lastmod`).
- The render queue is FIFO with a value floor; it should be a priority queue.
- The quality model is a heuristic; the scheduler is built to take a learned
  model as a drop-in.
- Results are from a synthetic web. The next step is a small, polite real-web
  run on an allowlisted set of domains.
