//! Pluggable memory allocation for `lio`.
//!
//! `lio` uses Rust's standard [`Allocator`] trait
//! directly, alongside [`Arena`], a bump allocator backed by any [`Allocator`].
//!
//! Pass a custom allocator to [`Lio::new_with_allocator`](crate::Lio::new_with_allocator)
//! (or [`Lio::with_allocator`](crate::Lio::with_allocator)) to route all core
//! driver bookkeeping through it.

mod arena;
mod collections;

pub use arena::Arena;
pub(crate) use collections::{
  AllocDeque, AllocRc, AllocWeak, try_box_in, try_vec_resize_with,
  try_vec_with_capacity_in,
};

use std::alloc::{AllocError, Allocator, Global, Layout};
use std::any::TypeId;
use std::cell::Cell;
use std::fmt;
use std::ptr::{self, NonNull};

#[inline]
pub(crate) fn dangling_ptr(align: usize) -> NonNull<u8> {
  // SAFETY: `align` comes from `Layout::align()`, which is non-zero.
  unsafe { NonNull::new_unchecked(core::ptr::without_provenance_mut(align)) }
}

/// Aborts the operation via panic when an infallible allocation fails.
#[cold]
#[inline(never)]
pub(crate) fn oom(layout: Layout) -> ! {
  panic!(
    "memory allocation of {} bytes (align {}) failed",
    layout.size(),
    layout.align()
  );
}

// ============================================================================
// Internal 8-byte type-erased allocator handle
// ============================================================================

type AllocateFn =
  unsafe fn(NonNull<AllocHeader>, Layout) -> Result<NonNull<[u8]>, AllocError>;
type DeallocateFn = unsafe fn(NonNull<AllocHeader>, NonNull<u8>, Layout);
type GrowFn = unsafe fn(
  NonNull<AllocHeader>,
  NonNull<u8>,
  Layout,
  Layout,
) -> Result<NonNull<[u8]>, AllocError>;
type DropBoxFn = unsafe fn(NonNull<AllocHeader>);

struct AllocVTable {
  allocate: AllocateFn,
  deallocate: DeallocateFn,
  grow: GrowFn,
  drop_box: DropBoxFn,
}

#[repr(C)]
struct AllocHeader {
  rc: Cell<usize>,
  vtable: &'static AllocVTable,
}

#[repr(C)]
struct ErasedAllocBox<A> {
  header: AllocHeader,
  alloc: A,
}

unsafe fn vtable_allocate<A: Allocator>(
  ptr: NonNull<AllocHeader>,
  layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>().as_ptr();
  // SAFETY: `ptr` points to a live `ErasedAllocBox<A>` with full allocation
  // provenance; projecting directly to `.alloc` avoids creating a reference
  // covering `header`.
  let alloc = unsafe { &(*box_ptr).alloc };
  alloc.allocate(layout)
}

unsafe fn vtable_deallocate<A: Allocator>(
  ptr: NonNull<AllocHeader>,
  block: NonNull<u8>,
  layout: Layout,
) {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>().as_ptr();
  // SAFETY: as in `vtable_allocate`, and caller upholds `Allocator::deallocate`.
  let alloc = unsafe { &(*box_ptr).alloc };
  // SAFETY: caller guarantees `block` was allocated by this allocator with `layout`.
  unsafe { alloc.deallocate(block, layout) };
}

unsafe fn vtable_grow<A: Allocator>(
  ptr: NonNull<AllocHeader>,
  block: NonNull<u8>,
  old_layout: Layout,
  new_layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>().as_ptr();
  // SAFETY: as in `vtable_allocate`.
  let alloc = unsafe { &(*box_ptr).alloc };
  // SAFETY: caller upholds `Allocator::grow`.
  unsafe { alloc.grow(block, old_layout, new_layout) }
}

unsafe fn vtable_drop_box<A: Allocator>(ptr: NonNull<AllocHeader>) {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>().as_ptr();
  // SAFETY: `rc` reached 0 so no other handle or reference to `ErasedAllocBox<A>`
  // exists. Moving `alloc` onto the stack leaves no live values in the box.
  let alloc = unsafe { ptr::read(&raw const (*box_ptr).alloc) };
  // SAFETY: `ptr` was allocated by `alloc` with `Layout::new::<ErasedAllocBox<A>>()`
  // and retains the full allocation's provenance.
  unsafe {
    alloc.deallocate(ptr.cast::<u8>(), Layout::new::<ErasedAllocBox<A>>());
  }
  drop(alloc);
}

fn vtable_for<A: Allocator>() -> &'static AllocVTable {
  &AllocVTable {
    allocate: vtable_allocate::<A>,
    deallocate: vtable_deallocate::<A>,
    grow: vtable_grow::<A>,
    drop_box: vtable_drop_box::<A>,
  }
}

/// Internal single-threaded, 8-byte type-erased [`Allocator`] handle.
///
/// `None` is the [`Global`] fast path (zero allocation, zero indirection).
/// `Some(ptr)` points to a refcounted [`ErasedAllocBox`] allocated inside `A`
/// itself.
pub(crate) struct AllocHandle(Option<NonNull<AllocHeader>>);

const _: () = assert!(
  size_of::<AllocHandle>() == size_of::<*const ()>(),
  "AllocHandle must be pointer-sized"
);

