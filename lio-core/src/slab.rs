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

use crate::alloc::{AllocHandle, oom};
use crate::slab_state::{
  ReleaseAction, RemoveAction, SlotMeta, SlotStatus as Status, pack_key,
  transition_allocate, transition_release, transition_remove, unpack_key,
};
use crate::verus_vec::{AllocBox, AllocVec};
use core::alloc::{AllocError, Layout};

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
  #[inline]
  pub fn slot(self) -> u32 {
    self.slot
  }

  /// Returns the generation.
  #[inline]
  pub fn generation(self) -> u32 {
    self.generation
  }
}

/// Slot storage with generation tracking.
pub struct Slot<T> {
  generation: u32,
  next_free: u32,
  state: T,
  status: Status,
}

impl<T> Slot<T> {
  #[inline]
  fn occupied(&self) -> bool {
    self.status == Status::Occupied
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
  slots: AllocVec<Slot<T>>,
  /// Slots replacing spent ones, at the indices after `slots`. Boxed: this
  /// grows, and a slot must not move while its state is in use.
  spares: AllocVec<AllocBox<Slot<T>>>,
  /// Allocator backing slots and spares.
  alloc: AllocHandle,
  /// Makes the state of a slot.
  init_slot: SlotInitFn<T>,
  /// Head of the intrusive free list, or `u32::MAX` when empty.
  free_head: u32,
  /// Next slot to bump-allocate
  next_slot: u32,
  /// Maximum capacity
  capacity: u32,
  /// Number of retired slots
  retired: u32,
}

impl<T> SlotPool<T> {
  #[inline]
  fn slot_ref(&self, index: u32) -> Option<&Slot<T>> {
    let index = index as usize;
    let slots_len = self.slots.len();
    if index < slots_len {
      Some(self.slots.get(index))
    } else {
      let spare = index - slots_len;
      if spare < self.spares.len() {
        Some(self.spares.get(spare).get())
      } else {
        None
      }
    }
  }

  #[inline]
  pub(crate) fn get(&self, key: SlabKey) -> Option<&T> {
    let slot = self.slot_ref(key.slot())?;
    if slot.occupied() && slot.generation == key.generation() {
      Some(&slot.state)
    } else {
      None
    }
  }

  #[inline]
  pub(crate) fn active_key(&self, index: u32) -> Option<SlabKey> {
    let slot = self.slot_ref(index)?;
    if slot.occupied() {
      Some(SlabKey { slot: index, generation: slot.generation })
    } else {
      None
    }
  }

  #[inline]
  pub(crate) fn max_capacity(&self) -> usize {
    self.capacity as usize
  }

