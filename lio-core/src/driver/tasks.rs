use alloc_crate::vec::Vec;
use core::alloc::{AllocError, Allocator, Layout};
use core::cell::Cell;
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::task::Waker;

use crate::alloc::{AllocDeque, AllocHandle};
use crate::driver::ops::NO_IDX;
use crate::model::Cx;
use crate::slab::{SlabKey, SlotPool};

const TASK_INLINE_WORDS: usize = 24;
const TASK_INLINE_BYTES: usize = TASK_INLINE_WORDS * size_of::<u64>();
const TASK_INLINE_ALIGN: usize = align_of::<u64>();

#[repr(C, align(8))]
pub struct TaskBlock {
  inline: [MaybeUninit<u64>; TASK_INLINE_WORDS],
}

pub enum TaskStep {
  Pending,
  Done,
}

pub type TaskPollFn = unsafe fn(*mut u8, Cx<'_>) -> TaskStep;
pub type TaskDropFn = unsafe fn(*mut u8);

pub struct TaskStorage {
  heap: Option<(NonNull<u8>, Layout)>,
  drop_fn: Option<TaskDropFn>,
}

impl TaskStorage {
  const fn empty() -> Self {
    Self { heap: None, drop_fn: None }
  }

  /// # Safety
  ///
  /// `inline_block` must belong exclusively to this task slot and not be
  /// concurrently accessed.
  #[inline]
  pub(crate) unsafe fn init<T: 'static>(
    &mut self,
    value: T,
    inline_block: Option<NonNull<TaskBlock>>,
    alloc: &AllocHandle,
  ) -> core::result::Result<*mut T, (AllocError, T)> {
    assert!(self.drop_fn.is_none(), "TaskStorage already occupied");
    let layout = Layout::new::<T>();
    let ptr = if layout.size() == 0 {
      NonNull::<T>::dangling().as_ptr()
    } else if layout.size() <= TASK_INLINE_BYTES
      && layout.align() <= TASK_INLINE_ALIGN
      && let Some(block) = inline_block
    {
      block.as_ptr().cast::<T>()
    } else {
      let Ok(raw) = alloc.allocate(layout) else {
        return Err((AllocError, value));
      };
      let base = raw.cast::<u8>();
      self.heap = Some((base, layout));
      base.as_ptr().cast::<T>()
    };
    // SAFETY: `ptr` is valid, aligned, and uniquely owned for `T`.
    unsafe { ptr.write(value) };
    self.drop_fn = Some(drop_task_erased::<T>);
    Ok(ptr)
  }

  #[inline]
  pub(crate) fn data_ptr(
    &self,
    inline_block: Option<NonNull<TaskBlock>>,
  ) -> *mut u8 {
    if let Some((heap_ptr, _)) = self.heap {
      heap_ptr.as_ptr()
    } else if let Some(block) = inline_block {
      block.as_ptr().cast::<u8>()
    } else {
      NonNull::<u8>::dangling().as_ptr()
    }
  }

  #[inline]
  pub(crate) fn detach_for_drop(
    &mut self,
    inline_block: Option<NonNull<TaskBlock>>,
    alloc: &AllocHandle,
  ) -> DetachedTaskDrop {
    let ptr = self.data_ptr(inline_block);
    let drop_fn = self.drop_fn.take();
    let heap = self.heap.take().map(|(p, l)| (p, l, alloc.clone()));
    DetachedTaskDrop { ptr, drop_fn, heap }
  }
}

pub struct DetachedTaskDrop {
  ptr: *mut u8,
  drop_fn: Option<TaskDropFn>,
  heap: Option<(NonNull<u8>, Layout, AllocHandle)>,
}

impl Drop for DetachedTaskDrop {
  fn drop(&mut self) {
    struct HeapDeallocGuard(Option<(NonNull<u8>, Layout, AllocHandle)>);
    impl Drop for HeapDeallocGuard {
      fn drop(&mut self) {
        if let Some((heap_ptr, layout, alloc)) = self.0.take() {
          // SAFETY: `heap_ptr` was allocated in `alloc` with `layout`.
          unsafe { alloc.deallocate(heap_ptr, layout) };
        }
      }
    }
    let _guard = HeapDeallocGuard(self.heap.take());
    if let Some(drop_fn) = self.drop_fn.take() {
      // SAFETY: `ptr` owns the initialized `T` matching `drop_fn`, and the task
      // slot was either copied to heap or kept retired until this guard drops.
      unsafe { drop_fn(self.ptr) };
    }
  }
}

