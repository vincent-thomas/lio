use core::alloc::AllocError;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::AllocHandle;
use crate::handle::FixedSlot;
use crate::verus_vec::AllocVec;

pub struct FixedTable {
  base: u32,
  count: u32,
  free: AllocVec<u32>,
  pending_closes: AllocVec<FixedSlot>,
}

#[cfg(verus_keep_ghost)]
verus! {
impl FixedTable {
  pub closed spec fn base_spec(&self) -> u32 {
    self.base
  }

  pub closed spec fn count_spec(&self) -> u32 {
    self.count
  }

  pub closed spec fn free_spec(&self) -> Seq<u32> {
    self.free@
  }

  pub closed spec fn pending_closes_spec(&self) -> Seq<FixedSlot> {
    self.pending_closes@
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl FixedTable {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        base as int + rem as int <= u32::MAX as int,
      ensures
        final(free)@.len() == old(free)@.len() + rem as int,
      decreases rem,
    )
  )]
  fn push_range_rev(free: &mut AllocVec<u32>, base: u32, rem: u32) {
    if rem == 0 {
      return;
    }
    let next_rem = rem - 1;
    free.push(base + next_rem);
    Self::push_range_rev(free, base, next_rem);
  }

  #[allow(clippy::question_mark)]
  pub(crate) fn try_new_in(
    base: u32,
    count: u32,
    alloc: AllocHandle,
  ) -> core::result::Result<Self, AllocError> {
    if base.checked_add(count).is_none() {
      return Err(AllocError);
    }
    let mut free =
      match AllocVec::try_with_capacity_in(count as usize, alloc.clone()) {
        Ok(v) => v,
        Err(e) => return Err(e),
      };
    Self::push_range_rev(&mut free, base, count);
    let pending_closes = AllocVec::new_in(alloc);
    Ok(Self { base, count, free, pending_closes })
  }

  #[inline]
  pub(crate) fn owns(&self, slot: FixedSlot) -> bool {
    let raw = slot.as_raw();
    raw >= self.base && (raw - self.base) < self.count
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.free_spec().len(),
    )
  )]
  #[inline]
  pub(crate) fn free_len(&self) -> usize {
    self.free.len()
  }

  #[allow(clippy::option_if_let_else, clippy::manual_map)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        old(self).free_spec().len() == 0
          ==> ret.is_none() && final(self).free_spec() == old(self).free_spec(),
        old(self).free_spec().len() > 0
          ==> ret.is_some()
            && final(self).free_spec() == old(self).free_spec().drop_last(),
    )
  )]
  #[inline]
  pub(crate) fn alloc(&mut self) -> Option<FixedSlot> {
    match self.free.pop() {
      Some(idx) => Some(FixedSlot::from_table_index(idx)),
      None => None,
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      ensures
        final(self).free_spec().len() == old(self).free_spec().len() + 1,
        final(self).pending_closes_spec() == old(self).pending_closes_spec(),
    )
  )]
  #[inline]
  pub(crate) fn release_unused(&mut self, slot: FixedSlot) {
    self.free.push(slot.as_raw());
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      ensures
        final(self).pending_closes_spec()
          == old(self).pending_closes_spec().push(slot),
        final(self).free_spec() == old(self).free_spec(),
    )
  )]
  #[inline]
  pub(crate) fn enqueue_close(&mut self, slot: FixedSlot) {
    self.pending_closes.push(slot);
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        old(self).pending_closes_spec().len() == 0
          ==> ret.is_none()
            && final(self).pending_closes_spec()
              == old(self).pending_closes_spec(),
        old(self).pending_closes_spec().len() > 0
          ==> ret == Some(old(self).pending_closes_spec().last())
            && final(self).pending_closes_spec()
              == old(self).pending_closes_spec().drop_last(),
    )
  )]
  #[inline]
  pub(crate) fn pop_pending_close(&mut self) -> Option<FixedSlot> {
    self.pending_closes.pop()
  }
}
