//! [`IoBackend`] wrapper that panics if submission, capacity, or completion invariants are violated.

use core::alloc::AllocError;
use core::time::Duration;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::AllocHandle;
use crate::backend::IoBackend;
use crate::backend::sys::{BufRings, Caps, Completions, Cqe, OpId, Submission};
use crate::error::{Error, ErrorKind, Result};
use crate::handle::RawCloseFn;
use crate::time::Instant;
use crate::verus_vec::AllocVec;

pub struct Checked<B> {
  inner: B,
  cap: Option<usize>,
  in_flight: Option<AllocVec<bool>>,
  active_count: usize,
  poisoned: bool,
  #[cfg(verus_keep_ghost)]
  in_flight_set: Ghost<Set<u32>>,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum CheckedViolation {
  OutOfRange(u32),
  DuplicateSubmission(u32),
  UnknownCompletion(u32),
}

#[cfg(verus_keep_ghost)]
verus! {
const fn empty_op_set() -> (r: Ghost<Set<u32>>)
  ensures
    r@ == Set::<u32>::empty(),
{
  Ghost(Set::empty())
}

spec fn count_true(table: Seq<bool>, n: int) -> nat
  decreases n,
{
  if n <= 0 {
    0
  } else {
    count_true(table, n - 1) + if table[n - 1] { 1nat } else { 0nat }
  }
}

proof fn lemma_count_true_all_false(table: Seq<bool>, n: int)
  requires
    0 <= n <= table.len(),
    forall|i: int| #![auto] 0 <= i < n ==> !table[i],
  ensures
    count_true(table, n) == 0,
  decreases n,
{
  if n > 0 {
    lemma_count_true_all_false(table, n - 1);
  }
}

proof fn lemma_count_true_update(table: Seq<bool>, n: int, idx: int, val: bool)
  requires
    0 <= n <= table.len(),
    0 <= idx < table.len(),
  ensures
    idx >= n ==> count_true(table.update(idx, val), n) == count_true(table, n),
    idx < n ==> count_true(table.update(idx, val), n)
      + (if table[idx] { 1nat } else { 0nat })
      == count_true(table, n) + (if val { 1nat } else { 0nat }),
  decreases n,
{
  if n > 0 {
    lemma_count_true_update(table, n - 1, idx, val);
  }
}

proof fn lemma_count_true_lt_when_false(table: Seq<bool>, n: int, idx: int)
  requires
    0 <= idx < n,
    n <= table.len(),
    !table[idx],
  ensures
    count_true(table, n) < n as nat,
  decreases n,
{
  if n - 1 == idx {
    lemma_count_true_le(table, n - 1);
  } else {
    lemma_count_true_lt_when_false(table, n - 1, idx);
  }
}

proof fn lemma_count_true_le(table: Seq<bool>, n: int)
  requires
    0 <= n <= table.len(),
  ensures
    count_true(table, n) <= n as nat,
  decreases n,
{
  if n > 0 {
    lemma_count_true_le(table, n - 1);
  }
}

proof fn lemma_count_true_pos_when_true(table: Seq<bool>, n: int, idx: int)
  requires
    0 <= idx < n,
    n <= table.len(),
    table[idx],
  ensures
    count_true(table, n) > 0,
  decreases n,
{
  if n - 1 != idx {
    lemma_count_true_pos_when_true(table, n - 1, idx);
  }
}

spec fn cqes_all_valid(init: Set<u32>, cap: usize, cqes: Seq<Cqe>, n: int) -> bool
  decreases n,
{
  if n <= 0 {
    true
  } else {
    let prev = apply_cqes(init, cqes, n - 1);
    let c = cqes[n - 1];
    cqes_all_valid(init, cap, cqes, n - 1)
      && (c.id.0 as usize) < cap
      && prev.contains(c.id.0)
  }
}

proof fn lemma_cqes_all_valid_prefix(
  init: Set<u32>,
  cap: usize,
  cqes: Seq<Cqe>,
  k: int,
  n: int,
)
  requires
    0 <= k <= n,
    cqes_all_valid(init, cap, cqes, n),
  ensures
    cqes_all_valid(init, cap, cqes, k),
  decreases n - k,
{
  if k < n {
    lemma_cqes_all_valid_prefix(init, cap, cqes, k, n - 1);
  }
}

spec fn apply_cqes(init: Set<u32>, cqes: Seq<Cqe>, n: int) -> Set<u32>
  decreases n,
{
  if n <= 0 {
    init
  } else {
    let prev = apply_cqes(init, cqes, n - 1);
    let c = cqes[n - 1];
    if prev.contains(c.id.0) && !c.has_more_spec() {
      prev.remove(c.id.0)
    } else {
      prev
    }
  }
}

impl<B> Checked<B> {
  pub closed spec fn cap_spec(&self) -> Option<usize> {
    self.cap
  }

  pub closed spec fn in_flight_view(&self) -> Set<u32> {
    self.in_flight_set@
  }

  pub closed spec fn active_count_spec(&self) -> usize {
    self.active_count
  }

  pub closed spec fn poisoned_spec(&self) -> bool {
    self.poisoned
  }

  pub closed spec fn wf(&self) -> bool {
    match (self.cap, &self.in_flight) {
      (None, None) => self.active_count == 0
        && self.in_flight_set@ =~= Set::empty(),
      (Some(cap), Some(table)) => cap > 0
        && cap <= u32::MAX as usize
        && table@.len() == cap
        && self.active_count as nat == count_true(table@, cap as int)
        && self.active_count as nat == self.in_flight_set@.len()
        && (forall|id: u32| #[trigger] self.in_flight_set@.contains(id)
          ==> (id as usize) < cap && table@[id as int])
        && (forall|i: int| #![auto] 0 <= i < cap && table@[i]
          ==> self.in_flight_set@.contains(i as u32)),
      _ => false,
    }
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<B> Checked<B> {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.wf(),
        ret.cap_spec().is_none(),
        ret.in_flight_view() =~= Set::empty(),
        ret.active_count_spec() == 0,
        !ret.poisoned_spec(),
    )
  )]
  #[inline]
  pub const fn new(inner: B) -> Self {
    Self {
      inner,
      cap: None,
      in_flight: None,
      active_count: 0,
      poisoned: false,
      #[cfg(verus_keep_ghost)]
      in_flight_set: empty_op_set(),
    }
  }

  #[allow(clippy::question_mark)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
        old(self).cap_spec().is_none(),
        cap > 0,
        cap <= u32::MAX as usize,
      ensures
        final(self).poisoned_spec() == old(self).poisoned_spec(),
        match ret {
          Ok(()) => final(self).wf()
            && final(self).cap_spec() == Some(cap)
            && final(self).active_count_spec() == 0
            && final(self).in_flight_view() =~= Set::empty(),
          Err(_) => final(self).wf()
            && final(self).cap_spec() == old(self).cap_spec()
            && final(self).active_count_spec() == old(self).active_count_spec()
            && final(self).in_flight_view() =~= old(self).in_flight_view(),
        },
    )
  )]
  fn init_table(
    &mut self,
    cap: usize,
    alloc: AllocHandle,
  ) -> core::result::Result<(), AllocError> {
    let mut in_flight = match AllocVec::try_with_capacity_in(cap, alloc) {
      Ok(v) => v,
      Err(e) => return Err(e),
    };
    if let Err(e) = in_flight.try_resize(cap, false) {
      return Err(e);
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_true_all_false(in_flight@, cap as int);
      self.in_flight_set = Ghost(Set::empty());
    }
    self.cap = Some(cap);
    self.in_flight = Some(in_flight);
    self.active_count = 0;
    Ok(())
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

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).cap_spec() == old(self).cap_spec(),
        final(self).in_flight_view() == old(self).in_flight_view(),
        final(self).active_count_spec() == old(self).active_count_spec(),
        final(self).poisoned_spec(),
    )
  )]
  #[inline]
  pub fn poison(&mut self) {
    self.poisoned = true;
  }

  #[allow(clippy::manual_let_else, clippy::option_if_let_else)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
        self.cap_spec().is_some(),
      ensures
        Some(ret) == self.cap_spec(),
    )
  )]
  fn assert_init(&self) -> usize {
    match self.cap {
      Some(cap) => cap,
      None => {
        #[cfg(not(verus_keep_ghost))]
        panic!("Checked: backend used before init");
        #[cfg(verus_keep_ghost)]
        unreached()
      }
    }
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
        count_true(final(table)@, final(table)@.len() as int)
          == count_true(old(table)@, old(table)@.len() as int) + 1,
    )
  )]
  fn mark_submitted(
    table: &mut AllocVec<bool>,
    active_count: &mut usize,
    idx: usize,
  ) {
    table.set(idx, true);
    *active_count += 1;
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_true_update(old(table)@, old(table)@.len() as int, idx as int, true);
    }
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
          && *final(active_count) == *old(active_count) - 1
          && count_true(final(table)@, final(table)@.len() as int) + 1
            == count_true(old(table)@, old(table)@.len() as int),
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
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_count_true_update(old(table)@, old(table)@.len() as int, idx as int, false);
      }
    }
  }

  #[allow(clippy::manual_let_else, clippy::option_if_let_else)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
        old(self).cap_spec() == Some(cap),
      ensures
        final(self).wf(),
        final(self).cap_spec() == Some(cap),
        final(self).poisoned_spec() == old(self).poisoned_spec(),
        ((id.0 as usize) < cap && !old(self).in_flight_view().contains(id.0)) <==> ret.is_ok(),
        ret.is_ok() ==> (
          final(self).in_flight_view() =~= old(self).in_flight_view().insert(id.0)
            && final(self).active_count_spec() == old(self).active_count_spec() + 1
        ),
        ret.is_err() ==> (
          final(self).in_flight_view() =~= old(self).in_flight_view()
            && final(self).active_count_spec() == old(self).active_count_spec()
        ),
        (id.0 as usize) >= cap ==> ret == Err(CheckedViolation::OutOfRange(id.0)),
        (id.0 as usize) < cap && old(self).in_flight_view().contains(id.0)
          ==> ret == Err(CheckedViolation::DuplicateSubmission(id.0)),
    )
  )]
  fn try_record_submission(
    &mut self,
    id: OpId,
    cap: usize,
  ) -> core::result::Result<(), CheckedViolation> {
    let idx = id.0 as usize;
    if idx >= cap {
      return Err(CheckedViolation::OutOfRange(id.0));
    }
    let mut table = match self.in_flight.take() {
      Some(t) => t,
      None => {
        #[cfg(not(verus_keep_ghost))]
        panic!("Checked: backend used before init");
        #[cfg(verus_keep_ghost)]
        unreached()
      }
    };
    if *table.at(idx) {
      self.in_flight = Some(table);
      return Err(CheckedViolation::DuplicateSubmission(id.0));
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_true_lt_when_false(table@, cap as int, idx as int);
    }
    Self::mark_submitted(&mut table, &mut self.active_count, idx);
    #[cfg(verus_keep_ghost)]
    proof! {
      self.in_flight_set = Ghost(self.in_flight_set@.insert(id.0));
    }
    self.in_flight = Some(table);
    Ok(())
  }

  #[allow(clippy::manual_let_else, clippy::option_if_let_else)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        old(self).cap_spec().is_some(),
      ensures
        final(self).wf(),
        final(self).cap_spec() == old(self).cap_spec(),
        final(self).poisoned_spec() == old(self).poisoned_spec(),
        final(self).in_flight_view() =~= old(self).in_flight_view().remove(id.0),
        final(self).active_count_spec() as nat == final(self).in_flight_view().len(),
    )
  )]
  fn rollback_submission(&mut self, id: OpId) {
    let mut table = match self.in_flight.take() {
      Some(t) => t,
      None => {
        #[cfg(not(verus_keep_ghost))]
        panic!("Checked: backend used before init");
        #[cfg(verus_keep_ghost)]
        unreached()
      }
    };
    let idx = id.0 as usize;
    if idx < table.len() && *table.at(idx) {
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_count_true_pos_when_true(table@, table@.len() as int, idx as int);
      }
      Self::mark_completed(&mut table, &mut self.active_count, idx, false);
      #[cfg(verus_keep_ghost)]
      proof! {
        self.in_flight_set = Ghost(self.in_flight_set@.remove(id.0));
      }
    }
    self.in_flight = Some(table);
  }

  #[allow(
    clippy::manual_let_else,
    clippy::option_if_let_else,
    clippy::too_many_lines
  )]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
        old(self).cap_spec() == Some(cap),
      ensures
        final(self).wf(),
        final(self).cap_spec() == Some(cap),
        final(self).poisoned_spec() == old(self).poisoned_spec(),
        final(self).active_count_spec() as nat == final(self).in_flight_view().len(),
        final(self).in_flight_view().subset_of(old(self).in_flight_view()),
        ret.is_ok() <==> cqes_all_valid(old(self).in_flight_view(), cap, slice@, slice@.len() as int),
        ret.is_ok() ==> final(self).in_flight_view()
          =~= apply_cqes(old(self).in_flight_view(), slice@, slice@.len() as int),
    )
  )]
  fn try_verify_completions(
    &mut self,
    slice: &[Cqe],
    cap: usize,
  ) -> core::result::Result<(), CheckedViolation> {
    let mut table = match self.in_flight.take() {
      Some(t) => t,
      None => {
        #[cfg(not(verus_keep_ghost))]
        panic!("Checked: backend used before init");
        #[cfg(verus_keep_ghost)]
        unreached()
      }
    };
    let mut pos = 0usize;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          pos <= slice@.len(),
          cap > 0,
          cap <= u32::MAX as usize,
          table@.len() == cap,
          self.cap == Some(cap),
          self.poisoned == old(self).poisoned,
          self.active_count as nat == count_true(table@, cap as int),
          self.active_count as nat == self.in_flight_set@.len(),
          cqes_all_valid(old(self).in_flight_set@, cap, slice@, pos as int),
          self.in_flight_set@
            =~= apply_cqes(old(self).in_flight_set@, slice@, pos as int),
          self.in_flight_set@.subset_of(old(self).in_flight_set@),
          forall|id: u32| #[trigger] self.in_flight_set@.contains(id)
            ==> (id as usize) < cap && table@[id as int],
          forall|i: int| #![auto] 0 <= i < cap && table@[i]
            ==> self.in_flight_set@.contains(i as u32),
        decreases slice@.len() - pos,
      )
    )]
    while pos < slice.len() {
      let cqe = slice[pos];
      let idx = cqe.id.0 as usize;
      if idx >= cap {
        #[cfg(verus_keep_ghost)]
        proof! {
          if cqes_all_valid(old(self).in_flight_set@, cap, slice@, slice@.len() as int) {
            lemma_cqes_all_valid_prefix(old(self).in_flight_set@, cap, slice@, (pos + 1) as int, slice@.len() as int);
            assert(false);
          }
        }
        self.in_flight = Some(table);
        return Err(CheckedViolation::OutOfRange(cqe.id.0));
      }
      let has_more = cqe.has_more();
      if *table.at(idx) {
        #[cfg(verus_keep_ghost)]
        proof! {
          lemma_count_true_pos_when_true(table@, cap as int, idx as int);
        }
        Self::mark_completed(&mut table, &mut self.active_count, idx, has_more);
        #[cfg(verus_keep_ghost)]
        proof! {
          if !has_more {
            self.in_flight_set = Ghost(self.in_flight_set@.remove(cqe.id.0));
          }
        }
      } else {
        #[cfg(verus_keep_ghost)]
        proof! {
          if cqes_all_valid(old(self).in_flight_set@, cap, slice@, slice@.len() as int) {
            lemma_cqes_all_valid_prefix(old(self).in_flight_set@, cap, slice@, (pos + 1) as int, slice@.len() as int);
            assert(false);
          }
        }
        self.in_flight = Some(table);
        return Err(CheckedViolation::UnknownCompletion(cqe.id.0));
      }
      pos += 1;
    }
    self.in_flight = Some(table);
    Ok(())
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
impl<B> Checked<B> {
  fn record_submission(&mut self, id: OpId, cap: usize) {
    match self.try_record_submission(id, cap) {
      Ok(()) => {}
      Err(CheckedViolation::OutOfRange(raw)) => {
        panic!("Checked: OpId {raw} >= capacity {cap}");
      }
      Err(CheckedViolation::DuplicateSubmission(raw)) => {
        panic!("Checked: duplicate in-flight OpId {raw}");
      }
      Err(CheckedViolation::UnknownCompletion(raw)) => {
        unreachable!("unexpected violation for submission OpId {raw}");
      }
    }
  }