  #[inline]
  pub(crate) fn peek_free(&self) -> Option<u32> {
    if self.free_head != u32::MAX {
      #[cfg(not(verus_keep_ghost))]
      assert!(
        (self.free_head as usize) < self.slots.len() + self.spares.len(),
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

  #[inline]
  pub(crate) fn has_free_slot(&self) -> bool {
    self.peek_free().is_some()
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn retired(&self) -> usize {
    self.retired as usize
  }

  #[inline]
  pub(crate) fn total_slots(&self) -> u32 {
    let total = self.slots.len().saturating_add(self.spares.len());
    if total > u32::MAX as usize { u32::MAX } else { total as u32 }
  }

  #[allow(clippy::question_mark)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      decreases rem,
    )
  )]
  fn push_initial_slots(
    slots: &mut AllocVec<Slot<T>>,
    alloc: &AllocHandle,
    init_slot: &SlotInitFn<T>,
    rem: u32,
  ) -> Result<(), AllocError> {
    if rem == 0 {
      return Ok(());
    }
    let state = match init_slot.call(alloc) {
      Ok(s) => s,
      Err(e) => return Err(e),
    };
    slots.push(Slot {
      generation: 0,
      next_free: u32::MAX,
      state,
      status: Status::Free,
    });
    Self::push_initial_slots(slots, alloc, init_slot, rem - 1)
  }

  #[allow(clippy::question_mark)]
  fn try_with_capacity_init(
    capacity: usize,
    alloc: AllocHandle,
    init_slot: SlotInitFn<T>,
  ) -> Result<Self, AllocError> {
    let cap_u32 =
      if capacity > u32::MAX as usize { u32::MAX } else { capacity as u32 };
    let mut slots =
      match AllocVec::try_with_capacity_in(cap_u32 as usize, alloc.clone()) {
        Ok(v) => v,
        Err(e) => return Err(e),
      };
    if let Err(e) =
      Self::push_initial_slots(&mut slots, &alloc, &init_slot, cap_u32)
    {
      return Err(e);
    }
    let spares = AllocVec::new_in(alloc.clone());
    Ok(Self {
      slots,
      spares,
      alloc,
      init_slot,
      free_head: u32::MAX,
      next_slot: 0,
      capacity: cap_u32,
      retired: 0,
    })
  }

  #[allow(clippy::manual_let_else, clippy::question_mark)]
  #[cold]
  fn add_spare(&mut self, state: T) -> Option<u32> {
    let index = match self.slots.len().checked_add(self.spares.len()) {
      Some(v) => v,
      None => return None,
    };
    if index >= u32::MAX as usize {
      return None;
    }
    let index_u32 = index as u32;
    let boxed = match AllocBox::try_new_in(
      Slot { generation: 0, next_free: u32::MAX, state, status: Status::Free },
      self.alloc.clone(),
    ) {
      Ok(b) => b,
      Err(_) => return None,
    };
    self.spares.push(boxed);
    Some(index_u32)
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
      Err(AllocError) => oom(Layout::new::<Slot<T>>()),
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
    self.allocate_with(|_| {})
  }

  /// `slot_idx` is free.
  ///
  /// # Panics
  ///
  /// It is not.
  #[inline]
  pub(crate) fn assert_free(&mut self, slot_idx: u32) {
    assert_eq!(
      self.at(slot_idx).status,
      Status::Free,
      "slot pool: allocated slot {slot_idx}, which is not free"
    );
  }

  /// Marks a slot from [`peek_free`](Self::peek_free) occupied.
  ///
  /// # Panics
  ///
  /// `slot_idx` is not a free slot.
  #[inline]
  pub(crate) fn commit(&mut self, slot_idx: u32) -> SlabKey {
    let is_free_head = self.free_head == slot_idx;
    let slot = self.at(slot_idx);
    assert_eq!(
      slot.status,
      Status::Free,
      "slot pool: allocated slot {slot_idx}, which is not free"
    );
    let next_free = slot.next_free;
    let generation = slot.generation;
    let next = transition_allocate(SlotMeta {
      generation: slot.generation,
      status: slot.status,
    });
    slot.generation = next.generation;
    slot.status = next.status;
    if is_free_head {
      self.free_head = next_free;
    } else {
      // `peek_free` offers a fresh slot only once the free list is empty.
      assert_eq!(
        slot_idx, self.next_slot,
        "slot pool: committed slot {slot_idx}, which peek_free did not offer"
      );
      assert_eq!(self.free_head, u32::MAX);
      assert!(self.next_slot < self.capacity);
      self.next_slot += 1;
    }
    assert_ne!(self.free_head, slot_idx, "slot pool: the free list loops");
    SlabKey { slot: slot_idx, generation }
  }

  /// The state of a slot that exists.
  #[inline]
  pub(crate) fn state_mut(&mut self, index: u32) -> &mut T {
    &mut self.at(index).state
  }

  /// Allocates a slot after `init` has prepared its state.
  ///
  /// The slot is only marked occupied once `init` returns, so a panicking
  /// `init` leaves the pool unchanged instead of holding an occupied slot
  /// whose state was never initialized.
  #[inline]
  pub(crate) fn allocate_with(
    &mut self,
    init: impl FnOnce(&mut T),
  ) -> Option<(SlabKey, &mut T)> {
    let slot_idx = self.peek_free()?;
    // Before `init`: on a corrupt free list it would overwrite a live slot.
    self.assert_free(slot_idx);
    init(self.state_mut(slot_idx));
    let key = self.commit(slot_idx);
    Some((key, self.state_mut(slot_idx)))
  }

  pub(crate) fn grow_and_allocate(
    &mut self,
  ) -> Result<Option<(SlabKey, &mut T)>, AllocError> {
    let state = (self.init_slot.0)(&self.alloc)?;
    let Some(idx) = self.add_spare(state) else {
      return Ok(None);
    };
    self.at(idx).next_free = self.free_head;
    self.free_head = idx;
    Ok(self.allocate())
  }

  #[inline]
  pub(crate) fn get_mut(&mut self, key: SlabKey) -> Option<&mut T> {
    let slot = self.slot_mut(key.slot())?;
    if slot.generation == key.generation() && slot.occupied() {
      Some(&mut slot.state)
    } else {
      None
    }
  }

  /// Removes the slot `key` names, handing its state to `on_remove`.
  ///
  /// `on_remove` runs before the slot is released, so it must not panic.
  /// Move the value out and drop it after this returns: a destructor that
  /// panicked here would leave the slot occupied around a dropped value.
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
    self.remove_with(key, |_| ()).is_some()
  }

