//! [`IoBackend`] wrapper that panics if submission, capacity, or completion invariants are violated.

use core::time::Duration;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::AllocHandle;
use crate::backend::IoBackend;
use crate::backend::sys::{BufRings, Caps, Completions, Cqe, OpId, Submission};
use crate::error::Result;
use crate::handle::RawCloseFn;
use crate::time::Instant;
use crate::verus_vec::AllocVec;

pub struct Checked<B> {
  inner: B,
  cap: Option<usize>,
  in_flight: Option<AllocVec<bool>>,
  active_count: usize,
  poisoned: bool,
}

impl<B> Checked<B> {
  #[inline]
  pub const fn new(inner: B) -> Self {
    Self { inner, cap: None, in_flight: None, active_count: 0, poisoned: false }
  }

  #[inline]
  pub fn inner(&self) -> &B {
    &self.inner
  }

  #[inline]
  #[cfg_attr(verus_keep_ghost, verifier::external)]
  pub fn inner_mut(&mut self) -> &mut B {
    &mut self.inner
  }

  #[inline]
  pub fn poison(&mut self) {
    self.poisoned = true;
  }

  #[allow(clippy::manual_let_else, clippy::option_if_let_else)]
  fn assert_init(&self) -> usize {
    match self.cap {
      Some(cap) => cap,
      None => {
        #[cfg(not(verus_keep_ghost))]
        panic!("Checked: backend used before init");
        #[cfg(verus_keep_ghost)]
        0
      }
    }
  }

