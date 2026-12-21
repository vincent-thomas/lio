use core::alloc::{AllocError, Allocator, Layout};
use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;
use core::mem::{self, ManuallyDrop, MaybeUninit};
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull};
use core::slice;

use super::{AllocHandle, oom};

struct RawDeallocGuard<'a, T> {
  ptr: NonNull<T>,
  cap: usize,
  alloc: &'a AllocHandle,
}

impl<T> Drop for RawDeallocGuard<'_, T> {
  fn drop(&mut self) {
    if size_of::<T>() == 0 || self.cap == 0 {
      return;
    }
    if let Ok(layout) = Layout::array::<T>(self.cap) {
      // SAFETY: `self.ptr` was allocated from `self.alloc` with `Layout::array::<T>(self.cap)`.
      unsafe {
        self.alloc.deallocate(self.ptr.cast::<u8>(), layout);
      }
    }
  }
}

pub struct CoreBox<T> {
  ptr: NonNull<T>,
  alloc: AllocHandle,
  _marker: PhantomData<T>,
}

impl<T> CoreBox<T> {
  #[inline]
  pub(crate) fn try_new_in(
    value: T,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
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
    }
    Ok(Self { ptr, alloc, _marker: PhantomData })
  }
}

impl<T> Deref for CoreBox<T> {
  type Target = T;

  #[inline]
  fn deref(&self) -> &T {
    // SAFETY: `self.ptr` points to a live, initialized `T`.
    unsafe { self.ptr.as_ref() }
  }
}

impl<T> DerefMut for CoreBox<T> {
  #[inline]
  fn deref_mut(&mut self) -> &mut T {
    // SAFETY: `self.ptr` points to a uniquely owned, initialized `T`.
    unsafe { self.ptr.as_mut() }
  }
}

impl<T> AsRef<T> for CoreBox<T> {
  #[inline]
  fn as_ref(&self) -> &T {
    self
  }
}

impl<T> AsMut<T> for CoreBox<T> {
  #[inline]
  fn as_mut(&mut self) -> &mut T {
    self
  }
}

impl<T: fmt::Debug> fmt::Debug for CoreBox<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    (**self).fmt(f)
  }
}

impl<T> Drop for CoreBox<T> {
  fn drop(&mut self) {
    let _guard = RawDeallocGuard { ptr: self.ptr, cap: 1, alloc: &self.alloc };
    // SAFETY: `self.ptr` points to a live `T` and `_guard` deallocates after drop.
    unsafe {
      ptr::drop_in_place(self.ptr.as_ptr());
    }
  }
}

pub struct CoreVec<T> {
  ptr: NonNull<T>,
  len: usize,
  cap: usize,
  alloc: AllocHandle,
  _marker: PhantomData<T>,
}

impl<T> CoreVec<T> {
  #[inline]
  pub(crate) const fn new_in(alloc: AllocHandle) -> Self {
    let cap = if size_of::<T>() == 0 { usize::MAX } else { 0 };
    Self { ptr: NonNull::dangling(), len: 0, cap, alloc, _marker: PhantomData }
  }

  #[inline]
  pub(crate) fn try_with_capacity_in(
    cap: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    let mut vec = Self::new_in(alloc);
    vec.try_reserve_exact(cap)?;
    Ok(vec)
  }

  #[inline]
  pub(crate) fn with_capacity_in(cap: usize, alloc: AllocHandle) -> Self {
    Self::try_with_capacity_in(cap, alloc).unwrap_or_else(|_| {
      let layout = Layout::array::<T>(cap).unwrap_or(Layout::new::<T>());
      oom(layout);
    })
  }

  #[inline]
  pub(crate) const fn len(&self) -> usize {
    self.len
  }

  #[inline]
  pub(crate) const fn is_empty(&self) -> bool {
    self.len == 0
  }

  #[inline]
  pub(crate) const fn capacity(&self) -> usize {
    self.cap
  }

