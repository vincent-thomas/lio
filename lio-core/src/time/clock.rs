use core::alloc::AllocError;
use core::time::Duration;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::AllocHandle;
use crate::verus_vec::AllocVec;

pub type TimerId = u64;

pub const TICK_MS: u64 = 1;

const STATE_EMPTY: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_EXPIRED: u8 = 2;

#[cfg_attr(verus_keep_ghost, verus_spec(ret =>
  ensures
    super::dur_secs(ret) == ticks / 1000,
    super::dur_subsec_nanos(ret) == ((ticks % 1000) * 1_000_000) as u32,
))]
#[inline]
pub fn ticks_duration(ticks: u64) -> Duration {
  Duration::from_millis(ticks)
}

#[derive(Copy, Clone, Debug)]
struct HeapEntry {
  deadline: u64,
  seq: u64,
  id: TimerId,
}

#[derive(Copy, Clone, Debug)]
struct SlotMeta {
  id: TimerId,
  #[cfg_attr(not(verus_keep_ghost), allow(dead_code))]
  deadline: u64,
  seq: u64,
  state: u8,
  heap_pos: usize,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl SlotMeta {
  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    ensures
      ret.state == STATE_EMPTY,
  ))]
  #[inline]
  const fn empty() -> Self {
    Self { id: 0, deadline: 0, seq: 0, state: STATE_EMPTY, heap_pos: 0 }
  }
}

