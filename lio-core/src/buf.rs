//! Owned zero-copy I/O buffers ([`IoBuf`], [`IoBufMut`], [`Slice`], [`SliceMut`], [`RecvBuf`]).
//!
//! Read and write operations move an owned [`IoBuf`] or [`IoBufMut`] into the
//! driver slot while the kernel touches its memory and return it inside
//! [`BufResult<T, B>`] on completion. Single buffers (`Vec<u8>`, `Box<[u8]>`,
//! `[u8; N]`, [`Slice`], [`SliceMut`]) store their slice descriptor inline;
//! tuples, fixed arrays, and `Vec`s of [`IoBytes`] / [`IoBytesMut`] perform
//! vectored scatter/gather I/O automatically.

#[cfg(feature = "alloc")]
use alloc_crate::boxed::Box;
#[cfg(feature = "alloc")]
use alloc_crate::vec::Vec;
use core::alloc::Allocator;
use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ops::Deref;
use core::ptr::NonNull;

use crate::alloc::{AllocHandle, AllocRc};

pub type BufResult<T, B> = (crate::Result<T>, B);

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BufSlice<'a> {
  ptr: NonNull<u8>,
  len: usize,
  _lt: PhantomData<&'a [u8]>,
}

// SAFETY: `BufSlice` is an immutable view over initialized bytes.
unsafe impl Send for BufSlice<'_> {}
// SAFETY: `BufSlice` carries no interior mutability.
unsafe impl Sync for BufSlice<'_> {}

impl<'a> BufSlice<'a> {
  #[inline]
  #[cfg_attr(
    kani,
    kani::ensures(|res: &Self| res.len == bytes.len()
      && res.ptr.as_ptr().cast_const() == bytes.as_ptr())
  )]
  pub const fn new(bytes: &'a [u8]) -> Self {
    Self {
      ptr: NonNull::from_ref(bytes).cast(),
      len: bytes.len(),
      _lt: PhantomData,
    }
  }

  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Self| res.len == 0))]
  pub const fn empty() -> Self {
    Self { ptr: NonNull::dangling(), len: 0, _lt: PhantomData }
  }

  #[inline]
  pub const fn as_ptr(self) -> *const u8 {
    self.ptr.as_ptr().cast_const()
  }

  #[inline]
  pub const fn len(self) -> usize {
    self.len
  }

  #[inline]
  pub const fn is_empty(self) -> bool {
    self.len == 0
  }

  #[inline]
  pub const fn as_slice(self) -> &'a [u8] {
    // SAFETY: `BufSlice<'a>` is only constructed from valid `'a` byte slices.
    unsafe {
      core::slice::from_raw_parts(self.ptr.as_ptr().cast_const(), self.len)
    }
  }
}

#[repr(C)]
#[derive(Debug)]
pub struct BufSliceMut<'a> {
  ptr: NonNull<u8>,
  len: usize,
  _lt: PhantomData<&'a mut [MaybeUninit<u8>]>,
}

// SAFETY: `BufSliceMut` uniquely borrows writable memory like `&mut [MaybeUninit<u8>]`.
unsafe impl Send for BufSliceMut<'_> {}

impl<'a> BufSliceMut<'a> {
  #[inline]
  pub fn from_uninit(bytes: &'a mut [MaybeUninit<u8>]) -> Self {
    Self {
      ptr: NonNull::from_mut(bytes).cast(),
      len: bytes.len(),
      _lt: PhantomData,
    }
  }

  #[inline]
  pub fn from_slice(bytes: &'a mut [u8]) -> Self {
    Self {
      ptr: NonNull::from_mut(bytes).cast(),
      len: bytes.len(),
      _lt: PhantomData,
    }
  }

  #[inline]
  pub const fn empty() -> Self {
    Self { ptr: NonNull::dangling(), len: 0, _lt: PhantomData }
  }

  #[inline]
  pub const fn as_mut_ptr(&self) -> *mut u8 {
    self.ptr.as_ptr()
  }

  #[inline]
  pub const fn len(&self) -> usize {
    self.len
  }

  #[inline]
  pub const fn is_empty(&self) -> bool {
    self.len == 0
  }

  /// # Safety
  ///
  /// The caller must not write `MaybeUninit::uninit()` into bytes that were
  /// already initialized before this call.
  #[inline]
  pub unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    // SAFETY: `BufSliceMut<'a>` uniquely borrows `self.len` writable bytes,
    // and the caller upholds not de-initializing initialized bytes.
    unsafe {
      core::slice::from_raw_parts_mut(self.ptr.as_ptr().cast(), self.len)
    }
  }

  #[inline]
  pub fn write_byte(&mut self, index: usize, value: u8) {
    assert!(index < self.len, "BufSliceMut write index out of bounds");
    // SAFETY: `index < self.len`, `self` uniquely borrows `self.len` bytes,
    // and writing an initialized `u8` preserves validity of initialized memory.
    unsafe { self.ptr.as_ptr().add(index).write(value) };
  }

  #[inline]
  pub fn copy_from_slice(&mut self, src: &[u8]) {
    assert_eq!(src.len(), self.len, "BufSliceMut copy length mismatch");
    // SAFETY: `self` uniquely borrows `self.len` writable bytes and `src` is
    // disjoint, initialized memory of the same length.
    unsafe {
      core::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.as_ptr(), self.len);
    }
  }
}

mod scratch {
  #[cfg(feature = "alloc")]
  use super::Vec;
  use super::{
    AllocHandle, BufSlice, BufSliceMut, MaybeUninit, NonNull, PhantomData,
  };

  #[repr(C)]
  #[derive(Copy, Clone, Debug)]
  pub struct RawSlice {
    ptr: NonNull<u8>,
    len: usize,
  }

