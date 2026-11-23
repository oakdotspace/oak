//! A fast hasher for maps keyed by every path of a tree.
//!
//! The standard one resists keys chosen to collide, which costs more than the
//! rest of a lookup on paths. These maps live for one command over the user's
//! own tree; a tree built to collide makes that command slow and nothing else.

use std::hash::{BuildHasherDefault, Hasher};

pub(crate) type BuildPathHasher = BuildHasherDefault<PathHasher>;

#[derive(Default)]
pub(crate) struct PathHasher(u64);

const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

impl PathHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(26) ^ word).wrapping_mul(MULTIPLIER);
    }
}

impl Hasher for PathHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_le_bytes(*word));
        }
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        // The length keeps trailing NULs apart from padding.
        last[7] = rest.len() as u8;
        self.add(u64::from_le_bytes(last));
    }

    // `str` ends its bytes with this; `write` already ends them.
    fn write_u8(&mut self, _: u8) {}

    fn finish(&self) -> u64 {
        // The table uses the top bits and the bottom bits, and a product has
        // its best bits on top.
        let mixed = self.0 ^ (self.0 >> 32);
        mixed.wrapping_mul(MULTIPLIER) ^ (mixed >> 29)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::hash::BuildHasher;

    #[test]
    fn similar_paths_spread_over_top_and_bottom_bits() {
        let hash = |path: &str| BuildPathHasher::default().hash_one(path);
        let paths: Vec<String> = (0..1 << 14)
            .map(|i| format!("src/dir{}/file{}.rs", i / 128, i))
            .collect();
        let hashes: Vec<u64> = paths.iter().map(|path| hash(path)).collect();
        let distinct = |values: &mut dyn Iterator<Item = u64>| values.collect::<HashSet<_>>().len();
        assert_eq!(distinct(&mut hashes.iter().copied()), paths.len());
        // About 63% of buckets are hit when as many random keys are thrown in.
        assert!(distinct(&mut hashes.iter().map(|h| h & 0x3fff)) > 9_500);
        assert!(distinct(&mut hashes.iter().map(|h| h >> 50)) > 9_500);
        assert_eq!(distinct(&mut hashes.iter().map(|h| h >> 57)), 128);
        assert_ne!(hash("a"), hash("a\0"));
        assert_ne!(hash(""), hash("\0"));
    }
}
