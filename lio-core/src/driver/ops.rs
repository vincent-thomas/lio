use alloc_crate::vec::Vec;
use core::alloc::{AllocError, Allocator, Layout};
use core::mem::MaybeUninit;
use core::ptr::NonNull;

use crate::alloc::{AllocDeque, AllocHandle, AllocRc};
use crate::backend::sys::Cqe;
use crate::buf::{BufPoolInner, RecvBuf, ReplenishFn};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::{DriverLease, FixedSlot, Handle, RawCloseFn, RawHandle};
use crate::slab::{SlabKey, SlotPool};

const INLINE_WORDS: usize = 16;
const INLINE_BYTES: usize = INLINE_WORDS * size_of::<u64>();
const INLINE_ALIGN: usize = align_of::<u64>();

#[repr(C, align(8))]
pub(crate) struct OpBlock {
  inline: [MaybeUninit<u64>; INLINE_WORDS],
}

pub(crate) struct PinnedState {
  heap: Option<(NonNull<u8>, Layout)>,
  drop_fn: Option<unsafe fn(*mut u8)>,
}

impl PinnedState {
  pub(crate) const fn empty() -> Self {
    Self { heap: None, drop_fn: None }
  }

  /// # Safety
  ///
  /// `inline_block` must belong exclusively to this op slot and not be aliased.
  pub(crate) unsafe fn store<S: 'static>(
    &mut self,
    value: S,
    inline_block: NonNull<OpBlock>,
    alloc: &AllocHandle,
  ) -> *mut S {
    assert!(self.drop_fn.is_none(), "PinnedState already occupied");
    let layout = Layout::new::<S>();
    let ptr = if layout.size() == 0 {
      NonNull::<S>::dangling().as_ptr()
    } else if layout.size() <= INLINE_BYTES && layout.align() <= INLINE_ALIGN {
      inline_block.as_ptr().cast::<S>()
    } else {
      let Ok(raw) = alloc.allocate(layout) else {
        crate::alloc::oom(layout);
      };
      let base = raw.cast::<u8>();
      self.heap = Some((base, layout));
      base.as_ptr().cast::<S>()
    };
    // SAFETY: `ptr` is aligned and sized for `S` (or dangling for ZST).
    unsafe { ptr.write(value) };
    self.drop_fn = Some(drop_in_place_erased::<S>);
    ptr
  }

  #[inline]
  pub(crate) fn raw_ptr(&self, inline_block: NonNull<OpBlock>) -> *mut u8 {
    match self.heap {
      Some((ptr, _)) => ptr.as_ptr(),
      None => inline_block.as_ptr().cast::<u8>(),
    }
  }

  /// # Safety
  ///
  /// Must hold a live value of type `S` stored via `store::<S>` with the same
  /// `inline_block`.
  pub(crate) unsafe fn take<S: 'static>(
    &mut self,
    inline_block: NonNull<OpBlock>,
    alloc: &AllocHandle,
  ) -> S {
    assert!(self.drop_fn.is_some(), "PinnedState::take on empty slot");
    self.drop_fn = None;
    let ptr = if size_of::<S>() == 0 {
      NonNull::<S>::dangling().as_ptr()
    } else {
      self.raw_ptr(inline_block).cast::<S>()
    };
    // SAFETY: caller guarantees `S` matches the stored type.
    let val = unsafe { ptr.read() };
    if let Some((heap_ptr, layout)) = self.heap.take() {
      // SAFETY: `heap_ptr` was allocated with `layout` in `alloc`.
      unsafe { alloc.deallocate(heap_ptr, layout) };
    }
    val
  }

  /// # Safety
  ///
  /// `inline_block` must match `store`, with no live borrows into the stored
  /// value.
  pub(crate) unsafe fn drop_stored(
    &mut self,
    inline_block: NonNull<OpBlock>,
    alloc: &AllocHandle,
  ) {
    if let Some(drop_fn) = self.drop_fn.take() {
      let ptr = self.raw_ptr(inline_block);
      // SAFETY: `drop_fn` matches the type written by `store`.
      unsafe { drop_fn(ptr) };
    }
    if let Some((heap_ptr, layout)) = self.heap.take() {
      // SAFETY: `heap_ptr` was allocated with `layout` in `alloc`.
      unsafe { alloc.deallocate(heap_ptr, layout) };
    }
  }
}

unsafe fn drop_in_place_erased<S>(ptr: *mut u8) {
  let typed = if size_of::<S>() == 0 {
    NonNull::<S>::dangling().as_ptr()
  } else {
    ptr.cast::<S>()
  };
  // SAFETY: `typed` points to a live `S` (or is aligned dangling for ZST).
  unsafe { core::ptr::drop_in_place(typed) };
}

#[derive(Clone, Debug, Default)]
pub(crate) enum RacedCleanup {
  #[default]
  None,
  CloseRawHandle,
  FixedTarget(Handle),
  CloseAllocatedFixed,
  ClosedFixed(FixedSlot),
  ReplenishBuf {
    group: u16,
  },
}

pub(crate) const NO_IDX: u32 = u32::MAX;

