//! Copy portable buffer descriptors into one native `iovec` array.
//!
//! io_uring and the poller both lower reads, writes, sends, and receives
//! through this. The array is fixed-size. A longer list is rejected so the
//! kernel cannot read past it.

use std::mem::MaybeUninit;
use std::ptr::NonNull;

use crate::backend::op::ByteSpan;
use crate::buf::IOV_COUNT_MAX;

/// Fixed-capacity native `iovec` array where only the first `count` slots are
/// initialized, avoiding zeroing unused tail entries on every lower.
#[derive(Debug)]
pub(crate) struct NativeIovecs {
  slots: [MaybeUninit<libc::iovec>; IOV_COUNT_MAX],
  #[cfg(any(target_os = "linux", test))]
  count: usize,
}

impl NativeIovecs {
  /// Pointer to the first `libc::iovec` entry.
  #[inline]
  pub(crate) fn as_ptr(&self) -> *const libc::iovec {
    self.slots.as_ptr().cast()
  }

  /// Mutable pointer to the first `libc::iovec` entry.
  #[inline]
  pub(crate) fn as_mut_ptr(&mut self) -> *mut libc::iovec {
    self.slots.as_mut_ptr().cast()
  }

  /// The initialized `libc::iovec` prefix.
  #[cfg(any(target_os = "linux", test))]
  #[inline]
  pub(crate) fn as_slice(&self) -> &[libc::iovec] {
    // SAFETY: `fill_iovecs` initialized the first `self.count` entries, and
    // `MaybeUninit<libc::iovec>` has the same layout as `libc::iovec`.
    unsafe { std::slice::from_raw_parts(self.as_ptr(), self.count) }
  }
}

/// Copy `count` spans starting at `first` into a native iovec array.
///
/// Returns `None` when `count` is greater than [`IOV_COUNT_MAX`]. The
/// pointer is not read in that case. Unused tail slots are left uninitialized.
///
/// # Safety
///
/// When `count` is at most [`IOV_COUNT_MAX`], `first` must point at `count`
/// live spans. Each span's address stays valid for as long as the returned
/// iovecs are used.
#[inline]
pub(crate) unsafe fn fill_iovecs<B: ByteSpan>(
  first: NonNull<B>,
  count: usize,
) -> Option<NativeIovecs> {
  if count > IOV_COUNT_MAX {
    return None;
  }
  // SAFETY: `count` is in range, and the caller guarantees that many live spans.
  let spans = unsafe { std::slice::from_raw_parts(first.as_ptr(), count) };
  let mut slots = [const { MaybeUninit::uninit() }; IOV_COUNT_MAX];
  for (dst, src) in slots.iter_mut().zip(spans.iter()) {
    dst.write(libc::iovec {
      iov_base: src.bytes_ptr().cast(),
      iov_len: src.bytes_len(),
    });
  }
  Some(NativeIovecs {
    slots,
    #[cfg(any(target_os = "linux", test))]
    count,
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::backend::op::{MsgBuf, MsgBufMut, RawBuf, RawBufMut};

  #[test]
  fn copies_each_span_without_touching_unused_slots() {
    let bytes = [9u8, 8, 7];
    let raw = [RawBuf::new(&bytes)];
    // SAFETY: `raw` is one live span, and `count` is 1.
    let native = unsafe { fill_iovecs(NonNull::from(&raw[0]), 1) }.unwrap();
    let slice = native.as_slice();
    assert_eq!(slice.len(), 1);
    assert_eq!(slice[0].iov_base.cast::<u8>(), bytes.as_ptr().cast_mut());
    assert_eq!(slice[0].iov_len, bytes.len());

    let msg = [MsgBuf::from_slice(&bytes)];
    // SAFETY: `msg` is one live span, and `count` is 1.
    let native = unsafe { fill_iovecs(NonNull::from(&msg[0]), 1) }.unwrap();
    let slice = native.as_slice();
    assert_eq!(slice.len(), 1);
    assert_eq!(slice[0].iov_base.cast::<u8>(), bytes.as_ptr().cast_mut());
    assert_eq!(slice[0].iov_len, bytes.len());

    let mut owned = *b"ab";
    let msg_mut = [MsgBufMut::from_slice(&mut owned)];
    // SAFETY: `msg_mut` is one live span, and `count` is 1.
    let native = unsafe { fill_iovecs(NonNull::from(&msg_mut[0]), 1) }.unwrap();
    let slice = native.as_slice();
    assert_eq!(slice.len(), 1);
    assert_eq!(slice[0].iov_base.cast::<u8>(), owned.as_mut_ptr());
    assert_eq!(slice[0].iov_len, owned.len());

    let mut raw_bytes = [1u8, 2];
    let raw_mut = [RawBufMut::from_mut(&mut raw_bytes)];
    // SAFETY: `raw_mut` is one live span, and `count` is 1.
    let native = unsafe { fill_iovecs(NonNull::from(&raw_mut[0]), 1) }.unwrap();
    let slice = native.as_slice();
    assert_eq!(slice.len(), 1);
    assert_eq!(slice[0].iov_base.cast::<u8>(), raw_bytes.as_mut_ptr());
    assert_eq!(slice[0].iov_len, raw_bytes.len());
  }

  #[test]
  fn rejects_a_list_past_the_native_array() {
    let raw = RawBuf::empty();
    // SAFETY: a count past the array is rejected before the pointer is read.
    let got = unsafe { fill_iovecs(NonNull::from(&raw), IOV_COUNT_MAX + 1) };
    assert!(got.is_none());
  }

  #[test]
  fn accepts_an_empty_list_without_reading_spans() {
    let raw = RawBuf::empty();
    // SAFETY: `count` is 0, so no span is read.
    let native = unsafe { fill_iovecs(NonNull::from(&raw), 0) }.unwrap();
    assert!(native.as_slice().is_empty());
  }
}