unsafe fn drop_task_erased<T>(ptr: *mut u8) {
  let typed = if size_of::<T>() == 0 {
    NonNull::<T>::dangling().as_ptr()
  } else {
    ptr.cast::<T>()
  };
  // SAFETY: `typed` points to a live `T` (or dangling for ZST).
  unsafe { core::ptr::drop_in_place(typed) };
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub enum DirtyList {
  None,
  LocalReady,
  ParentDirty,
}

pub enum TaskFlavor {
  Empty,
  Managed {
    poll_fn: TaskPollFn,
  },
  ExternalFuture {
    waker: Option<Waker>,
  },
  GroupChild {
    parent: SlabKey,
    group_id: u32,
    prev: u32,
    next: u32,
    dirty_prev: u32,
    dirty_next: u32,
    dirty_list: DirtyList,
  },
}

#[allow(clippy::struct_excessive_bools)]
pub struct TaskSlot {
  pub(crate) storage: TaskStorage,
  pub(crate) flavor: TaskFlavor,
  pub(crate) polling: bool,
  pub(crate) in_ready: bool,
  pub(crate) woke_during_poll: bool,
  pub(crate) cancel_after_poll: bool,
  pub(crate) in_op_waiters: bool,
  pub(crate) op_waiter_prev: u32,
  pub(crate) op_waiter_next: u32,
  pub(crate) child_dirty_head: u32,
  pub(crate) child_dirty_tail: u32,
}

impl TaskSlot {
  fn new() -> Self {
    Self {
      storage: TaskStorage::empty(),
      flavor: TaskFlavor::Empty,
      polling: false,
      in_ready: false,
      woke_during_poll: false,
      cancel_after_poll: false,
      in_op_waiters: false,
      op_waiter_prev: NO_IDX,
      op_waiter_next: NO_IDX,
      child_dirty_head: NO_IDX,
      child_dirty_tail: NO_IDX,
    }
  }

  pub(crate) fn reset_flags(&mut self) {
    self.flavor = TaskFlavor::Empty;
    self.polling = false;
    self.in_ready = false;
    self.woke_during_poll = false;
    self.cancel_after_poll = false;
    self.in_op_waiters = false;
    self.op_waiter_prev = NO_IDX;
    self.op_waiter_next = NO_IDX;
    self.child_dirty_head = NO_IDX;
    self.child_dirty_tail = NO_IDX;
  }
}

pub struct TaskPool {
  pub(crate) slots: SlotPool<TaskSlot>,
  blocks_ptr: NonNull<TaskBlock>,
  blocks_cap: usize,
  growable: bool,
  reserved: Cell<u32>,
  pub(crate) ready: AllocDeque<SlabKey>,
  pub(crate) pending_wakers: AllocDeque<Waker>,
  pub(crate) op_waiter_head: u32,
  pub(crate) op_waiter_tail: u32,
  pub(crate) cap_waiters: Vec<(u64, Waker), AllocHandle>,
  next_cap_waiter_id: u64,
  alloc: AllocHandle,
}

impl TaskPool {
  pub(crate) fn try_new_in(
    cap: usize,
    growable: bool,
    alloc: AllocHandle,
  ) -> core::result::Result<Self, AllocError> {
    let slots = SlotPool::try_with_capacity_in(cap, alloc.clone(), |_| {
      Ok(TaskSlot::new())
    })?;
    let ready = AllocDeque::try_with_capacity_in(cap, alloc.clone())?;
    let pending_wakers = AllocDeque::try_with_capacity_in(cap, alloc.clone())?;
    let blocks_layout =
      Layout::array::<TaskBlock>(cap).map_err(|_| AllocError)?;
    let blocks_ptr = alloc.allocate(blocks_layout)?.cast::<TaskBlock>();
    Ok(Self {
      slots,
      blocks_ptr,
      blocks_cap: cap,
      growable,
      reserved: Cell::new(0),
      ready,
      pending_wakers,
      op_waiter_head: NO_IDX,
      op_waiter_tail: NO_IDX,
      cap_waiters: Vec::new_in(alloc.clone()),
      next_cap_waiter_id: 1,
      alloc,
    })
  }

  #[inline]
  pub(crate) fn fits_inline<T>(&self, slot_idx: u32) -> bool {
    size_of::<T>() == 0
      || (size_of::<T>() <= TASK_INLINE_BYTES
        && align_of::<T>() <= TASK_INLINE_ALIGN
        && (slot_idx as usize) < self.blocks_cap)
  }

  #[inline]
  pub(crate) fn inline_block(
    &self,
    slot_idx: u32,
  ) -> Option<NonNull<TaskBlock>> {
    let idx = slot_idx as usize;
    if idx < self.blocks_cap {
      // SAFETY: `idx < blocks_cap` lies within the `blocks_ptr` allocation.
      Some(unsafe { NonNull::new_unchecked(self.blocks_ptr.as_ptr().add(idx)) })
    } else {
      None
    }
  }

  #[inline]
  pub(crate) fn has_unreserved_slot(&self) -> bool {
    self.slots.has_free_slots(self.reserved.get() as usize + 1)
  }

  #[inline]
  pub(crate) fn try_reserve_inline<T>(&self) -> bool {
    if self.reserved.get() != 0 {
      return false;
    }
    let Some(idx) = self.slots.peek_free() else {
      return false;
    };
    if !self.fits_inline::<T>(idx) {
      return false;
    }
    self.reserved.set(1);
    true
  }

  #[inline]
  pub(crate) fn try_reserve(&self) -> bool {
    if !self.has_unreserved_slot() {
      return false;
    }
    self.reserved.set(self.reserved.get() + 1);
    true
  }

  #[inline]
  pub(crate) fn unreserve(&self) {
    let cur = self.reserved.get();
    assert!(cur > 0, "TaskPool::unreserve underflow");
    self.reserved.set(cur - 1);
  }

  #[inline]
  pub(crate) fn alloc_reserved(&mut self) -> (SlabKey, &mut TaskSlot) {
    self.unreserve();
    self
      .slots
      .allocate()
      .unwrap_or_else(|| unreachable!("reserved task slot must exist"))
  }

  pub(crate) fn try_alloc(&mut self) -> Option<(SlabKey, &mut TaskSlot)> {
    if self.has_unreserved_slot() {
      return self.slots.allocate();
    }
    if !self.growable {
      return None;
    }
    self.slots.grow_and_allocate().ok().flatten()
  }

  pub(crate) fn try_alloc_with_block(
    &mut self,
  ) -> Option<(SlabKey, Option<NonNull<TaskBlock>>, &mut TaskSlot)> {
    let blocks_ptr = self.blocks_ptr;
    let blocks_cap = self.blocks_cap;
    let (key, slot) = self.try_alloc()?;
    let idx = key.slot() as usize;
    let block = if idx < blocks_cap {
      // SAFETY: `idx < blocks_cap` is within the allocated `TaskBlock` array.
      Some(unsafe { NonNull::new_unchecked(blocks_ptr.as_ptr().add(idx)) })
    } else {
      None
    };
    Some((key, block, slot))
  }

  pub(crate) fn unlink_op_waiter(&mut self, key: SlabKey) {
    let (prev, next) = {
      let Some(slot) = self.slots.get_mut(key) else {
        return;
      };
      if !slot.in_op_waiters {
        return;
      }
      let prev = slot.op_waiter_prev;
      let next = slot.op_waiter_next;
      slot.in_op_waiters = false;
      slot.op_waiter_prev = NO_IDX;
      slot.op_waiter_next = NO_IDX;
      (prev, next)
    };
    if prev == NO_IDX {
      self.op_waiter_head = next;
    } else if let Some(pk) = self.slots.active_key(prev)
      && let Some(ps) = self.slots.get_mut(pk)
    {
      ps.op_waiter_next = next;
    }
    if next == NO_IDX {
      self.op_waiter_tail = prev;
    } else if let Some(nk) = self.slots.active_key(next)
      && let Some(ns) = self.slots.get_mut(nk)
    {
      ns.op_waiter_prev = prev;
    }
  }

  pub(crate) fn prepare_release(
    &mut self,
    key: SlabKey,
  ) -> Option<(u32, DetachedTaskDrop)> {
    self.unlink_op_waiter(key);
    let block = self.inline_block(key.slot());
    let slot = self.slots.get_mut(key)?;
    assert!(!slot.polling, "cannot release task slot while polling");
    let guard = slot.storage.detach_for_drop(block, &self.alloc);
    slot.reset_flags();
    let _ = self.slots.retire_with(key, |_| ());
    Some((key.slot(), guard))
  }

  pub(crate) fn register_cap_waiter(
    &mut self,
    slot_id: &mut Option<u64>,
    waker: &Waker,
  ) {
    if let Some(wid) = *slot_id {
      if let Some((_, existing)) =
        self.cap_waiters.iter_mut().find(|(id, _)| *id == wid)
      {
        if !existing.will_wake(waker) {
          existing.clone_from(waker);
        }
      } else {
        self.cap_waiters.push((wid, waker.clone()));
      }
    } else {
      let wid = self.next_cap_waiter_id;
      self.next_cap_waiter_id = self.next_cap_waiter_id.wrapping_add(1);
      *slot_id = Some(wid);
      self.cap_waiters.push((wid, waker.clone()));
    }
  }

  pub(crate) fn clear_cap_waiter_on_acquire(
    &mut self,
    slot_id: &mut Option<u64>,
  ) {
    if let Some(wid) = slot_id.take()
      && let Some(pos) = self.cap_waiters.iter().position(|(id, _)| *id == wid)
    {
      let _ = self.cap_waiters.remove(pos);
    }
  }

  pub(crate) fn unregister_cap_waiter(
    &mut self,
    slot_id: &mut Option<u64>,
  ) -> bool {
    let Some(wid) = slot_id.take() else {
      return false;
    };
    if let Some(pos) = self.cap_waiters.iter().position(|(id, _)| *id == wid) {
      let _ = self.cap_waiters.remove(pos);
      return false;
    }
    if self.has_unreserved_slot() {
      self.wake_one_cap_waiter();
      return !self.pending_wakers.is_empty();
    }
    false
  }

  pub(crate) fn wake_one_cap_waiter(&mut self) {
    if !self.cap_waiters.is_empty() {
      let (_, waker) = self.cap_waiters.remove(0);
      self.pending_wakers.push_back(waker);
    }
  }

  pub(crate) fn finish_release(&mut self, slot_idx: u32) {
    self.slots.release(slot_idx);
    self.wake_one_cap_waiter();
  }

  pub(crate) fn release_empty(&mut self, key: SlabKey) {
    self.unlink_op_waiter(key);
    if let Some(slot) = self.slots.get_mut(key) {
      assert!(!slot.polling, "cannot release task slot while polling");
      slot.reset_flags();
    }
    let _ = self.slots.try_remove(key);
    self.wake_one_cap_waiter();
  }

  pub(crate) fn push_op_waiter(&mut self, key: SlabKey) {
    let idx = key.slot();
    let tail = self.op_waiter_tail;
    let Some(slot) = self.slots.get_mut(key) else {
      return;
    };
    if slot.in_op_waiters {
      return;
    }
    slot.in_op_waiters = true;
    slot.op_waiter_prev = tail;
    slot.op_waiter_next = NO_IDX;
    if tail == NO_IDX {
      self.op_waiter_head = idx;
    } else if let Some(tail_key) = self.slots.active_key(tail)
      && let Some(tail_slot) = self.slots.get_mut(tail_key)
    {
      tail_slot.op_waiter_next = idx;
    }
    self.op_waiter_tail = idx;
  }

  pub(crate) fn pop_op_waiter(&mut self) -> Option<SlabKey> {
    if self.op_waiter_head == NO_IDX {
      return None;
    }
    let head = self.op_waiter_head;
    let Some(key) = self.slots.active_key(head) else {
      self.op_waiter_head = NO_IDX;
      self.op_waiter_tail = NO_IDX;
      return None;
    };
    let Some(slot) = self.slots.get_mut(key) else {
      self.op_waiter_head = NO_IDX;
      self.op_waiter_tail = NO_IDX;
      return None;
    };
    let next = slot.op_waiter_next;
    slot.in_op_waiters = false;
    slot.op_waiter_prev = NO_IDX;
    slot.op_waiter_next = NO_IDX;
    self.op_waiter_head = next;
    if next == NO_IDX {
      self.op_waiter_tail = NO_IDX;
    } else if let Some(nk) = self.slots.active_key(next)
      && let Some(ns) = self.slots.get_mut(nk)
    {
      ns.op_waiter_prev = NO_IDX;
    }
    Some(key)
  }
}

impl Drop for TaskPool {
  fn drop(&mut self) {
    if let Ok(layout) = Layout::array::<TaskBlock>(self.blocks_cap) {
      // SAFETY: `blocks_ptr` was allocated with `layout` in `self.alloc`.
      unsafe {
        self.alloc.deallocate(self.blocks_ptr.cast::<u8>(), layout);
      }
    }
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn task_storage_inline_and_heap_roundtrip() {
    let alloc = crate::alloc::test_alloc();
    let mut block =
      TaskBlock { inline: [MaybeUninit::uninit(); TASK_INLINE_WORDS] };
    let block_ptr = NonNull::from(&mut block);

    let val: u64 = kani::any();
    let mut storage = TaskStorage::empty();
    let ptr = unsafe { storage.init(val, Some(block_ptr), &alloc) }.unwrap();
    assert!(storage.heap.is_none());
    assert_eq!(unsafe { *ptr }, val);
    let detached = storage.detach_for_drop(Some(block_ptr), &alloc);
    drop(detached);

    let big_val: u8 = kani::any();
    let mut big_storage = TaskStorage::empty();
    let big = [big_val; TASK_INLINE_BYTES + 8];
    let big_ptr =
      unsafe { big_storage.init(big, Some(block_ptr), &alloc) }.unwrap();
    assert!(big_storage.heap.is_some());
    assert_eq!(unsafe { (*big_ptr)[0] }, big_val);
    let detached_big = big_storage.detach_for_drop(Some(block_ptr), &alloc);
    drop(detached_big);
  }
}
