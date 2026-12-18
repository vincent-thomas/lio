use alloc_crate::boxed::Box;
use alloc_crate::vec::Vec;
use core::alloc::{AllocError, Allocator, Layout};
use core::cell::Cell;
use core::fmt;
use core::mem::{self, ManuallyDrop, MaybeUninit};
use core::ops::Deref;
use core::ptr::{self, NonNull};

use super::{AllocHandle, oom};

pub fn try_box_in<T>(
  value: T,
  alloc: AllocHandle,
) -> Result<Box<T, AllocHandle>, AllocError> {
  let layout = Layout::new::<T>();
  let ptr = if layout.size() == 0 {
    NonNull::dangling()
  } else {
    alloc.allocate(layout)?.cast::<T>()
  };
  // SAFETY: `ptr` is valid and aligned for writes of `T` (dangling for ZST, or
  // freshly allocated from `alloc` with `Layout::new::<T>()`).
  unsafe {
    ptr.as_ptr().write(value);
    Ok(Box::from_raw_in(ptr.as_ptr(), alloc))
  }
}

/// Creates an empty [`Vec`] backed by `alloc` with capacity for at least `cap`
/// elements, returning [`AllocError`] on allocation failure.
pub fn try_vec_with_capacity_in<T>(
  cap: usize,
  alloc: AllocHandle,
) -> Result<Vec<T, AllocHandle>, AllocError> {
  let mut vec = Vec::new_in(alloc);
  vec.try_reserve_exact(cap).map_err(|_| AllocError)?;
  Ok(vec)
}

/// Resizes `vec` to `new_len`, creating new elements with `f` and returning
/// [`AllocError`] on allocation failure without panicking.
pub fn try_vec_resize_with<T>(
  vec: &mut Vec<T, AllocHandle>,
  new_len: usize,
  mut f: impl FnMut() -> Result<T, AllocError>,
) -> Result<(), AllocError> {
  if new_len <= vec.len() {
    vec.truncate(new_len);
    return Ok(());
  }
  let additional = new_len - vec.len();
  vec.try_reserve(additional).map_err(|_| AllocError)?;
  for _ in 0..additional {
    vec.push(f()?);
  }
  Ok(())
}

// ============================================================================
// AllocRc<T> / AllocWeak<T>
// ============================================================================

#[cold]
#[inline(never)]
fn rc_overflow() -> ! {
  panic!("AllocRc reference count overflow");
}

struct RcBox<T> {
  strong: Cell<usize>,
  weak: Cell<usize>,
  alloc: AllocHandle,
  value: ManuallyDrop<T>,
}

/// Deallocates an [`RcBox`] whose `strong` and `weak` counts have both reached
/// zero.
///
/// # Safety
///
/// `value` must already have been dropped, and no other references to `ptr`
/// may exist.
unsafe fn dealloc_rc_box<T>(ptr: NonNull<RcBox<T>>) {
  // SAFETY: no references to `RcBox<T>` remain; reading `alloc` onto the stack
  // leaves no live values in the allocation.
  let alloc = unsafe { ptr::read(&raw const (*ptr.as_ptr()).alloc) };
  // SAFETY: `ptr` was allocated via `alloc` with `Layout::new::<RcBox<T>>()`.
  unsafe {
    alloc.deallocate(ptr.cast::<u8>(), Layout::new::<RcBox<T>>());
  }
  drop(alloc);
}

/// Single-threaded reference-counted pointer backed by [`AllocHandle`].
pub struct AllocRc<T> {
  ptr: NonNull<RcBox<T>>,
}

/// Non-owning counterpart to [`AllocRc`].
pub struct AllocWeak<T> {
  ptr: Option<NonNull<RcBox<T>>>,
}

impl<T> AllocRc<T> {
  /// Allocates `value` in a reference-counted box using `alloc`.
  #[inline]
  pub(crate) fn try_new_in(
    value: T,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    let layout = Layout::new::<RcBox<T>>();
    let ptr = alloc.allocate(layout)?.cast::<RcBox<T>>();
    // SAFETY: `ptr` is properly aligned and sized for `RcBox<T>`.
    unsafe {
      ptr.as_ptr().write(RcBox {
        strong: Cell::new(1),
        weak: Cell::new(1),
        alloc,
        value: ManuallyDrop::new(value),
      });
    }
    Ok(Self { ptr })
  }

  /// Allocates `value` in a reference-counted box using `alloc`, panicking on
  /// failure.
  #[inline]
  pub(crate) fn new_in(value: T, alloc: AllocHandle) -> Self {
    match Self::try_new_in(value, alloc) {
      Ok(rc) => rc,
      Err(AllocError) => oom(Layout::new::<RcBox<T>>()),
    }
  }

