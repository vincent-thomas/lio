//! Maps keyed by a descriptor number.
//!
//! The poller looks a descriptor up several times for every operation that
//! waits. The standard hasher is built to resist keys chosen by an attacker,
//! and a descriptor number is chosen by the kernel: the lowest free one. A
//! multiply spreads those small, dense numbers over the table at a fraction
//! of the cost.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::os::fd::RawFd;

/// A map keyed by descriptor number.
pub(crate) type FdMap<V> = HashMap<RawFd, V, BuildHasherDefault<FdHasher>>;

/// 2^64 divided by the golden ratio: odd, so multiplying by it is a
/// bijection, and it carries every bit of the key into the high bits the
/// table also reads.
const SPREAD: u64 = 0x9e37_79b9_7f4a_7c15;

/// Hashes the descriptor numbers of an [`FdMap`].
#[derive(Default, Clone, Copy)]
pub(crate) struct FdHasher(u64);

impl Hasher for FdHasher {
  fn finish(&self) -> u64 {
    self.0
  }

  fn write(&mut self, bytes: &[u8]) {
    for &byte in bytes {
      self.0 = (self.0.rotate_left(8) ^ u64::from(byte)).wrapping_mul(SPREAD);
    }
  }

  fn write_i32(&mut self, n: i32) {
    self.0 = (self.0 ^ u64::from(n as u32)).wrapping_mul(SPREAD);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::hash::{BuildHasher, Hash};

  fn hash(fd: RawFd) -> u64 {
    BuildHasherDefault::<FdHasher>::default().hash_one(fd)
  }

  #[test]
  fn distinct_descriptors_hash_apart() {
    let hashes: std::collections::HashSet<u64> = (-2..4096).map(hash).collect();
    assert_eq!(hashes.len(), 4098);
  }

  #[test]
  fn the_high_bits_tell_neighbors_apart() {
    // The table keeps the top 7 bits of a hash as a tag: neighbors that
    // shared it would be compared in full every time.
    let tags: std::collections::HashSet<u64> =
      (0..64).map(|fd| hash(fd) >> 57).collect();
    assert!(tags.len() > 32, "{} tags for 64 descriptors", tags.len());
  }

  #[test]
  fn bytes_hash_like_a_number_would_not_collide() {
    let mut a = FdHasher::default();
    [1u8, 2, 3].hash(&mut a);
    let mut b = FdHasher::default();
    [3u8, 2, 1].hash(&mut b);
    assert_ne!(a.finish(), b.finish());
  }

  #[test]
  fn a_map_finds_what_it_holds() {
    let mut map = FdMap::default();
    for fd in -2..1000 {
      map.insert(fd, fd * 2);
    }
    for fd in -2..1000 {
      assert_eq!(map.get(&fd), Some(&(fd * 2)));
    }
    assert_eq!(map.get(&1000), None);
  }
}
