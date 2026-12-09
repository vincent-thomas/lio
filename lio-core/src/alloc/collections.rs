use alloc_crate::boxed::Box;
use alloc_crate::vec::Vec;
use core::alloc::{AllocError, Allocator, Layout};
use core::cell::Cell;
use core::fmt;
use core::mem::ManuallyDrop;
use core::ops::Deref;
use core::ptr::{self, NonNull};

use super::{AllocHandle, oom};

/// Frees a raw allocation on drop, ensuring memory is not leaked if a value's
/// destructor unwinds.
struct DeallocGuard<'a> {
  ptr: NonNull<u8>,
  layout: Layout,
  alloc: &'a AllocHandle,
}

impl Drop for DeallocGuard<'_> {
  fn drop(&mut self) {
    // SAFETY: caller guarantees `ptr` was allocated by `alloc` with `layout`
    // and all values inside it have already been dropped.
    unsafe { self.alloc.deallocate(self.ptr, self.layout) };
  }
}

/// Drops a raw slice on drop, ensuring the second segment of a wrapped ring
/// buffer is still dropped if the first segment unwinds.
struct DropSliceGuard<T>(*mut [T]);

impl<T> Drop for DropSliceGuard<T> {
  fn drop(&mut self) {
    // SAFETY: caller guarantees the slice is initialized and uniquely owned.
    unsafe { ptr::drop_in_place(self.0) };
  }
}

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

// ============================================================================
// AllocDeque<T>
// ============================================================================

/// Power-of-two ring buffer backed by [`AllocHandle`].
pub struct AllocDeque<T> {
  ptr: NonNull<T>,
  /// Always 0 or a power of two when `size_of::<T>() > 0`; `usize::MAX` for ZSTs.
  cap: usize,
  /// Physical start index in `0..cap` (always 0 when `cap == 0` or ZST).
  head: usize,
  /// Number of initialized elements.
  len: usize,
  alloc: AllocHandle,
}

impl<T> AllocDeque<T> {
  /// Creates an empty deque backed by `alloc` without allocating.
  #[inline]
  pub(crate) fn new_in(alloc: AllocHandle) -> Self {
    let cap = if size_of::<T>() == 0 { usize::MAX } else { 0 };
    Self { ptr: NonNull::dangling(), cap, head: 0, len: 0, alloc }
  }

  /// Creates an empty deque with room for at least `cap` elements.
  pub(crate) fn try_with_capacity_in(
    cap: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    if cap == 0 || size_of::<T>() == 0 {
      return Ok(Self::new_in(alloc));
    }
    let cap = cap.checked_next_power_of_two().ok_or(AllocError)?;
    let layout = Layout::array::<T>(cap).map_err(|_| AllocError)?;
    let block = alloc.allocate(layout)?;
    Ok(Self { ptr: block.cast::<T>(), cap, head: 0, len: 0, alloc })
  }

  #[cfg(test)]
  #[inline]
  pub(crate) fn len(&self) -> usize {
    self.len
  }

  #[inline]
  pub(crate) fn is_empty(&self) -> bool {
    self.len == 0
  }

  /// Maps a logical offset `offset < self.cap` to its physical slot index.
  #[inline]
  #[cfg_attr(kani, kani::requires(self.cap.is_power_of_two()))]
  #[cfg_attr(kani, kani::ensures(|res: &usize| *res < self.cap))]
  fn physical(&self, offset: usize) -> usize {
    if size_of::<T>() == 0 {
      return 0;
    }
    self.head.wrapping_add(offset) & (self.cap - 1)
  }