  const _: () =
    assert!(size_of::<RawSlice>() == size_of::<BufSlice<'static>>());
  const _: () =
    assert!(align_of::<RawSlice>() == align_of::<BufSlice<'static>>());
  const _: () =
    assert!(size_of::<RawSlice>() == size_of::<BufSliceMut<'static>>());
  const _: () =
    assert!(align_of::<RawSlice>() == align_of::<BufSliceMut<'static>>());

  // SAFETY: `RawSlice` cannot be dereferenced outside crate-checked borrows.
  unsafe impl Send for RawSlice {}
  // SAFETY: `RawSlice` has no interior mutability.
  unsafe impl Sync for RawSlice {}

  pub trait BufScratch {
    fn new_in(alloc: AllocHandle) -> Self;
  }

  #[derive(Debug)]
  pub struct InlineScratch<const N: usize>([MaybeUninit<RawSlice>; N]);

  impl<const N: usize> InlineScratch<N> {
    #[inline]
    pub const fn new() -> Self {
      Self([MaybeUninit::uninit(); N])
    }
  }

  impl<const N: usize> BufScratch for InlineScratch<N> {
    #[inline]
    fn new_in(_alloc: AllocHandle) -> Self {
      Self::new()
    }
  }

  impl InlineScratch<1> {
    #[inline]
    pub fn one<'buf, 'scr>(
      &'scr mut self,
      bytes: &'buf [u8],
    ) -> &'scr [BufSlice<'buf>]
    where
      'buf: 'scr,
    {
      self.0[0].write(RawSlice {
        ptr: NonNull::from_ref(bytes).cast(),
        len: bytes.len(),
      });
      // SAFETY: `RawSlice` and `BufSlice<'buf>` are `#[repr(C)]` `(ptr, len)`
      // pairs, and `self.0[0]` was just initialized from `bytes` (`'buf: 'scr`).
      unsafe { core::slice::from_raw_parts(self.0.as_ptr().cast(), 1) }
    }

    #[inline]
    pub fn one_mut<'buf, 'scr>(
      &'scr mut self,
      bytes: &'buf mut [MaybeUninit<u8>],
    ) -> &'scr mut [BufSliceMut<'buf>]
    where
      'buf: 'scr,
    {
      self.0[0].write(RawSlice {
        ptr: NonNull::from_mut(bytes).cast(),
        len: bytes.len(),
      });
      // SAFETY: `RawSlice` and `BufSliceMut<'buf>` are `#[repr(C)]` `(ptr, len)`
      // pairs, and `self.0[0]` uniquely borrows `bytes` for `'scr` (`'buf: 'scr`).
      unsafe { core::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast(), 1) }
    }
  }

  impl<const N: usize> InlineScratch<N> {
    #[inline]
    pub fn cursor<'scr, 'buf>(&'scr mut self) -> ScratchCursor<'scr, 'buf>
    where
      'buf: 'scr,
    {
      ScratchCursor { slots: &mut self.0, len: 0, _lt: PhantomData }
    }

    #[inline]
    pub fn cursor_mut<'scr, 'buf>(
      &'scr mut self,
    ) -> ScratchCursorMut<'scr, 'buf>
    where
      'buf: 'scr,
    {
      ScratchCursorMut { slots: &mut self.0, len: 0, _lt: PhantomData }
    }
  }

  pub struct ScratchCursor<'scr, 'buf> {
    slots: &'scr mut [MaybeUninit<RawSlice>],
    len: usize,
    _lt: PhantomData<&'scr [BufSlice<'buf>]>,
  }

  impl<'scr, 'buf> ScratchCursor<'scr, 'buf>
  where
    'buf: 'scr,
  {
    #[inline]
    pub fn push(&mut self, bytes: &'buf [u8]) {
      assert!(self.len < self.slots.len(), "InlineScratch capacity exceeded");
      self.slots[self.len].write(RawSlice {
        ptr: NonNull::from_ref(bytes).cast(),
        len: bytes.len(),
      });
      self.len += 1;
    }

    #[inline]
    pub fn finish(self) -> &'scr [BufSlice<'buf>] {
      // SAFETY: the first `self.len` entries were initialized from `'buf` slices
      // with `'buf: 'scr`, and `RawSlice` matches `BufSlice` layout.
      unsafe {
        core::slice::from_raw_parts(self.slots.as_ptr().cast(), self.len)
      }
    }
  }

  pub struct ScratchCursorMut<'scr, 'buf> {
    slots: &'scr mut [MaybeUninit<RawSlice>],
    len: usize,
    _lt: PhantomData<&'scr mut [BufSliceMut<'buf>]>,
  }

  impl<'scr, 'buf> ScratchCursorMut<'scr, 'buf>
  where
    'buf: 'scr,
  {
    #[inline]
    pub fn push(&mut self, bytes: &'buf mut [MaybeUninit<u8>]) {
      assert!(self.len < self.slots.len(), "InlineScratch capacity exceeded");
      self.slots[self.len].write(RawSlice {
        ptr: NonNull::from_mut(bytes).cast(),
        len: bytes.len(),
      });
      self.len += 1;
    }

    #[inline]
    pub fn finish(self) -> &'scr mut [BufSliceMut<'buf>] {
      // SAFETY: the first `self.len` entries uniquely borrow disjoint `'buf`
      // regions with `'buf: 'scr`, and `RawSlice` matches `BufSliceMut` layout.
      unsafe {
        core::slice::from_raw_parts_mut(
          self.slots.as_mut_ptr().cast(),
          self.len,
        )
      }
    }
  }

  #[cfg(feature = "alloc")]
  #[derive(Debug)]
  pub struct ScratchVec(Vec<RawSlice, AllocHandle>);

  #[cfg(feature = "alloc")]
  impl BufScratch for ScratchVec {
    #[inline]
    fn new_in(alloc: AllocHandle) -> Self {
      Self(Vec::new_in(alloc))
    }
  }

  #[cfg(feature = "alloc")]
  impl ScratchVec {
    #[inline]
    pub fn cursor<'scr, 'buf>(
      &'scr mut self,
      cap: usize,
    ) -> ScratchVecCursor<'scr, 'buf>
    where
      'buf: 'scr,
    {
      self.0.clear();
      self.0.reserve(cap);
      ScratchVecCursor { vec: &mut self.0, _lt: PhantomData }
    }

    #[inline]
    pub fn cursor_mut<'scr, 'buf>(
      &'scr mut self,
      cap: usize,
    ) -> ScratchVecCursorMut<'scr, 'buf>
    where
      'buf: 'scr,
    {
      self.0.clear();
      self.0.reserve(cap);
      ScratchVecCursorMut { vec: &mut self.0, _lt: PhantomData }
    }
  }

  #[cfg(feature = "alloc")]
  pub struct ScratchVecCursor<'scr, 'buf> {
    vec: &'scr mut Vec<RawSlice, AllocHandle>,
    _lt: PhantomData<&'scr [BufSlice<'buf>]>,
  }

  #[cfg(feature = "alloc")]
  impl<'scr, 'buf> ScratchVecCursor<'scr, 'buf>
  where
    'buf: 'scr,
  {
    #[inline]
    pub fn push(&mut self, bytes: &'buf [u8]) {
      self.vec.push(RawSlice {
        ptr: NonNull::from_ref(bytes).cast(),
        len: bytes.len(),
      });
    }

    #[inline]
    pub fn finish(self) -> &'scr [BufSlice<'buf>] {
      // SAFETY: every element in `self.vec` was pushed from a `'buf` slice with
      // `'buf: 'scr`, and `RawSlice` matches `BufSlice` layout.
      unsafe {
        core::slice::from_raw_parts(self.vec.as_ptr().cast(), self.vec.len())
      }
    }
  }

  #[cfg(feature = "alloc")]
  pub struct ScratchVecCursorMut<'scr, 'buf> {
    vec: &'scr mut Vec<RawSlice, AllocHandle>,
    _lt: PhantomData<&'scr mut [BufSliceMut<'buf>]>,
  }

  #[cfg(feature = "alloc")]
  impl<'scr, 'buf> ScratchVecCursorMut<'scr, 'buf>
  where
    'buf: 'scr,
  {
    #[inline]
    pub fn push(&mut self, bytes: &'buf mut [MaybeUninit<u8>]) {
      self.vec.push(RawSlice {
        ptr: NonNull::from_mut(bytes).cast(),
        len: bytes.len(),
      });
    }

    #[inline]
    pub fn finish(self) -> &'scr mut [BufSliceMut<'buf>] {
      // SAFETY: every element in `self.vec` uniquely borrows a disjoint `'buf`
      // region with `'buf: 'scr`, and `RawSlice` matches `BufSliceMut` layout.
      unsafe {
        core::slice::from_raw_parts_mut(
          self.vec.as_mut_ptr().cast(),
          self.vec.len(),
        )
      }
    }
  }
}

