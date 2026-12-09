mod collections;
pub(crate) use collections::{
  AllocDeque, AllocRc, AllocWeak, try_box_in, try_vec_resize_with,
  try_vec_with_capacity_in,
};

use core::alloc::{AllocError, Allocator, Layout};
use core::any::TypeId;
use core::cell::Cell;
use core::fmt;
use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};

#[cold]
#[inline(never)]
pub(crate) fn oom(layout: Layout) -> ! {
  panic!(
    "memory allocation of {} bytes (align {}) failed",
    layout.size(),
    layout.align()
  );
}

type AllocateFn =
  unsafe fn(*const (), Layout) -> Result<NonNull<[u8]>, AllocError>;
type DeallocateFn = unsafe fn(*const (), NonNull<u8>, Layout);
type GrowFn = unsafe fn(
  *const (),
  NonNull<u8>,
  Layout,
  Layout,
) -> Result<NonNull<[u8]>, AllocError>;
type RefCountFn = unsafe fn(*const ());

struct AllocVTable {
  allocate: AllocateFn,
  deallocate: DeallocateFn,
  grow: GrowFn,
  clone_rc: RefCountFn,
  drop_rc: RefCountFn,
  is_static: bool,
}

#[repr(C)]
pub struct StaticAlloc<A> {
  vtable: &'static AllocVTable,
  alloc: A,
}

// SAFETY: `StaticAlloc` exposes only shared `&self` access to `vtable` and `alloc`.
unsafe impl<A: Sync> Sync for StaticAlloc<A> {}
// SAFETY: Moving `StaticAlloc<A>` across threads moves only `A` and a `'static` vtable reference.
unsafe impl<A: Send> Send for StaticAlloc<A> {}

unsafe fn static_allocate<A: Allocator>(
  ptr: *const (),
  layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
  let box_ptr = ptr.cast::<StaticAlloc<A>>();
  // SAFETY: `ptr` points to a `'static` `StaticAlloc<A>`.
  let alloc = unsafe { &(*box_ptr).alloc };
  alloc.allocate(layout)
}

unsafe fn static_deallocate<A: Allocator>(
  ptr: *const (),
  block: NonNull<u8>,
  layout: Layout,
) {
  let box_ptr = ptr.cast::<StaticAlloc<A>>();
  // SAFETY: `ptr` points to a `'static` `StaticAlloc<A>`.
  let alloc = unsafe { &(*box_ptr).alloc };
  // SAFETY: caller guarantees `block` was allocated by `alloc` with `layout`.
  unsafe { alloc.deallocate(block, layout) };
}

unsafe fn static_grow<A: Allocator>(
  ptr: *const (),
  block: NonNull<u8>,
  old_layout: Layout,
  new_layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
  let box_ptr = ptr.cast::<StaticAlloc<A>>();
  // SAFETY: `ptr` points to a `'static` `StaticAlloc<A>`.
  let alloc = unsafe { &(*box_ptr).alloc };
  // SAFETY: caller upholds `Allocator::grow`.
  unsafe { alloc.grow(block, old_layout, new_layout) }
}

unsafe fn static_noop_rc(_ptr: *const ()) {}

impl<A: Allocator + Sync> StaticAlloc<A> {
  pub const fn new(alloc: A) -> Self {
    Self {
      vtable: &AllocVTable {
        allocate: static_allocate::<A>,
        deallocate: static_deallocate::<A>,
        grow: static_grow::<A>,
        clone_rc: static_noop_rc,
        drop_rc: static_noop_rc,
        is_static: true,
      },
      alloc,
    }
  }

  #[inline]
  pub const fn handle(&'static self) -> AllocHandle {
    let ptr = (&raw const self.vtable).cast_mut();
    // SAFETY: `&raw const self.vtable` derives from a valid `'static` reference.
    AllocHandle(unsafe { NonNull::new_unchecked(ptr) })
  }

  #[inline]
  pub const fn allocator(&self) -> &A {
    &self.alloc
  }
}

#[repr(C)]
struct ErasedAllocBox<A> {
  vtable: &'static AllocVTable,
  rc: Cell<usize>,
  alloc: A,
}

unsafe fn rc_allocate<A: Allocator>(
  ptr: *const (),
  layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>();
  // SAFETY: `ptr` points to a live `ErasedAllocBox<A>`; projecting directly to
  // `.alloc` avoids aliasing `rc`.
  let alloc = unsafe { &(*box_ptr).alloc };
  alloc.allocate(layout)
}

unsafe fn rc_deallocate<A: Allocator>(
  ptr: *const (),
  block: NonNull<u8>,
  layout: Layout,
) {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>();
  // SAFETY: as in `rc_allocate`.
  let alloc = unsafe { &(*box_ptr).alloc };
  // SAFETY: caller guarantees `block` was allocated by `alloc` with `layout`.
  unsafe { alloc.deallocate(block, layout) };
}

unsafe fn rc_grow<A: Allocator>(
  ptr: *const (),
  block: NonNull<u8>,
  old_layout: Layout,
  new_layout: Layout,
) -> Result<NonNull<[u8]>, AllocError> {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>();
  // SAFETY: as in `rc_allocate`.
  let alloc = unsafe { &(*box_ptr).alloc };
  // SAFETY: caller upholds `Allocator::grow`.
  unsafe { alloc.grow(block, old_layout, new_layout) }
}