#[cfg(verus_keep_ghost)]
verus! {
  spec fn entry_le(a: HeapEntry, b: HeapEntry) -> bool {
    a.deadline < b.deadline || (a.deadline == b.deadline && a.seq <= b.seq)
  }

  spec fn count_expired(slots: Seq<SlotMeta>) -> nat
    decreases slots.len(),
  {
    if slots.len() == 0 {
      0nat
    } else {
      count_expired(slots.drop_last())
        + if slots.last().state == STATE_EXPIRED { 1nat } else { 0nat }
    }
  }

  proof fn lemma_count_expired_le_len(slots: Seq<SlotMeta>)
    ensures
      count_expired(slots) <= slots.len(),
    decreases slots.len(),
  {
    if slots.len() > 0 {
      lemma_count_expired_le_len(slots.drop_last());
    }
  }

  proof fn lemma_count_expired_update(slots: Seq<SlotMeta>, i: int, val: SlotMeta)
    requires
      0 <= i < slots.len(),
    ensures
      count_expired(slots.update(i, val))
        + if slots[i].state == STATE_EXPIRED { 1nat } else { 0nat }
        == count_expired(slots)
        + if val.state == STATE_EXPIRED { 1nat } else { 0nat },
    decreases slots.len(),
  {
    if i == slots.len() - 1 {
      assert(slots.update(i, val).drop_last() =~= slots.drop_last());
    } else {
      assert(slots.update(i, val).drop_last() =~= slots.drop_last().update(i, val));
      lemma_count_expired_update(slots.drop_last(), i, val);
    }
  }

  proof fn lemma_count_expired_push(slots: Seq<SlotMeta>, val: SlotMeta)
    ensures
      count_expired(slots.push(val))
        == count_expired(slots)
        + if val.state == STATE_EXPIRED { 1nat } else { 0nat },
  {
    assert(slots.push(val).drop_last() =~= slots);
  }

  proof fn lemma_count_expired_pos_iff(slots: Seq<SlotMeta>)
    ensures
      count_expired(slots) > 0 <==> exists|i: int| #![auto] 0 <= i < slots.len() && slots[i].state == STATE_EXPIRED,
    decreases slots.len(),
  {
    if slots.len() > 0 {
      lemma_count_expired_pos_iff(slots.drop_last());
      if count_expired(slots) > 0 {
        if slots.last().state == STATE_EXPIRED {
          assert(slots[slots.len() - 1].state == STATE_EXPIRED);
        } else {
          let i = choose|i: int| #![auto] 0 <= i < slots.drop_last().len() && slots.drop_last()[i].state == STATE_EXPIRED;
          assert(slots[i].state == STATE_EXPIRED);
        }
      }
      if exists|i: int| #![auto] 0 <= i < slots.len() && slots[i].state == STATE_EXPIRED {
        let i = choose|i: int| #![auto] 0 <= i < slots.len() && slots[i].state == STATE_EXPIRED;
        if i < slots.len() - 1 {
          assert(slots.drop_last()[i].state == STATE_EXPIRED);
        }
      }
    }
  }

  proof fn lemma_count_expired_zero_all_empty(slots: Seq<SlotMeta>)
    requires
      forall|i: int| #![auto] 0 <= i < slots.len() ==> slots[i].state != STATE_EXPIRED,
    ensures
      count_expired(slots) == 0,
    decreases slots.len(),
  {
    if slots.len() > 0 {
      lemma_count_expired_zero_all_empty(slots.drop_last());
    }
  }

  spec fn slots_bijection(heap: Seq<HeapEntry>, slots: Seq<SlotMeta>) -> bool {
    &&& (forall|p: int| 0 <= p < heap.len() ==> {
      let idx = (#[trigger] heap[p].id as u32) as int;
      0 <= idx < slots.len()
        && slots[idx].state == STATE_ACTIVE
        && slots[idx].id == heap[p].id
        && slots[idx].deadline == heap[p].deadline
        && slots[idx].seq == heap[p].seq
        && slots[idx].heap_pos == p
    })
    &&& (forall|i: int| 0 <= i < slots.len() ==> {
      let s = #[trigger] slots[i];
      s.state <= STATE_EXPIRED
        && (s.state != STATE_EMPTY ==> (s.id as u32) as int == i)
        && (s.state == STATE_ACTIVE ==>
          (s.heap_pos as int) < heap.len()
            && heap[s.heap_pos as int].id == s.id
            && heap[s.heap_pos as int].deadline == s.deadline
            && heap[s.heap_pos as int].seq == s.seq)
    })
  }

  spec fn heap_ordered(heap: Seq<HeapEntry>) -> bool {
    forall|p: int| 1 <= p < heap.len() ==> entry_le(heap[(p - 1) / 2], #[trigger] heap[p])
  }

  spec fn heap_ordered_except_up(heap: Seq<HeapEntry>, hole: int) -> bool {
    forall|p: int| 1 <= p < heap.len() && p != hole ==> (
      entry_le(heap[(p - 1) / 2], #[trigger] heap[p])
        && ((p - 1) / 2 == hole && hole > 0 ==> entry_le(heap[(hole - 1) / 2], heap[p]))
    )
  }

  spec fn heap_ordered_except_down(heap: Seq<HeapEntry>, hole: int) -> bool {
    forall|p: int| 1 <= p < heap.len() && (p - 1) / 2 != hole ==> (
      entry_le(heap[(p - 1) / 2], #[trigger] heap[p])
    )
  }

  proof fn lemma_sift_up_swap(
    old_heap: Seq<HeapEntry>,
    new_heap: Seq<HeapEntry>,
    pos: int,
    parent: int,
  )
    requires
      0 < pos < old_heap.len(),
      parent == (pos - 1) / 2,
      heap_ordered_except_up(old_heap, pos),
      !entry_le(old_heap[parent], old_heap[pos]),
      new_heap =~= old_heap.update(pos, old_heap[parent]).update(parent, old_heap[pos]),
    ensures
      heap_ordered_except_up(new_heap, parent),
  {
    assert(entry_le(old_heap[pos], old_heap[parent]));
    assert forall|p: int| 1 <= p < new_heap.len() && p != parent implies (
      entry_le(new_heap[(p - 1) / 2], #[trigger] new_heap[p])
        && ((p - 1) / 2 == parent && parent > 0 ==> entry_le(new_heap[(parent - 1) / 2], new_heap[p]))
    ) by {
      let par = (p - 1) / 2;
      if p == pos {
        assert(par == parent);
        assert(new_heap[par] == old_heap[pos]);
        assert(new_heap[p] == old_heap[parent]);
        if parent > 0 {
          assert(entry_le(old_heap[(parent - 1) / 2], old_heap[parent]));
        }
      } else if par == pos {
        assert(entry_le(old_heap[parent], old_heap[p]));
        assert(new_heap[par] == old_heap[parent]);
        assert(new_heap[p] == old_heap[p]);
      } else if par == parent {
        assert(entry_le(old_heap[parent], old_heap[p]));
        assert(entry_le(old_heap[pos], old_heap[p]));
        if parent > 0 {
          assert(entry_le(old_heap[(parent - 1) / 2], old_heap[parent]));
        }
      } else {
        assert(new_heap[par] == old_heap[par]);
        assert(new_heap[p] == old_heap[p]);
      }
    };
  }

  proof fn lemma_sift_down_swap(
    old_heap: Seq<HeapEntry>,
    new_heap: Seq<HeapEntry>,
    pos: int,
    best: int,
  )
    requires
      0 <= pos < old_heap.len() / 2,
      best == 2 * pos + 1 || best == 2 * pos + 2,
      best < old_heap.len(),
      heap_ordered_except_down(old_heap, pos),
      pos > 0 ==> (
        (2 * pos + 1 < old_heap.len() ==> entry_le(old_heap[(pos - 1) / 2], old_heap[2 * pos + 1]))
          && (2 * pos + 2 < old_heap.len() ==> entry_le(old_heap[(pos - 1) / 2], old_heap[2 * pos + 2]))
      ),
      2 * pos + 1 < old_heap.len() ==> entry_le(old_heap[best], old_heap[2 * pos + 1]),
      2 * pos + 2 < old_heap.len() ==> entry_le(old_heap[best], old_heap[2 * pos + 2]),
      !entry_le(old_heap[pos], old_heap[best]),
      new_heap =~= old_heap.update(pos, old_heap[best]).update(best, old_heap[pos]),
    ensures
      heap_ordered_except_down(new_heap, best),
      (2 * best + 1 < new_heap.len() ==> entry_le(new_heap[(best - 1) / 2], new_heap[2 * best + 1])),
      (2 * best + 2 < new_heap.len() ==> entry_le(new_heap[(best - 1) / 2], new_heap[2 * best + 2])),
  {
    assert((best - 1) / 2 == pos);
    assert(entry_le(old_heap[best], old_heap[pos]));
    assert forall|p: int| 1 <= p < new_heap.len() && (p - 1) / 2 != best implies (
      entry_le(new_heap[(p - 1) / 2], #[trigger] new_heap[p])
    ) by {
      let par = (p - 1) / 2;
      if p == pos {
        assert(pos > 0);
        assert(par == (pos - 1) / 2);
        assert(new_heap[par] == old_heap[par]);
        assert(new_heap[p] == old_heap[best]);
      } else if p == best {
        assert(par == pos);
        assert(new_heap[par] == old_heap[best]);
        assert(new_heap[p] == old_heap[pos]);
      } else if par == pos {
        assert(p == 2 * pos + 1 || p == 2 * pos + 2);
        assert(new_heap[par] == old_heap[best]);
        assert(new_heap[p] == old_heap[p]);
      } else {
        assert(new_heap[par] == old_heap[par]);
        assert(new_heap[p] == old_heap[p]);
      }
    };
    if 2 * best + 1 < new_heap.len() {
      assert(entry_le(old_heap[best], old_heap[2 * best + 1]));
    }
    if 2 * best + 2 < new_heap.len() {
      assert(entry_le(old_heap[best], old_heap[2 * best + 2]));
    }
  }

  proof fn lemma_remove_heap_bijection(
    old_heap: Seq<HeapEntry>,
    old_slots: Seq<SlotMeta>,
    new_heap: Seq<HeapEntry>,
    new_slots: Seq<SlotMeta>,
    pos: int,
    rem_slot: int,
    moved_slot: int,
  )
    requires
      slots_bijection(old_heap, old_slots),
      0 <= pos < old_heap.len() - 1,
      rem_slot == (old_heap[pos].id as u32) as int,
      moved_slot == (old_heap.last().id as u32) as int,
      rem_slot != moved_slot,
      new_heap =~= old_heap.drop_last().update(pos, old_heap.last()),
      new_slots.len() == old_slots.len(),
      new_slots[rem_slot].state == STATE_EMPTY,
      new_slots[moved_slot].state == STATE_ACTIVE,
      new_slots[moved_slot].id == old_heap.last().id,
      new_slots[moved_slot].deadline == old_heap.last().deadline,
      new_slots[moved_slot].seq == old_heap.last().seq,
      new_slots[moved_slot].heap_pos == pos,
      forall|i: int| 0 <= i < new_slots.len() && i != rem_slot && i != moved_slot ==> #[trigger] new_slots[i] == old_slots[i],
    ensures
      slots_bijection(new_heap, new_slots),
  {
    assert forall|p: int| 0 <= p < new_heap.len() implies {
      let idx = (#[trigger] new_heap[p].id as u32) as int;
      0 <= idx < new_slots.len()
        && new_slots[idx].state == STATE_ACTIVE
        && new_slots[idx].id == new_heap[p].id
        && new_slots[idx].deadline == new_heap[p].deadline
        && new_slots[idx].seq == new_heap[p].seq
        && new_slots[idx].heap_pos == p
    } by {
      if p == pos {
        assert(new_heap[p] == old_heap.last());
      } else {
        assert(new_heap[p] == old_heap[p]);
        let idx = (old_heap[p].id as u32) as int;
        assert(old_slots[idx].heap_pos == p);
        assert(idx != rem_slot);
        assert(idx != moved_slot);
      }
    };
  }

  proof fn lemma_remove_heap_order(
    old_heap: Seq<HeapEntry>,
    new_heap: Seq<HeapEntry>,
    pos: int,
  )
    requires
      heap_ordered(old_heap),
      0 <= pos < old_heap.len() - 1,
      new_heap =~= old_heap.drop_last().update(pos, old_heap.last()),
    ensures
      (pos == 0 || entry_le(new_heap[(pos - 1) / 2], new_heap[pos])) ==> heap_ordered_except_down(new_heap, pos),
      (pos > 0 && !entry_le(new_heap[(pos - 1) / 2], new_heap[pos])) ==> heap_ordered_except_up(new_heap, pos),
      pos > 0 ==> (
        (2 * pos + 1 < new_heap.len() ==> entry_le(new_heap[(pos - 1) / 2], new_heap[2 * pos + 1]))
          && (2 * pos + 2 < new_heap.len() ==> entry_le(new_heap[(pos - 1) / 2], new_heap[2 * pos + 2]))
      ),
  {
    if pos == 0 || entry_le(new_heap[(pos - 1) / 2], new_heap[pos]) {
      assert forall|p: int| 1 <= p < new_heap.len() && (p - 1) / 2 != pos implies (
        entry_le(new_heap[(p - 1) / 2], #[trigger] new_heap[p])
      ) by {
        let par = (p - 1) / 2;
        if p != pos {
          assert(new_heap[par] == old_heap[par]);
          assert(new_heap[p] == old_heap[p]);
        }
      };
    }
    if pos > 0 {
      let gp = (pos - 1) / 2;
      if 2 * pos + 1 < new_heap.len() {
        assert(entry_le(old_heap[gp], old_heap[pos]));
        assert(entry_le(old_heap[pos], old_heap[2 * pos + 1]));
      }
      if 2 * pos + 2 < new_heap.len() {
        assert(entry_le(old_heap[gp], old_heap[pos]));
        assert(entry_le(old_heap[pos], old_heap[2 * pos + 2]));
      }
      if !entry_le(new_heap[gp], new_heap[pos]) {
        assert(entry_le(new_heap[pos], new_heap[gp]));
        assert forall|p: int| 1 <= p < new_heap.len() && p != pos implies (
          entry_le(new_heap[(p - 1) / 2], #[trigger] new_heap[p])
            && ((p - 1) / 2 == pos && pos > 0 ==> entry_le(new_heap[gp], new_heap[p]))
        ) by {
          let par = (p - 1) / 2;
          if par == pos {
            assert(entry_le(old_heap[gp], old_heap[pos]));
            assert(entry_le(old_heap[pos], old_heap[p]));
            assert(entry_le(new_heap[gp], new_heap[p]));
            assert(entry_le(new_heap[pos], new_heap[p]));
          } else {
            assert(new_heap[par] == old_heap[par]);
            assert(new_heap[p] == old_heap[p]);
          }
        };
      }
    }
  }

  proof fn lemma_heap_min(heap: Seq<HeapEntry>, p: int)
    requires
      heap_ordered(heap),
      0 <= p < heap.len(),
    ensures
      entry_le(heap[0], heap[p]),
    decreases p,
  {
    if p > 0 {
      let parent = (p - 1) / 2;
      lemma_heap_min(heap, parent);
      assert(entry_le(heap[parent], heap[p]));
    }
  }

  spec fn pending_no_stale_wf(
    pending_has_stale: bool,
    pending_index: usize,
    pending_fire: Seq<(TimerId, u64)>,
    slots: Seq<SlotMeta>,
  ) -> bool {
    !pending_has_stale ==> (
      forall|j: int| (pending_index as int) <= j < pending_fire.len() ==> {
        let pair = #[trigger] pending_fire[j];
        let idx = (pair.0 as u32) as int;
        0 <= idx < slots.len()
          && slots[idx].state == STATE_EXPIRED
          && slots[idx].id == pair.0
          && slots[idx].seq == pair.1
      }
    )
  }

  fn empty_timer_map() -> (r: Ghost<Map<TimerId, u64>>)
    ensures
      r@ == Map::<TimerId, u64>::empty(),
  {
    Ghost(Map::empty())
  }

  fn snapshot_heap(clock: &Clock) -> (r: Ghost<Seq<HeapEntry>>)
    ensures
      r@ == clock.heap@,
  {
    Ghost(clock.heap@)
  }
}

#[inline]
#[cfg_attr(verus_keep_ghost, verus_spec(ret =>
  ensures
    ret == entry_le(a, b),
))]
fn entry_le_exec(a: HeapEntry, b: HeapEntry) -> bool {
  a.deadline < b.deadline || (a.deadline == b.deadline && a.seq <= b.seq)
}

#[inline]
#[cfg_attr(verus_keep_ghost, verus_spec(ret =>
  ensures
    ret == (id as u32) as usize,
))]
const fn slot_index(id: TimerId) -> usize {
  (id as u32) as usize
}

#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct Clock {
  current_tick: u64,
  next_seq: u64,
  slots: AllocVec<SlotMeta>,
  heap: AllocVec<HeapEntry>,
  pending_fire: AllocVec<(TimerId, u64)>,
  pending_index: usize,
  expired_count: usize,
  pending_has_stale: bool,
  #[cfg(verus_keep_ghost)]
  model: Ghost<Map<TimerId, u64>>,
}

#[cfg(verus_keep_ghost)]
verus! {
impl View for Clock {
  type V = Map<TimerId, u64>;

  closed spec fn view(&self) -> Map<TimerId, u64> {
    self.model@
  }
}

impl Clock {
  pub closed spec fn wf(&self) -> bool {
    &&& self.pending_index <= self.pending_fire@.len()
    &&& self.expired_count as nat == count_expired(self.slots@)
    &&& slots_bijection(self.heap@, self.slots@)
    &&& heap_ordered(self.heap@)
    &&& pending_no_stale_wf(
      self.pending_has_stale,
      self.pending_index,
      self.pending_fire@,
      self.slots@,
    )
    &&& (forall|id: TimerId| #![trigger self.model@.dom().contains(id)] #![trigger self.contains_spec(id)] self.model@.dom().contains(id) <==> self.contains_spec(id))
    &&& (forall|id: TimerId| #![trigger self.model@.dom().contains(id)] #![trigger self.contains_spec(id)] self.model@.dom().contains(id) ==> self.model@[id] == self.slots@[(id as u32) as int].deadline)
  }

  pub closed spec fn current_tick_spec(&self) -> u64 {
    self.current_tick
  }

  pub closed spec fn contains_spec(&self, id: TimerId) -> bool {
    let idx = (id as u32) as int;
    0 <= idx < self.slots@.len()
      && self.slots@[idx].state != STATE_EMPTY
      && self.slots@[idx].id == id
  }

  pub closed spec fn is_active_spec(&self, id: TimerId) -> bool {
    let idx = (id as u32) as int;
    0 <= idx < self.slots@.len()
      && self.slots@[idx].state == STATE_ACTIVE
      && self.slots@[idx].id == id
  }

  pub closed spec fn is_undelivered_spec(&self, id: TimerId) -> bool {
    let idx = (id as u32) as int;
    0 <= idx < self.slots@.len()
      && self.slots@[idx].state == STATE_EXPIRED
      && self.slots@[idx].id == id
  }

  pub closed spec fn has_expired_spec(&self) -> bool {
    self.expired_count > 0
  }

  pub closed spec fn active_count_spec(&self) -> nat {
    self.heap@.len()
  }

  pub proof fn lemma_active_in_dom(&self)
    requires
      self.wf(),
    ensures
      forall|id: TimerId| #[trigger] self.is_active_spec(id) ==> self@.dom().contains(id),
      forall|id: TimerId| #[trigger] self.is_undelivered_spec(id) ==> self@.dom().contains(id),
      self.has_expired_spec() <==> exists|id: TimerId| #[trigger] self.is_undelivered_spec(id),
      (self.active_count_spec() > 0) <==> exists|id: TimerId| #[trigger] self.is_active_spec(id),
  {
    lemma_count_expired_pos_iff(self.slots@);
    if self.expired_count > 0 {
      let i = choose|i: int| #![auto] 0 <= i < self.slots@.len() && self.slots@[i].state == STATE_EXPIRED;
      let id = self.slots@[i].id;
      assert(self.is_undelivered_spec(id));
    }
    if exists|id: TimerId| #[trigger] self.is_undelivered_spec(id) {
      let id = choose|id: TimerId| #[trigger] self.is_undelivered_spec(id);
      let idx = (id as u32) as int;
      assert(self.slots@[idx].state == STATE_EXPIRED);
    }
    if self.heap@.len() > 0 {
      let id = self.heap@[0].id;
      assert(self.is_active_spec(id));
    }
    if exists|id: TimerId| #[trigger] self.is_active_spec(id) {
      let id = choose|id: TimerId| #[trigger] self.is_active_spec(id);
      let idx = (id as u32) as int;
      assert((self.slots@[idx].heap_pos as int) < self.heap@.len());
    }
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Clock {
  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    ensures
      match ret {
        Ok(clock) =>
          clock.wf()
            && clock.current_tick_spec() == 0
            && !clock.has_expired_spec()
            && clock@ =~= Map::empty(),
        Err(_) => true,
      },
  ))]
  pub fn with_capacity_in(
    capacity: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    let slots = AllocVec::try_with_capacity_in(capacity, alloc.clone())?;
    let heap = AllocVec::try_with_capacity_in(capacity, alloc.clone())?;
    let pending_fire = AllocVec::try_with_capacity_in(capacity, alloc)?;
    let clock = Self {
      current_tick: 0,
      next_seq: 0,
      slots,
      heap,
      pending_fire,
      pending_index: 0,
      expired_count: 0,
      pending_has_stale: false,
      #[cfg(verus_keep_ghost)]
      model: empty_timer_map(),
    };
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(count_expired(clock.slots@) == 0);
      assert(clock@ =~= Map::empty());
    }
    Ok(clock)
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    ensures
      ret == self.current_tick_spec(),
  ))]
  #[inline]
  pub const fn current_tick(&self) -> u64 {
    self.current_tick
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      self.wf(),
    ensures
      ret <==> (!self.has_expired_spec() && self.active_count_spec() == 0),
      ret <==> (self@ =~= Map::empty()),
  ))]
  #[inline]
  pub fn is_empty(&self) -> bool {
    let empty = self.heap.is_empty() && self.expired_count == 0;
    #[cfg(verus_keep_ghost)]
    proof! {
      self.lemma_active_in_dom();
      if empty {
        assert forall|id: TimerId| !self.contains_spec(id) by {
          if self.contains_spec(id) {
            let idx = (id as u32) as int;
            if self.slots@[idx].state == STATE_ACTIVE {
              assert(self.is_active_spec(id));
            } else {
              assert(self.is_undelivered_spec(id));
            }
          }
        };
        assert(self@ =~= Map::empty());
      } else if self@ =~= Map::empty() {
        if self.heap@.len() > 0 {
          let id = self.heap@[0].id;
          assert(self@.dom().contains(id));
        } else {
          let id = choose|id: TimerId| #[trigger] self.is_undelivered_spec(id);
          assert(self@.dom().contains(id));
        }
      }
    }
    empty
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      self.wf(),
    ensures
      ret == self.has_expired_spec(),
  ))]
  #[inline]
  pub const fn has_expired(&self) -> bool {
    self.expired_count > 0
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      self.wf(),
    ensures
      ret == self.contains_spec(id),
      ret == self@.dom().contains(id),
  ))]
  #[inline]
  pub fn contains(&self, id: TimerId) -> bool {
    let idx = slot_index(id);
    if idx >= self.slots.len() {
      return false;
    }
    let meta = *self.slots.at(idx);
    meta.state != STATE_EMPTY && meta.id == id
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      self.wf(),
    ensures
      ret.is_some() <==> exists|id: TimerId| #[trigger] self.is_active_spec(id),
      ret matches Some(d) ==> (
        exists|id: TimerId| #[trigger] self.is_active_spec(id) && self@[id] == d
      ),
      ret matches Some(d) ==> (
        forall|id: TimerId| #[trigger] self.is_active_spec(id) ==> d <= self@[id]
      ),
  ))]
  #[inline]
  pub(crate) fn earliest_active_deadline(&self) -> Option<u64> {
    if self.heap.is_empty() {
      #[cfg(verus_keep_ghost)]
      proof! {
        self.lemma_active_in_dom();
      }
      return None;
    }
    let root = *self.heap.at(0);
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(self.is_active_spec(root.id));
      assert(self.contains_spec(root.id));
      assert(self@.dom().contains(root.id));
      assert(self@[root.id] == root.deadline);
      assert forall|id: TimerId| #[trigger] self.is_active_spec(id) implies self@.dom().contains(id) && root.deadline <= self@[id] by {
        assert(self.contains_spec(id));
        let idx = (id as u32) as int;
        let p = self.slots@[idx].heap_pos as int;
        lemma_heap_min(self.heap@, p);
      };
    }
    Some(root.deadline)
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      self.wf(),
    ensures
      self.has_expired_spec() ==> (ret matches Some(dur) && super::dur_secs(dur) == 0 && super::dur_subsec_nanos(dur) == 0),
      !self.has_expired_spec() && self.active_count_spec() == 0 ==> ret.is_none(),
  ))]
  #[inline]
  pub fn next_deadline(&self) -> Option<Duration> {
    if self.has_expired() {
      return Some(Duration::from_millis(0));
    }
    let deadline = self.earliest_active_deadline()?;
    if deadline <= self.current_tick {
      Some(Duration::from_millis(0))
    } else {
      Some(ticks_duration(deadline - self.current_tick))
    }
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    ensures
      ret >= 1,
      super::dur_secs(duration) == 0 && super::dur_subsec_nanos(duration) == 0 ==> ret == 1,
  ))]
  #[allow(clippy::option_if_let_else)]
  #[inline]
  pub(crate) fn duration_to_ticks(duration: Duration) -> u64 {
    let secs = duration.as_secs();
    let subsec_nanos = duration.subsec_nanos();
    if secs == 0 && subsec_nanos == 0 {
      return 1;
    }
    let extra_ms: u64 = if subsec_nanos == 0 {
      0
    } else {
      u64::from(subsec_nanos - 1) / 1_000_000 + 1
    };
    let ms = match secs.checked_mul(1000) {
      Some(sec_ms) => sec_ms.saturating_add(extra_ms),
      None => u64::MAX,
    };
    if ms == 0 { 1 } else { ms }
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      a < old(self).heap@.len(),
      b < old(self).heap@.len(),
      slots_bijection(old(self).heap@, old(self).slots@),
      old(self).expired_count as nat == count_expired(old(self).slots@),
    ensures
      final(self).heap@.len() == old(self).heap@.len(),
      final(self).heap@ =~= old(self).heap@.update(a as int, old(self).heap@[b as int]).update(b as int, old(self).heap@[a as int]),
      final(self).slots@.len() == old(self).slots@.len(),
      slots_bijection(final(self).heap@, final(self).slots@),
      final(self).expired_count == old(self).expired_count,
      final(self).expired_count as nat == count_expired(final(self).slots@),
      final(self).current_tick == old(self).current_tick,
      final(self).next_seq == old(self).next_seq,
      final(self).pending_fire@ == old(self).pending_fire@,
      final(self).pending_index == old(self).pending_index,
      final(self).pending_has_stale == old(self).pending_has_stale,
      final(self).model@ == old(self).model@,
      forall|i: int| #![auto] 0 <= i < final(self).slots@.len() ==> (
        final(self).slots@[i].state == old(self).slots@[i].state
          && final(self).slots@[i].id == old(self).slots@[i].id
          && final(self).slots@[i].deadline == old(self).slots@[i].deadline
          && final(self).slots@[i].seq == old(self).slots@[i].seq
      ),
  ))]
  #[inline]
  fn swap_heap(&mut self, a: usize, b: usize) {
    if a == b {
      return;
    }
    let ea = *self.heap.at(a);
    let eb = *self.heap.at(b);
    let ia = slot_index(ea.id);
    let ib = slot_index(eb.id);
    self.heap.set(a, eb);
    self.heap.set(b, ea);
    let mut ma = *self.slots.at(ia);
    ma.heap_pos = b;
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_expired_update(self.slots@, ia as int, ma);
    }
    self.slots.set(ia, ma);
    let mut mb = *self.slots.at(ib);
    mb.heap_pos = a;
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_expired_update(self.slots@, ib as int, mb);
    }
    self.slots.set(ib, mb);
  }

  #[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(50))]
  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      start < old(self).heap@.len(),
      slots_bijection(old(self).heap@, old(self).slots@),
      heap_ordered_except_up(old(self).heap@, start as int),
      old(self).expired_count as nat == count_expired(old(self).slots@),
      old(self).pending_index <= old(self).pending_fire@.len(),
      pending_no_stale_wf(old(self).pending_has_stale, old(self).pending_index, old(self).pending_fire@, old(self).slots@),
      forall|id: TimerId| #![trigger old(self).model@.dom().contains(id)] #![trigger old(self).contains_spec(id)] old(self).model@.dom().contains(id) <==> old(self).contains_spec(id),
      forall|id: TimerId| #![trigger old(self).model@.dom().contains(id)] #![trigger old(self).contains_spec(id)] old(self).model@.dom().contains(id) ==> old(self).model@[id] == old(self).slots@[(id as u32) as int].deadline,
    ensures
      final(self).wf(),
      final(self).model@ == old(self).model@,
      final(self).heap@.len() == old(self).heap@.len(),
      final(self).slots@.len() == old(self).slots@.len(),
      final(self).current_tick == old(self).current_tick,
      final(self).next_seq == old(self).next_seq,
      final(self).expired_count == old(self).expired_count,
      forall|i: int| #![auto] 0 <= i < final(self).slots@.len() ==> (
        final(self).slots@[i].state == old(self).slots@[i].state
          && final(self).slots@[i].id == old(self).slots@[i].id
          && final(self).slots@[i].deadline == old(self).slots@[i].deadline
          && final(self).slots@[i].seq == old(self).slots@[i].seq
      ),
  ))]
  fn sift_up(&mut self, start: usize) {
    let mut pos = start;
    #[cfg_attr(verus_keep_ghost, verus_spec(
      invariant
        pos < self.heap@.len(),
        self.heap@.len() == old(self).heap@.len(),
        self.slots@.len() == old(self).slots@.len(),
        slots_bijection(self.heap@, self.slots@),
        heap_ordered_except_up(self.heap@, pos as int),
        self.expired_count == old(self).expired_count,
        self.expired_count as nat == count_expired(self.slots@),
        self.current_tick == old(self).current_tick,
        self.next_seq == old(self).next_seq,
        self.pending_fire@ == old(self).pending_fire@,
        self.pending_index == old(self).pending_index,
        self.pending_has_stale == old(self).pending_has_stale,
        self.pending_index <= self.pending_fire@.len(),
        pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.slots@),
        self.model@ == old(self).model@,
        forall|id: TimerId| #![trigger self.model@.dom().contains(id)] #![trigger self.contains_spec(id)] self.model@.dom().contains(id) <==> self.contains_spec(id),
        forall|id: TimerId| #![trigger self.model@.dom().contains(id)] #![trigger self.contains_spec(id)] self.model@.dom().contains(id) ==> self.model@[id] == self.slots@[(id as u32) as int].deadline,
        forall|i: int| #![auto] 0 <= i < self.slots@.len() ==> (
          self.slots@[i].state == old(self).slots@[i].state
            && self.slots@[i].id == old(self).slots@[i].id
            && self.slots@[i].deadline == old(self).slots@[i].deadline
            && self.slots@[i].seq == old(self).slots@[i].seq
        ),
      decreases pos,
    ))]
    while pos > 0 {
      let parent = (pos - 1) / 2;
      let cur_e = *self.heap.at(pos);
      let par_e = *self.heap.at(parent);
      if entry_le_exec(par_e, cur_e) {
        #[cfg(verus_keep_ghost)]
        proof! {
          assert forall|p: int| 1 <= p < self.heap@.len() implies entry_le(self.heap@[(p - 1) / 2], #[trigger] self.heap@[p]) by {
            if p == pos as int {
              assert(par_e == self.heap@[(p - 1) / 2]);
              assert(cur_e == self.heap@[p]);
            }
          };
        }
        return;
      }
      #[cfg(verus_keep_ghost)]
      let prev_heap = snapshot_heap(self);
      self.swap_heap(pos, parent);
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_sift_up_swap(prev_heap@, self.heap@, pos as int, parent as int);
      }
      pos = parent;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(pos == 0);
      assert forall|p: int| 1 <= p < self.heap@.len() implies entry_le(self.heap@[(p - 1) / 2], #[trigger] self.heap@[p]) by {};
    }
  }

  #[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(50))]
  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      start < old(self).heap@.len(),
      slots_bijection(old(self).heap@, old(self).slots@),
      heap_ordered_except_down(old(self).heap@, start as int),
      start > 0 ==> (
        (2 * start + 1 < old(self).heap@.len() ==> entry_le(old(self).heap@[(start - 1) / 2], old(self).heap@[2 * start + 1]))
          && (2 * start + 2 < old(self).heap@.len() ==> entry_le(old(self).heap@[(start - 1) / 2], old(self).heap@[2 * start + 2]))
      ),
      old(self).expired_count as nat == count_expired(old(self).slots@),
      old(self).pending_index <= old(self).pending_fire@.len(),
      pending_no_stale_wf(old(self).pending_has_stale, old(self).pending_index, old(self).pending_fire@, old(self).slots@),
      forall|id: TimerId| #![trigger old(self).model@.dom().contains(id)] #![trigger old(self).contains_spec(id)] old(self).model@.dom().contains(id) <==> old(self).contains_spec(id),
      forall|id: TimerId| #![trigger old(self).model@.dom().contains(id)] #![trigger old(self).contains_spec(id)] old(self).model@.dom().contains(id) ==> old(self).model@[id] == old(self).slots@[(id as u32) as int].deadline,
    ensures
      final(self).wf(),
      final(self).model@ == old(self).model@,
      final(self).heap@.len() == old(self).heap@.len(),
      final(self).slots@.len() == old(self).slots@.len(),
      final(self).current_tick == old(self).current_tick,
      final(self).next_seq == old(self).next_seq,
      final(self).expired_count == old(self).expired_count,
      forall|i: int| #![auto] 0 <= i < final(self).slots@.len() ==> (
        final(self).slots@[i].state == old(self).slots@[i].state
          && final(self).slots@[i].id == old(self).slots@[i].id
          && final(self).slots@[i].deadline == old(self).slots@[i].deadline
          && final(self).slots@[i].seq == old(self).slots@[i].seq
      ),
  ))]
  #[allow(clippy::too_many_lines)]
  fn sift_down(&mut self, start: usize) {
    let len = self.heap.len();
    let mut pos = start;
    #[cfg_attr(verus_keep_ghost, verus_spec(
      invariant
        pos < len,
        len == self.heap@.len(),
        self.heap@.len() == old(self).heap@.len(),
        self.slots@.len() == old(self).slots@.len(),
        slots_bijection(self.heap@, self.slots@),
        heap_ordered_except_down(self.heap@, pos as int),
        pos > 0 ==> (
          (2 * pos + 1 < len ==> entry_le(self.heap@[(pos - 1) / 2], self.heap@[2 * pos + 1]))
            && (2 * pos + 2 < len ==> entry_le(self.heap@[(pos - 1) / 2], self.heap@[2 * pos + 2]))
        ),
        self.expired_count == old(self).expired_count,
        self.expired_count as nat == count_expired(self.slots@),
        self.current_tick == old(self).current_tick,
        self.next_seq == old(self).next_seq,
        self.pending_fire@ == old(self).pending_fire@,
        self.pending_index == old(self).pending_index,
        self.pending_has_stale == old(self).pending_has_stale,
        self.pending_index <= self.pending_fire@.len(),
        pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.slots@),
        self.model@ == old(self).model@,
        forall|id: TimerId| #![trigger self.model@.dom().contains(id)] #![trigger self.contains_spec(id)] self.model@.dom().contains(id) <==> self.contains_spec(id),
        forall|id: TimerId| #![trigger self.model@.dom().contains(id)] #![trigger self.contains_spec(id)] self.model@.dom().contains(id) ==> self.model@[id] == self.slots@[(id as u32) as int].deadline,
        forall|i: int| #![auto] 0 <= i < self.slots@.len() ==> (
          self.slots@[i].state == old(self).slots@[i].state
            && self.slots@[i].id == old(self).slots@[i].id
            && self.slots@[i].deadline == old(self).slots@[i].deadline
            && self.slots@[i].seq == old(self).slots@[i].seq
        ),
      decreases len - pos,
    ))]
    while pos < len / 2 {
      let left = 2 * pos + 1;
      let right = left + 1;
      let best = if right < len
        && !entry_le_exec(*self.heap.at(left), *self.heap.at(right))
      {
        right
      } else {
        left
      };
      if entry_le_exec(*self.heap.at(pos), *self.heap.at(best)) {
        #[cfg(verus_keep_ghost)]
        proof! {
          assert forall|p: int| 1 <= p < self.heap@.len() implies entry_le(self.heap@[(p - 1) / 2], #[trigger] self.heap@[p]) by {
            if (p - 1) / 2 == pos as int {
              assert(p == left as int || p == right as int);
              assert(entry_le(self.heap@[best as int], self.heap@[p]));
            }
          };
        }
        return;
      }
      #[cfg(verus_keep_ghost)]
      let prev_heap = snapshot_heap(self);
      self.swap_heap(pos, best);
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_sift_down_swap(prev_heap@, self.heap@, pos as int, best as int);
      }
      pos = best;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(pos >= len / 2);
      assert forall|p: int| 1 <= p < self.heap@.len() implies entry_le(self.heap@[(p - 1) / 2], #[trigger] self.heap@[p]) by {
        assert((p - 1) / 2 != pos as int);
      };
    }
  }

  #[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(50))]
  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      old(self).wf(),
      pos < old(self).heap@.len(),
    ensures
      final(self).wf(),
      ret == old(self).heap@[pos as int],
      final(self)@ =~= old(self)@.remove(ret.id),
      final(self).heap@.len() == old(self).heap@.len() - 1,
      final(self).slots@.len() == old(self).slots@.len(),
      final(self).current_tick == old(self).current_tick,
      final(self).next_seq == old(self).next_seq,
      final(self).expired_count == old(self).expired_count,
      final(self).slots@[(ret.id as u32) as int].state == STATE_EMPTY,
      forall|i: int| #![auto] 0 <= i < final(self).slots@.len() && i != (ret.id as u32) as int ==> (
        final(self).slots@[i].state == old(self).slots@[i].state
          && final(self).slots@[i].id == old(self).slots@[i].id
          && final(self).slots@[i].deadline == old(self).slots@[i].deadline
          && final(self).slots@[i].seq == old(self).slots@[i].seq
      ),
  ))]
  #[allow(clippy::too_many_lines)]
  fn remove_heap_at(&mut self, pos: usize) -> HeapEntry {
    let last_idx = self.heap.len() - 1;
    let removed = *self.heap.at(pos);
    let rem_slot = slot_index(removed.id);
    #[cfg(verus_keep_ghost)]
    proof! {
      self.model = Ghost(self.model@.remove(removed.id));
    }
    if pos == last_idx {
      let _ = self.heap.pop();
      let empty = SlotMeta::empty();
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_count_expired_update(self.slots@, rem_slot as int, empty);
      }
      self.slots.set(rem_slot, empty);
      #[cfg(verus_keep_ghost)]
      proof! {
        assert forall|id: TimerId| #[trigger] self.model@.dom().contains(id) <==> self.contains_spec(id) by {
          if (id as u32) as int == rem_slot as int {
            if id != removed.id {
              assert(!old(self).contains_spec(id));
            }
          }
        };
      }
      return removed;
    }
    let moved = *self.heap.at(last_idx);
    let moved_slot = slot_index(moved.id);
    let _ = self.heap.pop();
    self.heap.set(pos, moved);
    let empty = SlotMeta::empty();
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_expired_update(self.slots@, rem_slot as int, empty);
    }
    self.slots.set(rem_slot, empty);
    let mut moved_meta = *self.slots.at(moved_slot);
    moved_meta.heap_pos = pos;
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_expired_update(self.slots@, moved_slot as int, moved_meta);
    }
    self.slots.set(moved_slot, moved_meta);
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(rem_slot != moved_slot) by {
        assert(old(self).slots@[rem_slot as int].heap_pos == pos);
        assert(old(self).slots@[moved_slot as int].heap_pos == last_idx);
      };
      lemma_remove_heap_bijection(
        old(self).heap@,
        old(self).slots@,
        self.heap@,
        self.slots@,
        pos as int,
        rem_slot as int,
        moved_slot as int,
      );
      assert forall|id: TimerId| #[trigger] self.model@.dom().contains(id) <==> self.contains_spec(id) by {
        if (id as u32) as int == rem_slot as int {
          if id != removed.id {
            assert(!old(self).contains_spec(id));
          }
        }
      };
      assert forall|id: TimerId| #[trigger] self.model@.dom().contains(id) implies self.model@[id] == self.slots@[(id as u32) as int].deadline by {};
      lemma_remove_heap_order(old(self).heap@, self.heap@, pos as int);
    }

    if pos > 0
      && !entry_le_exec(*self.heap.at((pos - 1) / 2), *self.heap.at(pos))
    {
      self.sift_up(pos);
    } else {
      self.sift_down(pos);
    }
    removed
  }

  #[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(50))]
  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      old(self).wf(),
      (id as u32) < u32::MAX - 1,
    ensures
      final(self).wf(),
      final(self).current_tick_spec() == old(self).current_tick_spec(),
      final(self).is_active_spec(id),
      final(self)@.dom().contains(id),
      final(self)@[id] == deadline_ticks,
      forall|other: TimerId| #[trigger] final(self)@.dom().contains(other) && other != id ==> (
        (other as u32) != (id as u32)
          && old(self)@.dom().contains(other)
          && final(self)@[other] == old(self)@[other]
      ),
      forall|other: TimerId| #[trigger] old(self)@.dom().contains(other) && (other as u32) != (id as u32) ==> (
        final(self)@.dom().contains(other)
          && final(self)@[other] == old(self)@[other]
          && final(self).is_active_spec(other) == old(self).is_active_spec(other)
          && final(self).is_undelivered_spec(other) == old(self).is_undelivered_spec(other)
      ),
  ))]
  #[allow(clippy::too_many_lines)]
  pub(crate) fn schedule_at(&mut self, id: TimerId, deadline_ticks: u64) {
    let idx = slot_index(id);
    if idx >= self.slots.len() {
      let new_len = idx + 1;
      #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
          self.wf(),
          self.slots@.len() >= old(self).slots@.len(),
          self.slots@.len() <= new_len,
          self.current_tick == old(self).current_tick,
          self.next_seq == old(self).next_seq,
          self.expired_count == old(self).expired_count,
          self.model@ == old(self).model@,
          forall|i: int| 0 <= i < old(self).slots@.len() ==> self.slots@[i] == old(self).slots@[i],
          forall|i: int| old(self).slots@.len() <= i < self.slots@.len() ==> (#[trigger] self.slots@[i]).state == STATE_EMPTY,
        decreases new_len - self.slots@.len(),
      ))]
      while self.slots.len() < new_len {
        let empty = SlotMeta::empty();
        #[cfg(verus_keep_ghost)]
        proof! {
          lemma_count_expired_push(self.slots@, empty);
        }
        self.slots.push(empty);
        #[cfg(verus_keep_ghost)]
        proof! {
          assert forall|id: TimerId| #[trigger] self.model@.dom().contains(id) <==> self.contains_spec(id) by {};
        }
      }
    }

    let existing = *self.slots.at(idx);
    if existing.state == STATE_ACTIVE {
      let _ = self.remove_heap_at(existing.heap_pos);
    } else if existing.state == STATE_EXPIRED {
      let empty = SlotMeta::empty();
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_count_expired_update(self.slots@, idx as int, empty);
        assert(self.expired_count >= 1);
        self.model = Ghost(self.model@.remove(existing.id));
      }
      self.slots.set(idx, empty);
      self.expired_count -= 1;
      self.pending_has_stale = true;
      #[cfg(verus_keep_ghost)]
      proof! {
        assert forall|tid: TimerId| #[trigger] self.model@.dom().contains(tid) <==> self.contains_spec(tid) by {};
      }
    }

    let seq = self.next_seq;
    self.next_seq = self.next_seq.wrapping_add(1);
    let pos = self.heap.len();
    let entry = HeapEntry { deadline: deadline_ticks, seq, id };
    let meta = SlotMeta {
      id,
      deadline: deadline_ticks,
      seq,
      state: STATE_ACTIVE,
      heap_pos: pos,
    };
    self.heap.push(entry);
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_expired_update(self.slots@, idx as int, meta);
      self.model = Ghost(self.model@.insert(id, deadline_ticks));
    }
    self.slots.set(idx, meta);
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|tid: TimerId| #[trigger] self.model@.dom().contains(tid) <==> self.contains_spec(tid) by {};
      assert forall|tid: TimerId| #[trigger] self.model@.dom().contains(tid) implies self.model@[tid] == self.slots@[(tid as u32) as int].deadline by {};
    }
    self.sift_up(pos);
  }

  #[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(50))]
  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      old(self).wf(),
      (id as u32) < u32::MAX - 1,
    ensures
      final(self).wf(),
      final(self).current_tick_spec() == old(self).current_tick_spec(),
      final(self).is_active_spec(id),
      final(self)@.dom().contains(id),
  ))]
  pub fn schedule(&mut self, id: TimerId, duration: Duration) {
    let ticks = Self::duration_to_ticks(duration);
    let deadline = self.current_tick.saturating_add(ticks);
    self.schedule_at(id, deadline);
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      old(self).wf(),
    ensures
      final(self).wf(),
      final(self).current_tick_spec() == old(self).current_tick_spec(),
      ret == old(self)@.dom().contains(id),
      final(self)@ =~= old(self)@.remove(id),
      !final(self).is_undelivered_spec(id),
      !final(self).is_active_spec(id),
      forall|other: TimerId| #[trigger] old(self).is_undelivered_spec(other) && other != id
        ==> final(self).is_undelivered_spec(other),
      forall|other: TimerId| #[trigger] final(self).is_undelivered_spec(other)
        ==> other != id && old(self).is_undelivered_spec(other),
  ))]
  pub fn remove(&mut self, id: TimerId) -> bool {
    let idx = slot_index(id);
    if idx >= self.slots.len() {
      return false;
    }
    let meta = *self.slots.at(idx);
    if meta.state == STATE_EMPTY || meta.id != id {
      return false;
    }
    if meta.state == STATE_ACTIVE {
      let _ = self.remove_heap_at(meta.heap_pos);
    } else {
      let empty = SlotMeta::empty();
      #[cfg(verus_keep_ghost)]
      proof! {
        assert(meta.state == STATE_EXPIRED);
        lemma_count_expired_update(self.slots@, idx as int, empty);
        assert(self.expired_count >= 1);
        self.model = Ghost(self.model@.remove(id));
      }
      self.slots.set(idx, empty);
      self.expired_count -= 1;
      self.pending_has_stale = true;
      #[cfg(verus_keep_ghost)]
      proof! {
        assert forall|tid: TimerId| #[trigger] self.model@.dom().contains(tid) <==> self.contains_spec(tid) by {};
      }
    }
    true
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      old(self).wf(),
      old(self).heap@.len() > 0,
    ensures
      final(self).wf(),
      final(self).current_tick == old(self).current_tick,
      final(self)@ =~= old(self)@,
      final(self).heap@.len() == old(self).heap@.len() - 1,
      forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id) ==> final(self).is_undelivered_spec(id),
      forall|id: TimerId| #[trigger] final(self).is_undelivered_spec(id) ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
      forall|id: TimerId| #[trigger] final(self).is_active_spec(id) ==> old(self).is_active_spec(id),
      forall|id: TimerId| #[trigger] old(self).is_active_spec(id) ==> final(self).is_active_spec(id) || final(self).is_undelivered_spec(id),
  ))]
  fn expire_root(&mut self) {
    #[cfg(verus_keep_ghost)]
    proof! {
      let root_id = self.heap@[0].id;
      assert(self.is_active_spec(root_id));
      assert(self.contains_spec(root_id));
    }
    let entry = self.remove_heap_at(0);
    let idx = slot_index(entry.id);
    let expired = SlotMeta {
      id: entry.id,
      deadline: entry.deadline,
      seq: entry.seq,
      state: STATE_EXPIRED,
      heap_pos: 0,
    };
    let _slots_len = self.slots.len();
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(self.slots@[idx as int].state == STATE_EMPTY);
      lemma_count_expired_update(self.slots@, idx as int, expired);
      lemma_count_expired_le_len(self.slots@.update(idx as int, expired));
      assert(self.expired_count < usize::MAX);
      self.model = Ghost(self.model@.insert(entry.id, entry.deadline));
    }
    self.slots.set(idx, expired);
    self.expired_count += 1;
    self.pending_fire.push((entry.id, entry.seq));
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|tid: TimerId| #[trigger] self.model@.dom().contains(tid) <==> self.contains_spec(tid) by {};
      assert forall|tid: TimerId| #[trigger] self.model@.dom().contains(tid) implies self.model@[tid] == self.slots@[(tid as u32) as int].deadline by {};
    }
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      old(self).wf(),
    ensures
      final(self).wf(),
      final(self)@ =~= old(self)@,
      final(self).current_tick_spec() == (if now_ticks > old(self).current_tick_spec() { now_ticks } else { old(self).current_tick_spec() }),
      forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id) ==> final(self).is_undelivered_spec(id),
      forall|id: TimerId| #[trigger] final(self).is_undelivered_spec(id) ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
      forall|id: TimerId| #[trigger] old(self).is_active_spec(id) && old(self)@[id] <= final(self).current_tick_spec()
        ==> final(self).is_undelivered_spec(id),
  ))]
  pub fn advance_to(&mut self, now_ticks: u64) {
    if now_ticks > self.current_tick {
      self.current_tick = now_ticks;
    }
    let cur = self.current_tick;
    #[cfg_attr(verus_keep_ghost, verus_spec(
      invariant
        self.wf(),
        self.current_tick == cur,
        self@ =~= old(self)@,
        forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id) ==> self.is_undelivered_spec(id),
        forall|id: TimerId| #[trigger] self.is_undelivered_spec(id) ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] self.is_active_spec(id) ==> old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_spec(id) ==> self.is_active_spec(id) || self.is_undelivered_spec(id),
      decreases self.heap@.len(),
    ))]
    while !self.heap.is_empty() && self.heap.at(0).deadline <= cur {
      self.expire_root();
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|id: TimerId| #[trigger] old(self).is_active_spec(id) && old(self)@[id] <= cur
        implies self.is_undelivered_spec(id)
      by {
        if self.is_active_spec(id) {
          assert(self.contains_spec(id));
          let idx = (id as u32) as int;
          let p = self.slots@[idx].heap_pos as int;
          lemma_heap_min(self.heap@, p);
          assert(self.heap@[0].deadline <= self.heap@[p].deadline);
        }
      };
    }
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(
    requires
      old(self).wf(),
    ensures
      final(self).wf(),
      final(self)@ =~= old(self)@,
      final(self).current_tick_spec() == old(self).current_tick_spec().saturating_add(ticks),
  ))]
  pub fn advance_by(&mut self, ticks: u64) {
    let target = self.current_tick.saturating_add(ticks);
    self.advance_to(target);
  }

  #[cfg_attr(verus_keep_ghost, verus_spec(ret =>
    requires
      old(self).wf(),
    ensures
      final(self).wf(),
      final(self).current_tick_spec() == old(self).current_tick_spec(),
      ret matches Some(id) ==> old(self).is_undelivered_spec(id) && final(self)@ =~= old(self)@.remove(id),
      ret.is_none() ==> final(self)@ =~= old(self)@,
  ))]
  pub(crate) fn pop_expired(&mut self) -> Option<TimerId> {
    #[cfg_attr(verus_keep_ghost, verus_spec(
      invariant
        self.wf(),
        self.current_tick == old(self).current_tick,
        self.slots@ == old(self).slots@,
        self.heap@ == old(self).heap@,
        self.model@ == old(self).model@,
        self@ =~= old(self)@,
        forall|id: TimerId| #[trigger] self.is_undelivered_spec(id) == old(self).is_undelivered_spec(id),
      decreases self.pending_fire@.len() - self.pending_index,
    ))]
    while self.pending_index < self.pending_fire.len() {
      let (id, seq) = *self.pending_fire.at(self.pending_index);
      self.pending_index += 1;
      let idx = slot_index(id);
      if idx < self.slots.len() {
        let meta = *self.slots.at(idx);
        if meta.state == STATE_EXPIRED && meta.id == id && meta.seq == seq {
          let empty = SlotMeta::empty();
          #[cfg(verus_keep_ghost)]
          proof! {
            lemma_count_expired_update(self.slots@, idx as int, empty);
            assert(self.expired_count >= 1);
            self.model = Ghost(self.model@.remove(id));
          }
          self.slots.set(idx, empty);
          self.expired_count -= 1;
          if self.pending_index == self.pending_fire.len() {
            self.pending_fire.clear();
            self.pending_index = 0;
            self.pending_has_stale = false;
          } else {
            self.pending_has_stale = true;
          }
          #[cfg(verus_keep_ghost)]
          proof! {
            assert forall|tid: TimerId| #[trigger] self.model@.dom().contains(tid) <==> self.contains_spec(tid) by {};
          }
          return Some(id);
        }
      }
    }
    self.pending_fire.clear();
    self.pending_index = 0;
    self.pending_has_stale = false;
    None
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Clock {
  #[cfg(test)]
  pub fn new() -> Self {
    Self::with_capacity(64)
  }

  #[cfg(test)]
  pub fn with_capacity(capacity: usize) -> Self {
    match Self::with_capacity_in(capacity, crate::alloc::test_alloc()) {
      Ok(clock) => clock,
      Err(err) => panic!("clock allocation failed: {err:?}"),
    }
  }

  pub fn poll_expired(&mut self) -> impl Iterator<Item = TimerId> + '_ {
    ExpiredIterator { clock: self }
  }

  pub(crate) fn drain_expired_into(
    &mut self,
    out: &mut alloc_crate::vec::Vec<TimerId, AllocHandle>,
  ) {
    if !self.pending_has_stale {
      while self.pending_index < self.pending_fire.len() {
        let (id, _) = *self.pending_fire.at(self.pending_index);
        self.pending_index += 1;
        let idx = slot_index(id);
        self.slots.set(idx, SlotMeta::empty());
        self.expired_count -= 1;
        out.push(id);
      }
      self.pending_fire.clear();
      self.pending_index = 0;
      return;
    }
    while let Some(id) = self.pop_expired() {
      out.push(id);
    }
  }
}

