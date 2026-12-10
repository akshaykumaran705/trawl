//! A cache-friendly *blocked* Bloom filter for the URL-seen test.
//!
//! At web scale an exact `HashSet<u64>` of fingerprints costs ~16 bytes per
//! URL plus table overhead. A Bloom filter at 1% false positives costs ~1.2
//! bytes per URL. A false positive means we skip a URL we never fetched,
//! which for a crawler that already prioritises by value is a cheap error.
//!
//! "Blocked" means every probe for one key lands in the same 512-bit block
//! (one cache line), so a lookup costs one cache miss instead of k.

use xxhash_rust::xxh3::xxh3_128;

const BLOCK_BITS: u64 = 512;
const WORDS_PER_BLOCK: usize = 8;

pub struct BloomFilter {
    blocks: Vec<[u64; WORDS_PER_BLOCK]>,
    k: u32,
    inserted: u64,
}

impl BloomFilter {
    /// Size the filter for `expected` items at false-positive rate `fp`.
    pub fn new(expected: u64, fp: f64) -> Self {
        let expected = expected.max(1) as f64;
        let ln2 = std::f64::consts::LN_2;
        let bits = (-(expected * fp.ln()) / (ln2 * ln2)).ceil() as u64;
        // Blocked filters lose a little accuracy; pad by 10% to compensate.
        let bits = (bits as f64 * 1.1) as u64;
        let nblocks = bits.div_ceil(BLOCK_BITS).max(1) as usize;
        let k = ((bits as f64 / expected) * ln2).round().clamp(1.0, 16.0) as u32;
        Self {
            blocks: vec![[0u64; WORDS_PER_BLOCK]; nblocks],
            k,
            inserted: 0,
        }
    }

    #[inline]
    fn probes(&self, key: &[u8]) -> (usize, u64, u64) {
        let h = xxh3_128(key);
        let h1 = h as u64;
        let h2 = (h >> 64) as u64 | 1;
        let block = (h1 % self.blocks.len() as u64) as usize;
        (block, h1.rotate_left(32), h2)
    }

    /// Insert `key`; returns `true` if it was (probably) already present.
    pub fn check_and_insert(&mut self, key: &[u8]) -> bool {
        let (b, mut h, step) = self.probes(key);
        let block = &mut self.blocks[b];
        let mut present = true;
        for _ in 0..self.k {
            let bit = h % BLOCK_BITS;
            let (w, m) = ((bit / 64) as usize, 1u64 << (bit % 64));
            if block[w] & m == 0 {
                present = false;
                block[w] |= m;
            }
            h = h.wrapping_add(step);
        }
        if !present {
            self.inserted += 1;
        }
        present
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        let (b, mut h, step) = self.probes(key);
        let block = &self.blocks[b];
        for _ in 0..self.k {
            let bit = h % BLOCK_BITS;
            if block[(bit / 64) as usize] & (1u64 << (bit % 64)) == 0 {
                return false;
            }
            h = h.wrapping_add(step);
        }
        true
    }

    pub fn len(&self) -> u64 {
        self.inserted
    }
    pub fn is_empty(&self) -> bool {
        self.inserted == 0
    }
    pub fn memory_bytes(&self) -> usize {
        self.blocks.len() * WORDS_PER_BLOCK * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_false_negatives_and_bounded_fp() {
        let n = 200_000u64;
        let mut bf = BloomFilter::new(n, 0.01);
        for i in 0..n {
            assert!(!bf.contains(format!("http://h/{i}").as_bytes()) || i > 0);
            bf.check_and_insert(format!("http://h/{i}").as_bytes());
        }
        for i in 0..n {
            assert!(bf.contains(format!("http://h/{i}").as_bytes()));
        }
        let fps = (0..n)
            .filter(|i| bf.contains(format!("http://other/{i}").as_bytes()))
            .count();
        let rate = fps as f64 / n as f64;
        assert!(rate < 0.02, "fp rate {rate}");
        // ~1.3 bytes per item, an order of magnitude below a HashSet<u64>.
        assert!(bf.memory_bytes() < (n as usize) * 2);
    }
}
