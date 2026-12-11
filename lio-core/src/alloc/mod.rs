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
  drop_box: RefCountFn,
}

#[repr(C)]
pub struct StaticAlloc<A> {
  vtable: &'static AllocVTable,
  alloc: A,
}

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

unsafe fn static_noop_drop(_ptr: *const ()) {}

impl<A: Allocator + Sync> StaticAlloc<A> {
  pub const fn new(alloc: A) -> Self {
    Self {
      vtable: &AllocVTable {
        allocate: static_allocate::<A>,
        deallocate: static_deallocate::<A>,
        grow: static_grow::<A>,
        drop_box: static_noop_drop,
      },
      alloc,
    }
  }

  #[inline]
  pub const fn handle(&'static self) -> AllocHandle {
    // SAFETY: `StaticAlloc` has alignment >= align_of::<&AllocVTable>() >= 2,
    // so adding 1 byte sets the low tag bit within the object's allocation.
    let tagged = unsafe { NonNull::from_ref(self).cast::<u8>().byte_add(1) };
    AllocHandle(tagged)
  }

  #[inline]
  pub const fn allocator(&self) -> &A {
    &self.alloc
  }
}

#[repr(C)]
struct RcHeader {
  vtable: &'static AllocVTable,
  rc: Cell<usize>,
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

unsafe fn rc_drop_box<A: Allocator>(ptr: *const ()) {
  let box_ptr = ptr.cast::<ErasedAllocBox<A>>().cast_mut();
  // SAFETY: `rc == 0` guarantees exclusive ownership of `ErasedAllocBox<A>`.
  let alloc = unsafe { ptr::read(&raw const (*box_ptr).alloc) };
  // SAFETY: `box_ptr` was allocated from `alloc` with `Layout::new::<ErasedAllocBox<A>>()`.
  unsafe {
    let raw = NonNull::new_unchecked(box_ptr.cast::<u8>());
    alloc.deallocate(raw, Layout::new::<ErasedAllocBox<A>>());
  }
  drop(alloc);
}

fn rc_vtable_for<A: Allocator>() -> &'static AllocVTable {
  &AllocVTable {
    allocate: rc_allocate::<A>,
    deallocate: rc_deallocate::<A>,
    grow: rc_grow::<A>,
    drop_box: rc_drop_box::<A>,
  }
}

pub struct AllocHandle(NonNull<u8>);

const _: () = assert!(
  size_of::<AllocHandle>() == size_of::<*const ()>(),
  "AllocHandle must be pointer-sized"
);
const _: () = assert!(
  size_of::<Option<AllocHandle>>() == size_of::<*const ()>(),
  "Option<AllocHandle> must be pointer-sized"
);
const _: () = assert!(align_of::<&'static AllocVTable>() >= 2);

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
    Ok(Self(raw.cast::<u8>()))
  }

  #[inline]
  pub fn ptr_eq(a: &Self, b: &Self) -> bool {
    a.0 == b.0
  }

  #[inline]
  fn is_static(&self) -> bool {
    (self.0.addr().get() & 1) != 0
  }

  #[inline]
  fn raw_ptr(&self) -> *const () {
    if self.is_static() {
      // SAFETY: tagged static pointer was created via `byte_add(1)`.
      unsafe { self.0.as_ptr().byte_sub(1).cast() }
    } else {
      self.0.as_ptr().cast()
    }
  }

  #[inline]
  fn vtable(&self) -> &'static AllocVTable {
    // SAFETY: `raw_ptr()` points to the leading `vtable` field of a live
    // `StaticAlloc` or `ErasedAllocBox`.
    unsafe { *self.raw_ptr().cast::<&'static AllocVTable>() }
  }

  #[inline]
  #[allow(clippy::cast_ptr_alignment)]
  fn rc_header(&self) -> *const RcHeader {
    self.0.as_ptr().cast::<RcHeader>()
  }

  #[cold]
  #[inline(never)]
  fn rc_drop_slow(&self) {
    let func = self.vtable().drop_box;
    // SAFETY: `rc == 0` and `self.0` is an untagged `ErasedAllocBox` pointer.
    unsafe { func(self.0.as_ptr().cast()) };
  }
}

// SAFETY: `AllocHandle` delegates all allocations to the underlying `'static`
// or refcounted `A: Allocator`, keeping it alive until the last handle drops.
unsafe impl Allocator for AllocHandle {
  #[inline]
  fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
    let ptr = self.raw_ptr();
    // SAFETY: `ptr` points to a live `StaticAlloc` or `ErasedAllocBox`.
    let func = unsafe { (*ptr.cast::<&'static AllocVTable>()).allocate };
    // SAFETY: `ptr` is valid for `func`.
    unsafe { func(ptr, layout) }
  }

  #[inline]
  unsafe fn deallocate(&self, block: NonNull<u8>, layout: Layout) {
    let ptr = self.raw_ptr();
    // SAFETY: `ptr` points to a live `StaticAlloc` or `ErasedAllocBox`.
    let func = unsafe { (*ptr.cast::<&'static AllocVTable>()).deallocate };
    // SAFETY: `ptr` is valid for `func` and caller upholds `Allocator::deallocate`.
    unsafe { func(ptr, block, layout) };
  }

  #[inline]
  unsafe fn grow(
    &self,
    block: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
  ) -> Result<NonNull<[u8]>, AllocError> {
    let ptr = self.raw_ptr();
    // SAFETY: `ptr` points to a live `StaticAlloc` or `ErasedAllocBox`.
    let func = unsafe { (*ptr.cast::<&'static AllocVTable>()).grow };
    // SAFETY: `ptr` is valid for `func` and caller upholds `Allocator::grow`.
    unsafe { func(ptr, block, old_layout, new_layout) }
  }
}

#[cold]
#[inline(never)]
fn alloc_handle_rc_overflow() -> ! {
  panic!("AllocHandle reference count overflow");
}

impl Clone for AllocHandle {
  #[inline]
  fn clone(&self) -> Self {
    if !self.is_static() {
      // SAFETY: untagged `self.0` points to a live `ErasedAllocBox` whose
      // `#[repr(C)]` prefix matches `RcHeader`.
      unsafe {
        let rc = &(*self.rc_header()).rc;
        let Some(next) = rc.get().checked_add(1) else {
          alloc_handle_rc_overflow();
        };
        rc.set(next);
      }
    }
    Self(self.0)
  }
}

impl Drop for AllocHandle {
  #[inline]
  fn drop(&mut self) {
    if !self.is_static() {
      // SAFETY: untagged `self.0` points to a live `ErasedAllocBox` whose
      // `#[repr(C)]` prefix matches `RcHeader`.
      let remaining = unsafe {
        let rc = &(*self.rc_header()).rc;
        let next = rc.get() - 1;
        rc.set(next);
        next
      };
      if remaining == 0 {
        self.rc_drop_slow();
      }
    }
  }
}

impl fmt::Debug for AllocHandle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if self.is_static() {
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
