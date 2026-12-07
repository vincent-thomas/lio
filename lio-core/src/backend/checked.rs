//! [`IoBackend`] wrapper that panics if submission, capacity, or completion invariants are violated.

use alloc_crate::vec::Vec;
use core::time::Duration;

use crate::alloc::AllocHandle;
use crate::backend::IoBackend;
use crate::backend::sys::{BufRings, Caps, Completions, Cqe, OpId, Submission};
use crate::error::Result;
use crate::handle::RawCloseFn;
use crate::time::Instant;

pub struct Checked<B> {
  inner: B,
  cap: Option<usize>,
  in_flight: Option<Vec<bool, AllocHandle>>,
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
  pub fn inner_mut(&mut self) -> &mut B {
    &mut self.inner
  }

  #[inline]
  pub fn poison(&mut self) {
    self.poisoned = true;
  }

  fn assert_init(&self) -> usize {
    let Some(cap) = self.cap else {
      panic!("Checked: backend used before init");
    };
    cap
  }

  fn in_flight_mut(&mut self) -> &mut [bool] {
    let Some(vec) = self.in_flight.as_mut() else {
      panic!("Checked: backend used before init");
    };
    vec.as_mut_slice()
  }

  fn record_submission(&mut self, id: OpId, cap: usize) {
    let idx = id.0 as usize;
    assert!(idx < cap, "Checked: OpId {} >= capacity {}", id.0, cap);
    let table = self.in_flight_mut();
    assert!(!table[idx], "Checked: duplicate in-flight OpId {}", id.0);
    table[idx] = true;
    self.active_count += 1;
  }

  fn verify_completions(&mut self, slice: &[Cqe], cap: usize) {
    for cqe in slice {
      let idx = cqe.id.0 as usize;
      assert!(idx < cap, "Checked: Cqe OpId {} >= capacity {}", cqe.id.0, cap);
      let table = self.in_flight_mut();
      assert!(
        table[idx],
        "Checked: backend completed unknown or retired OpId {}",
        cqe.id.0
      );
      if !cqe.has_more() {
        table[idx] = false;
        self.active_count -= 1;
      }
    }
  }
}

impl<B: Default> Default for Checked<B> {
  #[inline]
  fn default() -> Self {
    Self::new(B::default())
  }
}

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

impl<B: IoBackend> IoBackend for Checked<B> {
  fn init(&mut self, cap: usize, alloc: AllocHandle) -> Result<()> {
    assert!(self.cap.is_none(), "Checked: backend initialized more than once");
    assert!(cap > 0, "Checked: capacity must be non-zero");
    self.inner.init(cap, alloc.clone())?;
    let mut in_flight = Vec::with_capacity_in(cap, alloc);
    in_flight.resize(cap, false);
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
        if table[idx] {
          table[idx] = false;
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
