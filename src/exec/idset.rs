//! A compact set of element ids, for the lists of tag index entries that
//! `Fetch::tag_candidates_all` compares.

use rustc_hash::FxHashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::model::Id;

/// Ids that share all but their lowest 16 bits: those bits, or from 4096
/// ids on a bit for each of the 65,536, which takes as much memory.
enum Part {
    List(Vec<u16>),
    Bits(Box<[u64; 1024]>),
}

const LIST_MAX: usize = 4096;

fn set_bit(bits: &mut [u64; 1024], low: u16) {
    bits[low as usize / 64] |= 1 << (low % 64);
}

/// Collects ids from several threads.
pub(super) struct IdSetBuilder {
    shards: Vec<Mutex<FxHashMap<Id, Part>>>,
    bytes: AtomicU64,
}

impl IdSetBuilder {
    pub fn new() -> IdSetBuilder {
        IdSetBuilder { shards: (0..64).map(|_| Mutex::default()).collect(), bytes: AtomicU64::new(0) }
    }

    pub fn insert(&self, id: Id) {
        let (high, low) = (id >> 16, id as u16);
        let mut parts = self.shards[high as usize % 64].lock().unwrap();
        let part = parts.entry(high).or_insert_with(|| {
            self.bytes.fetch_add(64, Relaxed);
            Part::List(Vec::new())
        });
        match part {
            Part::Bits(bits) => set_bit(bits, low),
            Part::List(v) if v.len() < LIST_MAX => {
                let before = v.capacity();
                v.push(low);
                if v.capacity() > before {
                    self.bytes.fetch_add(2 * (v.capacity() - before) as u64, Relaxed);
                }
            }
            Part::List(v) => {
                let mut bits = Box::new([0; 1024]);
                v.iter().for_each(|&l| set_bit(&mut bits, l));
                set_bit(&mut bits, low);
                *part = Part::Bits(bits);
            }
        }
    }

    /// Memory of the set.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Relaxed)
    }

    pub fn finish(self) -> IdSet {
        let mut len = 0;
        let mut shards: Vec<FxHashMap<Id, Part>> = self.shards.into_iter().map(|s| s.into_inner().unwrap()).collect();
        for part in shards.iter_mut().flat_map(|s| s.values_mut()) {
            len += match part {
                Part::List(v) => {
                    v.sort_unstable();
                    v.dedup();
                    v.len()
                }
                Part::Bits(bits) => bits.iter().map(|w| w.count_ones() as usize).sum(),
            };
        }
        IdSet { shards, len }
    }
}

pub(super) struct IdSet {
    shards: Vec<FxHashMap<Id, Part>>,
    len: usize,
}

impl IdSet {
    pub fn count(&self) -> usize {
        self.len
    }

    pub fn contains(&self, id: Id) -> bool {
        let (high, low) = (id >> 16, id as u16);
        match self.shards[high as usize % 64].get(&high) {
            Some(Part::List(v)) => v.binary_search(&low).is_ok(),
            Some(Part::Bits(bits)) => bits[low as usize / 64] >> (low % 64) & 1 == 1,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parts below, at and above the change to bits, inserted on two
    /// threads, some ids twice, and ids near the upper end.
    #[test]
    fn holds_what_was_inserted() {
        let far = Id::MAX - 70_000;
        for n in [1, 4095, 4096, 4097, 60_000] {
            let set = IdSetBuilder::new();
            let ids: Vec<Id> = (0..n).map(|k| k * 7).chain((0..n).map(|k| far + k)).collect();
            std::thread::scope(|s| {
                for half in ids.chunks(ids.len() / 2) {
                    let set = &set;
                    s.spawn(move || half.iter().for_each(|&id| set.insert(id)));
                }
            });
            set.insert(0);
            set.insert(far);
            assert!(set.bytes() <= 64 * 10 + 8192 * 10, "{}", set.bytes());
            let set = set.finish();
            assert_eq!(set.count(), ids.len(), "{n}");
            assert!(ids.iter().all(|&id| set.contains(id)), "{n}");
            assert!(![1, 6, n * 7, 1 << 40, far - 1, far + n].iter().any(|&id| set.contains(id)), "{n}");
        }
    }
}
