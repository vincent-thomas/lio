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
pub struct OpBlock {
  inline: [MaybeUninit<u64>; INLINE_WORDS],
}

pub struct PinnedState {
  heap: Option<(NonNull<u8>, Layout)>,
  drop_fn: Option<unsafe fn(*mut u8)>,
}

impl PinnedState {
  #[cfg_attr(kani, kani::ensures(|res: &Self| res.heap.is_none() && res.drop_fn.is_none()))]
  pub(crate) const fn empty() -> Self {
    Self { heap: None, drop_fn: None }
  }

  /// # Safety
  ///
  /// `inline_block` must belong exclusively to this op slot and not be aliased.
  #[inline]
  pub(crate) unsafe fn store<S: 'static>(
    &mut self,
    value: S,
    inline_block: Option<NonNull<OpBlock>>,
    alloc: &AllocHandle,
  ) -> *mut S {
    assert!(self.drop_fn.is_none(), "PinnedState already occupied");
    let layout = Layout::new::<S>();
    let ptr = if layout.size() == 0 {
      NonNull::<S>::dangling().as_ptr()
    } else if layout.size() <= INLINE_BYTES
      && layout.align() <= INLINE_ALIGN
      && let Some(block) = inline_block
    {
      block.as_ptr().cast::<S>()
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
  pub(crate) fn raw_ptr(
    &self,
    inline_block: Option<NonNull<OpBlock>>,
  ) -> *mut u8 {
    if let Some((ptr, _)) = self.heap {
      ptr.as_ptr()
    } else if let Some(block) = inline_block {
      block.as_ptr().cast::<u8>()
    } else {
      NonNull::<u8>::dangling().as_ptr()
    }
  }

  /// # Safety
  ///
  /// Must hold a live value of type `S` stored via `store::<S>` with the same
  /// `inline_block`.
  #[inline]
  pub(crate) unsafe fn take<S: 'static>(
    &mut self,
    inline_block: Option<NonNull<OpBlock>>,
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
  #[inline]
  pub(crate) unsafe fn drop_stored(
    &mut self,
    inline_block: Option<NonNull<OpBlock>>,
    alloc: &AllocHandle,
  ) {
    struct HeapDeallocGuard<'a> {
      heap: Option<(NonNull<u8>, Layout)>,
      alloc: &'a AllocHandle,
    }
    impl Drop for HeapDeallocGuard<'_> {
      fn drop(&mut self) {
        if let Some((heap_ptr, layout)) = self.heap.take() {
          // SAFETY: `heap_ptr` was allocated with `layout` in `self.alloc`.
          unsafe { self.alloc.deallocate(heap_ptr, layout) };
        }
      }
    }

    let ptr = self.raw_ptr(inline_block);
    let _guard = HeapDeallocGuard { heap: self.heap.take(), alloc };
    if let Some(drop_fn) = self.drop_fn.take() {
      // SAFETY: `drop_fn` matches the type written by `store`.
      unsafe { drop_fn(ptr) };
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
pub enum RacedCleanup {
  #[default]
  None,
  CloseRawHandle,
  FixedTarget(Handle),
  CloseAllocatedFixed,
  ClosedFixed(FixedSlot),
  MarkClosedInRing(Handle),
  ReplenishBuf {
    group: u16,
  },
}

pub const NO_IDX: u32 = u32::MAX;

pub enum OpKind {
  Empty,
  Single {
    cqe: Option<Cqe>,
    cleanup: RacedCleanup,
    in_backend: bool,
    cancelled: bool,
    ownership: crate::driver::op_flags::SingleOwnership,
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

impl OpKind {
  #[inline]
  pub(crate) const fn is_in_backend(&self) -> bool {
    matches!(
      self,
      Self::Single { in_backend: true, .. }
        | Self::Multi { in_backend: true, .. }
    )
  }
}

pub struct OpSlot {
  pub(crate) state: PinnedState,
  pub(crate) kind: OpKind,
  pub(crate) parent_task: SlabKey,
  pub(crate) batch_remaining: u32,
  pub(crate) turn_batch_idx: u32,
}

impl OpSlot {
  pub(crate) fn new() -> Self {
    Self {
      state: PinnedState::empty(),
      kind: OpKind::Empty,
      parent_task: SlabKey::from_u64(u64::MAX),
      batch_remaining: 0,
      turn_batch_idx: NO_IDX,
    }
  }
}

pub struct OpPool {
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
      )?
      .with_wrapping_generation();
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
  pub(crate) fn inline_block(&self, slot_idx: u32) -> Option<NonNull<OpBlock>> {
    let idx = slot_idx as usize;
    if idx < self.blocks_cap {
      // SAFETY: `idx < blocks_cap` lies within the `blocks_ptr` allocation.
      Some(unsafe { NonNull::new_unchecked(self.blocks_ptr.as_ptr().add(idx)) })
    } else {
      None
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
  ) -> Option<(SlabKey, Option<NonNull<OpBlock>>, &mut OpSlot)> {
    let blocks_ptr = self.blocks_ptr;
    let blocks_cap = self.blocks_cap;
    let (key, slot) = self.slots.allocate()?;
    slot.turn_batch_idx = NO_IDX;
    let idx = key.slot() as usize;
    let block = if idx < blocks_cap {
      // SAFETY: `idx < blocks_cap` lies within the `blocks_ptr` allocation.
      Some(unsafe { NonNull::new_unchecked(blocks_ptr.as_ptr().add(idx)) })
    } else {
      None
    };
    Some((key, block, slot))
  }

  pub(crate) fn release_slot(&mut self, key: SlabKey) {
    struct RemoveGuard<'a> {
      slots: &'a mut SlotPool<OpSlot>,
      key: SlabKey,
    }
    impl Drop for RemoveGuard<'_> {
      fn drop(&mut self) {
        let _ = self.slots.try_remove(self.key);
      }
    }

    let block = self.inline_block(key.slot());
    let alloc = self.alloc.clone();
    let guard = RemoveGuard { slots: &mut self.slots, key };
    if let Some(slot) = guard.slots.get_mut(key) {
      slot.kind = OpKind::Empty;
      slot.batch_remaining = 0;
      slot.turn_batch_idx = NO_IDX;
      // SAFETY: operation has retired, so no kernel or user borrow remains.
      unsafe { slot.state.drop_stored(block, &alloc) };
    }
    drop(guard);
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

pub use super::fixed_table::FixedTable;

pub struct BufGroupTable {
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

  pub(crate) fn contains(&self, group: u16) -> bool {
    self.groups.iter().any(|(g, _)| *g == group)
  }

  pub(crate) fn remove(&mut self, group: u16) -> Option<AllocRc<BufPoolInner>> {
    let pos = self.groups.iter().position(|(g, _)| *g == group)?;
    let (_, pool) = self.groups.remove(pos);
    pool.detach();
    Some(pool)
  }

  pub(crate) fn detach_only(&self) {
    for (_, pool) in &self.groups {
      pool.detach();
    }
  }

  pub(crate) fn resolve(&self, group: u16, cqe: Cqe) -> Result<RecvBuf> {
    let bytes = match cqe.result {
      Ok(bytes) => bytes,
      Err(err) => {
        if let Some(buf_id) = cqe.buf_id()
          && let Some((_, pool)) = self.groups.iter().find(|(g, _)| *g == group)
          && buf_id < pool.count()
        {
          drop(RecvBuf::new(pool.clone(), buf_id, 0));
        }
        return Err(err);
      }
    };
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

pub fn cleanup_raced_cqe(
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
      if let Some(slot) = handle.fixed_slot() {
        let mut has_target = true;
        crate::driver::op_flags::release_fixed_target_on_err(
          cqe.result.is_ok(),
          &mut has_target,
          slot,
          fixed,
        );
      }
    }
    RacedCleanup::CloseAllocatedFixed => {
      if let Ok(idx) = cqe.result {
        // SAFETY: `idx` is a fixed-file slot allocated by the kernel.
        let slot = unsafe { FixedSlot::from_raw(idx as u32) };
        let h = Handle::from_fixed_in(
          slot,
          true,
          false,
          lease.clone(),
          alloc.clone(),
        );
        drop(h);
      }
    }
    RacedCleanup::ClosedFixed(slot) => {
      let (cqe_ok, retry) = match &cqe.result {
        Ok(_) => (true, false),
        Err(err) => (
          false,
          matches!(
            err.kind(),
            crate::ErrorKind::Interrupted
              | crate::ErrorKind::WouldBlock
              | crate::ErrorKind::Cancelled
              | crate::ErrorKind::OutOfMemory
          ),
        ),
      };
      crate::driver::op_flags::cleanup_closed_fixed_slot(
        cqe_ok, retry, *slot, fixed,
      );
    }
    RacedCleanup::MarkClosedInRing(handle) => {
      if cqe.result.is_ok() {
        handle.mark_closed_in_ring();
      }
    }
    RacedCleanup::ReplenishBuf { group } => {
      drop(buf_groups.resolve(*group, cqe));
    }
  }
}

pub type ErasedBuildFn =
  unsafe fn(
    *mut u8,
    *const (),
    &AllocHandle,
  ) -> Result<crate::backend::sys::SysOp<'static>>;

#[cfg(test)]
mod tests {
  use core::alloc::{AllocError, Allocator, Layout};
  use core::cell::Cell;
  use core::ptr::NonNull;

  use super::*;
  use crate::alloc::{AllocHandle, test_alloc};

  #[test]
  fn op_pool_inline_block_bounds_checked_and_heap_fallback() {
    let alloc = test_alloc();
    let mut pool = OpPool::try_new_in(2, alloc.clone()).unwrap();
    assert!(pool.inline_block(0).is_some());
    assert!(pool.inline_block(1).is_some());
    assert!(pool.inline_block(2).is_none());
    assert!(pool.inline_block(u32::MAX).is_none());

    // Boundary check for `alloc_slot`: when `slot == blocks_cap`, block is `None`.
    let saved_cap = pool.blocks_cap;
    pool.blocks_cap = 0;
    let (key, block, _) = pool.alloc_slot().unwrap();
    assert_eq!(key.slot(), 0);
    assert!(block.is_none());
    pool.blocks_cap = saved_cap;
    pool.release_slot(key);

    let mut state = PinnedState::empty();
    // SAFETY: `inline_block` is `None`, forcing heap storage.
    let _ptr = unsafe { state.store(0xDEAD_BEEFu64, None, &alloc) };
    assert!(state.heap.is_some());
    // SAFETY: matches `store::<u64>` above.
    let val = unsafe { state.take::<u64>(None, &alloc) };
    assert_eq!(val, 0xDEAD_BEEF);
    assert!(state.heap.is_none());
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn pinned_state_drop_stored_deallocates_heap_on_unwind() {
    struct CountingAlloc {
      inner: AllocHandle,
      live: alloc_crate::rc::Rc<Cell<usize>>,
    }
    // SAFETY: delegates to `inner` while counting live allocations.
    unsafe impl Allocator for CountingAlloc {
      fn allocate(
        &self,
        layout: Layout,
      ) -> core::result::Result<NonNull<[u8]>, AllocError> {
        let ptr = self.inner.allocate(layout)?;
        self.live.set(self.live.get() + 1);
        Ok(ptr)
      }

      unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.live.set(self.live.get() - 1);
        // SAFETY: forwarded to `inner` with the original pointer and layout.
        unsafe { self.inner.deallocate(ptr, layout) };
      }
    }

    struct PanicOnDrop(#[allow(dead_code)] [u64; INLINE_WORDS + 1]);
    impl Drop for PanicOnDrop {
      fn drop(&mut self) {
        panic!("boom in drop");
      }
    }

    let live = alloc_crate::rc::Rc::new(Cell::new(0usize));
    let alloc = AllocHandle::new(CountingAlloc {
      inner: test_alloc(),
      live: live.clone(),
    })
    .unwrap();
    let before = live.get();

    let mut state = PinnedState::empty();
    // SAFETY: `None` forces heap allocation for `PanicOnDrop`.
    let _ =
      unsafe { state.store(PanicOnDrop([0; INLINE_WORDS + 1]), None, &alloc) };
    assert_eq!(live.get(), before + 1);

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      // SAFETY: matches `store::<PanicOnDrop>` above.
      unsafe { state.drop_stored(None, &alloc) };
    }));
    assert!(res.is_err());
    assert_eq!(live.get(), before);
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;
  use crate::alloc::test_alloc;

  #[kani::proof]
  fn pinned_state_inline_store_take() {
    let mut block = OpBlock { inline: [MaybeUninit::uninit(); INLINE_WORDS] };
    let mut state = PinnedState::empty();
    let val: u64 = kani::any();
    let alloc = test_alloc();
    let block_ptr = NonNull::from(&mut block);

    // SAFETY: `block` is exclusively owned for the duration of `state`.
    unsafe {
      let ptr = state.store(val, Some(block_ptr), &alloc);
      assert_eq!(*ptr, val);
      let taken = state.take::<u64>(Some(block_ptr), &alloc);
      assert_eq!(taken, val);
    }
  }

  #[kani::proof]
  fn pinned_state_zst_store_take() {
    let mut state = PinnedState::empty();
    let alloc = test_alloc();

    // SAFETY: ZST uses dangling pointer without heap allocation.
    unsafe {
      let _ = state.store((), None, &alloc);
      state.take::<()>(None, &alloc);
    }
  }

  #[kani::proof]
  fn pinned_state_inline_drop_stored() {
    let mut block = OpBlock { inline: [MaybeUninit::uninit(); INLINE_WORDS] };
    let mut state = PinnedState::empty();
    let val: u64 = kani::any();
    let alloc = test_alloc();
    let block_ptr = NonNull::from(&mut block);

    // SAFETY: `block` is exclusively owned for the duration of `state`.
    unsafe {
      let _ = state.store(val, Some(block_ptr), &alloc);
      state.drop_stored(Some(block_ptr), &alloc);
    }
  }

  #[kani::proof_for_contract(PinnedState::empty)]
  fn verify_pinned_state_empty_contract() {
    let _ = PinnedState::empty();
  }

  #[kani::proof]
  fn pinned_state_heap_store_take() {
    let mut state = PinnedState::empty();
    let val: u8 = kani::any();
    let big = [val; INLINE_BYTES + 8];
    let alloc = test_alloc();

    // SAFETY: `state` owns the heap-spilled allocation until `take`.
    unsafe {
      let ptr = state.store(big, None, &alloc);
      assert_eq!((*ptr)[0], val);
      assert_eq!((*ptr)[INLINE_BYTES + 7], val);
      let taken = state.take::<[u8; INLINE_BYTES + 8]>(None, &alloc);
      assert_eq!(taken[0], val);
    }
  }

  #[kani::proof]
  fn pinned_state_heap_drop_stored() {
    use core::cell::Cell;

    struct BigDrop {
      _pad: [u8; INLINE_BYTES + 8],
      drops: *const Cell<usize>,
    }
    impl Drop for BigDrop {
      fn drop(&mut self) {
        // SAFETY: `drops` outlives `state` in this harness.
        unsafe {
          let cell = &*self.drops;
          cell.set(cell.get() + 1);
        }
      }
    }

    let drops = Cell::new(0usize);
    let mut state = PinnedState::empty();
    let alloc = test_alloc();

    // SAFETY: `state` owns the heap-spilled allocation until `drop_stored`.
    unsafe {
      let _ = state.store(
        BigDrop { _pad: [0; INLINE_BYTES + 8], drops: &drops },
        None,
        &alloc,
      );
      state.drop_stored(None, &alloc);
    }
    assert_eq!(drops.get(), 1);
  }
}
