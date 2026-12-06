//! Owned zero-copy I/O buffers ([`IoBuf`], [`IoBufMut`], [`Slice`], [`SliceMut`], [`RecvBuf`]).
//!
//! Read and write operations move an owned [`IoBuf`] or [`IoBufMut`] into the
//! driver slot while the kernel touches its memory and return it inside
//! [`BufResult<T, B>`] on completion. Single buffers (`Vec<u8>`, `Box<[u8]>`,
//! `[u8; N]`, [`Slice`], [`SliceMut`]) store their slice descriptor inline;
//! tuples, fixed arrays, and `Vec`s of [`IoBytes`] / [`IoBytesMut`] perform
//! vectored scatter/gather I/O automatically.

use alloc_crate::boxed::Box;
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
  ptr: *const u8,
  len: usize,
  _lt: PhantomData<&'a [u8]>,
}

// SAFETY: `BufSlice` is an immutable view over initialized bytes.
unsafe impl Send for BufSlice<'_> {}
// SAFETY: `BufSlice` carries no interior mutability.
unsafe impl Sync for BufSlice<'_> {}

impl<'a> BufSlice<'a> {
  #[inline]
  pub const fn new(bytes: &'a [u8]) -> Self {
    Self { ptr: bytes.as_ptr(), len: bytes.len(), _lt: PhantomData }
  }

  #[inline]
  pub const fn empty() -> Self {
    Self { ptr: NonNull::<u8>::dangling().as_ptr(), len: 0, _lt: PhantomData }
  }

  #[inline]
  pub const fn as_ptr(self) -> *const u8 {
    self.ptr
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
    unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
  }
}

#[repr(C)]
#[derive(Debug)]
pub struct BufSliceMut<'a> {
  ptr: *mut u8,
  len: usize,
  _lt: PhantomData<&'a mut [MaybeUninit<u8>]>,
}

// SAFETY: `BufSliceMut` uniquely borrows writable memory like `&mut [MaybeUninit<u8>]`.
unsafe impl Send for BufSliceMut<'_> {}

impl<'a> BufSliceMut<'a> {
  #[inline]
  pub fn from_uninit(bytes: &'a mut [MaybeUninit<u8>]) -> Self {
    Self { ptr: bytes.as_mut_ptr().cast(), len: bytes.len(), _lt: PhantomData }
  }

  #[inline]
  pub fn from_slice(bytes: &'a mut [u8]) -> Self {
    Self { ptr: bytes.as_mut_ptr(), len: bytes.len(), _lt: PhantomData }
  }

  #[inline]
  pub const fn empty() -> Self {
    Self { ptr: NonNull::<u8>::dangling().as_ptr(), len: 0, _lt: PhantomData }
  }

  #[inline]
  pub const fn as_mut_ptr(&self) -> *mut u8 {
    self.ptr
  }

  #[inline]
  pub const fn len(&self) -> usize {
    self.len
  }

  #[inline]
  pub const fn is_empty(&self) -> bool {
    self.len == 0
  }

  #[inline]
  pub fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    // SAFETY: `BufSliceMut<'a>` uniquely borrows `self.len` writable bytes.
    unsafe { core::slice::from_raw_parts_mut(self.ptr.cast(), self.len) }
  }
}

mod scratch {
  use super::*;

  #[repr(C)]
  #[derive(Copy, Clone, Debug)]
  pub struct RawSlice {
    ptr: *mut u8,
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

  impl RawSlice {
    pub const EMPTY: Self =
      Self { ptr: NonNull::<u8>::dangling().as_ptr(), len: 0 };
  }

  impl Default for RawSlice {
    #[inline]
    fn default() -> Self {
      Self::EMPTY
    }
  }

  pub trait BufScratch: Default {
    #[inline]
    fn new_in(alloc: AllocHandle) -> Self {
      let _ = alloc;
      Self::default()
    }
  }

  #[derive(Debug)]
  pub struct InlineScratch<const N: usize>([RawSlice; N]);

  impl<const N: usize> Default for InlineScratch<N> {
    #[inline]
    fn default() -> Self {
      Self([RawSlice::EMPTY; N])
    }
  }