  /// Like [`remove_with`](Self::remove_with), but the slot is not reused
  /// until [`release`](Self::release)d: `key` stops resolving at once, while
  /// the slot's state stays untouched by allocation in the meantime.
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

  /// Removes the slot `key` names in a single lookup: when `should_retire`
  /// returns `true`, the slot stays retired until [`release`](Self::release)d;
  /// otherwise it is returned to the free list (or replaced if exhausted)
  /// immediately.
  ///
  /// `on_remove` receives the slot state and the `should_retire` decision,
  /// and must not panic.
  #[inline]
  pub(crate) fn remove_or_retire<R>(
    &mut self,
    key: SlabKey,
    should_retire: impl FnOnce(&T) -> bool,
    on_remove: impl FnOnce(&mut T, bool) -> R,
  ) -> Option<(R, bool)> {
    let slot_idx = key.slot();
    let init_slot = self.init_slot.0;
    let free_head = self.free_head;
    let slot = self.slot_mut(slot_idx)?;
    if slot.generation != key.generation() || !slot.occupied() {
      return None;
    }
    let retire = should_retire(&slot.state);
    let removed = on_remove(&mut slot.state, retire);
    let (next, action) = transition_remove(
      SlotMeta { generation: slot.generation, status: slot.status },
      retire,
    );
    slot.generation = next.generation;
    slot.status = next.status;
    match action {
      RemoveAction::Retired => {
        self.retired += 1;
      }
      RemoveAction::PushFree => {
        slot.next_free = free_head;
        self.free_head = slot_idx;
      }
      RemoveAction::ReplaceSpare => {
        let replacement = match init_slot(&self.alloc) {
          Ok(state) => state,
          Err(AllocError) => oom(Layout::new::<Slot<T>>()),
        };
        let state =
          core::mem::replace(&mut self.at(slot_idx).state, replacement);
        if let Some(free) = self.add_spare(state) {
          self.at(free).next_free = free_head;
          self.free_head = free;
        }
      }
    }
    if retire {
      // Each retired slot is one allocated so far.
      assert!(
        self.retired as usize <= self.next_slot as usize + self.spares.len()
      );
    }
    assert!(self.get_mut(key).is_none(), "a removed key stops resolving");
    Some((removed, retire))
  }

  /// Makes a slot retired by [`retire_with`](Self::retire_with) available
  /// for allocation again, or, if it used its last generation, a new slot
  /// in its place.
  #[inline]
  pub(crate) fn release(&mut self, slot_idx: u32) {
    let init_slot = self.init_slot.0;
    let alloc = self.alloc.clone();
    let slot = self.at(slot_idx);
    assert!(
      matches!(slot.status, Status::Retired | Status::Exhausted),
      "slot pool: released slot {slot_idx}, which is not retired (released \
       twice, or while in use)"
    );
    let (next, action) = transition_release(SlotMeta {
      generation: slot.generation,
      status: slot.status,
    });
    slot.generation = next.generation;
    slot.status = next.status;
    let free = match action {
      ReleaseAction::PushFree => Some(slot_idx),
      ReleaseAction::ReplaceSpare => {
        let replacement = match init_slot(&alloc) {
          Ok(state) => state,
          Err(AllocError) => oom(Layout::new::<Slot<T>>()),
        };
        let state = core::mem::replace(&mut slot.state, replacement);
        self.add_spare(state)
      }
    };
    // Paired with the count `retire_with` keeps: the slot was retired.
    assert!(self.retired > 0, "slot pool: released more slots than retired");
    self.retired -= 1;
    if let Some(free) = free {
      assert_eq!(self.at(free).status, Status::Free);
      self.at(free).next_free = self.free_head;
      self.free_head = free;
    }
  }

