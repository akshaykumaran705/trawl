//! Host -> node assignment with rendezvous (highest-random-weight) hashing.
//!
//! Every host is owned by exactly one node, so politeness and robots.txt
//! state never need cross-node coordination. When a node joins or leaves only
//! ~1/N of hosts move, and no ring or virtual nodes are needed.

use xxhash_rust::xxh3::xxh3_64_with_seed;

pub fn owner(host: &str, nodes: usize) -> usize {
    assert!(nodes > 0);
    (0..nodes)
        .max_by_key(|&n| xxh3_64_with_seed(host.as_bytes(), n as u64 ^ 0x9E37_79B9_7F4A_7C15))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balanced_and_stable() {
        let hosts: Vec<String> = (0..20_000).map(|i| format!("site{i}.sim")).collect();
        let mut counts = [0usize; 4];
        for h in &hosts {
            counts[owner(h, 4)] += 1;
        }
        for c in counts {
            assert!((4_500..5_500).contains(&c), "{counts:?}");
        }
        // Adding a 5th node moves only ~1/5 of hosts, and only onto the new node.
        let moved: Vec<_> = hosts
            .iter()
            .filter(|h| owner(h, 4) != owner(h, 5))
            .collect();
        assert!(moved.iter().all(|h| owner(h, 5) == 4));
        let frac = moved.len() as f64 / hosts.len() as f64;
        assert!((0.17..0.23).contains(&frac), "{frac}");
    }
}