#[cfg(test)]
impl Default for Clock {
  fn default() -> Self {
    Self::new()
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
struct ExpiredIterator<'a> {
  clock: &'a mut Clock,
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Iterator for ExpiredIterator<'_> {
  type Item = TimerId;

  #[inline]
  fn next(&mut self) -> Option<Self::Item> {
    if !self.clock.pending_has_stale {
      if self.clock.pending_index < self.clock.pending_fire.len() {
        let (id, _) = *self.clock.pending_fire.at(self.clock.pending_index);
        self.clock.pending_index += 1;
        let idx = slot_index(id);
        self.clock.slots.set(idx, SlotMeta::empty());
        self.clock.expired_count -= 1;
        if self.clock.pending_index == self.clock.pending_fire.len() {
          self.clock.pending_fire.clear();
          self.clock.pending_index = 0;
        }
        return Some(id);
      }
      return None;
    }
    self.clock.pop_expired()
  }

  fn fold<B, F>(self, mut init: B, mut f: F) -> B
  where
    F: FnMut(B, Self::Item) -> B,
  {
    if self.clock.pending_has_stale {
      while let Some(id) = self.clock.pop_expired() {
        init = f(init, id);
      }
      return init;
    }
    while self.clock.pending_index < self.clock.pending_fire.len() {
      let (id, _) = *self.clock.pending_fire.at(self.clock.pending_index);
      self.clock.pending_index += 1;
      let idx = slot_index(id);
      self.clock.slots.set(idx, SlotMeta::empty());
      self.clock.expired_count -= 1;
      init = f(init, id);
    }
    self.clock.pending_fire.clear();
    self.clock.pending_index = 0;
    init
  }
}

#[cfg(test)]
mod tests {
  use alloc_crate::vec::Vec;
  use core::time::Duration;
  use proptest::prelude::*;
  use std::collections::HashMap;