  fn verify_completions(&mut self, slice: &[Cqe], cap: usize) {
    match self.try_verify_completions(slice, cap) {
      Ok(()) => {}
      Err(CheckedViolation::OutOfRange(raw)) => {
        panic!("Checked: Cqe OpId {raw} >= capacity {cap}");
      }
      Err(CheckedViolation::UnknownCompletion(raw)) => {
        panic!("Checked: backend completed unknown or retired OpId {raw}");
      }
      Err(CheckedViolation::DuplicateSubmission(raw)) => {
        unreachable!("unexpected violation for completion OpId {raw}");
      }
    }
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<B: IoBackend> IoBackend for Checked<B> {
  fn init(&mut self, cap: usize, alloc: AllocHandle) -> Result<()> {
    assert!(self.cap.is_none(), "Checked: backend initialized more than once");
    assert!(cap > 0, "Checked: capacity must be non-zero");
    assert!(u32::try_from(cap).is_ok(), "Checked: capacity exceeds u32::MAX");
    self
      .init_table(cap, alloc.clone())
      .map_err(|AllocError| Error::new(ErrorKind::OutOfMemory))?;
    if let Err(err) = self.inner.init(cap, alloc) {
      self.cap = None;
      self.in_flight = None;
      self.active_count = 0;
      return Err(err);
    }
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
        if !added.iter().any(|c| c.id == sub.id) {
          self.rollback_submission(sub.id);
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
    let slot: u32 = kani::any();
    kani::assume(slot < 2);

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
    checked.record_submission(OpId(slot), 2);
    checked.poison();
  }
}