#[cfg(feature = "alloc")]
pub(crate) use scratch::ScratchVec;
pub(crate) use scratch::{BufScratch, InlineScratch};

/// Contiguous byte buffer with stable address while pinned inside a driver slot.
///
/// # Safety
///
/// `as_slice` must return bytes whose address stays valid while `self` is not
/// mutated or dropped, and shared borrows must not reallocate or move them.
pub unsafe trait IoBytes: Sized {
  fn as_slice(&self) -> &[u8];
}

/// Contiguous writable buffer with stable address while pinned inside a driver
/// slot.
///
/// # Safety
///
/// `as_uninit_mut` must return `capacity()` writable bytes whose address stays
/// valid while `self` is pinned, and `set_init(len)` is called only after the
/// first `len` bytes of that region have been initialized (`len <= capacity()`).
pub unsafe trait IoBytesMut: IoBytes {
  fn capacity(&self) -> usize;

  /// # Safety
  ///
  /// The caller must not write `MaybeUninit::uninit()` into bytes that were
  /// already initialized.
  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>];

  /// # Safety
  ///
  /// The caller must have initialized at least the first `len` bytes of the
  /// slice returned by `as_uninit_mut`.
  unsafe fn set_init(&mut self, len: usize);
}

/// Read-only buffer or scatter/gather collection of buffers.
///
/// # Safety
///
/// Every `BufSlice` returned by `fill_slices` must remain valid at its address
/// while `self` is held in place without mutation or drop.
pub unsafe trait IoBuf: Sized {
  type Scratch: BufScratch;

  fn fill_slices<'buf, 'scr>(
    &'buf self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr [BufSlice<'buf>]
  where
    'buf: 'scr;

  fn total_len(&self) -> usize;

  #[inline]
  fn is_empty(&self) -> bool {
    self.total_len() == 0
  }
}

/// Writable buffer or scatter/gather collection of buffers.
///
/// # Safety
///
/// Every `BufSliceMut` returned by `fill_slices_mut` must name disjoint
/// writable memory that stays at its address while `self` is held in place
/// without mutation or drop.
pub unsafe trait IoBufMut: Sized {
  type Scratch: BufScratch;

  fn fill_slices_mut<'buf, 'scr>(
    &'buf mut self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr mut [BufSliceMut<'buf>]
  where
    'buf: 'scr;

  fn total_capacity(&self) -> usize;

  /// # Safety
  ///
  /// The caller must have initialized `bytes` sequential bytes across the
  /// slices returned by `fill_slices_mut` (`bytes <= total_capacity()`).
  unsafe fn set_init(&mut self, bytes: usize);
}

// SAFETY: `Vec<u8, A>` keeps its heap allocation at a stable address.
#[cfg(feature = "alloc")]
unsafe impl<A: Allocator> IoBytes for Vec<u8, A> {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self
  }
}

// SAFETY: `as_uninit_mut` exposes `0..capacity()`, and `set_len` stays within
// capacity.
#[cfg(feature = "alloc")]
unsafe impl<A: Allocator> IoBytesMut for Vec<u8, A> {
  #[inline]
  fn capacity(&self) -> usize {
    Self::capacity(self)
  }

  #[inline]
  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    let cap = Self::capacity(self);
    // SAFETY: `Vec` owns `cap` writable bytes at `as_mut_ptr()`, and caller
    // upholds not writing uninit bytes over `0..len`.
    unsafe { core::slice::from_raw_parts_mut(self.as_mut_ptr().cast(), cap) }
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= Self::capacity(self), "set_init exceeds Vec capacity");
    // SAFETY: caller guarantees `len` bytes were initialized, and `len <= cap`.
    unsafe { self.set_len(len) };
  }
}

// SAFETY: `Box<[u8], A>` keeps its heap allocation at a stable address.
#[cfg(feature = "alloc")]
unsafe impl<A: Allocator> IoBytes for Box<[u8], A> {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self
  }
}

// SAFETY: `Box<[u8], A>` is fully initialized over its entire length.
#[cfg(feature = "alloc")]
unsafe impl<A: Allocator> IoBytesMut for Box<[u8], A> {
  #[inline]
  fn capacity(&self) -> usize {
    self.len()
  }

  #[inline]
  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    let len = self.len();
    // SAFETY: `Box<[u8], A>` owns `len` initialized writable bytes, and caller
    // upholds not writing uninit bytes.
    unsafe { core::slice::from_raw_parts_mut(self.as_mut_ptr().cast(), len) }
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= self.len(), "set_init exceeds Box<[u8]> length");
  }
}

// SAFETY: `&'static [u8]` stays valid for `'static`.
unsafe impl IoBytes for &'static [u8] {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self
  }
}

// SAFETY: `&'static [u8; N]` stays valid for `'static`.
unsafe impl<const N: usize> IoBytes for &'static [u8; N] {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    (*self).as_slice()
  }
}

// SAFETY: `&'static str` stays valid for `'static`.
unsafe impl IoBytes for &'static str {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self.as_bytes()
  }
}

// SAFETY: `String` keeps its heap allocation at a stable address while not mutated or dropped.
#[cfg(feature = "alloc")]
unsafe impl IoBytes for alloc_crate::string::String {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self.as_bytes()
  }
}

// SAFETY: while pinned in a driver slot, `[u8; N]` is not moved.
unsafe impl<const N: usize> IoBytes for [u8; N] {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self
  }
}

// SAFETY: `[u8; N]` is fully initialized and stays in place while pinned in a
// driver slot.
unsafe impl<const N: usize> IoBytesMut for [u8; N] {
  #[inline]
  fn capacity(&self) -> usize {
    N
  }

  #[inline]
  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    // SAFETY: `[u8; N]` owns `N` writable bytes in place, and caller upholds
    // not writing uninit bytes.
    unsafe { core::slice::from_raw_parts_mut(self.as_mut_ptr().cast(), N) }
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= N, "set_init exceeds [u8; N] length");
  }
}

