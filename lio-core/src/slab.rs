//! Generic slab allocator with bump allocation and slot reuse.
//!
//! Provides O(1) allocation and deallocation with:
//! - Bump allocation for fresh slots (cache-friendly sequential access)
//! - Free list for slot reuse (no malloc/free after warmup)
//! - Generational indices for ABA protection
//!
//! A slot whose generation would wrap is retired for good and replaced by a
//! fresh one, so stale keys never resolve and the capacity stays the same.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::AllocHandle;
#[cfg(test)]
use crate::alloc::oom;
use crate::slab_state::{
  ReleaseAction, RemoveAction, SlotMeta, SlotStatus as Status, pack_key,
  transition_allocate, transition_release, transition_remove, unpack_key,
};
use crate::verus_vec::{AllocBox, AllocVec};
use core::alloc::AllocError;
#[cfg(test)]
use core::alloc::Layout;

// A key packs its slot and its generation into the 64 bits of a kernel's
// `user_data`, with nothing to spare.
const _: () = assert!(size_of::<SlabKey>() == size_of::<u64>());

/// A generational index into a slab.
///
/// Combines a slot index with a generation counter to detect stale references.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SlabKey {
  slot: u32,
  generation: u32,
}

#[cfg(verus_keep_ghost)]
verus! {
  impl SlabKey {
    pub closed spec fn slot_spec(self) -> u32 {
      self.slot
    }

    pub closed spec fn generation_spec(self) -> u32 {
      self.generation
    }
  }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl SlabKey {
  /// Pack into a u64 for storage in kernel `user_data` fields.
  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        (res as u32) == self.slot_spec(),
        ((res >> 32) as u32) == self.generation_spec(),
        res == (((self.generation_spec() as u64) << 32) | (self.slot_spec() as u64)),
    )
  )]
  pub fn as_u64(self) -> u64 {
    let res = pack_key(self.slot, self.generation);
    #[cfg(verus_keep_ghost)]
    proof! {
      let s = self.slot;
      let g = self.generation;
      assert(
        (((res as u32) == s) && (((res >> 32) as u32) == g))
          ==> res == (((g as u64) << 32) | (s as u64))
      ) by (bit_vector);
    }
    res
  }

  /// Unpack from a u64.
  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.slot_spec() == (packed as u32),
        res.generation_spec() == ((packed >> 32) as u32),
    )
  )]
  pub fn from_u64(packed: u64) -> Self {
    let (slot, generation) = unpack_key(packed);
    let key = Self { slot, generation };
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(
        ((((packed >> 32) as u32 as u64) << 32) | ((packed as u32) as u64)) == packed
      ) by (bit_vector);
    }
    assert_eq!(key.as_u64(), packed, "a key unpacks to what was packed");
    key
  }

  /// Returns the slot index.
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.slot_spec(),
    )
  )]
  #[inline]
  pub fn slot(self) -> u32 {
    self.slot
  }

  /// Returns the generation.
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.generation_spec(),
    )
  )]
  #[inline]
  pub fn generation(self) -> u32 {
    self.generation
  }
}