  #[inline]
  pub(crate) const fn allocator(&self) -> &AllocHandle {
    &self.alloc
  }

  #[inline]
  pub(crate) const fn as_ptr(&self) -> *const T {
    self.ptr.as_ptr()
  }

  #[inline]
  pub(crate) const fn as_mut_ptr(&mut self) -> *mut T {
    self.ptr.as_ptr()
  }

  #[inline]
  pub(crate) const fn as_slice(&self) -> &[T] {
    // SAFETY: `self.ptr` is valid for `self.len` initialized elements.
    unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
  }

  #[inline]
  pub(crate) const fn as_mut_slice(&mut self) -> &mut [T] {
    // SAFETY: `self.ptr` is uniquely owned and valid for `self.len` initialized elements.
    unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
  }

  #[inline]
  pub(crate) fn try_reserve(
    &mut self,
    additional: usize,
  ) -> Result<(), AllocError> {
    if additional <= self.cap - self.len {
      return Ok(());
    }
    let required = self.len.checked_add(additional).ok_or(AllocError)?;
    let new_cap = required.max(self.cap.saturating_mul(2)).max(4);
    self.realloc_to(new_cap)
  }

  #[inline]
  pub(crate) fn try_reserve_exact(
    &mut self,
    additional: usize,
  ) -> Result<(), AllocError> {
    if additional <= self.cap - self.len {
      return Ok(());
    }
    let required = self.len.checked_add(additional).ok_or(AllocError)?;
    self.realloc_to(required)
  }

  #[cold]
  #[inline(never)]
  fn realloc_to(&mut self, new_cap: usize) -> Result<(), AllocError> {
    if size_of::<T>() == 0 {
      return Err(AllocError);
    }
    let new_layout = Layout::array::<T>(new_cap).map_err(|_| AllocError)?;
    if new_layout.size() > isize::MAX as usize {
      return Err(AllocError);
    }
    let raw = if self.cap == 0 {
      self.alloc.allocate(new_layout)?
    } else {
      let old_layout = Layout::array::<T>(self.cap).map_err(|_| AllocError)?;
      // SAFETY: `self.ptr` was allocated from `self.alloc` with `old_layout`,
      // and `new_layout.size() >= old_layout.size()`.
      unsafe { self.alloc.grow(self.ptr.cast::<u8>(), old_layout, new_layout)? }
    };
    self.ptr = raw.cast::<T>();
    self.cap = new_cap;
    Ok(())
  }

  #[inline]
  pub(crate) fn push(&mut self, value: T) {
    if self.len == self.cap && self.try_reserve(1).is_err() {
      let layout = Layout::array::<T>(self.len.saturating_add(1))
        .unwrap_or(Layout::new::<T>());
      oom(layout);
    }
    // SAFETY: `self.len < self.cap`, so `self.ptr.add(self.len)` is writable.
    unsafe {
      self.ptr.as_ptr().add(self.len).write(value);
    }
    self.len += 1;
  }

  #[inline]
  pub(crate) fn pop(&mut self) -> Option<T> {
    if self.len == 0 {
      return None;
    }
    self.len -= 1;
    // SAFETY: `self.len` was > 0, so the element at the new `self.len` is initialized.
    Some(unsafe { self.ptr.as_ptr().add(self.len).read() })
  }

  pub(crate) fn remove(&mut self, index: usize) -> T {
    assert!(index < self.len, "index out of bounds");
    let ptr = self.ptr.as_ptr();
    // SAFETY: `index < self.len`, so `ptr.add(index)` is initialized and
    // shifting the remaining `self.len - index - 1` elements left by 1 is in-bounds.
    unsafe {
      let val = ptr.add(index).read();
      ptr::copy(ptr.add(index + 1), ptr.add(index), self.len - index - 1);
      self.len -= 1;
      val
    }
  }