#[derive(Debug)]
pub struct Slice<B> {
  buf: B,
  start: usize,
  end: usize,
}

impl<B: IoBytes> Slice<B> {
  #[inline]
  pub fn new(buf: B, start: usize, end: usize) -> Self {
    let len = buf.as_slice().len();
    assert!(start <= end, "Slice start exceeds end");
    assert!(end <= len, "Slice end exceeds buffer length");
    Self { buf, start, end }
  }

  #[inline]
  pub fn from_offset(buf: B, start: usize) -> Self {
    let end = buf.as_slice().len();
    Self::new(buf, start, end)
  }
}

impl<B> Slice<B> {
  #[inline]
  pub const fn start(&self) -> usize {
    self.start
  }

  #[inline]
  pub const fn end(&self) -> usize {
    self.end
  }

  #[inline]
  pub fn into_inner(self) -> B {
    self.buf
  }

  #[inline]
  pub fn get_ref(&self) -> &B {
    &self.buf
  }
}

// SAFETY: `Slice<B>` projects a sub-range of `B::as_slice()`.
unsafe impl<B: IoBytes> IoBytes for Slice<B> {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    &self.buf.as_slice()[self.start..self.end]
  }
}

#[derive(Debug)]
pub struct SliceMut<B> {
  buf: B,
  start: usize,
  end: usize,
}

impl<B: IoBytesMut> SliceMut<B> {
  #[inline]
  pub fn new(buf: B, start: usize, end: usize) -> Self {
    let init_len = buf.as_slice().len();
    let cap = buf.capacity();
    assert!(start <= init_len, "SliceMut start exceeds initialized length");
    assert!(start <= end, "SliceMut start exceeds end");
    assert!(end <= cap, "SliceMut end exceeds buffer capacity");
    Self { buf, start, end }
  }

  #[inline]
  pub fn uninit_tail(buf: B) -> Self {
    let start = buf.as_slice().len();
    let end = buf.capacity();
    assert!(start <= end, "IoBytesMut initialized length exceeds capacity");
    Self { buf, start, end }
  }
}

impl<B> SliceMut<B> {
  #[inline]
  pub const fn start(&self) -> usize {
    self.start
  }

  #[inline]
  pub const fn end(&self) -> usize {
    self.end
  }

  #[inline]
  pub fn into_inner(self) -> B {
    self.buf
  }
}

// SAFETY: `start <= init_len`, so `as_slice()[start..]` is initialized.
unsafe impl<B: IoBytesMut> IoBytes for SliceMut<B> {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    let slice = self.buf.as_slice();
    let end = slice.len().min(self.end);
    &slice[self.start..end]
  }
}

// SAFETY: `start..end` lies within `buf.as_uninit_mut()`, and `start` bytes are
// already initialized before `start..start + written`.
unsafe impl<B: IoBytesMut> IoBytesMut for SliceMut<B> {
  #[inline]
  fn capacity(&self) -> usize {
    self.end - self.start
  }

  #[inline]
  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    // SAFETY: caller upholds not writing uninit bytes into initialized memory.
    let slice = unsafe { self.buf.as_uninit_mut() };
    &mut slice[self.start..self.end]
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= self.end - self.start, "set_init exceeds SliceMut window");
    let new_len = (self.start + len).max(self.buf.as_slice().len());
    // SAFETY: `0..self.buf.as_slice().len()` and `self.start..self.start + len`
    // are both initialized, and `self.start <= self.buf.as_slice().len()`.
    unsafe { self.buf.set_init(new_len) };
  }
}

// SAFETY: `B: IoBytes` guarantees stable slice memory while pinned.
unsafe impl<B: IoBytes> IoBuf for B {
  type Scratch = InlineScratch<1>;

  #[inline]
  fn fill_slices<'buf, 'scr>(
    &'buf self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr [BufSlice<'buf>]
  where
    'buf: 'scr,
  {
    scratch.one(self.as_slice())
  }

  #[inline]
  fn total_len(&self) -> usize {
    self.as_slice().len()
  }
}

// SAFETY: `B: IoBytesMut` guarantees stable writable memory while pinned.
unsafe impl<B: IoBytesMut> IoBufMut for B {
  type Scratch = InlineScratch<1>;

  #[inline]
  fn fill_slices_mut<'buf, 'scr>(
    &'buf mut self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr mut [BufSliceMut<'buf>]
  where
    'buf: 'scr,
  {
    // SAFETY: `BufSliceMut` only exposes safe initialized writes and requires
    // `unsafe` for `as_uninit_mut`.
    scratch.one_mut(unsafe { self.as_uninit_mut() })
  }

  #[inline]
  fn total_capacity(&self) -> usize {
    IoBytesMut::capacity(self)
  }

  #[inline]
  unsafe fn set_init(&mut self, bytes: usize) {
    // SAFETY: caller guarantees `bytes` bytes were initialized.
    unsafe { IoBytesMut::set_init(self, bytes) };
  }
}

macro_rules! impl_io_buf_tuple {
  ($count:expr, $($idx:tt: $T:ident),+) => {
    // SAFETY: each element is an `IoBytes`, so its bytes remain stable.
    unsafe impl<$($T: IoBytes),+> IoBuf for ($($T,)+) {
      type Scratch = InlineScratch<$count>;

      fn fill_slices<'buf, 'scr>(
        &'buf self,
        scratch: &'scr mut Self::Scratch,
      ) -> &'scr [BufSlice<'buf>]
      where
        'buf: 'scr,
      {
        let mut cur = scratch.cursor();
        $(cur.push(self.$idx.as_slice());)+
        cur.finish()
      }

      fn total_len(&self) -> usize {
        0usize $(.saturating_add(self.$idx.as_slice().len()))+
      }
    }

    // SAFETY: tuple fields are disjoint `IoBytesMut` buffers.
    unsafe impl<$($T: IoBytesMut),+> IoBufMut for ($($T,)+) {
      type Scratch = InlineScratch<$count>;

      fn fill_slices_mut<'buf, 'scr>(
        &'buf mut self,
        scratch: &'scr mut Self::Scratch,
      ) -> &'scr mut [BufSliceMut<'buf>]
      where
        'buf: 'scr,
      {
        let mut cur = scratch.cursor_mut();
        // SAFETY: `BufSliceMut` requires `unsafe` to expose `&mut [MaybeUninit<u8>]`.
        $(cur.push(unsafe { self.$idx.as_uninit_mut() });)+
        cur.finish()
      }

      fn total_capacity(&self) -> usize {
        0usize $(.saturating_add(IoBytesMut::capacity(&self.$idx)))+
      }

      unsafe fn set_init(&mut self, mut bytes: usize) {
        $(
          if bytes > 0 {
            let cap = IoBytesMut::capacity(&self.$idx);
            let take = bytes.min(cap);
            // SAFETY: caller initialized `bytes` sequential bytes across tuple elements.
            unsafe { IoBytesMut::set_init(&mut self.$idx, take) };
            bytes -= take;
          }
        )+
        assert_eq!(bytes, 0, "set_init exceeds tuple capacity");
      }
    }
  };
}