  fn try_reserve(&mut self, additional: usize) -> Result<(), AllocError> {
    let required = self.len.checked_add(additional).ok_or(AllocError)?;
    if required <= self.cap {
      return Ok(());
    }
    if size_of::<T>() == 0 {
      return Err(AllocError);
    }
    let new_cap =
      required.max(4).checked_next_power_of_two().ok_or(AllocError)?;
    let new_layout = Layout::array::<T>(new_cap).map_err(|_| AllocError)?;
    let block = self.alloc.allocate(new_layout)?;
    let new_ptr = block.cast::<T>();
    if self.len != 0 {
      let first = self.len.min(self.cap - self.head);
      let second = self.len - first;
      // SAFETY: `new_ptr` is a fresh buffer of size `new_cap >= self.len`,
      // disjoint from `self.ptr`; `first + second == self.len` covers all
      // initialized elements in logical order. Copying 0 elements when
      // `second == 0` is a no-op on valid aligned non-null pointers.
      unsafe {
        ptr::copy_nonoverlapping(
          self.ptr.as_ptr().add(self.head),
          new_ptr.as_ptr(),
          first,
        );
        ptr::copy_nonoverlapping(
          self.ptr.as_ptr(),
          new_ptr.as_ptr().add(first),
          second,
        );
      }
    }
    if self.cap != 0 {
      let Ok(old_layout) = Layout::array::<T>(self.cap) else {
        unreachable!("AllocDeque capacity always has a valid array layout");
      };
      // SAFETY: `self.ptr` was allocated by `self.alloc` with `old_layout`.
      unsafe { self.alloc.deallocate(self.ptr.cast::<u8>(), old_layout) };
    }
    self.ptr = new_ptr;
    self.cap = new_cap;
    self.head = 0;
    Ok(())
  }

  #[inline]
  pub(crate) fn push_back(&mut self, value: T) {
    if self.len == self.cap {
      self.grow_one();
    }
    let idx = self.physical(self.len);
    // SAFETY: `self.len < self.cap`, so `idx` is an uninitialized slot in bounds.
    unsafe {
      self.ptr.as_ptr().add(idx).write(value);
    }
    self.len += 1;
  }

  #[cold]
  #[inline(never)]
  fn grow_one(&mut self) {
    if self.try_reserve(1) == Err(AllocError) {
      oom(Layout::new::<T>());
    }
  }

  #[inline]
  pub(crate) fn pop_front(&mut self) -> Option<T> {
    if self.len == 0 {
      return None;
    }
    let idx = self.head;
    if size_of::<T>() != 0 {
      self.head = (self.head + 1) & (self.cap - 1);
    }
    self.len -= 1;
    // SAFETY: `idx` held the initialized front element.
    Some(unsafe { self.ptr.as_ptr().add(idx).read() })
  }

  /// Appends all elements from `src` in bulk, leaving `src` empty while
  /// preserving its capacity.
  #[cfg(test)]
  #[inline]
  pub(crate) fn extend_from_vec(&mut self, src: &mut Vec<T, AllocHandle>) {
    let count = src.len();
    if count == 0 {
      return;
    }
    if self.try_reserve(count) == Err(AllocError) {
      oom(Layout::new::<T>());
    }
    if size_of::<T>() != 0 {
      let tail = self.physical(self.len);
      let first = count.min(self.cap - tail);
      let second = count - first;
      // SAFETY: `self` has room for at least `count` elements, and `src` is a
      // distinct allocation with `count` initialized elements. Copying 0
      // elements when `second == 0` is a no-op on valid aligned pointers.
      unsafe {
        ptr::copy_nonoverlapping(
          src.as_ptr(),
          self.ptr.as_ptr().add(tail),
          first,
        );
        ptr::copy_nonoverlapping(
          src.as_ptr().add(first),
          self.ptr.as_ptr(),
          second,
        );
      }
    }
    self.len += count;
    // SAFETY: all `count` elements have been moved into `self` and must not be
    // dropped by `src`.
    unsafe {
      src.set_len(0);
    }
  }

  /// Removes and returns the element at logical `index`, preserving the order
  /// of the remaining elements.
  #[cfg(test)]
  pub(crate) fn remove(&mut self, index: usize) -> Option<T> {
    if index >= self.len {
      return None;
    }
    let slot = self.physical(index);
    // SAFETY: `index < self.len`, so `slot` holds an initialized element.
    let removed = unsafe { self.ptr.as_ptr().add(slot).read() };
    self.len -= 1;
    if size_of::<T>() != 0 {
      for i in index..self.len {
        let dst = self.physical(i);
        let src = self.physical(i + 1);
        // SAFETY: `src` is initialized and `dst` was just moved out of.
        unsafe {
          let val = self.ptr.as_ptr().add(src).read();
          self.ptr.as_ptr().add(dst).write(val);
        }
      }
    }
    Some(removed)
  }