  pub(crate) fn swap_remove(&mut self, index: usize) -> T {
    assert!(index < self.len, "index out of bounds");
    let last = self.len - 1;
    let ptr = self.ptr.as_ptr();
    // SAFETY: `index <= last < self.len`, so both slots are initialized.
    unsafe {
      let val = ptr.add(index).read();
      if index != last {
        ptr::copy_nonoverlapping(ptr.add(last), ptr.add(index), 1);
      }
      self.len = last;
      val
    }
  }

  pub(crate) fn retain(&mut self, mut f: impl FnMut(&T) -> bool) {
    struct RetainGuard<'a, T> {
      vec: &'a mut CoreVec<T>,
      write: usize,
      read: usize,
      orig_len: usize,
    }
    impl<T> Drop for RetainGuard<'_, T> {
      fn drop(&mut self) {
        let remaining = self.orig_len - self.read;
        if remaining > 0 && self.write != self.read {
          let ptr = self.vec.ptr.as_ptr();
          // SAFETY: `self.read + remaining == self.orig_len <= cap`, and
          // `self.write < self.read`, so shifting trailing live elements left is valid.
          unsafe {
            ptr::copy(ptr.add(self.read), ptr.add(self.write), remaining);
          }
        }
        self.vec.len = self.write + remaining;
      }
    }
    let orig_len = self.len;
    self.len = 0;
    let mut g = RetainGuard { vec: self, write: 0, read: 0, orig_len };
    while g.read < g.orig_len {
      let ptr = g.vec.ptr.as_ptr();
      // SAFETY: `g.read < g.orig_len`, so `ptr.add(g.read)` is initialized.
      let keep = unsafe { f(&*ptr.add(g.read)) };
      let idx = g.read;
      g.read += 1;
      if keep {
        if g.write != idx {
          // SAFETY: `g.write < idx < g.orig_len`; destination slot is empty.
          unsafe {
            ptr::copy_nonoverlapping(ptr.add(idx), ptr.add(g.write), 1);
          }
        }
        g.write += 1;
      } else {
        // SAFETY: `ptr.add(idx)` is initialized and outside `g.read..g.orig_len`.
        unsafe {
          ptr::drop_in_place(ptr.add(idx));
        }
      }
    }
  }

  #[inline]
  pub(crate) fn clear(&mut self) {
    self.truncate(0);
  }

  pub(crate) fn truncate(&mut self, new_len: usize) {
    if new_len >= self.len {
      return;
    }
    let drop_len = self.len - new_len;
    self.len = new_len;
    // SAFETY: elements in `new_len..new_len + drop_len` are initialized and no
    // longer part of `self.len`, so they will not be dropped twice.
    unsafe {
      ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
        self.ptr.as_ptr().add(new_len),
        drop_len,
      ));
    }
  }

  /// # Safety
  ///
  /// `new_len` must be `<= self.cap`, and all elements in `0..new_len` must be
  /// initialized.
  #[inline]
  pub(crate) unsafe fn set_len(&mut self, new_len: usize) {
    assert!(new_len <= self.cap);
    self.len = new_len;
  }

  pub(crate) fn try_resize_with(
    &mut self,
    new_len: usize,
    mut f: impl FnMut() -> Result<T, AllocError>,
  ) -> Result<(), AllocError> {
    if new_len <= self.len {
      self.truncate(new_len);
      return Ok(());
    }
    let additional = new_len - self.len;
    self.try_reserve(additional)?;
    for _ in 0..additional {
      self.push(f()?);
    }
    Ok(())
  }
}

impl<T: Clone> CoreVec<T> {
  pub(crate) fn resize(&mut self, new_len: usize, value: T) {
    if new_len <= self.len {
      self.truncate(new_len);
      return;
    }
    let additional = new_len - self.len;
    if self.try_reserve(additional).is_err() {
      let layout = Layout::array::<T>(new_len).unwrap_or(Layout::new::<T>());
      oom(layout);
    }
    for _ in 1..additional {
      self.push(value.clone());
    }
    self.push(value);
  }
}