  impl<const N: usize> BufScratch for InlineScratch<N> {}

  impl InlineScratch<1> {
    #[inline]
    pub fn one<'buf, 'scr>(
      &'scr mut self,
      bytes: &'buf [u8],
    ) -> &'scr [BufSlice<'buf>]
    where
      'buf: 'scr,
    {
      self.0[0] = RawSlice { ptr: bytes.as_ptr().cast_mut(), len: bytes.len() };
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
      self.0[0] = RawSlice { ptr: bytes.as_mut_ptr().cast(), len: bytes.len() };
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
    slots: &'scr mut [RawSlice],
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
      self.slots[self.len] =
        RawSlice { ptr: bytes.as_ptr().cast_mut(), len: bytes.len() };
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
    slots: &'scr mut [RawSlice],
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
      self.slots[self.len] =
        RawSlice { ptr: bytes.as_mut_ptr().cast(), len: bytes.len() };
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

  #[derive(Debug)]
  pub struct ScratchVec(Vec<RawSlice, AllocHandle>);

  impl Default for ScratchVec {
    #[inline]
    fn default() -> Self {
      Self(Vec::new_in(AllocHandle::global()))
    }
  }

  impl BufScratch for ScratchVec {
    #[inline]
    fn new_in(alloc: AllocHandle) -> Self {
      Self(Vec::new_in(alloc))
    }
  }

  impl ScratchVec {
    #[inline]
    pub fn cursor<'scr, 'buf>(&'scr mut self) -> ScratchVecCursor<'scr, 'buf>
    where
      'buf: 'scr,
    {
      self.0.clear();
      ScratchVecCursor { vec: &mut self.0, _lt: PhantomData }
    }

    #[inline]
    pub fn cursor_mut<'scr, 'buf>(
      &'scr mut self,
    ) -> ScratchVecCursorMut<'scr, 'buf>
    where
      'buf: 'scr,
    {
      self.0.clear();
      ScratchVecCursorMut { vec: &mut self.0, _lt: PhantomData }
    }
  }

  pub struct ScratchVecCursor<'scr, 'buf> {
    vec: &'scr mut Vec<RawSlice, AllocHandle>,
    _lt: PhantomData<&'scr [BufSlice<'buf>]>,
  }

  impl<'scr, 'buf> ScratchVecCursor<'scr, 'buf>
  where
    'buf: 'scr,
  {
    #[inline]
    pub fn reserve(&mut self, count: usize) {
      self.vec.reserve(count);
    }

    #[inline]
    pub fn push(&mut self, bytes: &'buf [u8]) {
      self
        .vec
        .push(RawSlice { ptr: bytes.as_ptr().cast_mut(), len: bytes.len() });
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

  pub struct ScratchVecCursorMut<'scr, 'buf> {
    vec: &'scr mut Vec<RawSlice, AllocHandle>,
    _lt: PhantomData<&'scr mut [BufSliceMut<'buf>]>,
  }

  impl<'scr, 'buf> ScratchVecCursorMut<'scr, 'buf>
  where
    'buf: 'scr,
  {
    #[inline]
    pub fn reserve(&mut self, count: usize) {
      self.vec.reserve(count);
    }

    #[inline]
    pub fn push(&mut self, bytes: &'buf mut [MaybeUninit<u8>]) {
      self
        .vec
        .push(RawSlice { ptr: bytes.as_mut_ptr().cast(), len: bytes.len() });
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

pub(crate) use scratch::{BufScratch, InlineScratch, ScratchVec};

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

  fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>];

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
unsafe impl<A: Allocator> IoBytes for Vec<u8, A> {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self
  }
}

// SAFETY: `as_uninit_mut` exposes `0..capacity()`, and `set_len` stays within
// capacity.
unsafe impl<A: Allocator> IoBytesMut for Vec<u8, A> {
  #[inline]
  fn capacity(&self) -> usize {
    Vec::capacity(self)
  }

  #[inline]
  fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    let cap = Vec::capacity(self);
    // SAFETY: `Vec` owns `cap` writable bytes at `as_mut_ptr()`.
    unsafe { core::slice::from_raw_parts_mut(self.as_mut_ptr().cast(), cap) }
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= Vec::capacity(self), "set_init exceeds Vec capacity");
    // SAFETY: caller guarantees `len` bytes were initialized, and `len <= cap`.
    unsafe { self.set_len(len) };
  }
}

// SAFETY: `Box<[u8], A>` keeps its heap allocation at a stable address.
unsafe impl<A: Allocator> IoBytes for Box<[u8], A> {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self
  }
}

// SAFETY: `Box<[u8], A>` is fully initialized over its entire length.
unsafe impl<A: Allocator> IoBytesMut for Box<[u8], A> {
  #[inline]
  fn capacity(&self) -> usize {
    self.len()
  }