  #[inline]
  fn slot_mut(&mut self, index: u32) -> Option<&mut Slot<T>> {
    let index = index as usize;
    match index.checked_sub(self.slots.len()) {
      None => Some(self.slots.get_mut(index)),
      Some(spare) => {
        if spare < self.spares.len() {
          Some(self.spares.get_mut(spare).get_mut())
        } else {
          None
        }
      }
    }
  }

  /// The slot at `index`, which must exist.
  #[inline]
  fn at_ref(&self, index: u32) -> &Slot<T> {
    let Some(slot) = self.slot_ref(index) else {
      unreachable!("slot pool: no slot at index {index}");
    };
    slot
  }

  /// The slot at `index`, which must exist.
  #[inline]
  fn at(&mut self, index: u32) -> &mut Slot<T> {
    let Some(slot) = self.slot_mut(index) else {
      unreachable!("slot pool: no slot at index {index}");
    };
    slot
  }

  /// The slots allocated so far, with their indices.
  #[cfg(test)]
  fn used(&self) -> impl Iterator<Item = (u32, &Slot<T>)> {
    // The slots go first in each `zip`, so no index past the last is made.
    let slots =
      self.slots.as_slice()[..self.next_slot as usize].iter().zip(0..);
    let spares = self.spares.as_slice().iter().map(AllocBox::get);
    let spares = spares.zip(self.slots.len() as u32..);
    slots.chain(spares).map(|(slot, index)| (index, slot))
  }

  /// Whether `key` names an occupied slot.
  #[cfg(test)]
  pub(crate) fn contains(&self, key: SlabKey) -> bool {
    self.used().any(|(index, slot)| {
      index == key.slot()
        && slot.occupied()
        && slot.generation == key.generation()
    })
  }

  /// Sets the generation of the slot at `index`.
  #[cfg(test)]
  pub(crate) fn set_generation(&mut self, index: u32, generation: u32) {
    self.at(index).generation = generation;
  }

  /// Whether at least `count` slots are currently free.
  #[inline]
  pub(crate) fn has_free_slots(&self, count: usize) -> bool {
    let mut remaining = count;
    let bump_free = (self.capacity - self.next_slot) as usize;
    if bump_free >= remaining {
      return true;
    }
    remaining -= bump_free;
    let mut cur = self.free_head;
    while cur != u32::MAX && remaining > 0 {
      remaining -= 1;
      cur = self.at_ref(cur).next_free;
    }
    remaining == 0
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn len(&self) -> usize {
    self.used().filter(|(_, slot)| slot.occupied()).count()
  }

  /// Calls `f` on the state of every occupied slot.
  pub(crate) fn for_each_occupied(&mut self, mut f: impl FnMut(&mut T)) {
    assert!(self.next_slot <= self.capacity);
    let spares = self.spares.as_mut_slice().iter_mut().map(AllocBox::get_mut);
    for slot in self.slots.as_mut_slice()[..self.next_slot as usize]
      .iter_mut()
      .chain(spares)
    {
      if slot.occupied() {
        f(&mut slot.state);
      }
    }
  }

  #[cfg(test)]
  pub(crate) fn for_each_reserved(
    &mut self,
    mut f: impl FnMut(SlabKey, &mut T),
  ) {
    assert!(self.next_slot <= self.capacity);
    let base_len = self.slots.len() as u32;
    let slots = self.slots.as_mut_slice()[..self.next_slot as usize]
      .iter_mut()
      .zip(0..self.next_slot);
    let spares = (0..self.spares.len() as u32)
      .zip(self.spares.as_mut_slice().iter_mut())
      .map(|(i, spare)| (spare.get_mut(), base_len + i));
    for (slot, index) in slots.chain(spares) {
      let generation = match slot.status {
        Status::Occupied | Status::Exhausted => slot.generation,
        Status::Retired => slot.generation - 1,
        Status::Free | Status::Spent => continue,
      };
      f(SlabKey { slot: index, generation }, &mut slot.state);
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
    let mut pool: SlotPool<()> = SlotPool::with_capacity(1, |_| Ok(()));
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
    pool.slots[0].generation = u32::MAX;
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