  #[cfg_attr(verus_keep_ghost, verifier::external)]
  fn in_flight_mut(&mut self) -> &mut AllocVec<bool> {
    let Some(vec) = self.in_flight.as_mut() else {
      panic!("Checked: backend used before init");
    };
    vec
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        idx < old(table)@.len(),
        !old(table)@[idx as int],
        *old(active_count) < usize::MAX,
      ensures
        final(table)@ == old(table)@.update(idx as int, true),
        *final(active_count) == *old(active_count) + 1,
    )
  )]
  fn mark_submitted(
    table: &mut AllocVec<bool>,
    active_count: &mut usize,
    idx: usize,
  ) {
    table.set(idx, true);
    *active_count += 1;
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        idx < old(table)@.len(),
        old(table)@[idx as int],
        !has_more ==> *old(active_count) > 0,
      ensures
        has_more ==> final(table)@ == old(table)@
          && *final(active_count) == *old(active_count),
        !has_more ==> final(table)@ == old(table)@.update(idx as int, false)
          && *final(active_count) == *old(active_count) - 1,
    )
  )]
  fn mark_completed(
    table: &mut AllocVec<bool>,
    active_count: &mut usize,
    idx: usize,
    has_more: bool,
  ) {
    if !has_more {
      table.set(idx, false);
      *active_count -= 1;
    }
  }

  #[allow(clippy::manual_let_else, clippy::option_if_let_else)]
  fn record_submission(&mut self, id: OpId, cap: usize) {
    let idx = id.0 as usize;
    #[cfg(not(verus_keep_ghost))]
    assert!(idx < cap, "Checked: OpId {} >= capacity {}", id.0, cap);
    let mut table = match self.in_flight.take() {
      Some(t) => t,
      None => {
        #[cfg(not(verus_keep_ghost))]
        panic!("Checked: backend used before init");
        #[cfg(verus_keep_ghost)]
        return;
      }
    };
    if idx < cap
      && idx < table.len()
      && !*table.get(idx)
      && self.active_count < usize::MAX
    {
      Self::mark_submitted(&mut table, &mut self.active_count, idx);
    } else {
      #[cfg(not(verus_keep_ghost))]
      {
        self.in_flight = Some(table);
        panic!("Checked: duplicate or out-of-range in-flight OpId {}", id.0);
      }
    }
    self.in_flight = Some(table);
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        pos <= slice@.len(),
      decreases slice@.len() - pos,
    )
  )]
  fn verify_completions_from(
    table: &mut AllocVec<bool>,
    active_count: &mut usize,
    slice: &[Cqe],
    pos: usize,
    cap: usize,
  ) {
    if pos >= slice.len() {
      return;
    }
    let cqe = slice[pos];
    let idx = cqe.id.0 as usize;
    #[cfg(not(verus_keep_ghost))]
    assert!(idx < cap, "Checked: Cqe OpId {} >= capacity {}", cqe.id.0, cap);
    let has_more = cqe.has_more();
    if idx < cap
      && idx < table.len()
      && *table.get(idx)
      && (has_more || *active_count > 0)
    {
      Self::mark_completed(table, active_count, idx, has_more);
    } else {
      #[cfg(not(verus_keep_ghost))]
      panic!("Checked: backend completed unknown or retired OpId {}", cqe.id.0);
    }
    Self::verify_completions_from(table, active_count, slice, pos + 1, cap);
  }

  #[allow(clippy::manual_let_else, clippy::option_if_let_else)]
  fn verify_completions(&mut self, slice: &[Cqe], cap: usize) {
    let mut table = match self.in_flight.take() {
      Some(t) => t,
      None => {
        #[cfg(not(verus_keep_ghost))]
        panic!("Checked: backend used before init");
        #[cfg(verus_keep_ghost)]
        return;
      }
    };
    Self::verify_completions_from(
      &mut table,
      &mut self.active_count,
      slice,
      0,
      cap,
    );
    self.in_flight = Some(table);
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<B: Default> Default for Checked<B> {
  #[inline]
  fn default() -> Self {
    Self::new(B::default())
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<B> Drop for Checked<B> {
  fn drop(&mut self) {
    if self.poisoned {
      return;
    }
    #[cfg(test)]
    if std::thread::panicking() {
      return;
    }
    assert_eq!(
      self.active_count, 0,
      "Checked: backend dropped with {} operations still in flight",
      self.active_count
    );
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<B: IoBackend> IoBackend for Checked<B> {
  fn init(&mut self, cap: usize, alloc: AllocHandle) -> Result<()> {
    assert!(self.cap.is_none(), "Checked: backend initialized more than once");
    assert!(cap > 0, "Checked: capacity must be non-zero");
    self.inner.init(cap, alloc.clone())?;
    let mut in_flight = AllocVec::new_in(alloc);
    for _ in 0..cap {
      in_flight.push(false);
    }
    self.cap = Some(cap);
    self.in_flight = Some(in_flight);
    self.active_count = 0;
    Ok(())
  }

  #[inline]
  fn now(&self) -> Instant {
    let _ = self.assert_init();
    self.inner.now()
  }

  #[inline]
  fn raw_close(&self) -> RawCloseFn {
    self.inner.raw_close()
  }

  #[inline]
  fn capabilities(&self) -> Caps {
    self.inner.capabilities()
  }

  #[inline]
  fn buf_rings(&mut self) -> Option<&mut dyn BufRings> {
    let _ = self.assert_init();
    self.inner.buf_rings()
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let cap = self.assert_init();
    self.poisoned = true;
    let before = done.len();
    for sub in batch {
      self.record_submission(sub.id, cap);
    }
    let res = self.inner.submit(batch, done);
    let added = &done.as_slice()[before..];
    self.verify_completions(added, cap);
    if res.is_err() {
      for sub in batch {
        let idx = sub.id.0 as usize;
        let table = self.in_flight_mut();
        if *table.get(idx) {
          table.set(idx, false);
          self.active_count -= 1;
        }
      }
    }
    self.poisoned = false;
    res
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let cap = self.assert_init();
    self.poisoned = true;
    let before = done.len();
    let res = self.inner.wait(timeout, done);
    let added = &done.as_slice()[before..];
    self.verify_completions(added, cap);
    self.poisoned = false;
    res
  }

  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
    let cap = self.assert_init();
    self.poisoned = true;
    assert!(
      (id.0 as usize) < cap,
      "Checked: cancel OpId {} >= capacity {}",
      id.0,
      cap
    );
    let before = done.len();
    self.inner.cancel(id, done);
    let added = &done.as_slice()[before..];
    self.verify_completions(added, cap);
    self.poisoned = false;
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;
  use crate::backend::sys::CqeFlags;

  #[kani::proof]
  #[kani::unwind(6)]
  fn checked_submission_and_completion_roundtrip() {
    let cap: usize = kani::any();
    kani::assume(cap >= 1 && cap <= 4);
    let slot: u32 = kani::any();
    kani::assume((slot as usize) < cap);
    let more: bool = kani::any();

    let alloc = crate::alloc::test_alloc();
    let mut in_flight = AllocVec::new_in(alloc);
    for _ in 0..cap {
      in_flight.push(false);
    }
    let mut checked = Checked {
      inner: (),
      cap: Some(cap),
      in_flight: Some(in_flight),
      active_count: 0,
      poisoned: false,
    };

    let id = OpId(slot);
    checked.record_submission(id, cap);
    assert_eq!(checked.active_count, 1);

    if more {
      let cqe = Cqe { id, result: Ok(1), flags: CqeFlags::MORE, aux: 0 };
      checked.verify_completions(&[cqe], cap);
      assert_eq!(checked.active_count, 1);
    }

    let terminal = Cqe::ok(id, 0);
    checked.verify_completions(&[terminal], cap);
    assert_eq!(checked.active_count, 0);
  }

  #[kani::proof]
  #[kani::unwind(6)]
  fn checked_poisoned_drop_allows_in_flight() {
    let alloc = crate::alloc::test_alloc();
    let mut in_flight = AllocVec::new_in(alloc);
    in_flight.push(false);
    in_flight.push(false);
    let mut checked = Checked {
      inner: (),
      cap: Some(2),
      in_flight: Some(in_flight),
      active_count: 0,
      poisoned: false,
    };
    checked.record_submission(OpId(0), 2);
    checked.poison();
  }
}
