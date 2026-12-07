pub use lio_core::alloc::{AllocHandle, StaticAlloc};

static GLOBAL_ALLOC: StaticAlloc<alloc_crate::alloc::Global> =
  StaticAlloc::new(alloc_crate::alloc::Global);

#[inline]
pub const fn global() -> AllocHandle {
  GLOBAL_ALLOC.handle()
}