impl AllocHandle {
  /// Returns the zero-cost handle for [`Global`].
  #[inline]
  pub(crate) const fn global() -> Self {
    Self(None)
  }

  /// Wraps `alloc` in a refcounted handle.
  ///
  /// When `A` is [`Global`], returns [`AllocHandle::global`] without allocating.
  pub(crate) fn new<A: Allocator + 'static>(
    alloc: A,
  ) -> Result<Self, AllocError> {
    if TypeId::of::<A>() == TypeId::of::<Global>() {
      return Ok(Self::global());
    }
    let layout = Layout::new::<ErasedAllocBox<A>>();
    let raw = alloc.allocate(layout)?.cast::<ErasedAllocBox<A>>();
    let boxed = ErasedAllocBox {
      header: AllocHeader { rc: Cell::new(1), vtable: vtable_for::<A>() },
      alloc,
    };
    // SAFETY: `raw` is a fresh allocation properly aligned and sized for
    // `ErasedAllocBox<A>`.
    unsafe { raw.as_ptr().write(boxed) };
    Ok(Self(Some(raw.cast::<AllocHeader>())))
  }
}

// SAFETY: `AllocHandle` delegates to `Global` when `None` and to the refcounted
// `A: Allocator` when `Some`. Cloning an `AllocHandle` only bumps its reference
// count, so memory allocated through it remains valid until deallocated or the
// last handle drops.
unsafe impl Allocator for AllocHandle {
  #[inline]
  fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
    match self.0 {
      None => Global.allocate(layout),
      Some(ptr) => {
        // SAFETY: `ptr` points to a live `ErasedAllocBox<A>`.
        let func = unsafe { (*ptr.as_ptr()).vtable.allocate };
        // SAFETY: `ptr` is valid for `func`.
        unsafe { func(ptr, layout) }
      }
    }
  }

  #[inline]
  unsafe fn deallocate(&self, block: NonNull<u8>, layout: Layout) {
    match self.0 {
      None => {
        // SAFETY: caller upholds `Allocator::deallocate`.
        unsafe { Global.deallocate(block, layout) };
      }
      Some(ptr) => {
        // SAFETY: `ptr` points to a live `ErasedAllocBox<A>`.
        let func = unsafe { (*ptr.as_ptr()).vtable.deallocate };
        // SAFETY: `ptr` is valid for `func` and caller upholds
        // `Allocator::deallocate`.
        unsafe { func(ptr, block, layout) };
      }
    }
  }

  #[inline]
  unsafe fn grow(
    &self,
    block: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
  ) -> Result<NonNull<[u8]>, AllocError> {
    match self.0 {
      None => {
        // SAFETY: caller upholds `Allocator::grow`.
        unsafe { Global.grow(block, old_layout, new_layout) }
      }
      Some(ptr) => {
        // SAFETY: `ptr` points to a live `ErasedAllocBox<A>`.
        let func = unsafe { (*ptr.as_ptr()).vtable.grow };
        // SAFETY: `ptr` is valid for `func` and caller upholds
        // `Allocator::grow`.
        unsafe { func(ptr, block, old_layout, new_layout) }
      }
    }
  }
}

impl Default for AllocHandle {
  #[inline]
  fn default() -> Self {
    Self::global()
  }
}

impl AllocHandle {
  #[cold]
  #[inline(never)]
  unsafe fn clone_custom(ptr: NonNull<AllocHeader>) {
    // SAFETY: `ptr` points to a live `AllocHeader`; only the `rc` cell is
    // accessed.
    unsafe {
      let rc = &(*ptr.as_ptr()).rc;
      let next = match rc.get().checked_add(1) {
        Some(next) => next,
        None => panic!("AllocHandle reference count overflow"),
      };
      rc.set(next);
    }
  }

  #[cold]
  #[inline(never)]
  unsafe fn drop_custom(ptr: NonNull<AllocHeader>) {
    // SAFETY: `ptr` points to a live `AllocHeader`. The borrow of `rc` ends
    // before `drop_box` runs.
    let remaining = unsafe {
      let rc = &(*ptr.as_ptr()).rc;
      let next = rc.get() - 1;
      rc.set(next);
      next
    };
    if remaining == 0 {
      // SAFETY: `remaining == 0` means no other `AllocHandle` exists.
      let drop_box = unsafe { (*ptr.as_ptr()).vtable.drop_box };
      // SAFETY: `ptr` was created by `AllocHandle::new` and has no remaining
      // live references.
      unsafe { drop_box(ptr) };
    }
  }
}

impl Clone for AllocHandle {
  #[inline]
  fn clone(&self) -> Self {
    if let Some(ptr) = self.0 {
      // SAFETY: `ptr` points to a live `AllocHeader`.
      unsafe { Self::clone_custom(ptr) };
    }
    Self(self.0)
  }
}

impl Drop for AllocHandle {
  #[inline]
  fn drop(&mut self) {
    if let Some(ptr) = self.0 {
      // SAFETY: `ptr` points to a live `AllocHeader`.
      unsafe { Self::drop_custom(ptr) };
    }
  }
}

impl fmt::Debug for AllocHandle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self.0 {
      None => f.write_str("AllocHandle(Global)"),
      Some(_) => f.write_str("AllocHandle(Custom)"),
    }
  }
}

#[cfg(test)]
mod tests;
