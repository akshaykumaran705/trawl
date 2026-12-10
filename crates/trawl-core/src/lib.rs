//! trawl-core: the scheduling brain of the Trawl crawler.
//!
//! Everything in here is pure, synchronous and I/O free so it can be unit
//! tested and benchmarked in isolation. The async node (`trawl-node`) wires
//! these pieces to the network.
//!
//! Modules:
//! - [`urlnorm`]    URL canonicalisation, fingerprints and crawler-trap heuristics
//! - [`bloom`]      memory-bounded "have I seen this URL" set
//! - [`politeness`] per-host AIMD rate controller (429/503/Retry-After aware)
//! - [`robots`]     robots.txt cache with RFC 9309 error semantics
//! - [`frontier`]   Mercator-style two-level frontier (per-host queues + ready heap)
//! - [`parse`]      HTML -> text, links, meta directives and page features
//! - [`quality`]    page quality model and expected-value URL scoring
//! - [`simhash`]    64-bit SimHash and a banded near-duplicate index
//! - [`detect`]     "does this page need JS rendering?" and challenge-page detection
//! - [`recrawl`]    Poisson change-rate estimation and recrawl timing
//! - [`shard`]      rendezvous hashing of hosts onto crawl nodes

pub mod bloom;
pub mod detect;
pub mod frontier;
pub mod parse;
pub mod politeness;
pub mod quality;
pub mod recrawl;
pub mod robots;
pub mod shard;
pub mod simhash;
pub mod urlnorm;

/// Milliseconds on a monotonic clock owned by the caller. Keeping time as a
/// plain integer makes every scheduling decision deterministic in tests.
pub type Millis = u64;