unsafe fn rc_clone<A>(ptr: *const ()) {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>();
  // SAFETY: `ptr` points to a live `ErasedAllocBox<A>`; only `rc` is accessed.
  unsafe {
    let rc = &(*box_ptr).rc;
    let Some(next) = rc.get().checked_add(1) else {
      panic!("AllocHandle reference count overflow");
    };
    rc.set(next);
  }
}

unsafe fn rc_drop<A: Allocator>(ptr: *const ()) {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>().cast_mut();
  // SAFETY: `ptr` points to a live `ErasedAllocBox<A>`.
  let remaining = unsafe {
    let rc = &(*box_ptr).rc;
    let next = rc.get() - 1;
    rc.set(next);
    next
  };
  if remaining == 0 {
    // SAFETY: `remaining == 0` guarantees exclusive ownership of `ErasedAllocBox<A>`.
    let alloc = unsafe { ptr::read(&raw const (*box_ptr).alloc) };
    // SAFETY: `box_ptr` was allocated from `alloc` with `Layout::new::<ErasedAllocBox<A>>()`.
    unsafe {
      let raw = NonNull::new_unchecked(box_ptr.cast::<u8>());
      alloc.deallocate(raw, Layout::new::<ErasedAllocBox<A>>());
    }
    drop(alloc);
  }
}

fn rc_vtable_for<A: Allocator>() -> &'static AllocVTable {
  &AllocVTable {
    allocate: rc_allocate::<A>,
    deallocate: rc_deallocate::<A>,
    grow: rc_grow::<A>,
    clone_rc: rc_clone::<A>,
    drop_rc: rc_drop::<A>,
    is_static: false,
  }
}

pub struct AllocHandle(NonNull<&'static AllocVTable>);

const _: () = assert!(
  size_of::<AllocHandle>() == size_of::<*const ()>(),
  "AllocHandle must be pointer-sized"
);
const _: () = assert!(
  size_of::<Option<AllocHandle>>() == size_of::<*const ()>(),
  "Option<AllocHandle> must be pointer-sized"
);

impl AllocHandle {
  pub fn new<A: Allocator + 'static>(alloc: A) -> Result<Self, AllocError> {
    if TypeId::of::<A>() == TypeId::of::<Self>() {
      let manual = ManuallyDrop::new(alloc);
      // SAFETY: `TypeId` equality guarantees `A` is `AllocHandle`.
      return Ok(unsafe { ptr::read((&raw const manual).cast::<Self>()) });
    }
    let layout = Layout::new::<ErasedAllocBox<A>>();
    let raw = alloc.allocate(layout)?.cast::<ErasedAllocBox<A>>();
    let boxed =
      ErasedAllocBox { vtable: rc_vtable_for::<A>(), rc: Cell::new(1), alloc };
    // SAFETY: `raw` is freshly allocated and aligned for `ErasedAllocBox<A>`.
    unsafe { raw.as_ptr().write(boxed) };
    Ok(Self(raw.cast::<&'static AllocVTable>()))
  }

  #[inline]
  pub fn ptr_eq(a: &Self, b: &Self) -> bool {
    a.0 == b.0
  }

  #[inline]
  fn vtable(&self) -> &'static AllocVTable {
    // SAFETY: `self.0` points to the leading `vtable` field of a live `StaticAlloc`
    // or `ErasedAllocBox`.
    unsafe { *self.0.as_ptr() }
  }
}

// SAFETY: `AllocHandle` delegates all allocations to the underlying `'static`
// or refcounted `A: Allocator`, keeping it alive until the last handle drops.
unsafe impl Allocator for AllocHandle {
  #[inline]
  fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
    let func = self.vtable().allocate;
    // SAFETY: `self.0` is valid for `func`.
    unsafe { func(self.0.as_ptr().cast(), layout) }
  }

  #[inline]
  unsafe fn deallocate(&self, block: NonNull<u8>, layout: Layout) {
    let func = self.vtable().deallocate;
    // SAFETY: `self.0` is valid for `func` and caller upholds `Allocator::deallocate`.
    unsafe { func(self.0.as_ptr().cast(), block, layout) };
  }

  #[inline]
  unsafe fn grow(
    &self,
    block: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
  ) -> Result<NonNull<[u8]>, AllocError> {
    let func = self.vtable().grow;
    // SAFETY: `self.0` is valid for `func` and caller upholds `Allocator::grow`.
    unsafe { func(self.0.as_ptr().cast(), block, old_layout, new_layout) }
  }
}

impl Clone for AllocHandle {
  #[inline]
  fn clone(&self) -> Self {
    let func = self.vtable().clone_rc;
    // SAFETY: `self.0` is valid for `func`.
    unsafe { func(self.0.as_ptr().cast()) };
    Self(self.0)
  }
}

impl Drop for AllocHandle {
  #[inline]
  fn drop(&mut self) {
    let func = self.vtable().drop_rc;
    // SAFETY: `self.0` is valid for `func`.
    unsafe { func(self.0.as_ptr().cast()) };
  }
}

impl fmt::Debug for AllocHandle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if self.vtable().is_static {
      f.write_str("AllocHandle(Static)")
    } else {
      f.write_str("AllocHandle(Custom)")
    }
  }
}

#[cfg(any(test, kani))]
pub(crate) fn test_alloc() -> AllocHandle {
  static TEST_GLOBAL: StaticAlloc<alloc_crate::alloc::Global> =
    StaticAlloc::new(alloc_crate::alloc::Global);
  TEST_GLOBAL.handle()
}

#[cfg(test)]
mod tests;