  use crate::time::{Clock, TimerId};

  fn collect_expired(clock: &mut Clock) -> Vec<TimerId> {
    clock.poll_expired().collect()
  }

  #[test]
  fn schedule_order_remove_reschedule_and_saturation() {
    let mut clock = Clock::new();
    assert_eq!(clock.next_deadline(), None);
    clock.schedule(3, Duration::from_millis(30));
    clock.schedule(1, Duration::from_millis(10));
    clock.schedule(2, Duration::from_millis(20));
    assert_eq!(clock.next_deadline(), Some(Duration::from_millis(10)));
    clock.advance_by(30);
    assert_eq!(collect_expired(&mut clock), [1, 2, 3]);
    assert_eq!(clock.next_deadline(), None);

    clock.schedule(1, Duration::from_millis(5));
    clock.schedule(1, Duration::from_millis(20));
    clock.advance_by(5);
    assert!(collect_expired(&mut clock).is_empty());
    clock.advance_by(15);
    assert_eq!(collect_expired(&mut clock), [1]);

    clock.schedule(1, Duration::from_millis(1));
    clock.advance_by(1);
    assert!(clock.remove(1));
    assert!(collect_expired(&mut clock).is_empty());

    clock.schedule(10, Duration::from_millis(5));
    clock.schedule(11, Duration::from_millis(5));
    clock.schedule(12, Duration::from_millis(5));
    clock.advance_by(5);
    assert_eq!(collect_expired(&mut clock), [10, 11, 12]);

    assert_eq!(Clock::duration_to_ticks(Duration::ZERO), 1);
    assert_eq!(Clock::duration_to_ticks(Duration::from_nanos(1)), 1);
    assert_eq!(Clock::duration_to_ticks(Duration::from_nanos(1_000_001)), 2);
    assert_eq!(Clock::duration_to_ticks(Duration::MAX), u64::MAX);

    let mut sat = Clock::new();
    sat.advance_to(u64::MAX - 5);
    sat.schedule(1, Duration::MAX);
    assert!(sat.contains(1));
  }