  #[inline]
  fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    let len = self.len();
    // SAFETY: `Box<[u8], A>` owns `len` initialized writable bytes.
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
  fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    // SAFETY: `[u8; N]` owns `N` writable bytes in place.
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

  #[inline]
  pub fn get_mut(&mut self) -> &mut B {
    &mut self.buf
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
  fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    &mut self.buf.as_uninit_mut()[self.start..self.end]
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= self.end - self.start, "set_init exceeds SliceMut window");
    // SAFETY: `0..self.start` was already initialized on construction, and the
    // caller initialized `self.start..self.start + len`.
    unsafe { self.buf.set_init(self.start + len) };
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
    scratch.one_mut(self.as_uninit_mut())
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
        0 $(+ self.$idx.as_slice().len())+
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
        $(cur.push(self.$idx.as_uninit_mut());)+
        cur.finish()
      }

      fn total_capacity(&self) -> usize {
        0 $(+ IoBytesMut::capacity(&self.$idx))+
      }

      unsafe fn set_init(&mut self, mut bytes: usize) {
        $(
          let cap = IoBytesMut::capacity(&self.$idx);
          let take = bytes.min(cap);
          // SAFETY: caller initialized `bytes` sequential bytes across tuple elements.
          unsafe { IoBytesMut::set_init(&mut self.$idx, take) };
          bytes -= take;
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
    let mut sum = 0;
    for item in self {
      sum += item.as_slice().len();
    }
    sum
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
      cur.push(item.as_uninit_mut());
    }
    cur.finish()
  }

  fn total_capacity(&self) -> usize {
    let mut sum = 0;
    for item in self {
      sum += IoBytesMut::capacity(item);
    }
    sum
  }

  unsafe fn set_init(&mut self, mut bytes: usize) {
    for item in self {
      let cap = IoBytesMut::capacity(item);
      let take = bytes.min(cap);
      // SAFETY: caller initialized `bytes` sequential bytes across array elements.
      unsafe { IoBytesMut::set_init(item, take) };
      bytes -= take;
    }
    assert_eq!(bytes, 0, "set_init exceeds array capacity");
  }
}

// SAFETY: `Vec` elements remain at stable addresses while `self` is not mutated.
unsafe impl<B: IoBytes, A: Allocator> IoBuf for Vec<B, A> {
  type Scratch = ScratchVec;

  fn fill_slices<'buf, 'scr>(
    &'buf self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr [BufSlice<'buf>]
  where
    'buf: 'scr,
  {
    let mut cur = scratch.cursor();
    cur.reserve(self.len());
    for item in self {
      cur.push(item.as_slice());
    }
    cur.finish()
  }

  fn total_len(&self) -> usize {
    let mut sum = 0;
    for item in self {
      sum += item.as_slice().len();
    }
    sum
  }
}

// SAFETY: `Vec` elements are disjoint `IoBytesMut` buffers while `self` is pinned.
unsafe impl<B: IoBytesMut, A: Allocator> IoBufMut for Vec<B, A> {
  type Scratch = ScratchVec;

