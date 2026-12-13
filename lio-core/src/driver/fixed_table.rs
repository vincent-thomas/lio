use core::alloc::AllocError;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::AllocHandle;
use crate::handle::FixedSlot;
use crate::verus_vec::AllocVec;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum FixedDropAction {
  None,
  QueueClose,
  ReturnUnused,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(ret =>
    ensures
      handled ==> ret == FixedDropAction::None,
      (!handled && opened) ==> ret == FixedDropAction::QueueClose,
      (!handled && !opened && owned_by_table) ==> ret == FixedDropAction::ReturnUnused,
      (!handled && !opened && !owned_by_table) ==> ret == FixedDropAction::None,
      ret == FixedDropAction::ReturnUnused ==> (owned_by_table && !opened && !handled),
  )
)]
#[inline]
pub const fn decide_fixed_drop(
  opened: bool,
  handled: bool,
  owned_by_table: bool,
) -> FixedDropAction {
  if handled {
    FixedDropAction::None
  } else if opened {
    FixedDropAction::QueueClose
  } else if owned_by_table {
    FixedDropAction::ReturnUnused
  } else {
    FixedDropAction::None
  }
}

pub struct FixedTable {
  base: u32,
  count: u32,
  free: AllocVec<u32>,
  pending_closes: AllocVec<FixedSlot>,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl FixedTable {
  #[allow(clippy::question_mark)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        (base as int + count as int > u32::MAX as int) ==> ret.is_err(),
        match ret {
          Ok(t) => t.wf()
            && t.base_spec() == base
            && t.count_spec() == count
            && t.free_spec().len() == count as nat
            && forall|x: u32| t.free_set().contains(x)
              <==> (base <= x && (x - base) < count)
            && t.pending_closes_spec().len() == 0
            && t.pending_close_set() =~= Set::empty(),
          Err(_) => true,
        },
    )
  )]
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
    let mut rem = count;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          base as int + count as int <= u32::MAX as int,
          rem <= count,
          free@.len() == (count - rem) as int,
          forall|i: int| #![auto] 0 <= i < free@.len()
            ==> free@[i] == (base as int + count as int - 1 - i) as u32,
        decreases rem,
      )
    )]
    while rem > 0 {
      rem -= 1;
      free.push(base + rem);
    }
    let pending_closes = AllocVec::new_in(alloc);
    let table = Self { base, count, free, pending_closes };
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|x: u32|
        table.free_set().contains(x) <==> (base <= x && (x - base) < count) by {
        if base <= x && (x - base) < count {
          let i = (base as int + count as int - 1) - x as int;
          assert(0 <= i && i < table.free@.len());
          assert(table.free@[i] == x);
        }
      };
    }
    Ok(table)
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.owns_raw_spec(slot.raw_spec()),
    )
  )]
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

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.pending_closes_spec().len(),
    )
  )]
  #[inline]
  pub(crate) fn pending_close_count(&self) -> usize {
    self.pending_closes.len()
  }

  #[allow(clippy::option_if_let_else, clippy::manual_map)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).base_spec() == old(self).base_spec(),
        final(self).count_spec() == old(self).count_spec(),
        final(self).pending_closes_spec() == old(self).pending_closes_spec(),
        final(self).pending_close_set() == old(self).pending_close_set(),
        old(self).free_spec().len() == 0
          ==> ret.is_none()
            && final(self).free_spec() == old(self).free_spec()
            && final(self).free_set() == old(self).free_set(),
        old(self).free_spec().len() > 0 ==> match ret {
          Some(slot) => old(self).owns_raw_spec(slot.raw_spec())
            && slot.raw_spec() == old(self).free_spec().last()
            && old(self).free_set().contains(slot.raw_spec())
            && final(self).free_spec() == old(self).free_spec().drop_last()
            && final(self).free_set() =~= old(self).free_set().remove(slot.raw_spec()),
          None => false,
        },
    )
  )]
  #[inline]
  pub(crate) fn alloc(&mut self) -> Option<FixedSlot> {
    match self.free.pop() {
      Some(idx) => {
        #[cfg(verus_keep_ghost)]
        proof! {
          let prev = old(self).free@;
          let last = prev.len() - 1;
          assert(!self.free@.contains(idx)) by {
            if self.free@.contains(idx) {
              let j = choose|j: int| 0 <= j < self.free@.len() && self.free@[j] == idx;
              assert(prev[j] == prev[last]);
            }
          };
          assert forall|x: u32| #![auto]
            self.free_set().contains(x) <==> old(self).free_set().remove(idx).contains(x) by {
            if self.free@.contains(x) {
              let j = choose|j: int| 0 <= j < self.free@.len() && self.free@[j] == x;
              assert(prev[j] == x);
            }
            if prev.contains(x) && x != idx {
              let j = choose|j: int| 0 <= j < prev.len() && prev[j] == x;
              assert(j < last);
              assert(self.free@[j] == x);
            }
          };
        }
        Some(FixedSlot::from_table_index(idx))
      }
      None => None,
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        old(self).owns_raw_spec(slot.raw_spec()),
        !old(self).free_set().contains(slot.raw_spec()),
        !old(self).pending_close_set().contains(slot.raw_spec()),
      ensures
        final(self).wf(),
        final(self).base_spec() == old(self).base_spec(),
        final(self).count_spec() == old(self).count_spec(),
        final(self).free_spec() == old(self).free_spec().push(slot.raw_spec()),
        final(self).free_set() =~= old(self).free_set().insert(slot.raw_spec()),
        final(self).pending_closes_spec() == old(self).pending_closes_spec(),
        final(self).pending_close_set() == old(self).pending_close_set(),
    )
  )]
  #[inline]
  pub(crate) fn release_unused(&mut self, slot: FixedSlot) {
    assert!(
      self.owns(slot),
      "fixed table: released slot {} outside owned range",
      slot.as_raw()
    );
    if self.free.len() == usize::MAX {
      crate::verus_vec::oom_abort::<()>();
    }
    self.free.push(slot.as_raw());
    #[cfg(verus_keep_ghost)]
    proof! {
      let raw = slot.raw_spec();
      assert forall|j: int| #![auto]
        0 <= j < self.pending_closes@.len() implies self.pending_closes@[j].raw_spec() != raw by {
        if self.pending_closes@[j].raw_spec() == raw {
          let mapped = old(self).pending_closes@.map_values(|s: FixedSlot| s.raw_spec());
          assert(mapped[j] == raw);
          assert(old(self).pending_close_set().contains(raw));
        }
      };
      assert forall|x: u32| #![auto]
        self.free_set().contains(x) <==> old(self).free_set().insert(raw).contains(x) by {
        if self.free@.contains(x) {
          let j = choose|j: int| 0 <= j < self.free@.len() && self.free@[j] == x;
          if j < old(self).free@.len() {
            assert(old(self).free@[j] == x);
          }
        }
        if old(self).free@.contains(x) {
          let j = choose|j: int| 0 <= j < old(self).free@.len() && old(self).free@[j] == x;
          assert(self.free@[j] == x);
        }
        if x == raw {
          assert(self.free@[old(self).free@.len() as int] == raw);
        }
      };
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        !old(self).free_set().contains(slot.raw_spec()),
        !old(self).pending_close_set().contains(slot.raw_spec()),
      ensures
        final(self).wf(),
        final(self).base_spec() == old(self).base_spec(),
        final(self).count_spec() == old(self).count_spec(),
        final(self).pending_closes_spec()
          == old(self).pending_closes_spec().push(slot),
        final(self).pending_close_set()
          =~= old(self).pending_close_set().insert(slot.raw_spec()),
        final(self).free_spec() == old(self).free_spec(),
        final(self).free_set() == old(self).free_set(),
    )
  )]
  #[inline]
  pub(crate) fn enqueue_close(&mut self, slot: FixedSlot) {
    if self.pending_closes.len() == usize::MAX {
      crate::verus_vec::oom_abort::<()>();
    }
    self.pending_closes.push(slot);
    #[cfg(verus_keep_ghost)]
    proof! {
      let raw = slot.raw_spec();
      let old_mapped = old(self).pending_closes@.map_values(|s: FixedSlot| s.raw_spec());
      let new_mapped = self.pending_closes@.map_values(|s: FixedSlot| s.raw_spec());
      assert forall|j: int| #![auto]
        0 <= j < old(self).pending_closes@.len() implies old(self).pending_closes@[j].raw_spec() != raw by {
        if old(self).pending_closes@[j].raw_spec() == raw {
          assert(old_mapped[j] == raw);
          assert(old(self).pending_close_set().contains(raw));
        }
      };
      assert forall|j: int| #![auto]
        0 <= j < self.free@.len() implies self.free@[j] != raw by {
        if self.free@[j] == raw {
          assert(old(self).free_set().contains(raw));
        }
      };
      assert forall|x: u32| #![auto]
        self.pending_close_set().contains(x)
          <==> old(self).pending_close_set().insert(raw).contains(x) by {
        if new_mapped.contains(x) {
          let j = choose|j: int| 0 <= j < new_mapped.len() && new_mapped[j] == x;
          if j < old_mapped.len() {
            assert(old_mapped[j] == x);
          }
        }
        if old_mapped.contains(x) {
          let j = choose|j: int| 0 <= j < old_mapped.len() && old_mapped[j] == x;
          assert(new_mapped[j] == x);
        }
        if x == raw {
          assert(new_mapped[old_mapped.len() as int] == raw);
        }
      };
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).base_spec() == old(self).base_spec(),
        final(self).count_spec() == old(self).count_spec(),
        final(self).free_spec() == old(self).free_spec(),
        final(self).free_set() == old(self).free_set(),
        old(self).pending_closes_spec().len() == 0
          ==> ret.is_none()
            && final(self).pending_closes_spec()
              == old(self).pending_closes_spec()
            && final(self).pending_close_set()
              == old(self).pending_close_set(),
        old(self).pending_closes_spec().len() > 0 ==> match ret {
          Some(slot) => slot == old(self).pending_closes_spec().last()
            && old(self).pending_close_set().contains(slot.raw_spec())
            && final(self).pending_closes_spec()
              == old(self).pending_closes_spec().drop_last()
            && final(self).pending_close_set()
              =~= old(self).pending_close_set().remove(slot.raw_spec()),
          None => false,
        },
    )
  )]
  #[inline]
  pub(crate) fn pop_pending_close(&mut self) -> Option<FixedSlot> {
    let popped = self.pending_closes.pop();
    #[cfg(verus_keep_ghost)]
    proof! {
      if let Some(slot) = popped {
        let raw = slot.raw_spec();
        let prev = old(self).pending_closes@;
        let last = prev.len() - 1;
        let old_mapped = prev.map_values(|s: FixedSlot| s.raw_spec());
        let new_mapped = self.pending_closes@.map_values(|s: FixedSlot| s.raw_spec());
        assert(old_mapped[last] == raw);
        assert forall|x: u32| #![auto]
          self.pending_close_set().contains(x)
            <==> old(self).pending_close_set().remove(raw).contains(x) by {
          if new_mapped.contains(x) {
            let j = choose|j: int| 0 <= j < new_mapped.len() && new_mapped[j] == x;
            assert(old_mapped[j] == x);
            assert(prev[j].raw_spec() != prev[last].raw_spec());
          }
          if old_mapped.contains(x) && x != raw {
            let j = choose|j: int| 0 <= j < old_mapped.len() && old_mapped[j] == x;
            assert(j < last);
            assert(new_mapped[j] == x);
          }
        };
      }
    }
    popped
  }
}