pub(crate) enum OpKind {
  Empty,
  Single {
    cqe: Option<Cqe>,
    cleanup: RacedCleanup,
    in_backend: bool,
    cancelled: bool,
    abandoned: bool,
    batch_leader: u32,
  },
  Multi {
    cqes: AllocDeque<Cqe>,
    terminal: Option<Cqe>,
    cleanup: RacedCleanup,
    in_backend: bool,
    cancelled: bool,
    abandoned: bool,
  },
  Timer {
    fired: bool,
    cancelled: bool,
    abandoned: bool,
  },
}

pub(crate) struct OpSlot {
  pub(crate) state: PinnedState,
  pub(crate) kind: OpKind,
  pub(crate) parent_task: SlabKey,
  pub(crate) batch_remaining: u32,
}

impl OpSlot {
  pub(crate) fn new() -> Self {
    Self {
      state: PinnedState::empty(),
      kind: OpKind::Empty,
      parent_task: SlabKey::from_u64(u64::MAX),
      batch_remaining: 0,
    }
  }
}

pub(crate) struct OpPool {
  pub(crate) slots: SlotPool<OpSlot>,
  blocks_ptr: NonNull<OpBlock>,
  blocks_cap: usize,
  alloc: AllocHandle,
}

impl OpPool {
  pub(crate) fn try_new_in(
    cap: usize,
    alloc: AllocHandle,
  ) -> core::result::Result<Self, AllocError> {
    let slots =
      SlotPool::try_with_capacity_in(
        cap,
        alloc.clone(),
        |_| Ok(OpSlot::new()),
      )?;
    let blocks_layout =
      Layout::array::<OpBlock>(cap).map_err(|_| AllocError)?;
    let blocks_ptr = if cap == 0 {
      NonNull::dangling()
    } else {
      alloc.allocate(blocks_layout)?.cast::<OpBlock>()
    };
    Ok(Self { slots, blocks_ptr, blocks_cap: cap, alloc })
  }

  #[inline]
  pub(crate) fn inline_block(&self, slot_idx: u32) -> NonNull<OpBlock> {
    // SAFETY: `self.slots` never grows beyond `blocks_ptr`'s capacity.
    unsafe {
      NonNull::new_unchecked(self.blocks_ptr.as_ptr().add(slot_idx as usize))
    }
  }

  #[inline]
  pub(crate) fn can_alloc(&self, count: usize) -> bool {
    self.slots.has_free_slots(count)
  }

  #[inline]
  pub(crate) fn max_capacity(&self) -> usize {
    self.slots.max_capacity()
  }

  #[inline]
  pub(crate) fn slots_peek_next(&self) -> u32 {
    self.slots.peek_free().unwrap_or(NO_IDX)
  }

  pub(crate) fn alloc_slot(
    &mut self,
  ) -> Option<(SlabKey, NonNull<OpBlock>, &mut OpSlot)> {
    let blocks_ptr = self.blocks_ptr;
    let (key, slot) = self.slots.allocate()?;
    // SAFETY: `self.slots` never grows beyond `blocks_ptr`'s capacity.
    let block = unsafe {
      NonNull::new_unchecked(blocks_ptr.as_ptr().add(key.slot() as usize))
    };
    Some((key, block, slot))
  }

  pub(crate) fn release_slot(&mut self, key: SlabKey) {
    let block = self.inline_block(key.slot());
    if let Some(slot) = self.slots.get_mut(key) {
      // SAFETY: operation has retired, so no kernel or user borrow remains.
      unsafe { slot.state.drop_stored(block, &self.alloc) };
      slot.kind = OpKind::Empty;
      slot.batch_remaining = 0;
    }
    let _ = self.slots.try_remove(key);
  }
}

impl Drop for OpPool {
  fn drop(&mut self) {
    if self.blocks_cap > 0
      && let Ok(layout) = Layout::array::<OpBlock>(self.blocks_cap)
    {
      // SAFETY: `blocks_ptr` was allocated with `layout` in `self.alloc`.
      unsafe { self.alloc.deallocate(self.blocks_ptr.cast::<u8>(), layout) };
    }
  }
}

pub(crate) struct FixedTable {
  base: u32,
  count: u32,
  free: Vec<u32, AllocHandle>,
  pending_closes: Vec<FixedSlot, AllocHandle>,
}

impl FixedTable {
  pub(crate) fn try_new_in(
    base: u32,
    count: u32,
    alloc: AllocHandle,
  ) -> core::result::Result<Self, AllocError> {
    let mut free =
      crate::alloc::try_vec_with_capacity_in(count as usize, alloc.clone())?;
    for idx in (base..base + count).rev() {
      free.push(idx);
    }
    let pending_closes = Vec::new_in(alloc);
    Ok(Self { base, count, free, pending_closes })
  }

  #[inline]
  pub(crate) fn owns(&self, slot: FixedSlot) -> bool {
    let raw = slot.as_raw();
    raw >= self.base && raw < self.base + self.count
  }

  #[inline]
  pub(crate) fn free_len(&self) -> usize {
    self.free.len()
  }