impl<T: Copy> CoreVec<T> {
  pub(crate) fn extend_from_slice(&mut self, other: &[T]) {
    if other.is_empty() {
      return;
    }
    if self.try_reserve(other.len()).is_err() {
      let layout = Layout::array::<T>(self.len.saturating_add(other.len()))
        .unwrap_or(Layout::new::<T>());
      oom(layout);
    }
    // SAFETY: reserved capacity fits `self.len + other.len()`, and `other` does
    // not overlap `self`'s uninitialized tail.
    unsafe {
      ptr::copy_nonoverlapping(
        other.as_ptr(),
        self.ptr.as_ptr().add(self.len),
        other.len(),
      );
    }
    self.len += other.len();
  }
}

impl<T> Deref for CoreVec<T> {
  type Target = [T];

  #[inline]
  fn deref(&self) -> &[T] {
    self.as_slice()
  }
}

impl<T> DerefMut for CoreVec<T> {
  #[inline]
  fn deref_mut(&mut self) -> &mut [T] {
    self.as_mut_slice()
  }
}

impl<T: fmt::Debug> fmt::Debug for CoreVec<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    self.as_slice().fmt(f)
  }
}

impl<T: Clone> Clone for CoreVec<T> {
  fn clone(&self) -> Self {
    let mut out = Self::with_capacity_in(self.len, self.alloc.clone());
    for item in self.as_slice() {
      out.push(item.clone());
    }
    out
  }
}

impl<T: PartialEq> PartialEq for CoreVec<T> {
  fn eq(&self, other: &Self) -> bool {
    self.as_slice() == other.as_slice()
  }
}

impl<T: Eq> Eq for CoreVec<T> {}

impl<T> Drop for CoreVec<T> {
  fn drop(&mut self) {
    let _guard =
      RawDeallocGuard { ptr: self.ptr, cap: self.cap, alloc: &self.alloc };
    let len = self.len;
    self.len = 0;
    // SAFETY: `self.ptr` holds `len` initialized elements; `_guard` deallocates after drop.
    unsafe {
      ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), len));
    }
  }
}

pub struct CoreVecIntoIter<T> {
  ptr: NonNull<T>,
  cap: usize,
  start: usize,
  end: usize,
  alloc: AllocHandle,
  _marker: PhantomData<T>,
}

impl<T> Iterator for CoreVecIntoIter<T> {
  type Item = T;

  #[inline]
  fn next(&mut self) -> Option<T> {
    if self.start == self.end {
      return None;
    }
    let idx = self.start;
    self.start += 1;
    // SAFETY: `idx < self.end <= self.cap`, so the element is initialized and read once.
    Some(unsafe { self.ptr.as_ptr().add(idx).read() })
  }

  #[inline]
  fn size_hint(&self) -> (usize, Option<usize>) {
    let rem = self.end - self.start;
    (rem, Some(rem))
  }
}

impl<T> ExactSizeIterator for CoreVecIntoIter<T> {}

impl<T> Drop for CoreVecIntoIter<T> {
  fn drop(&mut self) {
    let _guard =
      RawDeallocGuard { ptr: self.ptr, cap: self.cap, alloc: &self.alloc };
    let start = self.start;
    let rem = self.end - start;
    self.start = self.end;
    // SAFETY: elements in `start..start + rem` are initialized and unconsumed.
    unsafe {
      ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
        self.ptr.as_ptr().add(start),
        rem,
      ));
    }
  }
}

impl<T> IntoIterator for CoreVec<T> {
  type Item = T;
  type IntoIter = CoreVecIntoIter<T>;