  /// Returns a raw pointer to the inner value.
  #[inline]
  pub(crate) fn as_ptr(this: &Self) -> *const T {
    // SAFETY: `this.ptr` points to a live `RcBox<T>`, and `ManuallyDrop<T>` is
    // `#[repr(transparent)]`.
    unsafe { (&raw const (*this.ptr.as_ptr()).value).cast::<T>() }
  }

  /// Returns the number of strong references.
  #[inline]
  pub(crate) fn strong_count(this: &Self) -> usize {
    // SAFETY: `this.ptr` points to a live `RcBox<T>`.
    unsafe { (*this.ptr.as_ptr()).strong.get() }
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn alloc_handle(this: &Self) -> AllocHandle {
    // SAFETY: `this.ptr` points to a live `RcBox<T>`.
    unsafe { (*this.ptr.as_ptr()).alloc.clone() }
  }

  /// Creates a new [`AllocWeak`] pointer to the same allocation.
  #[inline]
  pub(crate) fn downgrade(this: &Self) -> AllocWeak<T> {
    // SAFETY: `this.ptr` points to a live `RcBox<T>`.
    unsafe {
      let weak = &(*this.ptr.as_ptr()).weak;
      let Some(next) = weak.get().checked_add(1) else {
        rc_overflow();
      };
      weak.set(next);
    }
    AllocWeak { ptr: Some(this.ptr) }
  }

  pub(crate) fn try_unwrap(this: Self) -> Result<T, Self> {
    if Self::strong_count(&this) != 1 {
      return Err(this);
    }
    let ptr = this.ptr;
    let _ = ManuallyDrop::new(this);
    // SAFETY: `strong == 1`, so `this` had exclusive ownership of `value`.
    let value = unsafe {
      (*ptr.as_ptr()).strong.set(0);
      ManuallyDrop::take(&mut (*ptr.as_ptr()).value)
    };
    // SAFETY: releases the implicit strong->weak count; deallocates if 0.
    let weak = unsafe {
      let cell = &(*ptr.as_ptr()).weak;
      let next = cell.get() - 1;
      cell.set(next);
      next
    };
    if weak == 0 {
      // SAFETY: both strong and weak counts are now 0.
      unsafe { dealloc_rc_box(ptr) };
    }
    Ok(value)
  }
}

impl<T> Deref for AllocRc<T> {
  type Target = T;

  #[inline]
  fn deref(&self) -> &T {
    // SAFETY: `strong >= 1`, so `value` is initialized. Projecting directly
    // through the raw pointer borrows only `.value`, leaving the `Cell` counts
    // untouched.
    unsafe { &(*self.ptr.as_ptr()).value }
  }
}

impl<T> Clone for AllocRc<T> {
  #[inline]
  fn clone(&self) -> Self {
    // SAFETY: `self.ptr` points to a live `RcBox<T>`.
    unsafe {
      let strong = &(*self.ptr.as_ptr()).strong;
      let Some(next) = strong.get().checked_add(1) else {
        rc_overflow();
      };
      strong.set(next);
    }
    Self { ptr: self.ptr }
  }
}

impl<T> AllocRc<T> {
  #[cold]
  #[inline(never)]
  fn drop_slow(&mut self) {
    // Ensure the implicit strong->weak reference is still released even if
    // `T::drop` unwinds.
    struct WeakRelease<T>(NonNull<RcBox<T>>);
    impl<T> Drop for WeakRelease<T> {
      fn drop(&mut self) {
        // SAFETY: `self.0` stays allocated while the implicit weak count >= 1.
        let weak = unsafe {
          let cell = &(*self.0.as_ptr()).weak;
          let next = cell.get() - 1;
          cell.set(next);
          next
        };
        if weak == 0 {
          // SAFETY: both strong and weak counts are now 0.
          unsafe { dealloc_rc_box(self.0) };
        }
      }
    }
    let _release = WeakRelease(self.ptr);
    // SAFETY: `strong == 0`, so no `AllocRc` can access `value` again, and
    // `weak >= 1` keeps the `RcBox` allocation alive during `drop`.
    unsafe { ManuallyDrop::drop(&mut (*self.ptr.as_ptr()).value) };
  }
}

impl<T> Drop for AllocRc<T> {
  #[inline]
  fn drop(&mut self) {
    // SAFETY: `self.ptr` points to a live `RcBox<T>`. The borrow of `strong`
    // ends before `drop_slow` runs.
    let strong = unsafe {
      let cell = &(*self.ptr.as_ptr()).strong;
      let next = cell.get() - 1;
      cell.set(next);
      next
    };
    if strong == 0 {
      self.drop_slow();
    }
  }
}

impl<T: fmt::Debug> fmt::Debug for AllocRc<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Debug::fmt(&**self, f)
  }
}