  #[inline]
  pub(crate) fn alloc(&mut self) -> Option<FixedSlot> {
    let idx = self.free.pop()?;
    // SAFETY: `idx < count` comes from this driver's fixed-slot table.
    Some(unsafe { FixedSlot::from_raw(idx) })
  }

  #[inline]
  pub(crate) fn release_unused(&mut self, slot: FixedSlot) {
    self.free.push(slot.as_raw());
  }

  #[inline]
  pub(crate) fn enqueue_close(&mut self, slot: FixedSlot) {
    self.pending_closes.push(slot);
  }

  #[inline]
  pub(crate) fn pop_pending_close(&mut self) -> Option<FixedSlot> {
    self.pending_closes.pop()
  }
}

pub(crate) struct BufGroupTable {
  groups: Vec<(u16, AllocRc<BufPoolInner>), AllocHandle>,
  alloc: AllocHandle,
}

impl BufGroupTable {
  pub(crate) fn new_in(alloc: AllocHandle) -> Self {
    Self { groups: Vec::new_in(alloc.clone()), alloc }
  }

  pub(crate) fn insert(
    &mut self,
    group: u16,
    buf_size: u32,
    count: u16,
    driver_ctx: *mut (),
    replenish: ReplenishFn,
  ) -> Result<AllocRc<BufPoolInner>> {
    if self.groups.iter().any(|(g, _)| *g == group) {
      return Err(Error::new(ErrorKind::AlreadyExists));
    }
    let total = (buf_size as usize)
      .checked_mul(usize::from(count))
      .ok_or_else(|| Error::new(ErrorKind::InvalidInput))?;
    if total == 0 {
      return Err(Error::with_reason(
        ErrorKind::InvalidInput,
        Reason::EmptyBuffer,
      ));
    }
    let raw_pool = BufPoolInner::try_new_in(
      buf_size,
      count,
      group,
      driver_ctx,
      replenish,
      self.alloc.clone(),
    )
    .map_err(|AllocError| Error::new(ErrorKind::OutOfMemory))?;
    let pool = AllocRc::try_new_in(raw_pool, self.alloc.clone())
      .map_err(|AllocError| Error::new(ErrorKind::OutOfMemory))?;
    self.groups.push((group, pool.clone()));
    Ok(pool)
  }

  pub(crate) fn remove(&mut self, group: u16) -> Option<AllocRc<BufPoolInner>> {
    let pos = self.groups.iter().position(|(g, _)| *g == group)?;
    let (_, pool) = self.groups.remove(pos);
    pool.detach();
    Some(pool)
  }

  pub(crate) fn resolve(&self, group: u16, cqe: Cqe) -> Result<RecvBuf> {
    let bytes = cqe.result?;
    let Some(buf_id) = cqe.buf_id() else {
      return Err(Error::with_reason(
        ErrorKind::InvalidData,
        Reason::NoProvidedBuf,
      ));
    };
    let (_, pool) = self
      .groups
      .iter()
      .find(|(g, _)| *g == group)
      .ok_or_else(|| Error::new(ErrorKind::NotFound))?;
    if buf_id >= pool.count() || bytes > pool.buf_size() as usize {
      return Err(Error::new(ErrorKind::InvalidData));
    }
    Ok(RecvBuf::new(pool.clone(), buf_id, bytes as u32))
  }

  pub(crate) fn detach_all(&mut self) {
    for (_, pool) in &self.groups {
      pool.detach();
    }
    self.groups.clear();
  }
}

pub(crate) fn cleanup_raced_cqe(
  cqe: Cqe,
  cleanup: &RacedCleanup,
  raw_close: RawCloseFn,
  fixed: &mut FixedTable,
  buf_groups: &BufGroupTable,
  lease: &AllocRc<DriverLease>,
  alloc: &AllocHandle,
) {
  match cleanup {
    RacedCleanup::None => {}
    RacedCleanup::CloseRawHandle => {
      if let Ok(raw) = cqe.result {
        // SAFETY: `cqe` created a fresh OS handle whose ticket was abandoned.
        unsafe { raw_close.call(RawHandle(raw as u64)) };
      }
    }
    RacedCleanup::FixedTarget(handle) => {
      handle.mark_fixed_opened(cqe.result.is_ok());
      if cqe.result.is_err()
        && let Some(slot) = handle.fixed_slot()
      {
        fixed.release_unused(slot);
      }
    }
    RacedCleanup::CloseAllocatedFixed => {
      if let Ok(idx) = cqe.result {
        // SAFETY: `idx` is a fixed-file slot allocated by the kernel.
        let slot = unsafe { FixedSlot::from_raw(idx as u32) };
        let h = Handle::from_fixed_in(slot, true, lease.clone(), alloc.clone());
        drop(h);
      }
    }
    RacedCleanup::ClosedFixed(slot) => {
      if fixed.owns(*slot) {
        fixed.release_unused(*slot);
      }
    }
    RacedCleanup::ReplenishBuf { group } => {
      drop(buf_groups.resolve(*group, cqe));
    }
  }
}

pub(crate) type ErasedBuildFn =
  unsafe fn(
    *mut u8,
    *const (),
    &AllocHandle,
  ) -> Result<crate::backend::sys::SysOp<'static>>;