  fn into_iter(self) -> Self::IntoIter {
    let this = ManuallyDrop::new(self);
    // SAFETY: `this` is `ManuallyDrop`, so `alloc` is moved out once and `CoreVec::drop` never runs.
    let alloc = unsafe { ptr::read(&raw const this.alloc) };
    CoreVecIntoIter {
      ptr: this.ptr,
      cap: this.cap,
      start: 0,
      end: this.len,
      alloc,
      _marker: PhantomData,
    }
  }
}

impl<'a, T> IntoIterator for &'a CoreVec<T> {
  type Item = &'a T;
  type IntoIter = slice::Iter<'a, T>;

  #[inline]
  fn into_iter(self) -> Self::IntoIter {
    self.as_slice().iter()
  }
}

impl<'a, T> IntoIterator for &'a mut CoreVec<T> {
  type Item = &'a mut T;
  type IntoIter = slice::IterMut<'a, T>;

  #[inline]
  fn into_iter(self) -> Self::IntoIter {
    self.as_mut_slice().iter_mut()
  }
}

pub struct CoreBytes {
  ptr: NonNull<u8>,
  len: usize,
  alloc: AllocHandle,
}

impl CoreBytes {
  pub(crate) fn from_parts_in(parts: &[&[u8]], alloc: AllocHandle) -> Self {
    let mut len = 0usize;
    for part in parts {
      len =
        len.checked_add(part.len()).unwrap_or_else(|| oom(Layout::new::<u8>()));
    }
    let ptr = if len == 0 {
      NonNull::dangling()
    } else {
      let Ok(layout) = Layout::array::<u8>(len) else {
        oom(Layout::new::<u8>());
      };
      match alloc.allocate(layout) {
        Ok(raw) => raw.cast::<u8>(),
        Err(AllocError) => oom(layout),
      }
    };
    let mut offset = 0usize;
    for part in parts {
      if !part.is_empty() {
        // SAFETY: `offset + part.len() <= len`, and `ptr` is freshly allocated.
        unsafe {
          ptr::copy_nonoverlapping(
            part.as_ptr(),
            ptr.as_ptr().add(offset),
            part.len(),
          );
        }
        offset += part.len();
      }
    }
    Self { ptr, len, alloc }
  }

  #[inline]
  pub(crate) const fn as_slice(&self) -> &[u8] {
    // SAFETY: `self.ptr` is valid for `self.len` initialized bytes.
    unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
  }
}

impl Clone for CoreBytes {
  fn clone(&self) -> Self {
    Self::from_parts_in(&[self.as_slice()], self.alloc.clone())
  }
}

impl Drop for CoreBytes {
  fn drop(&mut self) {
    if self.len == 0 {
      return;
    }
    if let Ok(layout) = Layout::array::<u8>(self.len) {
      // SAFETY: `self.ptr` was allocated from `self.alloc` with `Layout::array::<u8>(self.len)`.
      unsafe {
        self.alloc.deallocate(self.ptr, layout);
      }
    }
  }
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
  buf: CoreVec<MaybeUninit<T>>,
  head: usize,
  len: usize,
}

impl<T> AllocDeque<T> {
  #[inline]
  pub(crate) fn new_in(alloc: AllocHandle) -> Self {
    Self { buf: CoreVec::new_in(alloc), head: 0, len: 0 }
  }

  pub(crate) fn try_with_capacity_in(
    cap: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    if cap == 0 || size_of::<T>() == 0 {
      return Ok(Self::new_in(alloc));
    }
    let alloc_cap = cap.checked_next_power_of_two().ok_or(AllocError)?;
    let mut buf = CoreVec::try_with_capacity_in(alloc_cap, alloc)?;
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
    let mut next =
      CoreVec::with_capacity_in(new_cap, self.buf.allocator().clone());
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
  fn core_box_zst_and_scalar() {
    let alloc = test_alloc();
    let zst = CoreBox::try_new_in((), alloc.clone());
    assert!(zst.is_ok());

    let val: u64 = kani::any();
    if let Ok(boxed) = CoreBox::try_new_in(val, alloc) {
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