#[derive(Copy, Clone)]
struct SlotHeader {
  generation: u32,
  next_free: u32,
  status: Status,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl SlotHeader {
  const FREE: Self =
    Self { generation: 0, next_free: u32::MAX, status: Status::Free };

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == (self.status == Status::Occupied),
    )
  )]
  #[inline]
  fn occupied(self) -> bool {
    matches!(self.status, Status::Occupied)
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
#[cfg_attr(verus_keep_ghost, verifier::reject_recursive_types(T))]
struct SlotInitFn<T>(fn(&AllocHandle) -> Result<T, AllocError>);

impl<T> SlotInitFn<T> {
  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[inline]
  fn call(&self, alloc: &AllocHandle) -> Result<T, AllocError> {
    (self.0)(alloc)
  }
}

/// Generic generational slot pool with stable per-slot state.
#[cfg_attr(verus_keep_ghost, verifier::reject_recursive_types(T))]
pub struct SlotPool<T> {
  headers: AllocVec<SlotHeader>,
  states: AllocVec<T>,
  /// States replacing spent ones, at the indices after `states`. Boxed: this
  /// grows, and a state must not move while in use.
  spares: AllocVec<AllocBox<T>>,
  /// Allocator backing slots and spares.
  alloc: AllocHandle,
  /// Makes the state of a slot.
  init_slot: SlotInitFn<T>,
  /// Head of the intrusive free list, or `u32::MAX` when empty.
  free_head: u32,
  free_list_len: u32,
  /// Next slot to bump-allocate
  next_slot: u32,
  /// Maximum capacity
  capacity: u32,
  /// Number of retired slots
  retired: u32,
  #[cfg(verus_keep_ghost)]
  free_list: Ghost<Seq<u32>>,
  #[cfg(verus_keep_ghost)]
  model: Ghost<Map<SlabKey, T>>,
}

#[cfg(verus_keep_ghost)]
verus! {
fn empty_ghost_seq() -> (r: Ghost<Seq<u32>>)
  ensures
    r@ == Seq::<u32>::empty(),
{
  Ghost(Seq::empty())
}

fn empty_ghost_map<T>() -> (r: Ghost<Map<SlabKey, T>>)
  ensures
    r@ == Map::<SlabKey, T>::empty(),
{
  Ghost(Map::empty())
}

spec fn is_retired_status(s: Status) -> bool {
  matches!(s, Status::Retired | Status::Exhausted)
}

spec fn count_retired(headers: Seq<SlotHeader>, n: int) -> nat
  decreases n,
{
  if n <= 0 {
    0
  } else {
    count_retired(headers, n - 1)
      + if is_retired_status(headers[n - 1].status) { 1nat } else { 0nat }
  }
}

proof fn lemma_count_retired_all_free(headers: Seq<SlotHeader>, n: int)
  requires
    0 <= n <= headers.len(),
    forall|i: int| #![auto] 0 <= i < n ==> headers[i].status == Status::Free,
  ensures
    count_retired(headers, n) == 0,
  decreases n,
{
  if n > 0 {
    lemma_count_retired_all_free(headers, n - 1);
  }
}

proof fn lemma_count_retired_push_free(headers: Seq<SlotHeader>, h: SlotHeader)
  requires
    h.status == Status::Free,
  ensures
    count_retired(headers.push(h), headers.len() as int + 1)
      == count_retired(headers, headers.len() as int),
{
  lemma_count_retired_prefix(headers, headers.push(h), headers.len() as int);
}

proof fn lemma_count_retired_prefix(a: Seq<SlotHeader>, b: Seq<SlotHeader>, n: int)
  requires
    0 <= n <= a.len(),
    n <= b.len(),
    forall|i: int| #![auto] 0 <= i < n ==> a[i] == b[i],
  ensures
    count_retired(a, n) == count_retired(b, n),
  decreases n,
{
  if n > 0 {
    lemma_count_retired_prefix(a, b, n - 1);
  }
}

proof fn lemma_count_retired_update(headers: Seq<SlotHeader>, n: int, idx: int, val: SlotHeader)
  requires
    0 <= n <= headers.len(),
    0 <= idx < headers.len(),
  ensures
    idx >= n ==> count_retired(headers.update(idx, val), n) == count_retired(headers, n),
    idx < n ==> count_retired(headers.update(idx, val), n)
      + (if is_retired_status(headers[idx].status) { 1nat } else { 0nat })
      == count_retired(headers, n)
        + (if is_retired_status(val.status) { 1nat } else { 0nat }),
  decreases n,
{
  if n > 0 {
    lemma_count_retired_update(headers, n - 1, idx, val);
  }
}

spec fn count_occupied_status(headers: Seq<SlotHeader>, n: int) -> nat
  decreases n,
{
  if n <= 0 {
    0
  } else {
    count_occupied_status(headers, n - 1)
      + if headers[n - 1].status == Status::Occupied { 1nat } else { 0nat }
  }
}

spec fn count_free_status(headers: Seq<SlotHeader>, n: int) -> nat
  decreases n,
{
  if n <= 0 {
    0
  } else {
    count_free_status(headers, n - 1)
      + if headers[n - 1].status == Status::Free { 1nat } else { 0nat }
  }
}

spec fn count_spent_status(headers: Seq<SlotHeader>, n: int) -> nat
  decreases n,
{
  if n <= 0 {
    0
  } else {
    count_spent_status(headers, n - 1)
      + if headers[n - 1].status == Status::Spent { 1nat } else { 0nat }
  }
}

proof fn lemma_status_counts_partition(headers: Seq<SlotHeader>, n: int)
  requires
    0 <= n <= headers.len(),
  ensures
    count_occupied_status(headers, n)
      + count_retired(headers, n)
      + count_free_status(headers, n)
      + count_spent_status(headers, n) == n as nat,
  decreases n,
{
  if n > 0 {
    lemma_status_counts_partition(headers, n - 1);
  }
}

spec fn status_index_set(headers: Seq<SlotHeader>, n: int, target: Status) -> Set<int>
  decreases n,
{
  if n <= 0 {
    Set::empty()
  } else {
    let prev = status_index_set(headers, n - 1, target);
    if headers[n - 1].status == target {
      prev.insert(n - 1)
    } else {
      prev
    }
  }
}

proof fn lemma_status_index_set_spec(headers: Seq<SlotHeader>, n: int, target: Status)
  requires
    0 <= n <= headers.len(),
  ensures
    forall|i: int| #![auto] status_index_set(headers, n, target).contains(i)
      <==> (0 <= i < n && headers[i].status == target),
    target == Status::Occupied ==> status_index_set(headers, n, target).len() == count_occupied_status(headers, n),
    target == Status::Free ==> status_index_set(headers, n, target).len() == count_free_status(headers, n),
  decreases n,
{
  if n > 0 {
    lemma_status_index_set_spec(headers, n - 1, target);
    let prev = status_index_set(headers, n - 1, target);
    assert(!prev.contains(n - 1));
    assert forall|i: int| #![auto]
      status_index_set(headers, n, target).contains(i)
        <==> (0 <= i < n && headers[i].status == target)
    by {
      if i < n - 1 {
        assert(prev.contains(i) <==> (0 <= i < n - 1 && headers[i].status == target));
      }
    };
  }
}

spec fn int_range_set(lo: int, hi: int) -> Set<int>
  decreases if hi > lo { hi - lo } else { 0 },
{
  if hi <= lo {
    Set::empty()
  } else {
    int_range_set(lo, hi - 1).insert(hi - 1)
  }
}

proof fn lemma_int_range_set(lo: int, hi: int)
  requires
    lo <= hi,
  ensures
    int_range_set(lo, hi).len() == (hi - lo) as nat,
    forall|i: int| int_range_set(lo, hi).contains(i) <==> (lo <= i < hi),
  decreases hi - lo,
{
  if hi > lo {
    lemma_int_range_set(lo, hi - 1);
  }
}

proof fn lemma_seq_u32_no_dup_int_set_len(s: Seq<u32>)
  requires
    s.no_duplicates(),
  ensures
    s.map_values(|x: u32| x as int).to_set().len() == s.len(),
  decreases s.len(),
{
  let ints = s.map_values(|x: u32| x as int);
  if s.len() > 0 {
    let pref = s.drop_last();
    lemma_seq_u32_no_dup_int_set_len(pref);
    let pref_ints = pref.map_values(|x: u32| x as int);
    let last = s.last() as int;
    assert(ints.to_set() =~= pref_ints.to_set().insert(last)) by {
      assert forall|v: int| #![auto] ints.to_set().contains(v) <==> pref_ints.to_set().insert(last).contains(v) by {
        if ints.to_set().contains(v) {
          let i = choose|i: int| 0 <= i < ints.len() && ints[i] == v;
          if i < pref.len() {
            assert(pref_ints[i] == v);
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

proof fn lemma_bijection_card<A, B>(s: Set<A>, t: Set<B>, f: spec_fn(A) -> B, g: spec_fn(B) -> A)
  requires
    forall|a: A| #[trigger] s.contains(a) ==> t.contains(f(a)) && g(f(a)) == a,
    forall|b: B| #[trigger] t.contains(b) ==> s.contains(g(b)) && f(g(b)) == b,
  ensures
    s.len() == t.len(),
  decreases s.len(),
{
  if s.len() == 0 {
    assert(t =~= Set::empty()) by {
      assert forall|b: B| !t.contains(b) by {
        if t.contains(b) {
          assert(s.contains(g(b)));
        }
      };
    };
  } else {
    let a0 = s.choose();
    let b0 = f(a0);
    let s1 = s.remove(a0);
    let t1 = t.remove(b0);
    assert forall|a: A| #[trigger] s1.contains(a) implies t1.contains(f(a)) && g(f(a)) == a by {
      assert(s.contains(a));
      if f(a) == b0 {
        assert(a == g(f(a)));
        assert(a == g(b0));
      }
    };
    assert forall|b: B| #[trigger] t1.contains(b) implies s1.contains(g(b)) && f(g(b)) == b by {
      assert(t.contains(b));
      if g(b) == a0 {
        assert(b == f(g(b)));
        assert(b == f(a0));
      }
    };
    lemma_bijection_card(s1, t1, f, g);
  }
}

proof fn lemma_count_retired_le(headers: Seq<SlotHeader>, n: int)
  requires
    0 <= n <= headers.len(),
  ensures
    count_retired(headers, n) <= n as nat,
  decreases n,
{
  if n > 0 {
    lemma_count_retired_le(headers, n - 1);
  }
}

proof fn lemma_count_retired_pos(headers: Seq<SlotHeader>, n: int, idx: int)
  requires
    0 <= idx < n,
    n <= headers.len(),
    is_retired_status(headers[idx].status),
  ensures
    count_retired(headers, n) > 0,
  decreases n,
{
  if n - 1 != idx {
    lemma_count_retired_pos(headers, n - 1, idx);
  }
}

proof fn lemma_count_retired_lt(headers: Seq<SlotHeader>, n: int, idx: int)
  requires
    0 <= idx < n,
    n <= headers.len(),
    !is_retired_status(headers[idx].status),
  ensures
    count_retired(headers, n) < n as nat,
  decreases n,
{
  if n - 1 == idx {
    lemma_count_retired_le(headers, n - 1);
  } else {
    lemma_count_retired_lt(headers, n - 1, idx);
  }
}

impl<T> SlotPool<T> {
  pub closed spec fn slot_count_spec(&self) -> nat {
    self.headers@.len()
  }

  pub closed spec fn slot_value_spec(&self, idx: int) -> T {
    if idx < self.states@.len() {
      self.states@[idx]
    } else {
      self.spares@[idx - self.states@.len()]@
    }
  }

  pub closed spec fn header_status_spec(&self, idx: int) -> Status {
    self.headers@[idx].status
  }

  pub closed spec fn header_generation_spec(&self, idx: int) -> u32 {
    self.headers@[idx].generation
  }

  pub closed spec fn retired_spec(&self) -> u32 {
    self.retired
  }

  pub closed spec fn free_count_spec(&self) -> nat {
    self.free_list@.len() + (self.capacity - self.next_slot) as nat
  }

  pub closed spec fn peek_free_spec(&self) -> Option<u32> {
    if self.free_head != u32::MAX {
      Some(self.free_head)
    } else if self.next_slot < self.capacity {
      Some(self.next_slot)
    } else {
      None
    }
  }

  pub closed spec fn wf_except_free(&self, pending_free: int) -> bool {
    self.headers@.len() == self.states@.len() + self.spares@.len()
      && self.headers@.len() <= u32::MAX as usize
      && self.capacity as usize == self.states@.len()
      && self.next_slot <= self.capacity
      && self.retired as nat == count_retired(self.headers@, self.headers@.len() as int)
      && (forall|i: int| #![auto] 0 <= i < self.headers@.len() ==> (
        (self.headers@[i].status == Status::Retired ==> self.headers@[i].generation >= 1)
          && ((self.headers@[i].status == Status::Exhausted || self.headers@[i].status == Status::Spent)
            ==> self.headers@[i].generation == u32::MAX)
      ))
      && (self.free_head == u32::MAX
        || (self.free_head as usize) < self.headers@.len())
      && (forall|i: int| #![auto] 0 <= i < self.headers@.len() ==> (
        self.headers@[i].next_free == u32::MAX
          || (self.headers@[i].next_free as usize) < self.headers@.len()
      ))
      && (forall|i: int| #![auto] self.next_slot as int <= i < self.capacity as int ==> (
        self.headers@[i].status == Status::Free
          && self.headers@[i].next_free == u32::MAX
      ))
      && self.free_list@.no_duplicates()
      && (self.free_list_len as int == self.free_list@.len())
      && (self.free_list@.len() == 0 ==> self.free_head == u32::MAX)
      && (self.free_list@.len() > 0 ==> self.free_head == self.free_list@[0])
      && (forall|k: int| 0 <= k < self.free_list@.len() ==> (
        (#[trigger] self.free_list@[k] as int) < self.headers@.len()
          && self.headers@[self.free_list@[k] as int].status == Status::Free
          && !(self.next_slot <= self.free_list@[k]
            && self.free_list@[k] < self.capacity)
          && (if k + 1 < self.free_list@.len() {
            self.headers@[self.free_list@[k] as int].next_free
              == self.free_list@[k + 1]
          } else {
            self.headers@[self.free_list@[k] as int].next_free == u32::MAX
          })
      ))
      && (forall|i: int| #![auto]
        0 <= i < self.headers@.len()
          && i != pending_free
          && self.headers@[i].status == Status::Free
          && !(self.next_slot as int <= i && i < self.capacity as int)
          ==> self.free_list@.contains(i as u32))
      && (forall|k: SlabKey| #[trigger] self.model@.dom().contains(k) ==> (
        (k.slot_spec() as int) < self.headers@.len()
          && self.headers@[k.slot_spec() as int].status == Status::Occupied
          && self.headers@[k.slot_spec() as int].generation == k.generation_spec()
          && self.model@[k] == self.slot_value_spec(k.slot_spec() as int)
      ))
      && (forall|i: int| #![auto] 0 <= i < self.headers@.len()
        && self.headers@[i].status == Status::Occupied
        ==> self.model@.dom().contains(SlabKey {
          slot: i as u32,
          generation: self.headers@[i].generation,
        }))
  }

  pub closed spec fn wf(&self) -> bool {
    self.wf_except_free(-1)
  }

  pub closed spec fn capacity_spec(&self) -> usize {
    self.capacity as usize
  }

  pub closed spec fn spent_count_spec(&self) -> nat {
    count_spent_status(self.headers@, self.headers@.len() as int)
  }

  pub proof fn lemma_wf_bounds(&self)
    requires
      self.wf(),
    ensures
      self.capacity_spec() as nat <= self.slot_count_spec(),
      self.retired_spec() as nat <= self.slot_count_spec(),
      self@.dom().len()
        + self.retired_spec() as nat
        + self.free_count_spec()
        + self.spent_count_spec() == self.slot_count_spec(),
      forall|i: int| #![auto] 0 <= i < self.slot_count_spec() ==> (
        (self.header_status_spec(i) == Status::Retired ==> self.header_generation_spec(i) >= 1)
          && ((self.header_status_spec(i) == Status::Exhausted || self.header_status_spec(i) == Status::Spent)
            ==> self.header_generation_spec(i) == u32::MAX)
      ),
      forall|k1: SlabKey, k2: SlabKey|
        #[trigger] self@.dom().contains(k1) && #[trigger] self@.dom().contains(k2)
          && k1.slot_spec() == k2.slot_spec()
        ==> k1 == k2,
  {
    let n = self.headers@.len() as int;
    lemma_count_retired_le(self.headers@, n);
    lemma_status_counts_partition(self.headers@, n);
    lemma_status_index_set_spec(self.headers@, n, Status::Occupied);
    lemma_status_index_set_spec(self.headers@, n, Status::Free);

    let occ_set = status_index_set(self.headers@, n, Status::Occupied);
    let f_occ = |k: SlabKey| k.slot_spec() as int;
    let g_occ = |i: int| SlabKey { slot: i as u32, generation: self.headers@[i].generation };
    lemma_bijection_card(self.model@.dom(), occ_set, f_occ, g_occ);

    let free_set = status_index_set(self.headers@, n, Status::Free);
    let fl_set = self.free_list@.map_values(|x: u32| x as int).to_set();
    let tail_set = int_range_set(self.next_slot as int, self.capacity as int);
    lemma_seq_u32_no_dup_int_set_len(self.free_list@);
    lemma_int_range_set(self.next_slot as int, self.capacity as int);
    assert(fl_set.disjoint(tail_set)) by {
      assert forall|i: int| fl_set.contains(i) && tail_set.contains(i) implies false by {
        let k = choose|k: int| 0 <= k < self.free_list@.len() && self.free_list@[k] as int == i;
        assert(!(self.next_slot <= self.free_list@[k] && self.free_list@[k] < self.capacity));
      };
    };
    assert(free_set =~= fl_set.union(tail_set)) by {
      assert forall|i: int| #![auto] free_set.contains(i) <==> fl_set.union(tail_set).contains(i) by {
        if free_set.contains(i) {
          if !(self.next_slot as int <= i && i < self.capacity as int) {
            assert(self.free_list@.contains(i as u32));
            let k = choose|k: int| 0 <= k < self.free_list@.len() && self.free_list@[k] == i as u32;
            assert(self.free_list@.map_values(|x: u32| x as int)[k] == i);
          }
        }
        if fl_set.contains(i) {
          let k = choose|k: int| 0 <= k < self.free_list@.len() && self.free_list@[k] as int == i;
          assert(self.headers@[self.free_list@[k] as int].status == Status::Free);
        }
      };
    };
    vstd::set_lib::lemma_set_disjoint_lens(fl_set, tail_set);
  }
}