  #[derive(Clone, Debug)]
  enum Op {
    Schedule { slot: u32, gen_id: u32, delay: u64 },
    Remove { slot: u32, gen_id: u32 },
    Advance(u64),
    Poll(Option<usize>),
  }

  fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
      (0u32..16, 0u32..3, 1u64..100_000).prop_map(|(slot, gen_id, delay)| {
        Op::Schedule { slot, gen_id, delay }
      }),
      (0u32..16, 0u32..3)
        .prop_map(|(slot, gen_id)| Op::Remove { slot, gen_id }),
      (0u64..50_000).prop_map(Op::Advance),
      prop_oneof![Just(None), (1usize..8).prop_map(Some)].prop_map(Op::Poll),
    ]
  }

  fn make_id(slot: u32, gen_id: u32) -> TimerId {
    (u64::from(gen_id) << 32) | u64::from(slot)
  }

  proptest! {
    #[test]
    fn clock_matches_model(ops in proptest::collection::vec(op_strategy(), 0..200)) {
      let mut clock = Clock::with_capacity(4);
      let mut now = 0u64;
      let mut model: HashMap<u32, (TimerId, u64)> = HashMap::new();

      for op in ops {
        match op {
          Op::Schedule { slot, gen_id, delay } => {
            let id = make_id(slot, gen_id);
            let deadline = now.saturating_add(delay);
            clock.schedule_at(id, deadline);
            model.insert(slot, (id, deadline));
          }
          Op::Remove { slot, gen_id } => {
            let id = make_id(slot, gen_id);
            let removed = clock.remove(id);
            let expected = match model.get(&slot) {
              Some(&(cur_id, _)) if cur_id == id => {
                model.remove(&slot);
                true
              }
              _ => false,
            };
            prop_assert_eq!(removed, expected);
          }
          Op::Advance(delta) => {
            now = now.saturating_add(delta);
            clock.advance_by(delta);
          }
          Op::Poll(limit) => {
            let got: Vec<TimerId> = match limit {
              Some(n) => clock.poll_expired().take(n).collect(),
              None => clock.poll_expired().collect(),
            };
            let mut prev_deadline = 0u64;
            for id in got {
              let slot = id as u32;
              let Some(&(cur_id, deadline)) = model.get(&slot) else {
                prop_assert!(false, "fired unknown timer {id}");
                unreachable!();
              };
              prop_assert_eq!(cur_id, id);
              prop_assert!(deadline <= now, "fired early");
              prop_assert!(deadline >= prev_deadline, "out of deadline order");
              prev_deadline = deadline;
              model.remove(&slot);
            }
            if limit.is_none() {
              for &(_, deadline) in model.values() {
                prop_assert!(deadline > now, "missed expired timer");
              }
            }
          }
        }
        prop_assert_eq!(clock.is_empty(), model.is_empty());
        let expected_expired = model.values().any(|&(_, d)| d <= now);
        prop_assert_eq!(clock.has_expired(), expected_expired);
        let expected_earliest = model.values().filter(|&&(_, d)| d > now).map(|&(_, d)| d).min();
        prop_assert_eq!(clock.earliest_active_deadline(), expected_earliest);
      }
    }
  }
}