#[cfg(verus_keep_ghost)]
verus! {
spec fn range_set(base: int, count: nat) -> Set<int>
  decreases count,
{
  if count == 0 {
    Set::empty()
  } else {
    range_set(base, (count - 1) as nat).insert(base + (count - 1) as int)
  }
}

proof fn lemma_range_set(base: int, count: nat)
  ensures
    range_set(base, count).len() == count,
    forall|x: int| range_set(base, count).contains(x) <==> (base <= x && x < base + count as int),
  decreases count,
{
  if count > 0 {
    lemma_range_set(base, (count - 1) as nat);
  }
}

proof fn lemma_distinct_seq_to_int_set_len(s: Seq<u32>)
  requires
    s.no_duplicates(),
  ensures
    s.map_values(|x: u32| x as int).to_set().len() == s.len(),
  decreases s.len(),
{
  let ints = s.map_values(|x: u32| x as int);
  if s.len() > 0 {
    let pref = s.drop_last();
    lemma_distinct_seq_to_int_set_len(pref);
    let pref_ints = pref.map_values(|x: u32| x as int);
    let last = s.last() as int;
    assert(ints.to_set() =~= pref_ints.to_set().insert(last)) by {
      assert forall|v: int| #![auto] ints.to_set().contains(v) <==> pref_ints.to_set().insert(last).contains(v) by {
        if ints.to_set().contains(v) {
          let i = choose|i: int| 0 <= i < ints.len() && ints[i] == v;
          if i < pref.len() {
            assert(pref_ints[i] == v);
          } else {
            assert(v == last);
          }
        }
        if pref_ints.to_set().contains(v) {
          let i = choose|i: int| 0 <= i < pref_ints.len() && pref_ints[i] == v;
          assert(ints[i] == v);
        }
        if v == last {
          assert(ints[ints.len() - 1] == last);
        }
      };
    };
    assert(!pref_ints.to_set().contains(last)) by {
      if pref_ints.to_set().contains(last) {
        let i = choose|i: int| 0 <= i < pref_ints.len() && pref_ints[i] == last;
        assert(s[i] == s[s.len() - 1]);
      }
    };
  } else {
    assert(ints.to_set() =~= Set::empty());
  }
}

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

  pub open spec fn owns_raw_spec(&self, raw: u32) -> bool {
    raw >= self.base_spec() && (raw - self.base_spec()) < self.count_spec()
  }

  pub open spec fn free_set(&self) -> Set<u32> {
    self.free_spec().to_set()
  }

  pub open spec fn pending_close_set(&self) -> Set<u32> {
    self.pending_closes_spec().map_values(|s: FixedSlot| s.raw_spec()).to_set()
  }

  pub closed spec fn wf(&self) -> bool {
    self.base as int + self.count as int <= u32::MAX as int
      && (forall|i: int| #![auto] 0 <= i < self.free@.len()
        ==> self.owns_raw_spec(self.free@[i]))
      && (forall|i: int, j: int| #![auto]
        0 <= i < self.free@.len() && 0 <= j < self.free@.len() && i != j
          ==> self.free@[i] != self.free@[j])
      && (forall|i: int, j: int| #![auto]
        0 <= i < self.pending_closes@.len()
          && 0 <= j < self.pending_closes@.len()
          && i != j
          ==> self.pending_closes@[i].raw_spec()
            != self.pending_closes@[j].raw_spec())
      && (forall|i: int, j: int| #![auto]
        0 <= i < self.free@.len() && 0 <= j < self.pending_closes@.len()
          ==> self.free@[i] != self.pending_closes@[j].raw_spec())
  }

  pub proof fn lemma_wf_properties(&self)
    requires
      self.wf(),
    ensures
      self.base_spec() as int + self.count_spec() as int <= u32::MAX as int,
      self.free_spec().no_duplicates(),
      self.free_set().disjoint(self.pending_close_set()),
      self.free_spec().len() <= self.count_spec() as nat,
      forall|x: u32| #[trigger] self.free_set().contains(x) ==> self.owns_raw_spec(x),
  {
    assert(self.free_set().disjoint(self.pending_close_set())) by {
      assert forall|x: u32|
        #[trigger] self.free_set().contains(x) && self.pending_close_set().contains(x)
        implies false
      by {
        let i = choose|i: int| 0 <= i < self.free@.len() && self.free@[i] == x;
        let mapped = self.pending_closes@.map_values(|s: FixedSlot| s.raw_spec());
        let j = choose|j: int| 0 <= j < mapped.len() && mapped[j] == x;
        assert(self.pending_closes@[j].raw_spec() == x);
        assert(self.free@[i] != self.pending_closes@[j].raw_spec());
      };
    };
    lemma_distinct_seq_to_int_set_len(self.free@);
    let free_int_set = self.free@.map_values(|x: u32| x as int).to_set();
    let rs = range_set(self.base as int, self.count as nat);
    lemma_range_set(self.base as int, self.count as nat);
    assert(free_int_set.subset_of(rs)) by {
      assert forall|v: int| free_int_set.contains(v) implies rs.contains(v) by {
        let i = choose|i: int| 0 <= i < self.free@.len() && self.free@[i] as int == v;
        assert(self.owns_raw_spec(self.free@[i]));
      };
    };
    vstd::set_lib::lemma_len_subset(free_int_set, rs);
  }
}
}