  /// Retains only the elements specified by the predicate, preserving order.
  #[cfg(test)]
  pub(crate) fn retain(&mut self, mut f: impl FnMut(&T) -> bool) {
    for _ in 0..self.len {
      let Some(item) = self.pop_front() else {
        break;
      };
      if f(&item) {
        self.push_back(item);
      }
    }
  }

  /// Iterates over elements from front to back.
  #[cfg(test)]
  #[inline]
  pub(crate) fn iter(&self) -> DequeIter<'_, T> {
    DequeIter { deque: self, pos: 0 }
  }

  /// Drops all elements, resetting the deque to empty while keeping capacity.
  #[cfg(test)]
  #[inline]
  pub(crate) fn clear(&mut self) {
    let old_head = self.head;
    let old_len = self.len;
    self.head = 0;
    self.len = 0;
    if old_len == 0 {
      return;
    }
    if size_of::<T>() == 0 {
      // SAFETY: `old_len` ZST elements were initialized.
      unsafe {
        ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
          self.ptr.as_ptr(),
          old_len,
        ));
      }
      return;
    }
    let first = old_len.min(self.cap - old_head);
    let second = old_len - first;
    let _second_guard =
      DropSliceGuard(ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), second));
    // SAFETY: `old_head..old_head + first` are initialized and no longer
    // reachable from `self`.
    unsafe {
      ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
        self.ptr.as_ptr().add(old_head),
        first,
      ));
    }
  }
}

impl<T> Drop for AllocDeque<T> {
  fn drop(&mut self) {
    let old_head = self.head;
    let old_len = self.len;
    self.head = 0;
    self.len = 0;
    let ptr = self.ptr;
    let cap = self.cap;
    let _dealloc = (cap != 0 && size_of::<T>() != 0).then(|| {
      let Ok(layout) = Layout::array::<T>(cap) else {
        unreachable!("AllocDeque capacity always has a valid array layout");
      };
      DeallocGuard { ptr: ptr.cast::<u8>(), layout, alloc: &self.alloc }
    });
    if old_len == 0 {
      return;
    }
    if size_of::<T>() == 0 {
      // SAFETY: `old_len` ZST elements were initialized.
      unsafe {
        ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
          ptr.as_ptr(),
          old_len,
        ));
      }
      return;
    }
    let first = old_len.min(cap - old_head);
    let second = old_len - first;
    let _second_guard =
      DropSliceGuard(ptr::slice_from_raw_parts_mut(ptr.as_ptr(), second));
    // SAFETY: `old_head..old_head + first` are initialized elements in bounds.
    unsafe {
      ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
        ptr.as_ptr().add(old_head),
        first,
      ));
    }
  }
}

/// Front-to-back iterator over an [`AllocDeque`].
#[cfg(test)]
pub(crate) struct DequeIter<'a, T> {
  deque: &'a AllocDeque<T>,
  pos: usize,
}

#[cfg(test)]
impl<'a, T> Iterator for DequeIter<'a, T> {
  type Item = &'a T;

  #[inline]
  fn next(&mut self) -> Option<&'a T> {
    if self.pos == self.deque.len {
      return None;
    }
    let idx = self.deque.physical(self.pos);
    self.pos += 1;
    // SAFETY: `idx` holds an initialized element for the lifetime `'a`.
    Some(unsafe { &*self.deque.ptr.as_ptr().add(idx) })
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

  #[kani::proof_for_contract(AllocDeque::physical)]
  fn verify_alloc_deque_physical_contract() {
    let mut dq = AllocDeque::<u64>::new_in(test_alloc());
    let shift: u32 = kani::any();
    kani::assume(shift < 16);
    dq.cap = 1usize << shift;
    dq.head = kani::any();
    let offset: usize = kani::any();
    let _ = dq.physical(offset);
    dq.cap = 0;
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
    assert_eq!(dq.len, 2);
    assert_eq!(dq.pop_front(), Some(a));
    dq.push_back(c);
    dq.push_back(d);
    assert_eq!(dq.len, 3);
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