  fn fill_slices_mut<'buf, 'scr>(
    &'buf mut self,
    scratch: &'scr mut Self::Scratch,
  ) -> &'scr mut [BufSliceMut<'buf>]
  where
    'buf: 'scr,
  {
    let mut cur = scratch.cursor_mut();
    cur.reserve(self.len());
    for item in self {
      cur.push(item.as_uninit_mut());
    }
    cur.finish()
  }

  fn total_capacity(&self) -> usize {
    let mut sum = 0;
    for item in self {
      sum += IoBytesMut::capacity(item);
    }
    sum
  }

  unsafe fn set_init(&mut self, mut bytes: usize) {
    for item in self {
      let cap = IoBytesMut::capacity(item);
      let take = bytes.min(cap);
      // SAFETY: caller initialized `bytes` sequential bytes across `Vec` elements.
      unsafe { IoBytesMut::set_init(item, take) };
      bytes -= take;
    }
    assert_eq!(bytes, 0, "set_init exceeds Vec<B> capacity");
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
    if self.total_len > 0
      && let Ok(layout) = core::alloc::Layout::array::<u8>(self.total_len)
    {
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
    let layout = core::alloc::Layout::array::<u8>(total_len)
      .map_err(|_| core::alloc::AllocError)?;
    let ptr = if total_len == 0 {
      NonNull::dangling()
    } else {
      let raw = alloc.allocate(layout)?.cast::<u8>();
      // SAFETY: `raw` points to `total_len` freshly allocated writable bytes.
      unsafe { core::ptr::write_bytes(raw.as_ptr(), 0, total_len) };
      raw
    };
    Ok(Self {
      ptr,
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
  use alloc_crate::vec;

  #[test]
  fn single_tuple_array_and_vec_buffers_fill_and_set_init() {
    assert_eq!(size_of::<InlineScratch<1>>(), 2 * size_of::<usize>());

    let mut single: Vec<u8, AllocHandle> =
      Vec::with_capacity_in(8, AllocHandle::global());
    let mut s1 = InlineScratch::<1>::default();
    assert_eq!(single.total_capacity(), 8);
    {
      let slices = single.fill_slices_mut(&mut s1);
      assert_eq!(slices.len(), 1);
      assert_eq!(slices[0].len(), 8);
      slices[0].as_uninit_mut()[0].write(b'a');
      slices[0].as_uninit_mut()[1].write(b'b');
    }
    // SAFETY: 2 bytes were written above.
    unsafe { IoBufMut::set_init(&mut single, 2) };
    assert_eq!(single.as_slice(), b"ab");

    let mut tail = SliceMut::uninit_tail(single);
    {
      let slices = tail.fill_slices_mut(&mut s1);
      assert_eq!(slices[0].len(), 6);
      slices[0].as_uninit_mut()[0].write(b'c');
    }
    // SAFETY: 1 byte was written into the uninitialized tail above.
    unsafe { IoBufMut::set_init(&mut tail, 1) };
    let full = tail.into_inner();
    assert_eq!(full.as_slice(), b"abc");

    let sub = Slice::new(full, 1, 3);
    assert_eq!(sub.fill_slices(&mut s1)[0].as_slice(), b"bc");

    let mut tup = (vec![0u8; 2], Vec::with_capacity(4));
    let mut s2 = InlineScratch::<2>::default();
    {
      let slices = tup.fill_slices_mut(&mut s2);
      assert_eq!(slices.len(), 2);
      slices[0].as_uninit_mut()[0].write(1);
      slices[0].as_uninit_mut()[1].write(2);
      slices[1].as_uninit_mut()[0].write(3);
      slices[1].as_uninit_mut()[1].write(4);
      slices[1].as_uninit_mut()[2].write(5);
    }
    // SAFETY: 5 bytes were written across both tuple segments above.
    unsafe { IoBufMut::set_init(&mut tup, 5) };
    assert_eq!(tup.0, [1, 2]);
    assert_eq!(tup.1, [3, 4, 5]);

    let dyn_bufs: Vec<Vec<u8>> = (0..20u8).map(|b| vec![b]).collect();
    let mut sv = ScratchVec::new_in(AllocHandle::global());
    let slices = dyn_bufs.fill_slices(&mut sv);
    assert_eq!(slices.len(), 20);
    assert_eq!(dyn_bufs.total_len(), 20);
  }
}
