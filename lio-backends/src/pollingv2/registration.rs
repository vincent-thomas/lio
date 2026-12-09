use std::collections::VecDeque;
use std::os::fd::RawFd;

use crate::backend::sys::OpId;
use crate::handle::RawHandle;
use crate::pollingv2::interest::Interest;
use crate::pollingv2::registration_math::{
  BackoffState, pack_registration_key, record_read_miss, step_read_drained,
  unpack_key_fd,
};

pub struct Registration {
  owner: RawHandle,
  pub(crate) key: u64,
  pub(crate) watched: Interest,
  pub(crate) unreported: Interest,
  speculate: Interest,
  read_misses: u8,
  read_skip: u8,
  pub(crate) readers: VecDeque<OpId>,
  pub(crate) writers: VecDeque<OpId>,
}

impl Registration {
  pub(crate) fn new(owner: RawHandle, key: u64) -> Self {
    Self {
      owner,
      key,
      watched: Interest::NONE,
      unreported: Interest::NONE,
      speculate: Interest::NONE,
      read_misses: 0,
      read_skip: 0,
      readers: VecDeque::new(),
      writers: VecDeque::new(),
    }
  }

  pub(crate) fn is_for(&self, raw: RawHandle) -> bool {
    self.owner == raw || !(self.readers.is_empty() && self.writers.is_empty())
  }

  pub(crate) fn queue(&mut self, interest: Interest) -> &mut VecDeque<OpId> {
    if interest.is_writable() { &mut self.writers } else { &mut self.readers }
  }

  pub(crate) fn should_park_read(
    &self,
    raw: RawHandle,
    may_speculate: bool,
  ) -> (bool, bool) {
    if self.is_for(raw)
      && self.watched.contains(Interest::READ)
      && !self.unreported.contains(Interest::READ)
    {
      if may_speculate && self.speculate.contains(Interest::READ) {
        (false, self.read_misses > 0)
      } else {
        (true, false)
      }
    } else {
      (false, false)
    }
  }

  pub(crate) fn record_not_ready(&mut self, interest: Interest) {
    self.unreported = self.unreported.without(interest);
    if interest.is_readable() && self.speculate.contains(interest) {
      self.speculate = self.speculate.without(interest);
      let next = record_read_miss(BackoffState {
        misses: self.read_misses,
        skip: self.read_skip,
      });
      self.read_misses = next.misses;
      self.read_skip = next.skip;
    }
  }

  pub(crate) fn reset_read_backoff(&mut self) {
    self.read_misses = 0;
  }

  pub(crate) fn on_read_drained(&mut self) {
    let (next, enable_speculate) = step_read_drained(BackoffState {
      misses: self.read_misses,
      skip: self.read_skip,
    });
    self.read_skip = next.skip;
    if enable_speculate {
      self.speculate |= Interest::READ;
    }
  }

  pub(crate) fn needs_watch_update(&self, interest: Interest) -> bool {
    !self.watched.contains(interest) || self.unreported.contains(interest)
  }

  pub(crate) fn is_empty(&self) -> bool {
    self.watched.is_none() && self.readers.is_empty() && self.writers.is_empty()
  }
}

pub(crate) fn registration_key(fd: RawFd, generation: u32) -> u64 {
  pack_registration_key(fd, generation)
}

pub(crate) fn key_fd(key: u64) -> Option<RawFd> {
  unpack_key_fd(key)
}

#[cfg(any(test, kani))]
use crate::pollingv2::registration_math::MAX_READ_MISSES;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn registration_key_round_trips_non_negative_fd() {
    for fd in [0, 1, 7, 1024, RawFd::MAX] {
      for generation in [0u32, 1, 42, u32::MAX] {
        let key = registration_key(fd, generation);
        assert_eq!(key_fd(key), Some(fd));
      }
    }
  }

  #[test]
  fn negative_fd_rejected_by_key_fd() {
    assert_eq!(key_fd(registration_key(-1, 0)), None);
  }

  #[test]
  fn speculative_backoff_caps_and_drains() {
    let raw = crate::native::from_raw_fd_val(3);
    let mut reg = Registration::new(raw, registration_key(3, 1));
    reg.watched = Interest::READ;

    reg.on_read_drained();
    assert_eq!(reg.should_park_read(raw, true), (false, false));

    for expected_misses in 1..=MAX_READ_MISSES {
      reg.record_not_ready(Interest::READ);
      assert_eq!(reg.read_misses, expected_misses);
      assert_eq!(reg.read_skip, (1u8 << expected_misses) - 1);
      assert_eq!(reg.should_park_read(raw, true), (true, false));

      for _ in 0..((1u8 << expected_misses) - 1) {
        reg.on_read_drained();
        assert_eq!(reg.should_park_read(raw, true), (true, false));
      }
      reg.on_read_drained();
      assert_eq!(reg.should_park_read(raw, true), (false, true));
    }

    reg.record_not_ready(Interest::READ);
    assert_eq!(reg.read_misses, MAX_READ_MISSES);
    reg.reset_read_backoff();
    assert_eq!(reg.read_misses, 0);
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn registration_key_round_trip_for_valid_fd() {
    let fd: RawFd = kani::any();
    let generation: u32 = kani::any();
    kani::assume(fd >= 0);

    let key = registration_key(fd, generation);
    assert_eq!(key_fd(key), Some(fd));
  }

  #[kani::proof]
  fn registration_key_distinguishes_generations() {
    let fd: RawFd = kani::any();
    let g1: u32 = kani::any();
    let g2: u32 = kani::any();
    kani::assume(fd >= 0);
    kani::assume(g1 != g2);

    assert_ne!(registration_key(fd, g1), registration_key(fd, g2));
  }

  #[kani::proof]
  fn record_not_ready_preserves_backoff_bounds() {
    let raw = crate::native::from_raw_fd_val(1);
    let mut reg = Registration::new(raw, registration_key(1, 0));
    reg.watched = Interest::READ;
    reg.read_misses = kani::any();
    kani::assume(reg.read_misses <= MAX_READ_MISSES);
    reg.speculate = Interest::READ;

    reg.record_not_ready(Interest::READ);

    assert!(reg.read_misses <= MAX_READ_MISSES);
    assert!(reg.read_misses >= 1);
    assert_eq!(reg.read_skip, (1u8 << reg.read_misses) - 1);
    assert!(!reg.speculate.contains(Interest::READ));
    assert!(!reg.unreported.contains(Interest::READ));
  }
}