impl<T> AllocWeak<T> {
  /// Constructs a dangling weak pointer that does not allocate and never
  /// upgrades.
  #[inline]
  pub(crate) const fn new() -> Self {
    Self { ptr: None }
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn as_ptr(&self) -> *const T {
    match self.ptr {
      // SAFETY: `ptr` points to a live `RcBox<T>` allocation while `weak >= 1`.
      Some(ptr) => unsafe { (&raw const (*ptr.as_ptr()).value).cast::<T>() },
      None => ptr::null(),
    }
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn alloc_handle(&self) -> Option<AllocHandle> {
    // SAFETY: `ptr` points to a live `RcBox<T>` allocation while `weak >= 1`.
    self.ptr.map(|ptr| unsafe { (*ptr.as_ptr()).alloc.clone() })
  }

  /// Attempts to upgrade to an [`AllocRc`], returning `None` if the inner value
  /// has been dropped.
  #[inline]
  pub(crate) fn upgrade(&self) -> Option<AllocRc<T>> {
    let ptr = self.ptr?;
    // SAFETY: `ptr` points to a live `RcBox<T>` while `weak >= 1`.
    unsafe {
      let strong = &(*ptr.as_ptr()).strong;
      let count = strong.get();
      if count == 0 {
        return None;
      }
      let Some(next) = count.checked_add(1) else {
        rc_overflow();
      };
      strong.set(next);
    }
    Some(AllocRc { ptr })
  }
}

impl<T> Clone for AllocWeak<T> {
  #[inline]
  fn clone(&self) -> Self {
    if let Some(ptr) = self.ptr {
      // SAFETY: `ptr` points to a live `RcBox<T>` while `weak >= 1`.
      unsafe {
        let weak = &(*ptr.as_ptr()).weak;
        let Some(next) = weak.get().checked_add(1) else {
          rc_overflow();
        };
        weak.set(next);
      }
    }
    Self { ptr: self.ptr }
  }
}

impl<T> AllocWeak<T> {
  #[inline]
  pub(crate) fn ptr_eq_rc(&self, rc: &AllocRc<T>) -> bool {
    self.ptr == Some(rc.ptr)
  }

  #[cold]
  #[inline(never)]
  unsafe fn drop_slow(ptr: NonNull<RcBox<T>>) {
    // SAFETY: `weak == 0` implies `strong == 0` and `value` was already
    // dropped.
    unsafe { dealloc_rc_box(ptr) };
  }
}

impl<T> Drop for AllocWeak<T> {
  #[inline]
  fn drop(&mut self) {
    let Some(ptr) = self.ptr else {
      return;
    };
    // SAFETY: `ptr` points to a live `RcBox<T>` while `weak >= 1`.
    let remaining = unsafe {
      let weak = &(*ptr.as_ptr()).weak;
      let next = weak.get() - 1;
      weak.set(next);
      next
    };
    if remaining == 0 {
      // SAFETY: `weak == 0` implies `strong == 0` and `value` was already
      // dropped.
      unsafe { Self::drop_slow(ptr) };
    }
  }
}

pub struct AllocDeque<T> {
  buf: Vec<MaybeUninit<T>, AllocHandle>,
  head: usize,
  len: usize,
}

impl<T> AllocDeque<T> {
  #[inline]
  pub(crate) fn new_in(alloc: AllocHandle) -> Self {
    Self { buf: Vec::new_in(alloc), head: 0, len: 0 }
  }

  pub(crate) fn try_with_capacity_in(
    cap: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    if cap == 0 || size_of::<T>() == 0 {
      return Ok(Self::new_in(alloc));
    }
    let alloc_cap = cap.checked_next_power_of_two().ok_or(AllocError)?;
    let mut buf = try_vec_with_capacity_in(alloc_cap, alloc)?;
    // SAFETY: `MaybeUninit<T>` requires no initialization, and `buf` was
    // reserved for at least `alloc_cap` elements.
    unsafe { buf.set_len(alloc_cap) };
    Ok(Self { buf, head: 0, len: 0 })
  }

  #[inline]
  pub(crate) fn is_empty(&self) -> bool {
    self.len == 0
  }

  #[inline]
  pub(crate) fn push_back(&mut self, value: T) {
    if self.len == self.buf.len() {
      self.grow();
    }
    let tail = (self.head + self.len) & (self.buf.len() - 1);
    self.buf[tail].write(value);
    self.len += 1;
  }

  #[inline]
  pub(crate) fn pop_front(&mut self) -> Option<T> {
    if self.len == 0 {
      return None;
    }
    let idx = self.head;
    self.head = (idx + 1) & (self.buf.len() - 1);
    self.len -= 1;
    // SAFETY: `idx` was at the front of the live range before decrementing
    // `self.len`, so the slot is initialized and ownership transfers out.
    Some(unsafe { self.buf[idx].assume_init_read() })
  }

  #[cold]
  #[inline(never)]
  fn grow(&mut self) {
    let old_cap = self.buf.len();
    let new_cap = if old_cap == 0 {
      4
    } else {
      let Some(doubled) = old_cap.checked_mul(2) else {
        panic!("AllocDeque capacity overflow");
      };
      doubled
    };
    let mut next = Vec::with_capacity_in(new_cap, self.buf.allocator().clone());
    let dst = next.as_mut_ptr();
    if self.len > 0 {
      let first = (old_cap - self.head).min(self.len);
      let second = self.len - first;
      let src = self.buf.as_ptr();
      // SAFETY: `self.head + first <= old_cap == self.buf.len()`,
      // `first <= self.len <= new_cap`, and `next` is a distinct allocation.
      unsafe {
        ptr::copy_nonoverlapping(src.add(self.head), dst, first);
      }
      if second > 0 {
        // SAFETY: `second == self.len - first <= self.head < old_cap`,
        // `first + second == self.len <= new_cap`, and `next` is distinct.
        unsafe {
          ptr::copy_nonoverlapping(src, dst.add(first), second);
        }
      }
    }
    // SAFETY: `MaybeUninit<T>` requires no initialization, and `next` was
    // allocated with capacity at least `new_cap`.
    unsafe { next.set_len(new_cap) };
    self.buf = next;
    self.head = 0;
  }
}

impl<T> Drop for AllocDeque<T> {
  fn drop(&mut self) {
    if !mem::needs_drop::<T>() {
      return;
    }
    let mask = self.buf.len().wrapping_sub(1);
    while self.len > 0 {
      let idx = self.head;
      self.head = (idx + 1) & mask;
      self.len -= 1;
      // SAFETY: `idx` was at the front of the live range before decrementing
      // `self.len`, so the slot is initialized and uniquely owned.
      unsafe { ptr::drop_in_place(self.buf[idx].as_mut_ptr()) };
    }
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;
  use crate::alloc::test_alloc;

  #[kani::proof]
  fn try_box_in_zst_and_scalar() {
    let alloc = test_alloc();
    let zst = try_box_in((), alloc.clone());
    assert!(zst.is_ok());

    let val: u64 = kani::any();
    if let Ok(boxed) = try_box_in(val, alloc) {
      assert_eq!(*boxed, val);
    }
  }

  #[kani::proof]
  fn alloc_rc_clone_drop() {
    let alloc = test_alloc();
    let val: u64 = kani::any();
    let Ok(rc1) = AllocRc::try_new_in(val, alloc) else {
      return;
    };
    assert_eq!(*rc1, val);
    let rc2 = rc1.clone();
    assert_eq!(*rc2, val);
    drop(rc1);
    assert_eq!(*rc2, val);
    drop(rc2);
  }

  #[kani::proof]
  #[kani::unwind(6)]
  fn alloc_deque_push_pop_wrap_and_drop() {
    let alloc = test_alloc();
    let mut dq = AllocDeque::<u64>::new_in(alloc);
    let a: u64 = kani::any();
    let b: u64 = kani::any();
    let c: u64 = kani::any();
    let d: u64 = kani::any();
    dq.push_back(a);
    dq.push_back(b);
    assert_eq!(dq.pop_front(), Some(a));
    dq.push_back(c);
    dq.push_back(d);
    assert_eq!(dq.pop_front(), Some(b));
    assert_eq!(dq.pop_front(), Some(c));
    assert_eq!(dq.pop_front(), Some(d));
    assert!(dq.is_empty());
    assert_eq!(dq.pop_front(), None);
  }

  #[kani::proof]
  #[kani::unwind(8)]
  fn alloc_deque_drop_runs_element_destructors() {
    use core::cell::Cell;

    struct Track<'a>(&'a Cell<usize>);
    impl Drop for Track<'_> {
      fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
      }
    }

    let drops = Cell::new(0usize);
    {
      let mut dq = AllocDeque::new_in(test_alloc());
      dq.push_back(Track(&drops));
      dq.push_back(Track(&drops));
      let _ = dq.pop_front();
      assert_eq!(drops.get(), 1);
      dq.push_back(Track(&drops));
    }
    assert_eq!(drops.get(), 3);
  }
}