impl_io_buf_tuple!(1, 0: B0);
impl_io_buf_tuple!(2, 0: B0, 1: B1);
impl_io_buf_tuple!(3, 0: B0, 1: B1, 2: B2);
impl_io_buf_tuple!(4, 0: B0, 1: B1, 2: B2, 3: B3);
impl_io_buf_tuple!(5, 0: B0, 1: B1, 2: B2, 3: B3, 4: B4);
impl_io_buf_tuple!(6, 0: B0, 1: B1, 2: B2, 3: B3, 4: B4, 5: B5);
impl_io_buf_tuple!(7, 0: B0, 1: B1, 2: B2, 3: B3, 4: B4, 5: B5, 6: B6);
impl_io_buf_tuple!(8, 0: B0, 1: B1, 2: B2, 3: B3, 4: B4, 5: B5, 6: B6, 7: B7);

fn total_len_slice<B: IoBytes>(items: &[B]) -> usize {
  items.iter().fold(0usize, |sum, b| sum.saturating_add(b.as_slice().len()))
}

fn total_cap_slice<B: IoBytesMut>(items: &[B]) -> usize {
  items
    .iter()
    .fold(0usize, |sum, b| sum.saturating_add(IoBytesMut::capacity(b)))
}

unsafe fn set_init_slice<B: IoBytesMut>(
  items: &mut [B],
  mut bytes: usize,
  label: &str,
) {
  for item in items {
    if bytes == 0 {
      break;
    }
    let take = bytes.min(IoBytesMut::capacity(item));
    // SAFETY: caller initialized `bytes` sequential bytes across elements.
    unsafe { IoBytesMut::set_init(item, take) };
    bytes -= take;
  }
  assert_eq!(bytes, 0, "set_init exceeds {label} capacity");
}

// SAFETY: array elements are `IoBytes` whose slices stay stable while pinned.
unsafe impl<B: IoBytes, const N: usize> IoBuf for [B; N] {
  type Scratch = InlineScratch<N>;

  fn fill_slices<'buf, 'scr>(
    &'buf self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr [BufSlice<'buf>]
  where
    'buf: 'scr,
  {
    let mut cur = scratch.cursor();
    for item in self {
      cur.push(item.as_slice());
    }
    cur.finish()
  }

  fn total_len(&self) -> usize {
    total_len_slice(self)
  }
}

// SAFETY: array elements are disjoint `IoBytesMut` buffers.
unsafe impl<B: IoBytesMut, const N: usize> IoBufMut for [B; N] {
  type Scratch = InlineScratch<N>;

  fn fill_slices_mut<'buf, 'scr>(
    &'buf mut self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr mut [BufSliceMut<'buf>]
  where
    'buf: 'scr,
  {
    let mut cur = scratch.cursor_mut();
    for item in self {
      // SAFETY: `BufSliceMut` requires `unsafe` to expose `&mut [MaybeUninit<u8>]`.
      cur.push(unsafe { item.as_uninit_mut() });
    }
    cur.finish()
  }

  fn total_capacity(&self) -> usize {
    total_cap_slice(self)
  }

  unsafe fn set_init(&mut self, bytes: usize) {
    // SAFETY: caller initialized `bytes` sequential bytes across array elements.
    unsafe { set_init_slice(self, bytes, "array") };
  }
}

// SAFETY: `Vec` elements remain at stable addresses while `self` is not mutated.
#[cfg(feature = "alloc")]
unsafe impl<B: IoBytes, A: Allocator> IoBuf for Vec<B, A> {
  type Scratch = ScratchVec;

  fn fill_slices<'buf, 'scr>(
    &'buf self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr [BufSlice<'buf>]
  where
    'buf: 'scr,
  {
    let mut cur = scratch.cursor(self.len());
    for item in self {
      cur.push(item.as_slice());
    }
    cur.finish()
  }

  fn total_len(&self) -> usize {
    total_len_slice(self)
  }
}

// SAFETY: `Vec` elements are disjoint `IoBytesMut` buffers while `self` is pinned.
#[cfg(feature = "alloc")]
unsafe impl<B: IoBytesMut, A: Allocator> IoBufMut for Vec<B, A> {
  type Scratch = ScratchVec;

  fn fill_slices_mut<'buf, 'scr>(
    &'buf mut self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr mut [BufSliceMut<'buf>]
  where
    'buf: 'scr,
  {
    let mut cur = scratch.cursor_mut(self.len());
    for item in self {
      // SAFETY: `BufSliceMut` requires `unsafe` to expose `&mut [MaybeUninit<u8>]`.
      cur.push(unsafe { item.as_uninit_mut() });
    }
    cur.finish()
  }

  fn total_capacity(&self) -> usize {
    total_cap_slice(self)
  }

  unsafe fn set_init(&mut self, bytes: usize) {
    // SAFETY: caller initialized `bytes` sequential bytes across `Vec` elements.
    unsafe { set_init_slice(self, bytes, "Vec<B>") };
  }
}

pub(crate) type ReplenishFn =
  unsafe fn(ctx: *mut (), group: u16, buf_id: u16, ptr: *mut u8, len: u32);

pub(crate) struct BufPoolInner {
  ptr: NonNull<u8>,
  total_len: usize,
  alloc: AllocHandle,
  buf_size: u32,
  count: u16,
  group: u16,
  ctx: Cell<*mut ()>,
  replenish: ReplenishFn,
}

impl Drop for BufPoolInner {
  fn drop(&mut self) {
    if let Ok(layout) = core::alloc::Layout::array::<u8>(self.total_len) {
      // SAFETY: `ptr` was allocated with `layout` in `self.alloc` and all
      // `RecvBuf` borrows ended when the last `AllocRc<BufPoolInner>` dropped.
      unsafe { self.alloc.deallocate(self.ptr, layout) };
    }
  }
}

impl BufPoolInner {
  pub(crate) fn try_new_in(
    buf_size: u32,
    count: u16,
    group: u16,
    ctx: *mut (),
    replenish: ReplenishFn,
    alloc: AllocHandle,
  ) -> core::result::Result<Self, core::alloc::AllocError> {
    let total_len = usize::from(count)
      .checked_mul(buf_size as usize)
      .ok_or(core::alloc::AllocError)?;
    if total_len == 0 {
      return Err(core::alloc::AllocError);
    }
    let layout = core::alloc::Layout::array::<u8>(total_len)
      .map_err(|_| core::alloc::AllocError)?;
    let raw = alloc.allocate(layout)?.cast::<u8>();
    Ok(Self {
      ptr: raw,
      total_len,
      alloc,
      buf_size,
      count,
      group,
      ctx: Cell::new(ctx),
      replenish,
    })
  }