impl<T> View for SlotPool<T> {
  type V = Map<SlabKey, T>;

  closed spec fn view(&self) -> Map<SlabKey, T> {
    self.model@
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> SlotPool<T> {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        (index as int) < self.headers@.len()
          ==> ret == Some(self.headers@[index as int]),
        (index as int) >= self.headers@.len() ==> ret.is_none(),
    )
  )]
  #[inline]
  fn header_ref(&self, index: u32) -> Option<SlotHeader> {
    let index = index as usize;
    if index < self.headers.len() {
      Some(*self.headers.at(index))
    } else {
      None
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret.is_some() <==> (index as int) < self.headers@.len(),
        ret matches Some(v) ==> *v == self.slot_value_spec(index as int),
    )
  )]
  #[inline]
  fn state_ref(&self, index: u32) -> Option<&T> {
    let index = index as usize;
    let states_len = self.states.len();
    if index < states_len {
      Some(self.states.at(index))
    } else {
      let spare = index - states_len;
      if spare < self.spares.len() {
        Some(self.spares.at(spare).get())
      } else {
        None
      }
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret.is_some() <==> self@.dom().contains(key),
        ret matches Some(v) ==> *v == self@[key],
    )
  )]
  #[inline]
  pub(crate) fn get(&self, key: SlabKey) -> Option<&T> {
    let hdr = self.header_ref(key.slot())?;
    if hdr.occupied() && hdr.generation == key.generation() {
      self.state_ref(key.slot())
    } else {
      None
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        match ret {
          Some(k) => k.slot_spec() == index && self@.dom().contains(k),
          None => forall|k: SlabKey| #![auto]
            self@.dom().contains(k) ==> k.slot_spec() != index,
        },
    )
  )]
  #[inline]
  pub(crate) fn active_key(&self, index: u32) -> Option<SlabKey> {
    let hdr = self.header_ref(index)?;
    if hdr.occupied() {
      Some(SlabKey { slot: index, generation: hdr.generation })
    } else {
      None
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret == self.capacity_spec(),
        ret as nat <= self.slot_count_spec(),
    )
  )]
  #[inline]
  pub(crate) fn max_capacity(&self) -> usize {
    self.capacity as usize
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret == self.peek_free_spec(),
        match ret {
          Some(idx) => (idx as nat) < self.slot_count_spec()
            && self.header_status_spec(idx as int) == Status::Free
            && self.free_count_spec() > 0,
          None => self.free_count_spec() == 0
            && (forall|i: int| #![auto] 0 <= i < self.slot_count_spec()
              ==> self.header_status_spec(i) != Status::Free),
        },
    )
  )]
  #[inline]
  pub(crate) fn peek_free(&self) -> Option<u32> {
    if self.free_head != u32::MAX {
      #[cfg(not(verus_keep_ghost))]
      assert!(
        (self.free_head as usize) < self.headers.len(),
        "slot pool: the free list names slot {}, which does not exist",
        self.free_head
      );
      Some(self.free_head)
    } else if self.next_slot < self.capacity {
      Some(self.next_slot)
    } else {
      None
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret == (self.free_count_spec() > 0),
        ret == self.peek_free_spec().is_some(),
    )
  )]
  #[inline]
  pub(crate) fn has_free_slot(&self) -> bool {
    self.peek_free().is_some()
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn retired(&self) -> usize {
    self.retired as usize
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret as nat == self.slot_count_spec(),
    )
  )]
  #[inline]
  pub(crate) fn total_slots(&self) -> u32 {
    self.headers.len() as u32
  }

  #[allow(clippy::question_mark)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        match ret {
          Ok(pool) => pool.wf()
            && pool@ =~= Map::empty()
            && pool.retired_spec() == 0
            && pool.slot_count_spec()
              == (if capacity > u32::MAX as usize { u32::MAX as nat } else { capacity as nat })
            && pool.free_count_spec()
              == (if capacity > u32::MAX as usize { u32::MAX as nat } else { capacity as nat }),
          Err(_) => true,
        },
    )
  )]
  fn try_with_capacity_init(
    capacity: usize,
    alloc: AllocHandle,
    init_slot: SlotInitFn<T>,
  ) -> Result<Self, AllocError> {
    let cap_u32 =
      if capacity > u32::MAX as usize { u32::MAX } else { capacity as u32 };
    let mut headers =
      match AllocVec::try_with_capacity_in(cap_u32 as usize, alloc.clone()) {
        Ok(v) => v,
        Err(e) => return Err(e),
      };
    let mut states =
      match AllocVec::try_with_capacity_in(cap_u32 as usize, alloc.clone()) {
        Ok(v) => v,
        Err(e) => return Err(e),
      };
    let mut rem = cap_u32;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          rem <= cap_u32,
          headers@.len() == (cap_u32 - rem) as int,
          states@.len() == (cap_u32 - rem) as int,
          forall|i: int| #![auto] 0 <= i < headers@.len() ==>
            headers@[i].status == Status::Free
              && headers@[i].next_free == u32::MAX,
        decreases rem,
      )
    )]
    while rem > 0 {
      let state = match init_slot.call(&alloc) {
        Ok(s) => s,
        Err(e) => return Err(e),
      };
      headers.push(SlotHeader::FREE);
      states.push(state);
      rem -= 1;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_retired_all_free(headers@, headers@.len() as int);
    }
    let spares = AllocVec::new_in(alloc.clone());
    Ok(Self {
      headers,
      states,
      spares,
      alloc,
      init_slot,
      free_head: u32::MAX,
      free_list_len: 0,
      next_slot: 0,
      capacity: cap_u32,
      retired: 0,
      #[cfg(verus_keep_ghost)]
      free_list: empty_ghost_seq(),
      #[cfg(verus_keep_ghost)]
      model: empty_ghost_map(),
    })
  }

  #[allow(clippy::manual_let_else, clippy::question_mark)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self)@ =~= old(self)@,
        final(self).retired_spec() == old(self).retired_spec(),
        forall|j: int| #![auto] 0 <= j < old(self).headers@.len()
          ==> final(self).headers@[j] == old(self).headers@[j],
        match ret {
          Some(idx) => final(self).wf_except_free(idx as int)
            && final(self).slot_count_spec() == old(self).slot_count_spec() + 1
            && final(self).free_count_spec() == old(self).free_count_spec()
            && (idx as usize) == old(self).headers@.len()
            && (idx as usize) < final(self).headers@.len()
            && idx < u32::MAX
            && idx >= final(self).capacity
            && final(self).headers@[idx as int].status == Status::Free
            && !final(self).free_list@.contains(idx),
          None => final(self).wf()
            && final(self).slot_count_spec() == old(self).slot_count_spec()
            && final(self).free_count_spec() == old(self).free_count_spec(),
        },
    )
  )]
  #[cold]
  fn add_spare(&mut self, state: T) -> Option<u32> {
    let index = self.headers.len();
    if index >= u32::MAX as usize {
      return None;
    }
    let index_u32 = index as u32;
    let boxed = match AllocBox::try_new_in(state, self.alloc.clone()) {
      Ok(b) => b,
      Err(_) => return None,
    };
    self.headers.push(SlotHeader::FREE);
    self.spares.push(boxed);
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_retired_push_free(old(self).headers@, SlotHeader::FREE);
      assert(!self.free_list@.contains(index_u32)) by {
        if self.free_list@.contains(index_u32) {
          let k = choose|k: int| 0 <= k < self.free_list@.len() && self.free_list@[k] == index_u32;
          assert((self.free_list@[k] as int) < old(self).headers@.len());
        }
      };
    }
    Some(index_u32)
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf_except_free(slot_idx as int),
        (slot_idx as int) < old(self).headers@.len(),
        slot_idx < u32::MAX,
        old(self).headers@[slot_idx as int].status == Status::Free,
        !old(self).free_list@.contains(slot_idx),
        !(old(self).next_slot <= slot_idx && slot_idx < old(self).capacity),
      ensures
        final(self).wf(),
        final(self)@ =~= old(self)@,
        final(self).retired_spec() == old(self).retired_spec(),
        final(self).free_count_spec() == old(self).free_count_spec() + 1,
        final(self).headers@.len() == old(self).headers@.len(),
        final(self).peek_free_spec() == Some(slot_idx),
        forall|j: int| #![auto] 0 <= j < old(self).headers@.len() && j != slot_idx as int
          ==> final(self).headers@[j] == old(self).headers@[j],
        final(self).header_generation_spec(slot_idx as int)
          == old(self).header_generation_spec(slot_idx as int),
        final(self).header_status_spec(slot_idx as int) == Status::Free,
    )
  )]
  #[inline]
  fn push_free_head(&mut self, slot_idx: u32) {
    let idx = slot_idx as usize;
    let mut hdr = *self.headers.at(idx);
    hdr.next_free = self.free_head;
    self.headers.set(idx, hdr);
    self.free_head = slot_idx;
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(self.free_list@.len() < self.headers@.len()) by {
        lemma_seq_u32_no_dup_int_set_len(self.free_list@);
        let s = self.free_list@.map_values(|x: u32| x as int).to_set();
        let all = vstd::set_lib::set_int_range(0, self.headers@.len() as int);
        vstd::set_lib::lemma_int_range(0, self.headers@.len() as int);
        assert(s.subset_of(all));
        assert(!s.contains(slot_idx as int));
        assert(all.contains(slot_idx as int));
        vstd::set_lib::lemma_len_subset(s.insert(slot_idx as int), all);
      };
    }
    self.free_list_len += 1;
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_retired_update(
        old(self).headers@,
        old(self).headers@.len() as int,
        idx as int,
        hdr,
      );
      let old_fl = self.free_list@;
      self.free_list = Ghost(seq![slot_idx].add(old_fl));
      assert(self.free_list@.no_duplicates()) by {
        assert forall|a: int, b: int|
          0 <= a < self.free_list@.len() && 0 <= b < self.free_list@.len() && a != b
          implies self.free_list@[a] != self.free_list@[b] by {
          if a == 0 {
            assert(old_fl[b - 1] != slot_idx);
          } else if b == 0 {
            assert(old_fl[a - 1] != slot_idx);
          } else {
            assert(old_fl[a - 1] != old_fl[b - 1]);
          }
        };
      };
      assert forall|i: int| #![auto]
        0 <= i < self.headers@.len()
          && self.headers@[i].status == Status::Free
          && !(self.next_slot as int <= i && i < self.capacity as int)
        implies self.free_list@.contains(i as u32) by {
        if i == slot_idx as int {
          assert(self.free_list@[0] == slot_idx);
        } else {
          assert(old_fl.contains(i as u32));
          let k = choose|k: int| 0 <= k < old_fl.len() && old_fl[k] == i as u32;
          assert(self.free_list@[k + 1] == i as u32);
        }
      };
    }
  }

  #[allow(clippy::manual_let_else, clippy::question_mark)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self)@ =~= old(self)@,
        final(self).retired_spec() == old(self).retired_spec(),
        forall|j: int| #![auto] 0 <= j < old(self).headers@.len()
          ==> final(self).headers@[j] == old(self).headers@[j],
        match ret {
          Some(idx) => final(self).peek_free_spec() == Some(idx)
            && final(self).slot_count_spec() == old(self).slot_count_spec() + 1
            && final(self).free_count_spec() == old(self).free_count_spec() + 1,
          None => final(self).slot_count_spec() == old(self).slot_count_spec()
            && final(self).free_count_spec() == old(self).free_count_spec(),
        },
    )
  )]
  fn push_spare_to_free(&mut self, state: T) -> Option<u32> {
    let idx = match self.add_spare(state) {
      Some(i) => i,
      None => return None,
    };
    self.push_free_head(idx);
    Some(idx)
  }

  #[cfg(any(test, verus_keep_ghost))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        self.wf(),
        (slot_idx as nat) < self.slot_count_spec(),
        self.header_status_spec(slot_idx as int) == Status::Free,
    )
  )]
  #[inline]
  pub(crate) fn assert_free(&self, slot_idx: u32) {
    let hdr = self.headers.at(slot_idx as usize);
    assert!(
      matches!(hdr.status, Status::Free),
      "slot pool: allocated slot {slot_idx}, which is not free"
    );
  }

  #[cfg_attr(verus_keep_ghost, verifier::spinoff_prover)]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(30))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
        old(self).peek_free_spec() == Some(slot_idx),
      ensures
        final(self).wf(),
        ret.slot_spec() == slot_idx,
        ret.generation_spec() == old(self).header_generation_spec(slot_idx as int),
        !old(self)@.dom().contains(ret),
        final(self)@ =~= old(self)@.insert(ret, old(self).slot_value_spec(slot_idx as int)),
        final(self).slot_count_spec() == old(self).slot_count_spec(),
        final(self).header_status_spec(slot_idx as int) == Status::Occupied,
        final(self).header_generation_spec(slot_idx as int)
          == old(self).header_generation_spec(slot_idx as int),
        forall|j: int| #![auto] 0 <= j < old(self).slot_count_spec() && j != slot_idx as int ==> (
          final(self).header_status_spec(j) == old(self).header_status_spec(j)
            && final(self).header_generation_spec(j) == old(self).header_generation_spec(j)
        ),
        final(self).free_count_spec() == old(self).free_count_spec() - 1,
        final(self).retired_spec() == old(self).retired_spec(),
    )
  )]
  #[allow(clippy::too_many_lines)]
  #[inline]
  pub(crate) fn commit(&mut self, slot_idx: u32) -> SlabKey {
    let is_free_head = self.free_head == slot_idx;
    let idx = slot_idx as usize;
    let mut hdr = *self.headers.at(idx);
    #[cfg(not(verus_keep_ghost))]
    assert!(
      matches!(hdr.status, Status::Free),
      "slot pool: allocated slot {slot_idx}, which is not free"
    );
    let next_free = hdr.next_free;
    let generation = hdr.generation;
    let next = transition_allocate(SlotMeta {
      generation: hdr.generation,
      status: hdr.status,
    });
    hdr.generation = next.generation;
    hdr.status = next.status;
    self.headers.set(idx, hdr);
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_retired_update(
        old(self).headers@,
        old(self).headers@.len() as int,
        idx as int,
        hdr,
      );
    }
    if is_free_head {
      self.free_head = next_free;
      self.free_list_len -= 1;
      #[cfg(verus_keep_ghost)]
      proof! {
        let old_fl = self.free_list@;
        self.free_list = Ghost(old_fl.subrange(1, old_fl.len() as int));
        assert(self.free_list@.no_duplicates()) by {
          assert forall|a: int, b: int|
            0 <= a < self.free_list@.len() && 0 <= b < self.free_list@.len() && a != b
            implies self.free_list@[a] != self.free_list@[b] by {
            assert(old_fl[a + 1] != old_fl[b + 1]);
          };
        };
        assert forall|k: int| #![auto] 0 <= k < self.free_list@.len()
          implies self.free_list@[k] != slot_idx by {
          assert(old_fl[k + 1] != old_fl[0]);
        };
        assert forall|i: int| #![auto]
          0 <= i < self.headers@.len()
            && self.headers@[i].status == Status::Free
            && !(self.next_slot as int <= i && i < self.capacity as int)
          implies self.free_list@.contains(i as u32) by {
          assert(i != idx as int);
          assert(old_fl.contains(i as u32));
          let k = choose|k: int| 0 <= k < old_fl.len() && old_fl[k] == i as u32;
          assert(k > 0);
          assert(self.free_list@[k - 1] == i as u32);
        };
      }
    } else {
      #[cfg(not(verus_keep_ghost))]
      {
        assert_eq!(
          slot_idx, self.next_slot,
          "slot pool: committed slot {slot_idx}, which peek_free did not offer"
        );
        assert_eq!(self.free_head, u32::MAX);
        assert!(self.next_slot < self.capacity);
      }
      self.next_slot += 1;
    }
    #[cfg(not(verus_keep_ghost))]
    assert_ne!(self.free_head, slot_idx, "slot pool: the free list loops");
    let key = SlabKey { slot: slot_idx, generation };
    #[cfg(verus_keep_ghost)]
    proof! {
      self.model = Ghost(self.model@.insert(key, old(self).slot_value_spec(slot_idx as int)));
    }
    key
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret <==> (self.free_count_spec() >= count as nat),
    )
  )]
  #[inline]
  pub(crate) fn has_free_slots(&self, count: usize) -> bool {
    let bump_free = (self.capacity - self.next_slot) as usize;
    let total = bump_free.saturating_add(self.free_list_len as usize);
    total >= count
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
        (index as int) < old(self).headers@.len(),
        old(self).headers@[index as int].status != Status::Occupied,
      ensures
        ret == old(self).slot_value_spec(index as int),
        final(self).wf(),
        final(self).headers@ == old(self).headers@,
        final(self).free_head == old(self).free_head,
        final(self).free_list_len == old(self).free_list_len,
        final(self).free_list@ == old(self).free_list@,
        final(self).next_slot == old(self).next_slot,
        final(self).capacity == old(self).capacity,
        final(self).retired == old(self).retired,
        final(self)@ =~= old(self)@,
        final(self).slot_value_spec(index as int) == replacement,
        forall|j: int| #![auto] 0 <= j < old(self).headers@.len() && j != index as int
          ==> final(self).slot_value_spec(j) == old(self).slot_value_spec(j),
    )
  )]
  #[inline]
  fn replace_state(&mut self, index: u32, replacement: T) -> T {
    core::mem::replace(self.state_mut(index), replacement)
  }

  #[allow(
    clippy::manual_assert,
    clippy::manual_let_else,
    clippy::option_if_let_else
  )]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        (slot_idx as nat) < old(self).slot_count_spec(),
        old(self).header_status_spec(slot_idx as int) == Status::Retired
          || old(self).header_status_spec(slot_idx as int) == Status::Exhausted,
      ensures
        final(self).wf(),
        final(self)@ =~= old(self)@,
        final(self).retired_spec() == old(self).retired_spec() - 1,
        final(self).header_generation_spec(slot_idx as int)
          == old(self).header_generation_spec(slot_idx as int),
        forall|j: int| #![auto] 0 <= j < old(self).slot_count_spec() && j != slot_idx as int ==> (
          final(self).header_status_spec(j) == old(self).header_status_spec(j)
            && final(self).header_generation_spec(j) == old(self).header_generation_spec(j)
        ),
        old(self).header_status_spec(slot_idx as int) == Status::Retired
          ==> final(self).header_status_spec(slot_idx as int) == Status::Free
            && final(self).slot_count_spec() == old(self).slot_count_spec()
            && final(self).free_count_spec() == old(self).free_count_spec() + 1
            && final(self).peek_free_spec() == Some(slot_idx),
        old(self).header_status_spec(slot_idx as int) == Status::Exhausted
          ==> final(self).header_status_spec(slot_idx as int) == Status::Spent
            && final(self).slot_count_spec() >= old(self).slot_count_spec()
            && final(self).free_count_spec() >= old(self).free_count_spec(),
    )
  )]
  #[inline]
  pub(crate) fn release(&mut self, slot_idx: u32) {
    let idx = slot_idx as usize;
    let mut hdr = *self.headers.at(idx);
    let valid = matches!(hdr.status, Status::Retired | Status::Exhausted);
    if !valid {
      #[cfg(not(verus_keep_ghost))]
      panic!(
        "slot pool: released slot {slot_idx}, which is not retired (released \
         twice, or while in use)"
      );
      #[cfg(verus_keep_ghost)]
      unreached()
    }
    let (next, action) = transition_release(SlotMeta {
      generation: hdr.generation,
      status: hdr.status,
    });
    hdr.generation = next.generation;
    hdr.status = next.status;
    self.headers.set(idx, hdr);
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_retired_pos(
        old(self).headers@,
        old(self).headers@.len() as int,
        idx as int,
      );
      lemma_count_retired_update(
        old(self).headers@,
        old(self).headers@.len() as int,
        idx as int,
        hdr,
      );
      assert(!self.free_list@.contains(slot_idx)) by {
        if self.free_list@.contains(slot_idx) {
          let k = choose|k: int| 0 <= k < self.free_list@.len() && self.free_list@[k] == slot_idx;
          assert(old(self).headers@[self.free_list@[k] as int].status == Status::Free);
        }
      };
      assert(!(self.next_slot <= slot_idx && slot_idx < self.capacity));
    }
    #[cfg(not(verus_keep_ghost))]
    assert!(self.retired > 0, "slot pool: released more slots than retired");
    self.retired -= 1;
    match action {
      ReleaseAction::PushFree => {
        self.push_free_head(slot_idx);
      }
      ReleaseAction::ReplaceSpare => {
        let replacement = match self.init_slot.call(&self.alloc) {
          Ok(state) => state,
          Err(_) => crate::verus_vec::oom_abort::<T>(),
        };
        let state = self.replace_state(slot_idx, replacement);
        let _ = self.push_spare_to_free(state);
      }
    }
  }

  #[allow(clippy::manual_let_else, clippy::option_if_let_else)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        old(self)@.dom().contains(key),
      ensures
        final(self).wf(),
        !final(self)@.dom().contains(key),
        final(self)@ =~= old(self)@.remove(key),
        forall|j: int| #![auto] 0 <= j < old(self).slot_count_spec() && j != key.slot_spec() as int ==> (
          final(self).header_status_spec(j) == old(self).header_status_spec(j)
            && final(self).header_generation_spec(j) == old(self).header_generation_spec(j)
        ),
        final(self).header_generation_spec(key.slot_spec() as int) > key.generation_spec()
          || final(self).header_status_spec(key.slot_spec() as int) == Status::Exhausted
          || final(self).header_status_spec(key.slot_spec() as int) == Status::Spent,
        retire ==> final(self).retired_spec() == old(self).retired_spec() + 1
          && final(self).free_count_spec() == old(self).free_count_spec()
          && final(self).slot_count_spec() == old(self).slot_count_spec()
          && (key.generation_spec() < u32::MAX ==> (
            final(self).header_status_spec(key.slot_spec() as int) == Status::Retired
              && final(self).header_generation_spec(key.slot_spec() as int) == key.generation_spec() + 1
          ))
          && (key.generation_spec() == u32::MAX ==> (
            final(self).header_status_spec(key.slot_spec() as int) == Status::Exhausted
              && final(self).header_generation_spec(key.slot_spec() as int) == u32::MAX
          )),
        !retire ==> final(self).retired_spec() == old(self).retired_spec()
          && (key.generation_spec() < u32::MAX ==> (
            final(self).header_status_spec(key.slot_spec() as int) == Status::Free
              && final(self).header_generation_spec(key.slot_spec() as int) == key.generation_spec() + 1
              && final(self).slot_count_spec() == old(self).slot_count_spec()
              && final(self).free_count_spec() == old(self).free_count_spec() + 1
              && final(self).peek_free_spec() == Some(key.slot_spec())
          ))
          && (key.generation_spec() == u32::MAX ==> (
            final(self).header_status_spec(key.slot_spec() as int) == Status::Spent
              && final(self).header_generation_spec(key.slot_spec() as int) == u32::MAX
              && final(self).slot_count_spec() >= old(self).slot_count_spec()
              && final(self).free_count_spec() >= old(self).free_count_spec()
          )),
    )
  )]
  #[inline]
  fn apply_remove(&mut self, key: SlabKey, retire: bool) {
    let slot_idx = key.slot();
    let idx = slot_idx as usize;
    let mut hdr = *self.headers.at(idx);
    let (next, action) = transition_remove(
      SlotMeta { generation: hdr.generation, status: hdr.status },
      retire,
    );
    hdr.generation = next.generation;
    hdr.status = next.status;
    self.headers.set(idx, hdr);
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_retired_lt(
        old(self).headers@,
        old(self).headers@.len() as int,
        idx as int,
      );
      lemma_count_retired_update(
        old(self).headers@,
        old(self).headers@.len() as int,
        idx as int,
        hdr,
      );
      self.model = Ghost(self.model@.remove(key));
      assert(!self.free_list@.contains(slot_idx)) by {
        if self.free_list@.contains(slot_idx) {
          let k = choose|k: int| 0 <= k < self.free_list@.len() && self.free_list@[k] == slot_idx;
          assert(old(self).headers@[self.free_list@[k] as int].status == Status::Free);
        }
      };
      assert(!(self.next_slot <= slot_idx && slot_idx < self.capacity));
      assert forall|i: int| #![auto]
        0 <= i < self.headers@.len() && self.headers@[i].status == Status::Occupied
        implies self.model@.dom().contains(SlabKey {
          slot: i as u32,
          generation: self.headers@[i].generation,
        }) by {
        assert(i != idx as int);
        let k = SlabKey { slot: i as u32, generation: self.headers@[i].generation };
        assert(old(self).model@.dom().contains(k));
        assert(k.slot_spec() != key.slot_spec());
      };
    }
    match action {
      RemoveAction::Retired => {
        self.retired += 1;
      }
      RemoveAction::PushFree => {
        self.push_free_head(slot_idx);
      }
      RemoveAction::ReplaceSpare => {
        let replacement = match self.init_slot.call(&self.alloc) {
          Ok(state) => state,
          Err(_) => crate::verus_vec::oom_abort::<T>(),
        };
        let state = self.replace_state(slot_idx, replacement);
        let _ = self.push_spare_to_free(state);
      }
    }
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<T> SlotPool<T> {
  #[cfg(test)]
  pub(crate) fn with_capacity(
    capacity: usize,
    init_slot: fn(&AllocHandle) -> Result<T, AllocError>,
  ) -> Self {
    match Self::try_with_capacity_in(
      capacity,
      crate::alloc::test_alloc(),
      init_slot,
    ) {
      Ok(pool) => pool,
      Err(AllocError) => oom(Layout::new::<T>()),
    }
  }

  pub(crate) fn try_with_capacity_in(
    capacity: usize,
    alloc: AllocHandle,
    init_slot: fn(&AllocHandle) -> Result<T, AllocError>,
  ) -> Result<Self, AllocError> {
    Self::try_with_capacity_init(capacity, alloc, SlotInitFn(init_slot))
  }

  #[inline]
  pub(crate) fn allocate(&mut self) -> Option<(SlabKey, &mut T)> {
    let slot_idx = self.peek_free()?;
    let key = self.commit(slot_idx);
    Some((key, self.state_mut(slot_idx)))
  }

  #[inline]
  pub(crate) fn state_mut(&mut self, index: u32) -> &mut T {
    let Some(state) = self.state_mut_opt(index) else {
      unreachable!("slot pool: no slot at index {index}");
    };
    state
  }

  pub(crate) fn grow_and_allocate(
    &mut self,
  ) -> Result<Option<(SlabKey, &mut T)>, AllocError> {
    let state = (self.init_slot.0)(&self.alloc)?;
    if self.push_spare_to_free(state).is_none() {
      return Ok(None);
    }
    Ok(self.allocate())
  }

  #[inline]
  pub(crate) fn get_mut(&mut self, key: SlabKey) -> Option<&mut T> {
    let hdr = self.header_ref(key.slot())?;
    if hdr.generation == key.generation() && hdr.occupied() {
      self.state_mut_opt(key.slot())
    } else {
      None
    }
  }

  #[inline]
  pub(crate) fn get_mut_by_slot(
    &mut self,
    index: u32,
  ) -> Option<(SlabKey, &mut T)> {
    let hdr = self.header_ref(index)?;
    if hdr.occupied() {
      let key =
        SlabKey::from_u64((u64::from(hdr.generation) << 32) | u64::from(index));
      self.state_mut_opt(index).map(|state| (key, state))
    } else {
      None
    }
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn allocate_with(
    &mut self,
    init: impl FnOnce(&mut T),
  ) -> Option<(SlabKey, &mut T)> {
    let slot_idx = self.peek_free()?;
    self.assert_free(slot_idx);
    init(self.state_mut(slot_idx));
    let key = self.commit(slot_idx);
    Some((key, self.state_mut(slot_idx)))
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn remove_with<R>(
    &mut self,
    key: SlabKey,
    on_remove: impl FnOnce(&mut T) -> R,
  ) -> Option<R> {
    self
      .remove_or_retire(key, |_| false, |state, _| on_remove(state))
      .map(|(removed, _)| removed)
  }

  #[inline]
  pub(crate) fn try_remove(&mut self, key: SlabKey) -> bool {
    let slot_idx = key.slot();
    let Some(hdr) = self.header_ref(slot_idx) else {
      return false;
    };
    if hdr.generation != key.generation() || !hdr.occupied() {
      return false;
    }
    self.apply_remove(key, false);
    true
  }

  #[inline]
  pub(crate) fn retire_with<R>(
    &mut self,
    key: SlabKey,
    on_remove: impl FnOnce(&mut T) -> R,
  ) -> Option<R> {
    self
      .remove_or_retire(key, |_| true, |state, _| on_remove(state))
      .map(|(removed, _)| removed)
  }

  #[inline]
  pub(crate) fn remove_or_retire<R>(
    &mut self,
    key: SlabKey,
    should_retire: impl FnOnce(&T) -> bool,
    on_remove: impl FnOnce(&mut T, bool) -> R,
  ) -> Option<(R, bool)> {
    let slot_idx = key.slot();
    let hdr = self.header_ref(slot_idx)?;
    if hdr.generation != key.generation() || !hdr.occupied() {
      return None;
    }
    let state_ref = self.state_mut(slot_idx);
    let retire = should_retire(state_ref);
    let removed = on_remove(state_ref, retire);
    self.apply_remove(key, retire);
    if retire {
      assert!(
        self.retired as usize <= self.next_slot as usize + self.spares.len()
      );
    }
    assert!(self.get_mut(key).is_none(), "a removed key stops resolving");
    Some((removed, retire))
  }

  #[inline]
  fn state_mut_opt(&mut self, index: u32) -> Option<&mut T> {
    let index = index as usize;
    match index.checked_sub(self.states.len()) {
      None => Some(self.states.at_mut(index)),
      Some(spare) => {
        if spare < self.spares.len() {
          Some(self.spares.at_mut(spare).get_mut())
        } else {
          None
        }
      }
    }
  }

  #[cfg(test)]
  fn used(&self) -> impl Iterator<Item = (u32, SlotHeader)> + '_ {
    let base = self.states.len() as u32;
    let initial = self.headers.as_slice()[..self.next_slot as usize]
      .iter()
      .copied()
      .enumerate()
      .map(|(i, h)| (i as u32, h));
    let spares = self.headers.as_slice()[self.states.len()..]
      .iter()
      .copied()
      .enumerate()
      .map(move |(i, h)| (base + i as u32, h));
    initial.chain(spares)
  }

  #[cfg(test)]
  pub(crate) fn contains(&self, key: SlabKey) -> bool {
    self.used().any(|(index, hdr)| {
      index == key.slot()
        && hdr.occupied()
        && hdr.generation == key.generation()
    })
  }

  #[cfg(test)]
  pub(crate) fn set_generation(&mut self, index: u32, generation: u32) {
    let mut hdr = *self.headers.at(index as usize);
    hdr.generation = generation;
    self.headers.set(index as usize, hdr);
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn len(&self) -> usize {
    self.used().filter(|(_, hdr)| hdr.occupied()).count()
  }

  pub(crate) fn for_each_occupied(&mut self, mut f: impl FnMut(&mut T)) {
    assert!(self.next_slot <= self.capacity);
    let headers = self.headers.as_slice();
    let states = self.states.as_mut_slice();
    for i in 0..self.next_slot as usize {
      if headers[i].occupied() {
        f(&mut states[i]);
      }
    }
    let base = self.states.len();
    for (i, spare) in self.spares.as_mut_slice().iter_mut().enumerate() {
      if headers[base + i].occupied() {
        f(spare.get_mut());
      }
    }
  }

  #[cfg(test)]
  pub(crate) fn for_each_reserved(
    &mut self,
    mut f: impl FnMut(SlabKey, &mut T),
  ) {
    assert!(self.next_slot <= self.capacity);
    let headers = self.headers.as_slice();
    let states = self.states.as_mut_slice();
    for i in 0..self.next_slot as usize {
      let hdr = headers[i];
      let generation = match hdr.status {
        Status::Occupied | Status::Exhausted => hdr.generation,
        Status::Retired => hdr.generation - 1,
        Status::Free | Status::Spent => continue,
      };
      f(SlabKey { slot: i as u32, generation }, &mut states[i]);
    }
    let base = self.states.len();
    for (i, spare) in self.spares.as_mut_slice().iter_mut().enumerate() {
      let hdr = headers[base + i];
      let generation = match hdr.status {
        Status::Occupied | Status::Exhausted => hdr.generation,
        Status::Retired => hdr.generation - 1,
        Status::Free | Status::Spent => continue,
      };
      f(SlabKey { slot: (base + i) as u32, generation }, spare.get_mut());
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use alloc_crate::vec::Vec;

  #[test]
  #[should_panic(expected = "released slot 0, which is not retired")]
  fn releasing_a_slot_twice_panics() {
    let mut pool: SlotPool<()> = SlotPool::with_capacity(2, |_| Ok(()));
    let (key, ()) = pool.allocate().unwrap();
    pool.remove_with(key, |()| ()).unwrap();
    pool.release(key.slot());
  }

  #[test]
  #[should_panic(expected = "released slot 0, which is not retired")]
  fn releasing_an_occupied_slot_panics() {
    let mut pool: SlotPool<()> = SlotPool::with_capacity(2, |_| Ok(()));
    let (key, ()) = pool.allocate().unwrap();
    pool.release(key.slot());
  }

  #[test]
  #[should_panic(expected = "allocated slot 0, which is not free")]
  fn allocating_from_a_corrupt_free_list_panics() {
    let mut pool: SlotPool<u32> = SlotPool::with_capacity(2, |_| Ok(0));
    let (_, value) = pool.allocate().unwrap();
    *value = 7;
    pool.free_head = 0;
    let _ = pool.allocate_with(|value| *value = 0);
  }

  #[test]
  #[should_panic(expected = "allocated slot 0, which is not free")]
  fn an_occupied_slot_is_not_free() {
    let mut pool: SlotPool<()> = SlotPool::with_capacity(1, |_| Ok(()));
    let (key, ()) = pool.allocate().unwrap();
    pool.assert_free(key.slot());
  }

  #[test]
  fn a_free_slot_is_free() {
    let pool: SlotPool<()> = SlotPool::with_capacity(1, |_| Ok(()));
    pool.assert_free(0);
  }

  #[test]
  fn a_retired_slot_is_reused_only_after_release() {
    let mut pool: SlotPool<()> = SlotPool::with_capacity(1, |_| Ok(()));
    let (key, ()) = pool.allocate().unwrap();
    pool.retire_with(key, |()| ()).unwrap();
    assert!(pool.allocate().is_none(), "retired, not free");
    pool.release(key.slot());
    let (again, ()) = pool.allocate().unwrap();
    assert_eq!((again.slot(), again.generation()), (0, 1));
  }

  #[test]
  fn the_last_generation_is_usable() {
    let mut pool: SlotPool<u32> = SlotPool::with_capacity(1, |_| Ok(0));
    pool.set_generation(0, u32::MAX - 1);
    let (key, _) = pool.allocate().unwrap();
    pool.remove_with(key, |_| ()).unwrap();
    let (last, value) = pool.allocate().unwrap();
    *value = 7;
    assert_eq!(last.generation(), u32::MAX);
    assert_eq!(pool.get_mut(last), Some(&mut 7));
    assert_eq!(pool.get_mut(key), None, "the previous key stays stale");
  }

  /// A pool whose slot 0 holds the key of its last generation.
  fn on_last_generation(cap: usize) -> (SlotPool<u32>, SlabKey) {
    let mut pool: SlotPool<u32> = SlotPool::with_capacity(cap, |_| Ok(0));
    pool.set_generation(0, u32::MAX);
    let (key, _) = pool.allocate_with(|value| *value = 7).unwrap();
    assert_eq!((key.slot(), key.generation()), (0, u32::MAX));
    (pool, key)
  }

  #[test]
  fn a_spent_slot_is_replaced_by_a_fresh_one() {
    let (mut pool, spent) = on_last_generation(1);
    assert_eq!(pool.remove_with(spent, |value| *value), Some(7));
    assert!(!pool.contains(spent));
    assert_eq!(pool.get_mut(spent), None);
    assert_eq!(pool.retire_with(spent, |_| ()), None);

    let (fresh, _) = pool.allocate().unwrap();
    assert_eq!((fresh.slot(), fresh.generation()), (1, 0));
    assert!(pool.allocate().is_none(), "the capacity is still one");
    assert_eq!(pool.get_mut(spent), None, "the old key stays stale");
    pool.remove_with(fresh, |_| ()).unwrap();
    let (again, _) = pool.allocate().unwrap();
    assert_eq!((again.slot(), again.generation()), (1, 1));
  }

  #[test]
  fn a_spent_slot_is_held_until_released() {
    let (mut pool, spent) = on_last_generation(1);
    assert_eq!(pool.retire_with(spent, |value| *value), Some(7));
    assert_eq!(pool.retired(), 1);
    assert!(!pool.has_free_slot(), "retired, not replaced yet");
    assert_eq!(pool.get_mut(spent), None);
    pool.release(spent.slot());
    assert_eq!(pool.retired(), 0);
    assert!(pool.has_free_slot());
    let (fresh, _) = pool.allocate().unwrap();
    assert_eq!(fresh.slot(), 1);
  }

  #[test]
  fn spending_a_slot_keeps_the_capacity() {
    let (mut pool, spent) = on_last_generation(3);
    pool.remove_with(spent, |_| ()).unwrap();
    let keys: Vec<_> =
      std::iter::from_fn(|| pool.allocate().map(|(key, _)| key)).collect();
    let slots: Vec<_> = keys.iter().map(|key| key.slot()).collect();
    assert_eq!(slots, [3, 1, 2], "the replacement first, then the rest");
    assert_eq!(pool.len(), 3);
    for key in keys {
      pool.remove_with(key, |_| ()).unwrap();
    }
    for _ in 0..3 {
      assert_ne!(pool.allocate().unwrap().0.slot(), 0, "never handed out");
    }
    assert!(pool.allocate().is_none());
  }

  #[test]
  fn a_replacement_slot_can_be_spent_too() {
    let (mut pool, spent) = on_last_generation(1);
    pool.remove_with(spent, |_| ()).unwrap();
    pool.set_generation(1, u32::MAX);
    let (last, _) = pool.allocate().unwrap();
    assert_eq!((last.slot(), last.generation()), (1, u32::MAX));
    pool.remove_with(last, |_| ()).unwrap();
    let (fresh, _) = pool.allocate().unwrap();
    assert_eq!((fresh.slot(), fresh.generation()), (2, 0));
    assert_eq!(pool.get_mut(last), None);
  }

  #[test]
  fn reserved_slots_are_visited_with_the_key_they_had_last() {
    let (mut pool, spent) = on_last_generation(2);
    let (other, _) = pool.allocate().unwrap();
    let reserved = |pool: &mut SlotPool<u32>| {
      let mut seen = Vec::new();
      pool.for_each_reserved(|key, _| seen.push(key));
      seen
    };
    assert_eq!(reserved(&mut pool), [spent, other]);

    // Retired, each keeps the key it was allocated with: one used its last
    // generation, the other moved on to its next.
    pool.retire_with(spent, |_| ()).unwrap();
    pool.retire_with(other, |_| ()).unwrap();
    assert_eq!(reserved(&mut pool), [spent, other]);

    // Released, neither is reserved. The spent slot's replacement is.
    pool.release(spent.slot());
    pool.release(other.slot());
    assert!(reserved(&mut pool).is_empty());
    let (again, _) = pool.allocate().unwrap();
    let (spare, _) = pool.allocate().unwrap();
    assert_eq!((again.slot(), spare.slot()), (1, 2));
    assert_eq!(reserved(&mut pool), [again, spare]);
  }

  #[test]
  #[should_panic(expected = "released slot 0, which is not retired")]
  fn releasing_a_spent_slot_twice_panics() {
    let (mut pool, spent) = on_last_generation(2);
    pool.remove_with(spent, |_| ()).unwrap();
    pool.release(spent.slot());
  }

  #[test]
  fn get_and_total_slots_reflect_generation_occupancy_and_spares() {
    let mut pool: SlotPool<u32> = SlotPool::with_capacity(2, |_| Ok(0));
    let (k0, s0) = pool.allocate().unwrap();
    *s0 = 77;
    let (k1, s1) = pool.allocate().unwrap();
    *s1 = 88;
    assert_eq!(pool.total_slots(), 2);
    assert_eq!(pool.get(k0), Some(&77));
    let wrong_gen =
      SlabKey { slot: k0.slot(), generation: k0.generation() + 1 };
    assert_eq!(pool.get(wrong_gen), None);
    pool.retire_with(k0, |_| ()).unwrap();
    assert_eq!(pool.get(k0), None);
    assert_eq!(pool.get(wrong_gen), None);
    let (k2, s2) = pool.grow_and_allocate().unwrap().unwrap();
    *s2 = 99;
    assert_eq!(pool.total_slots(), 3);
    assert_eq!(pool.get(k2), Some(&99));
    assert_eq!(pool.get(k1), Some(&88));
    pool.release(k0.slot());
  }

  /// Random step sequences against a reference model of the pool.
  mod model {
    use super::*;
    use proptest::prelude::*;

    #[derive(Clone, Debug)]
    enum Step {
      Allocate(u32),
      Remove(usize),
      Retire(usize),
      Release(usize),
      /// Gives a retired slot its last generation.
      Age(usize),
      Get(usize),
      Stale(usize),
    }

    fn step() -> impl Strategy<Value = Step> {
      prop_oneof![
        4 => any::<u32>().prop_map(Step::Allocate),
        2 => any::<usize>().prop_map(Step::Remove),
        2 => any::<usize>().prop_map(Step::Retire),
        2 => any::<usize>().prop_map(Step::Release),
        1 => any::<usize>().prop_map(Step::Age),
        1 => any::<usize>().prop_map(Step::Get),
        1 => any::<usize>().prop_map(Step::Stale),
      ]
    }

    #[derive(Default)]
    struct Model {
      live: Vec<(SlabKey, u32)>,
      retired: Vec<u32>,
      /// Every key ever handed out.
      issued: Vec<SlabKey>,
    }

    fn run(cap: usize, steps: Vec<Step>) {
      let mut pool: SlotPool<u32> = SlotPool::with_capacity(cap, |_| Ok(0));
      let mut model = Model::default();
      for step in steps {
        match step {
          Step::Allocate(value) => {
            let free = model.live.len() + model.retired.len() < cap;
            let got = pool.allocate_with(|slot| *slot = value);
            assert_eq!(got.is_some(), free, "allocates iff a slot is free");
            if let Some((key, _)) = got {
              assert!(!model.issued.contains(&key), "{key:?} handed out twice");
              model.live.push((key, value));
              model.issued.push(key);
            }
          }
          Step::Remove(i) if !model.live.is_empty() => {
            let (key, value) = model.live.remove(i % model.live.len());
            assert_eq!(pool.remove_with(key, |slot| *slot), Some(value));
          }
          Step::Retire(i) if !model.live.is_empty() => {
            let (key, value) = model.live.remove(i % model.live.len());
            assert_eq!(pool.retire_with(key, |slot| *slot), Some(value));
            model.retired.push(key.slot());
          }
          Step::Release(i) if !model.retired.is_empty() => {
            pool.release(model.retired.remove(i % model.retired.len()));
          }
          Step::Age(i) if !model.retired.is_empty() => {
            let slot = model.retired[i % model.retired.len()];
            pool.set_generation(slot, u32::MAX);
          }
          Step::Get(i) if !model.live.is_empty() => {
            let (key, mut value) = model.live[i % model.live.len()];
            assert_eq!(pool.get_mut(key), Some(&mut value));
          }
          Step::Stale(i) => {
            let stale: Vec<_> = model
              .issued
              .iter()
              .filter(|key| !model.live.iter().any(|(live, _)| live == *key))
              .collect();
            if let Some(&&key) = stale.get(i % stale.len().max(1)) {
              assert!(!pool.contains(key));
              assert_eq!(pool.get_mut(key), None);
              assert_eq!(pool.retire_with(key, |_| ()), None);
            }
          }
          _ => {}
        }

        assert_eq!(pool.len(), model.live.len());
        assert_eq!(pool.retired(), model.retired.len());
        assert_eq!(
          pool.has_free_slot(),
          model.live.len() + model.retired.len() < cap
        );
        let free_count = cap - (model.live.len() + model.retired.len());
        for need in 0..=(cap + 1) {
          assert_eq!(pool.has_free_slots(need), need <= free_count);
        }
        for &(key, mut value) in &model.live {
          assert!(pool.contains(key));
          assert_eq!(pool.get_mut(key), Some(&mut value));
        }
      }
    }

    /// Miri runs each step thousands of times slower.
    const STEPS: usize = if cfg!(miri) { 24 } else { 200 };

    proptest! {
      #[test]
      fn pool_matches_model(
        cap in 1..8usize,
        steps in prop::collection::vec(step(), 0..STEPS),
      ) {
        run(cap, steps);
      }
    }

    #[test]
    fn has_free_slots_counts_bump_and_free_list_accurately() {
      // cap=6, allocate 3, remove 1 -> bump_free=3, free_list=1, total_free=4.
      let mut pool: SlotPool<u32> = SlotPool::with_capacity(6, |_| Ok(0));
      let (k0, _) = pool.allocate_with(|s| *s = 0).unwrap();
      let (k1, _) = pool.allocate_with(|s| *s = 1).unwrap();
      let (k2, _) = pool.allocate_with(|s| *s = 2).unwrap();
      assert!(pool.has_free_slots(3));
      assert!(!pool.has_free_slots(4));
      assert_eq!(pool.remove_with(k0, |s| *s), Some(0));
      for need in 0..=4 {
        assert!(pool.has_free_slots(need), "expected {need} free slots");
      }
      assert!(!pool.has_free_slots(5));
      assert_eq!(pool.remove_with(k1, |s| *s), Some(1));
      assert!(pool.has_free_slots(5));
      assert!(!pool.has_free_slots(6));
      assert_eq!(pool.remove_with(k2, |s| *s), Some(2));
      assert!(pool.has_free_slots(6));
      assert!(!pool.has_free_slots(7));

      // Fill completely (bump_free=0), then free two via the free list.
      let mut keys = Vec::new();
      for i in 0..6u32 {
        keys.push(pool.allocate_with(|s| *s = i).unwrap().0);
      }
      assert!(!pool.has_free_slots(1));
      assert!(pool.has_free_slots(0));
      pool.remove_with(keys[0], |_| ());
      pool.remove_with(keys[1], |_| ());
      assert!(pool.has_free_slots(2));
      assert!(!pool.has_free_slots(3));
    }
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;
  use crate::alloc::test_alloc;

  #[kani::proof]
  #[kani::unwind(4)]
  fn slot_pool_alloc_remove_release() {
    let Ok(mut pool) =
      SlotPool::try_with_capacity_in(2, test_alloc(), |_| Ok(0u32))
    else {
      return;
    };
    let Some((k1, v1)) = pool.allocate() else { panic!("k1") };
    *v1 = 11;
    let Some((k2, v2)) = pool.allocate() else { panic!("k2") };
    *v2 = 22;
    assert!(pool.allocate().is_none());

    let retire: bool = kani::any();
    let Some((removed, was_retired)) =
      pool.remove_or_retire(k1, |_| retire, |v, _| *v)
    else {
      panic!("remove_or_retire")
    };
    assert_eq!(removed, 11);
    assert_eq!(was_retired, retire);
    assert!(pool.get_mut(k1).is_none());
    let Some(v2_ref) = pool.get_mut(k2) else { panic!("get_k2") };
    assert_eq!(*v2_ref, 22);

    if was_retired {
      assert!(pool.allocate().is_none());
      pool.release(k1.slot());
    }

    let Some((k3, _)) = pool.allocate() else { panic!("k3") };
    assert_eq!(k3.slot(), k1.slot());
    assert_eq!(k3.generation(), k1.generation() + 1);
    assert!(pool.get_mut(k1).is_none());
  }

  #[kani::proof]
  #[kani::unwind(4)]
  fn slot_pool_generation_wraparound() {
    let Ok(mut pool) =
      SlotPool::try_with_capacity_in(1, test_alloc(), |_| Ok(0u32))
    else {
      return;
    };
    pool.headers[0].generation = u32::MAX;
    let (k1, v1) = pool.allocate().unwrap();
    *v1 = 99;
    assert_eq!(k1.generation(), u32::MAX);

    let retire: bool = kani::any();
    let Some((removed, was_retired)) =
      pool.remove_or_retire(k1, |_| retire, |v, _| *v)
    else {
      panic!("remove_or_retire")
    };
    assert_eq!(removed, 99);
    assert_eq!(was_retired, retire);
    assert!(pool.get_mut(k1).is_none());

    if was_retired {
      pool.release(k1.slot());
    }

    if let Some((k2, _)) = pool.allocate() {
      assert_ne!(k2, k1);
      assert_eq!(k2.generation(), 0);
      assert!(pool.get_mut(k1).is_none());
    }
  }
}
