//! 64-bit SimHash (Charikar) over word 3-shingles, plus a banded index that
//! finds any stored hash within Hamming distance 3 (Manku et al., WWW 2007).
//!
//! With 4 bands of 16 bits, two hashes that differ in <= 3 bits must agree
//! exactly on at least one band (pigeonhole), so candidate lookup is 4 hash
//! probes instead of a scan.

use std::collections::HashMap;
use xxhash_rust::xxh3::xxh3_64;

pub fn simhash(text: &str) -> u64 {
    // Hash each normalised word once (no per-word allocation), then combine
    // three consecutive word hashes into a shingle hash.
    let mut buf = String::with_capacity(32);
    let mut words: Vec<u64> = Vec::with_capacity(text.len() / 6);
    for w in text.split_whitespace() {
        buf.clear();
        for c in w.chars().filter(|c| c.is_alphanumeric()) {
            if c.is_ascii() {
                buf.push(c.to_ascii_lowercase());
            } else {
                buf.extend(c.to_lowercase());
            }
        }
        if !buf.is_empty() {
            words.push(xxh3_64(buf.as_bytes()));
        }
    }
    if words.is_empty() {
        return 0;
    }
    let mut v = [0i32; 64];
    let mut add = |h: u64| {
        // Branch-free: +1 for set bits, -1 for clear bits.
        for (i, slot) in v.iter_mut().enumerate() {
            *slot += (((h >> i) & 1) as i32) * 2 - 1;
        }
    };
    if words.len() < 3 {
        words.iter().for_each(|&h| add(h));
    } else {
        for w in words.windows(3) {
            add(mix(w[0] ^ w[1].rotate_left(21) ^ w[2].rotate_left(42)));
        }
    }
    v.iter().enumerate().fold(
        0u64,
        |acc, (i, &c)| if c > 0 { acc | (1 << i) } else { acc },
    )
}

/// splitmix64 finaliser: decorrelates the combined word hashes.
#[inline]
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[derive(Default)]
pub struct NearDupIndex {
    bands: [HashMap<u16, Vec<u64>>; 4],
    pub max_distance: u32,
    len: usize,
}

impl NearDupIndex {
    pub fn new(max_distance: u32) -> Self {
        assert!(
            max_distance <= 3,
            "4 bands only guarantee recall up to distance 3"
        );
        Self {
            max_distance,
            ..Default::default()
        }
    }

    /// Returns the closest stored hash within `max_distance`, if any.
    pub fn find(&self, h: u64) -> Option<u64> {
        for (b, band) in self.bands.iter().enumerate() {
            let key = (h >> (b * 16)) as u16;
            if let Some(cands) = band.get(&key)
                && let Some(&c) = cands.iter().find(|&&c| hamming(c, h) <= self.max_distance)
            {
                return Some(c);
            }
        }
        None
    }

    pub fn insert(&mut self, h: u64) {
        for (b, band) in self.bands.iter_mut().enumerate() {
            band.entry((h >> (b * 16)) as u16).or_default().push(h);
        }
        self.len += 1;
    }

    /// Insert unless a near-duplicate exists; returns the duplicate if found.
    pub fn check_and_insert(&mut self, h: u64) -> Option<u64> {
        if h == 0 {
            return None;
        }
        let d = self.find(h);
        if d.is_none() {
            self.insert(h);
        }
        d
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "the quick brown fox jumps over the lazy dog while the crawler \
        politely fetches pages from thousands of hosts and builds a fresh index of \
        high quality documents for agents that need to search the entire web today";

    #[test]
    fn near_duplicates_are_close_and_distinct_docs_far() {
        let a = simhash(DOC);
        let b = simhash(&format!("{DOC} sponsored"));
        let c = simhash(
            "completely different text about cooking pasta with garlic olive oil and fresh basil leaves from the garden in summer",
        );
        assert!(hamming(a, b) <= 6, "near dup distance {}", hamming(a, b));
        assert!(hamming(a, c) > 12, "distinct distance {}", hamming(a, c));
    }

    #[test]
    fn index_finds_within_three_bits() {
        let mut idx = NearDupIndex::new(3);
        let h = 0xDEAD_BEEF_1234_5678u64;
        assert!(idx.check_and_insert(h).is_none());
        assert_eq!(idx.find(h ^ 0b1011), Some(h));
        assert_eq!(
            idx.find(h ^ (1 << 3 | 1 << 20 | 1 << 40)),
            Some(h),
            "bits in 3 bands"
        );
        assert!(idx.find(h ^ 0b1111).is_none());
    }
}