  #[inline]
  pub(crate) fn detach(&self) {
    self.ctx.set(core::ptr::null_mut());
  }

  #[inline]
  pub(crate) fn base_ptr(&self) -> *mut u8 {
    self.ptr.as_ptr()
  }

  #[inline]
  pub(crate) fn buf_size(&self) -> u32 {
    self.buf_size
  }

  #[inline]
  pub(crate) fn count(&self) -> u16 {
    self.count
  }

  #[inline]
  pub(crate) fn buf_ptr(&self, buf_id: u16) -> *mut u8 {
    assert!(buf_id < self.count, "buf_id out of bounds");
    let offset = usize::from(buf_id) * (self.buf_size as usize);
    // SAFETY: `buf_id < count` and `total_len == count * buf_size`.
    unsafe { self.ptr.as_ptr().add(offset) }
  }
}

pub struct RecvBuf {
  pool: AllocRc<BufPoolInner>,
  buf_id: u16,
  len: u32,
  _not_send: PhantomData<*const ()>,
}

const _: () = assert!(size_of::<RecvBuf>() <= 16);

impl RecvBuf {
  pub(crate) fn new(
    pool: AllocRc<BufPoolInner>,
    buf_id: u16,
    len: u32,
  ) -> Self {
    assert!(buf_id < pool.count, "RecvBuf buf_id out of bounds");
    assert!(len <= pool.buf_size, "RecvBuf len exceeds buf_size");
    Self { pool, buf_id, len, _not_send: PhantomData }
  }

  #[inline]
  pub fn group(&self) -> u16 {
    self.pool.group
  }

  #[inline]
  pub fn buf_id(&self) -> u16 {
    self.buf_id
  }
}

impl Deref for RecvBuf {
  type Target = [u8];

  #[inline]
  fn deref(&self) -> &[u8] {
    let ptr = self.pool.buf_ptr(self.buf_id).cast_const();
    // SAFETY: `self` exclusively owns `buf_id`'s `buf_size` region until drop,
    // and `self.len <= buf_size` bytes were initialized.
    unsafe { core::slice::from_raw_parts(ptr, self.len as usize) }
  }
}

impl AsRef<[u8]> for RecvBuf {
  #[inline]
  fn as_ref(&self) -> &[u8] {
    self
  }
}

impl fmt::Debug for RecvBuf {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RecvBuf")
      .field("group", &self.pool.group)
      .field("buf_id", &self.buf_id)
      .field("len", &self.len)
      .finish()
  }
}

impl Drop for RecvBuf {
  fn drop(&mut self) {
    let ctx = self.pool.ctx.get();
    if !ctx.is_null() {
      let ptr = self.pool.buf_ptr(self.buf_id);
      // SAFETY: `ctx` is live until `BufPoolInner::detach` clears it on driver
      // drop, and `self` exclusively owned `buf_id` until now.
      unsafe {
        (self.pool.replenish)(
          ctx,
          self.pool.group,
          self.buf_id,
          ptr,
          self.pool.buf_size,
        );
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use alloc_crate::format;
  use alloc_crate::rc::Rc;
  use alloc_crate::vec;
  use core::alloc::{AllocError, Layout};

  #[derive(Clone)]
  struct CountingAlloc(Rc<Cell<usize>>);

  // SAFETY: forwards directly to `Global` while tracking live allocations.
  unsafe impl Allocator for CountingAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
      let ptr = alloc_crate::alloc::Global.allocate(layout)?;
      self.0.set(self.0.get() + 1);
      Ok(ptr)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
      self.0.set(self.0.get() - 1);
      // SAFETY: `ptr` and `layout` came from `Global::allocate` above.
      unsafe { alloc_crate::alloc::Global.deallocate(ptr, layout) };
    }
  }

  #[test]
  fn buf_slice_and_primitive_io_bytes_contracts() {
    let empty = BufSlice::empty();
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    assert!(!empty.as_ptr().is_null());
    assert_eq!(empty.as_slice(), b"");

    let two = BufSlice::new(b"xy");
    assert_eq!(two.len(), 2);
    assert!(!two.is_empty());
    assert_eq!(two.as_ptr(), b"xy".as_ptr());
    assert_eq!(two.as_slice(), b"xy");

    let mut empty_m = BufSliceMut::empty();
    assert_eq!(empty_m.len(), 0);
    assert!(empty_m.is_empty());
    assert!(!empty_m.as_mut_ptr().is_null());
    // SAFETY: slice is empty; no bytes are written.
    assert!(unsafe { empty_m.as_uninit_mut() }.is_empty());

    let mut bytes = [9u8, 8u8];
    let raw_ptr = bytes.as_mut_ptr();
    let mut sm = BufSliceMut::from_slice(&mut bytes);
    assert_eq!(sm.len(), 2);
    assert!(!sm.is_empty());
    assert_eq!(sm.as_mut_ptr(), raw_ptr);
    sm.write_byte(1, 7);
    assert_eq!(bytes, [9, 7]);

    let mut uninit = [MaybeUninit::<u8>::uninit(); 3];
    let mut su = BufSliceMut::from_uninit(&mut uninit);
    assert_eq!(su.len(), 3);
    assert!(!su.is_empty());
    su.write_byte(2, 5);
    // SAFETY: index 2 was written above.
    assert_eq!(unsafe { uninit[2].assume_init() }, 5);

    let static_bytes: &'static [u8] = b"hello";
    assert!(!IoBuf::is_empty(&static_bytes));
    assert_eq!(IoBytes::as_slice(&static_bytes), b"hello");
    let empty_static: &'static [u8] = b"";
    assert!(IoBuf::is_empty(&empty_static));
    let static_arr: &'static [u8; 2] = b"hi";
    assert_eq!(IoBytes::as_slice(&static_arr), b"hi");
    let static_str: &'static str = "str";
    assert_eq!(IoBytes::as_slice(&static_str), b"str");
    let owned_str = alloc_crate::string::String::from("owned");
    assert_eq!(IoBytes::as_slice(&owned_str), b"owned");

    let mut boxed: Box<[u8]> = vec![1u8, 2, 3].into_boxed_slice();
    assert_eq!(IoBytes::as_slice(&boxed), &[1, 2, 3]);
    assert_eq!(IoBytesMut::capacity(&boxed), 3);
    // SAFETY: only initialized bytes are written.
    unsafe { IoBytesMut::as_uninit_mut(&mut boxed)[1].write(9) };
    // SAFETY: `Box<[u8]>` is initialized over its entire length.
    unsafe { IoBytesMut::set_init(&mut boxed, 3) };
    assert_eq!(&*boxed, &[1, 9, 3]);

    let mut arr = [4u8, 5, 6];
    assert_eq!(IoBytes::as_slice(&arr), &[4, 5, 6]);
    assert_eq!(IoBytesMut::capacity(&arr), 3);
    // SAFETY: only initialized bytes are written.
    unsafe { IoBytesMut::as_uninit_mut(&mut arr)[0].write(8) };
    // SAFETY: `[u8; 3]` is initialized over all 3 elements.
    unsafe { IoBytesMut::set_init(&mut arr, 3) };
    assert_eq!(arr, [8, 5, 6]);
  }

  #[test]
  fn single_slice_and_slice_mut_projections() {
    assert_eq!(size_of::<InlineScratch<1>>(), 2 * size_of::<usize>());

    let mut single: Vec<u8, AllocHandle> =
      Vec::with_capacity_in(8, crate::alloc::test_alloc());
    let mut s1 = InlineScratch::<1>::new();
    assert!(IoBuf::is_empty(&single));
    assert_eq!(single.total_capacity(), 8);
    {
      let slices = single.fill_slices_mut(&mut s1);
      assert_eq!(slices.len(), 1);
      assert_eq!(slices[0].len(), 8);
      slices[0].write_byte(0, b'a');
      slices[0].write_byte(1, b'b');
    }
    // SAFETY: 2 bytes were written above.
    unsafe { IoBufMut::set_init(&mut single, 2) };
    assert!(!IoBuf::is_empty(&single));
    assert_eq!(single.total_len(), 2);
    assert_eq!(single.fill_slices(&mut s1)[0].as_slice(), b"ab");

    let mut tail = SliceMut::uninit_tail(single);
    assert_eq!(tail.start(), 2);
    assert_eq!(tail.end(), 8);
    assert_eq!(IoBytes::as_slice(&tail), b"");
    assert_eq!(IoBytesMut::capacity(&tail), 6);
    tail.fill_slices_mut(&mut s1)[0].write_byte(0, b'c');
    tail.fill_slices_mut(&mut s1)[0].write_byte(1, b'd');
    // SAFETY: 2 bytes were written into the uninitialized tail above.
    unsafe { IoBufMut::set_init(&mut tail, 2) };
    let mut full = tail.into_inner();
    assert_eq!(full.as_slice(), b"abcd");
    full.reserve(4);

    let mut win = SliceMut::new(full, 2, 5);
    assert_eq!(win.start(), 2);
    assert_eq!(win.end(), 5);
    assert_eq!(IoBytes::as_slice(&win), b"cd");
    assert_eq!(IoBytesMut::capacity(&win), 3);
    for (idx, b) in (*b"xyz").into_iter().enumerate() {
      // SAFETY: only initialized bytes are written.
      unsafe { IoBytesMut::as_uninit_mut(&mut win)[idx].write(b) };
    }
    // SAFETY: 3 bytes were written across `2..5`.
    unsafe { IoBytesMut::set_init(&mut win, 3) };
    let updated = win.into_inner();
    assert_eq!(updated.as_slice(), b"abxyz");

    let sub = Slice::from_offset(updated, 2);
    assert_eq!(sub.start(), 2);
    assert_eq!(sub.end(), 5);
    assert_eq!(sub.get_ref().as_slice(), b"abxyz");
    assert_eq!(IoBytes::as_slice(&sub), b"xyz");
    let back = sub.into_inner();
    assert_eq!(back.as_slice(), b"abxyz");
  }

  #[test]
  fn tuple_array_and_vec_vectored_buffers() {
    let mut tup = (vec![0u8; 2], Vec::with_capacity(4));
    let mut s2 = InlineScratch::<2>::new();
    assert_eq!(tup.total_capacity(), 6);
    {
      let slices = tup.fill_slices_mut(&mut s2);
      assert_eq!(slices.len(), 2);
      slices[0].write_byte(0, 1);
      slices[0].write_byte(1, 2);
      slices[1].write_byte(0, 3);
      slices[1].write_byte(1, 4);
      slices[1].write_byte(2, 5);
    }
    // SAFETY: 5 bytes were written across both tuple segments above.
    unsafe { IoBufMut::set_init(&mut tup, 5) };
    assert_eq!(tup.total_len(), 5);
    let r_tup = tup.fill_slices(&mut s2);
    assert_eq!(r_tup.len(), 2);
    assert_eq!(r_tup[0].as_slice(), &[1, 2]);
    assert_eq!(r_tup[1].as_slice(), &[3, 4, 5]);

    let mut arr = [Vec::<u8>::with_capacity(2), Vec::<u8>::with_capacity(3)];
    assert_eq!(arr.total_capacity(), 5);
    {
      let slices = arr.fill_slices_mut(&mut s2);
      assert_eq!(slices.len(), 2);
      slices[0].write_byte(0, 10);
      slices[0].write_byte(1, 20);
      slices[1].write_byte(0, 30);
      slices[1].write_byte(1, 40);
    }
    // SAFETY: 4 bytes were written sequentially across array elements.
    unsafe { IoBufMut::set_init(&mut arr, 4) };
    assert_eq!(arr.total_len(), 4);
    let r_arr = arr.fill_slices(&mut s2);
    assert_eq!(r_arr.len(), 2);
    assert_eq!(r_arr[0].as_slice(), &[10, 20]);
    assert_eq!(r_arr[1].as_slice(), &[30, 40]);

    let live = Rc::new(Cell::new(0));
    let handle = AllocHandle::new(CountingAlloc(live.clone())).unwrap();
    let mut sv = ScratchVec::new_in(handle);
    let mut dyn_bufs =
      vec![Vec::<u8>::with_capacity(2), Vec::<u8>::with_capacity(3)];
    assert_eq!(dyn_bufs.total_capacity(), 5);
    {
      let slices = dyn_bufs.fill_slices_mut(&mut sv);
      assert_eq!(live.get(), 2);
      assert_eq!(slices.len(), 2);
      slices[0].write_byte(0, 7);
      slices[0].write_byte(1, 8);
      slices[1].write_byte(0, 9);
      slices[1].write_byte(1, 10);
    }
    // SAFETY: 4 bytes were written sequentially across `Vec` elements.
    unsafe { IoBufMut::set_init(&mut dyn_bufs, 4) };
    assert_eq!(dyn_bufs.total_len(), 4);
    let r_vec = dyn_bufs.fill_slices(&mut sv);
    assert_eq!(r_vec.len(), 2);
    assert_eq!(r_vec[0].as_slice(), &[7, 8]);
    assert_eq!(r_vec[1].as_slice(), &[9, 10]);
    drop(sv);
    assert_eq!(live.get(), 0);
  }

  unsafe fn record_replenish(
    ctx: *mut (),
    group: u16,
    buf_id: u16,
    ptr: *mut u8,
    len: u32,
  ) {
    // SAFETY: `ctx` points to `Cell<(u16, u16, *mut u8, u32, usize)>` on stack.
    let slot =
      unsafe { &*(ctx as *const Cell<(u16, u16, *mut u8, u32, usize)>) };
    let prev = slot.get();
    slot.set((group, buf_id, ptr, len, prev.4 + 1));
  }

  #[test]
  fn buf_pool_and_recv_buf_lifecycle() {
    let live = Rc::new(Cell::new(0));
    let alloc = AllocHandle::new(CountingAlloc(live.clone())).unwrap();
    assert!(
      BufPoolInner::try_new_in(
        0,
        4,
        1,
        core::ptr::null_mut(),
        record_replenish,
        alloc.clone()
      )
      .is_err()
    );
    assert!(
      BufPoolInner::try_new_in(
        4,
        0,
        1,
        core::ptr::null_mut(),
        record_replenish,
        alloc.clone()
      )
      .is_err()
    );

    let recorded = Cell::new((0u16, 0u16, core::ptr::null_mut(), 0u32, 0usize));
    let ctx_ptr = (&raw const recorded).cast_mut().cast::<()>();
    let raw_pool = BufPoolInner::try_new_in(
      4,
      3,
      7,
      ctx_ptr,
      record_replenish,
      alloc.clone(),
    )
    .unwrap();
    assert_eq!(raw_pool.buf_size(), 4);
    assert_eq!(raw_pool.count(), 3);
    assert!(!raw_pool.base_ptr().is_null());
    let pool = AllocRc::try_new_in(raw_pool, alloc).unwrap();
    let p2 = pool.buf_ptr(2);
    assert_eq!(p2, pool.base_ptr().wrapping_add(8));
    // SAFETY: `p2` points to 4 writable bytes in `buf_id == 2`.
    unsafe { core::ptr::copy_nonoverlapping(b"wxyz".as_ptr(), p2, 4) };

    let rbuf = RecvBuf::new(pool.clone(), 2, 4);
    assert_eq!(rbuf.group(), 7);
    assert_eq!(rbuf.buf_id(), 2);
    assert_eq!(&*rbuf, b"wxyz");
    assert_eq!(rbuf.as_ref(), b"wxyz");
    let dbg = format!("{rbuf:?}");
    assert!(dbg.contains("RecvBuf"));
    assert!(dbg.contains('7'));
    drop(rbuf);
    assert_eq!(recorded.get(), (7, 2, p2, 4, 1));

    pool.detach();
    let detached_buf = RecvBuf::new(pool.clone(), 2, 2);
    assert_eq!(&*detached_buf, b"wx");
    drop(detached_buf);
    assert_eq!(recorded.get().4, 1);
    drop(pool);
    assert_eq!(live.get(), 0);
  }

  #[test]
  fn slice_mut_and_vectored_set_init_preserve_existing_bytes() {
    let mut v = Vec::from(b"abcdef".as_slice());
    let mut sm = SliceMut::new(v, 1, 5);
    // SAFETY: `1..3` was already initialized and remains initialized.
    unsafe { IoBytesMut::set_init(&mut sm, 2) };
    v = sm.into_inner();
    assert_eq!(v.as_slice(), b"abcdef");

    let mut pair = (Vec::from(b"aa".as_slice()), Vec::from(b"bbb".as_slice()));
    // SAFETY: 1 byte initialized in first element; second element untouched.
    unsafe { IoBufMut::set_init(&mut pair, 1) };
    assert_eq!(pair.0.len(), 1);
    assert_eq!(pair.1.as_slice(), b"bbb");

    let mut arr = [Vec::from(b"xx".as_slice()), Vec::from(b"yyy".as_slice())];
    // SAFETY: 1 byte initialized in first element; second element untouched.
    unsafe { IoBufMut::set_init(&mut arr, 1) };
    assert_eq!(arr[0].len(), 1);
    assert_eq!(arr[1].as_slice(), b"yyy");
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  #[kani::unwind(6)]
  fn buf_slice_as_slice_sound() {
    let arr: [u8; 4] = kani::any();
    let start: usize = kani::any();
    let end: usize = kani::any();
    kani::assume(start <= end && end <= arr.len());

    let sub = &arr[start..end];
    let bs = BufSlice::new(sub);
    assert_eq!(bs.len(), end - start);
    assert_eq!(bs.is_empty(), start == end);
    assert_eq!(bs.as_slice(), sub);
  }

  #[kani::proof]
  fn buf_slice_empty_sound() {
    let bs = BufSlice::empty();
    assert_eq!(bs.len(), 0);
    assert!(bs.is_empty());
    assert_eq!(bs.as_slice(), &[]);
  }

  #[kani::proof]
  #[kani::unwind(6)]
  fn slice_and_slice_mut_bounds() {
    let arr: [u8; 4] = kani::any();
    let start: usize = kani::any();
    let end: usize = kani::any();
    kani::assume(start <= end && end <= arr.len());

    let s = Slice::new(arr, start, end);
    assert_eq!(s.start(), start);
    assert_eq!(s.end(), end);
    assert_eq!(s.as_slice(), &arr[start..end]);

    let mut sm = SliceMut::new(arr, start, end);
    assert_eq!(sm.start(), start);
    assert_eq!(sm.end(), end);
    // SAFETY: no uninit bytes are written.
    assert_eq!(unsafe { sm.as_uninit_mut() }.len(), end - start);
  }

  #[kani::proof_for_contract(BufSlice::new)]
  fn verify_buf_slice_new_contract() {
    let arr: [u8; 4] = kani::any();
    let start: usize = kani::any();
    let end: usize = kani::any();
    kani::assume(start <= end && end <= arr.len());
    let _ = BufSlice::new(&arr[start..end]);
  }

  #[kani::proof_for_contract(BufSlice::empty)]
  fn verify_buf_slice_empty_contract() {
    let _ = BufSlice::empty();
  }

  #[kani::proof]
  #[kani::unwind(6)]
  fn buf_slice_mut_from_slice_and_empty_sound() {
    let mut arr: [u8; 4] = kani::any();
    let start: usize = kani::any();
    let end: usize = kani::any();
    kani::assume(start <= end && end <= arr.len());

    let mut bsm = BufSliceMut::from_slice(&mut arr[start..end]);
    assert_eq!(bsm.len(), end - start);
    assert_eq!(bsm.is_empty(), start == end);
    // SAFETY: no uninit bytes are written.
    assert_eq!(unsafe { bsm.as_uninit_mut() }.len(), end - start);

    let mut empty = BufSliceMut::empty();
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    // SAFETY: slice is empty; no bytes are written.
    assert_eq!(unsafe { empty.as_uninit_mut() }.len(), 0);
  }
}
