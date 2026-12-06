//! Unified resource handles over OS descriptors and ring-local fixed slots.
//!
//! [`Handle`] (`!Send`) abstracts over OS descriptors ([`RawHandle`]: Unix `fd`
//! or Windows `HANDLE`), ring-registered fixed slots ([`FixedSlot`], such as
//! `io_uring` `IOSQE_FIXED_FILE`), and static sentinels (`stdin`, `stdout`,
//! `stderr`, `cwd`). In-flight operations retain a clone of their [`Handle`]
//! inside the driver slot until the kernel posts the terminal completion,
//! preventing descriptor-reuse races if the caller drops its last clone early.
//!
//! Use [`DirHandle`] for `*at` directory bases and [`SharedHandle`] (`Send`) to
//! move an OS-backed descriptor across threads.

use alloc_crate::sync::Arc;
use core::cell::{Cell, RefCell};
use core::fmt;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;

use crate::alloc::{AllocHandle, AllocRc};
use crate::error::{Error, ErrorKind, Reason, Result};

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct RawHandle(pub u64);

impl RawHandle {
  pub const CWD: Self = Self(u64::MAX);
  pub const INVALID: Self = Self(u64::MAX - 1);
  pub const STDIN: Self = Self(u64::MAX - 2);
  pub const STDOUT: Self = Self(u64::MAX - 3);
  pub const STDERR: Self = Self(u64::MAX - 4);

  #[inline]
  pub const fn is_sentinel(self) -> bool {
    self.0 >= Self::STDERR.0
  }
}

#[derive(Copy, Clone)]
pub struct RawCloseFn(unsafe fn(RawHandle));

unsafe fn noop_raw_close(_raw: RawHandle) {}

impl RawCloseFn {
  #[inline]
  pub const fn noop() -> Self {
    Self(noop_raw_close)
  }

  /// # Safety
  ///
  /// `close` must safely release an owned `RawHandle` produced by the same
  /// backend when invoked once on final drop.
  #[inline]
  pub const unsafe fn new(close: unsafe fn(RawHandle)) -> Self {
    Self(close)
  }

  #[inline]
  pub(crate) unsafe fn call(self, raw: RawHandle) {
    if !raw.is_sentinel() {
      // SAFETY: caller guarantees `raw` is an owned handle paired with `self`
      // and closed at most once.
      unsafe { (self.0)(raw) };
    }
  }
}

impl fmt::Debug for RawCloseFn {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("RawCloseFn")
  }
}

impl PartialEq for RawCloseFn {
  #[inline]
  fn eq(&self, other: &Self) -> bool {
    core::ptr::fn_addr_eq(self.0, other.0)
  }
}

impl Eq for RawCloseFn {}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FixedSlot(u32);

impl FixedSlot {
  /// # Safety
  ///
  /// `index` must refer to a valid fixed-file slot managed by the owning
  /// driver.
  #[inline]
  pub const unsafe fn from_raw(index: u32) -> Self {
    Self(index)
  }

  #[inline]
  pub const fn as_raw(self) -> u32 {
    self.0
  }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum OpTarget {
  Os(RawHandle),
  Fixed(FixedSlot),
}

pub(crate) type FixedReleaseFn =
  unsafe fn(driver_ptr: *mut (), slot: FixedSlot, opened: bool);

pub(crate) struct DriverLease {
  driver_ptr: Cell<*mut ()>,
  release_fixed: FixedReleaseFn,
}

impl DriverLease {
  pub(crate) fn new(
    driver_ptr: *mut (),
    release_fixed: FixedReleaseFn,
  ) -> Self {
    Self { driver_ptr: Cell::new(driver_ptr), release_fixed }
  }

  #[inline]
  pub(crate) fn detach(&self) {
    self.driver_ptr.set(core::ptr::null_mut());
  }

  #[inline]
  pub(crate) fn matches(&self, expected_ptr: *const ()) -> bool {
    let cur = self.driver_ptr.get().cast_const();
    !cur.is_null() && core::ptr::eq(cur, expected_ptr)
  }
}

struct OsInner {
  raw: RawHandle,
  close: Option<RawCloseFn>,
}

impl Drop for OsInner {
  fn drop(&mut self) {
    if let Some(close) = self.close {
      // SAFETY: `OsInner` owns `self.raw` and drops once when the last
      // reference goes away.
      unsafe { close.call(self.raw) };
    }
  }
}

pub(crate) struct FixedInner {
  slot: FixedSlot,
  opened: Cell<bool>,
  handled: Cell<bool>,
  closed_in_ring: Cell<bool>,
  lease: AllocRc<DriverLease>,
}

impl Drop for FixedInner {
  fn drop(&mut self) {
    if self.handled.get() {
      return;
    }
    let ptr = self.lease.driver_ptr.get();
    if !ptr.is_null() {
      // SAFETY: `ptr` points to the live owning driver until `detach` clears it.
      unsafe { (self.lease.release_fixed)(ptr, self.slot, self.opened.get()) };
    }
  }
}

#[derive(Clone)]
enum HandleRepr {
  Static(RawHandle),
  Os(AllocRc<OsInner>),
  Fixed(AllocRc<FixedInner>),
  Deferred(AllocRc<RefCell<Option<Handle>>>),
}

#[derive(Clone)]
pub struct Handle {
  repr: HandleRepr,
  _not_send: PhantomData<*const ()>,
}

impl Handle {
  #[inline]
  pub const fn cwd() -> Self {
    Self { repr: HandleRepr::Static(RawHandle::CWD), _not_send: PhantomData }
  }

  #[inline]
  pub const fn stdin() -> Self {
    Self { repr: HandleRepr::Static(RawHandle::STDIN), _not_send: PhantomData }
  }

  #[inline]
  pub const fn stdout() -> Self {
    Self { repr: HandleRepr::Static(RawHandle::STDOUT), _not_send: PhantomData }
  }

  #[inline]
  pub const fn stderr() -> Self {
    Self { repr: HandleRepr::Static(RawHandle::STDERR), _not_send: PhantomData }
  }

  #[inline]
  pub const fn invalid() -> Self {
    Self {
      repr: HandleRepr::Static(RawHandle::INVALID),
      _not_send: PhantomData,
    }
  }

  /// # Safety
  ///
  /// `raw` must either be a sentinel or remain open for every use of this
  /// handle and its clones without being closed by `Handle`.
  #[inline]
  pub const unsafe fn borrow_raw(raw: RawHandle) -> Self {
    Self { repr: HandleRepr::Static(raw), _not_send: PhantomData }
  }

  /// # Safety
  ///
  /// `raw` must be a newly owned handle paired with `close`.
  pub unsafe fn from_raw_in(
    raw: RawHandle,
    close: RawCloseFn,
    alloc: AllocHandle,
  ) -> Self {
    Self {
      repr: HandleRepr::Os(AllocRc::new_in(
        OsInner { raw, close: Some(close) },
        alloc,
      )),
      _not_send: PhantomData,
    }
  }

  pub(crate) fn from_fixed_in(
    slot: FixedSlot,
    opened: bool,
    lease: AllocRc<DriverLease>,
    alloc: AllocHandle,
  ) -> Self {
    Self {
      repr: HandleRepr::Fixed(AllocRc::new_in(
        FixedInner {
          slot,
          opened: Cell::new(opened),
          handled: Cell::new(false),
          closed_in_ring: Cell::new(false),
          lease,
        },
        alloc,
      )),
      _not_send: PhantomData,
    }
  }

  #[inline]
  pub(crate) fn mark_fixed_opened(&self, ok: bool) {
    if let HandleRepr::Fixed(inner) = &self.repr {
      if ok {
        if !inner.closed_in_ring.get() {
          inner.opened.set(true);
        }
      } else {
        inner.handled.set(true);
      }
    }
  }

  #[inline]
  pub(crate) fn mark_closed_in_ring(&self) {
    match &self.repr {
      HandleRepr::Fixed(inner) => {
        inner.closed_in_ring.set(true);
        inner.opened.set(false);
      }
      HandleRepr::Deferred(slot) => {
        if let Some(inner) = slot.borrow().as_ref() {
          inner.mark_closed_in_ring();
        }
      }
      HandleRepr::Static(_) | HandleRepr::Os(_) => {}
    }
  }

  pub(crate) fn deferred_in(
    alloc: AllocHandle,
  ) -> (Self, AllocRc<RefCell<Option<Handle>>>) {
    let slot = AllocRc::new_in(RefCell::new(None), alloc);
    let h =
      Self { repr: HandleRepr::Deferred(slot.clone()), _not_send: PhantomData };
    (h, slot)
  }

  #[inline]
  pub fn target(&self) -> OpTarget {
    match &self.repr {
      HandleRepr::Static(raw) => OpTarget::Os(*raw),
      HandleRepr::Os(inner) => OpTarget::Os(inner.raw),
      HandleRepr::Fixed(inner) => OpTarget::Fixed(inner.slot),
      HandleRepr::Deferred(slot) => match slot.borrow().as_ref() {
        Some(inner) => inner.target(),
        None => OpTarget::Os(RawHandle::INVALID),
      },
    }
  }

  #[inline]
  pub(crate) fn checked_target(
    &self,
    driver_ptr: *const (),
  ) -> Result<OpTarget> {
    match &self.repr {
      HandleRepr::Static(raw) => Ok(OpTarget::Os(*raw)),
      HandleRepr::Os(inner) => Ok(OpTarget::Os(inner.raw)),
      HandleRepr::Fixed(inner) => {
        if inner.closed_in_ring.get() {
          Err(Error::with_reason(ErrorKind::InvalidInput, Reason::Closed))
        } else if inner.lease.matches(driver_ptr) {
          Ok(OpTarget::Fixed(inner.slot))
        } else {
          Err(Error::with_reason(
            ErrorKind::InvalidInput,
            Reason::ForeignDriver,
          ))
        }
      }
      HandleRepr::Deferred(slot) => match slot.borrow().as_ref() {
        Some(inner) => inner.checked_target(driver_ptr),
        None => {
          Err(Error::with_reason(ErrorKind::InvalidInput, Reason::Closed))
        }
      },
    }
  }

  #[inline]
  pub fn is_fixed(&self) -> bool {
    match &self.repr {
      HandleRepr::Fixed(_) => true,
      HandleRepr::Deferred(s) => {
        s.borrow().as_ref().is_some_and(Handle::is_fixed)
      }
      HandleRepr::Static(_) | HandleRepr::Os(_) => false,
    }
  }

  #[inline]
  pub fn raw(&self) -> Option<RawHandle> {
    match &self.repr {
      HandleRepr::Static(raw) => Some(*raw),
      HandleRepr::Os(inner) => Some(inner.raw),
      HandleRepr::Fixed(_) => None,
      HandleRepr::Deferred(s) => s.borrow().as_ref().and_then(Handle::raw),
    }
  }

  #[inline]
  pub fn fixed_slot(&self) -> Option<FixedSlot> {
    match &self.repr {
      HandleRepr::Fixed(inner) => Some(inner.slot),
      HandleRepr::Static(_) | HandleRepr::Os(_) => None,
      HandleRepr::Deferred(s) => {
        s.borrow().as_ref().and_then(Handle::fixed_slot)
      }
    }
  }

  #[inline]
  pub fn count(&self) -> usize {
    match &self.repr {
      HandleRepr::Static(_) => 1,
      HandleRepr::Os(inner) => AllocRc::strong_count(inner),
      HandleRepr::Fixed(inner) => AllocRc::strong_count(inner),
      HandleRepr::Deferred(s) => s.borrow().as_ref().map_or(1, Handle::count),
    }
  }

  #[inline]
  pub fn will_close(&self) -> bool {
    match &self.repr {
      HandleRepr::Static(_) => false,
      HandleRepr::Os(inner) => {
        inner.close.is_some() && AllocRc::strong_count(inner) == 1
      }
      HandleRepr::Fixed(inner) => {
        !inner.handled.get()
          && inner.opened.get()
          && AllocRc::strong_count(inner) == 1
      }
      HandleRepr::Deferred(s) => {
        s.borrow().as_ref().is_some_and(Handle::will_close)
      }
    }
  }

  pub fn into_shared(
    self,
  ) -> core::result::Result<SharedHandle, (Error, Self)> {
    match self.repr {
      HandleRepr::Static(raw) => {
        Ok(SharedHandle(Arc::new(OsInner { raw, close: None })))
      }
      HandleRepr::Fixed(inner) => Err((
        Error::new(ErrorKind::Unsupported),
        Self { repr: HandleRepr::Fixed(inner), _not_send: PhantomData },
      )),
      HandleRepr::Deferred(slot) => Err((
        Error::new(ErrorKind::Unsupported),
        Self { repr: HandleRepr::Deferred(slot), _not_send: PhantomData },
      )),
      HandleRepr::Os(rc) => match AllocRc::try_unwrap(rc) {
        Ok(inner) => {
          let inner = ManuallyDrop::new(inner);
          Ok(SharedHandle(Arc::new(OsInner {
            raw: inner.raw,
            close: inner.close,
          })))
        }
        Err(rc) => Err((
          Error::new(ErrorKind::ResourceBusy),
          Self { repr: HandleRepr::Os(rc), _not_send: PhantomData },
        )),
      },
    }
  }
}

impl fmt::Debug for Handle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.repr {
      HandleRepr::Static(raw) => {
        f.debug_tuple("Handle::Static").field(raw).finish()
      }
      HandleRepr::Os(inner) => {
        f.debug_tuple("Handle::Os").field(&inner.raw).finish()
      }
      HandleRepr::Fixed(inner) => {
        f.debug_tuple("Handle::Fixed").field(&inner.slot).finish()
      }
      HandleRepr::Deferred(_) => f.write_str("Handle::Deferred"),
    }
  }
}

#[derive(Clone)]
pub struct SharedHandle(Arc<OsInner>);

// SAFETY: `OsInner` holds an OS-level handle identifier and function pointer
// with no thread-local state.
unsafe impl Send for SharedHandle {}
// SAFETY: `OsInner` is immutable after creation and refcounted with `Arc`.
unsafe impl Sync for SharedHandle {}

impl SharedHandle {
  /// # Safety
  ///
  /// `raw` must be a newly owned OS handle paired with `close`.
  pub unsafe fn from_raw(raw: RawHandle, close: RawCloseFn) -> Self {
    Self(Arc::new(OsInner { raw, close: Some(close) }))
  }

  #[inline]
  pub fn raw(&self) -> RawHandle {
    self.0.raw
  }

  pub fn into_local_in(
    self,
    alloc: AllocHandle,
  ) -> core::result::Result<Handle, (Error, Self)> {
    match Arc::try_unwrap(self.0) {
      Ok(inner) => {
        let inner = ManuallyDrop::new(inner);
        match inner.close {
          None => Ok(Handle {
            repr: HandleRepr::Static(inner.raw),
            _not_send: PhantomData,
          }),
          Some(close) => Ok(Handle {
            repr: HandleRepr::Os(AllocRc::new_in(
              OsInner { raw: inner.raw, close: Some(close) },
              alloc,
            )),
            _not_send: PhantomData,
          }),
        }
      }
      Err(arc) => Err((Error::new(ErrorKind::ResourceBusy), Self(arc))),
    }
  }

  #[inline]
  pub fn into_local(self) -> core::result::Result<Handle, (Error, Self)> {
    self.into_local_in(AllocHandle::global())
  }
}

impl fmt::Debug for SharedHandle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_tuple("SharedHandle").field(&self.0.raw).finish()
  }
}

#[derive(Clone)]
pub struct DirHandle(Handle);

impl DirHandle {
  #[inline]
  pub const fn cwd() -> Self {
    // SAFETY: `RawHandle::CWD` is a sentinel never closed on drop.
    Self(unsafe { Handle::borrow_raw(RawHandle::CWD) })
  }

  pub fn try_from_handle(handle: &Handle) -> Result<Self> {
    match &handle.repr {
      HandleRepr::Static(_) | HandleRepr::Os(_) => Ok(Self(handle.clone())),
      HandleRepr::Fixed(_) | HandleRepr::Deferred(_) => {
        Err(Error::new(ErrorKind::Unsupported))
      }
    }
  }

  #[inline]
  pub fn raw(&self) -> RawHandle {
    match &self.0.repr {
      HandleRepr::Static(raw) => *raw,
      HandleRepr::Os(inner) => inner.raw,
      HandleRepr::Fixed(_) | HandleRepr::Deferred(_) => {
        unreachable!("DirHandle never wraps FixedSlot or Deferred")
      }
    }
  }

  #[inline]
  pub fn as_handle(&self) -> &Handle {
    &self.0
  }
}

impl fmt::Debug for DirHandle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_tuple("DirHandle").field(&self.raw()).finish()
  }
}

pub trait AsHandle {
  fn as_handle(&self) -> &Handle;
}

impl AsHandle for Handle {
  #[inline]
  fn as_handle(&self) -> &Handle {
    self
  }
}

impl AsHandle for &Handle {
  #[inline]
  fn as_handle(&self) -> &Handle {
    self
  }
}

impl AsHandle for DirHandle {
  #[inline]
  fn as_handle(&self) -> &Handle {
    &self.0
  }
}

impl AsHandle for &DirHandle {
  #[inline]
  fn as_handle(&self) -> &Handle {
    &self.0
  }
}

pub trait IntoHandle {
  fn into_handle(self) -> Handle;
}

impl IntoHandle for Handle {
  #[inline]
  fn into_handle(self) -> Handle {
    self
  }
}

impl IntoHandle for DirHandle {
  #[inline]
  fn into_handle(self) -> Handle {
    self.0
  }
}

pub trait FromHandle {
  fn from_handle(handle: Handle) -> Self;
}

impl FromHandle for Handle {
  #[inline]
  fn from_handle(handle: Handle) -> Self {
    handle
  }
}

pub trait AsDirHandle {
  fn to_dir_handle(&self) -> Result<DirHandle>;
}

impl AsDirHandle for DirHandle {
  #[inline]
  fn to_dir_handle(&self) -> Result<DirHandle> {
    Ok(self.clone())
  }
}

impl AsDirHandle for &DirHandle {
  #[inline]
  fn to_dir_handle(&self) -> Result<DirHandle> {
    Ok((*self).clone())
  }
}

impl AsDirHandle for Handle {
  #[inline]
  fn to_dir_handle(&self) -> Result<DirHandle> {
    DirHandle::try_from_handle(self)
  }
}

impl AsDirHandle for &Handle {
  #[inline]
  fn to_dir_handle(&self) -> Result<DirHandle> {
    DirHandle::try_from_handle(self)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use core::sync::atomic::{AtomicUsize, Ordering};

  static CLOSED: AtomicUsize = AtomicUsize::new(0);

  unsafe fn record_close(raw: RawHandle) {
    CLOSED.fetch_add(raw.0 as usize, Ordering::SeqCst);
  }

  #[test]
  fn static_os_fixed_and_shared_handles_manage_lifetimes() {
    CLOSED.store(0, Ordering::SeqCst);
    let cwd = DirHandle::cwd();
    assert_eq!(cwd.raw(), RawHandle::CWD);
    assert!(!cwd.as_handle().will_close());

    // SAFETY: `record_close` records the handle id without side effects.
    let close = unsafe { RawCloseFn::new(record_close) };
    // SAFETY: `RawHandle(7)` is a synthetic handle paired with `record_close`.
    let h = unsafe {
      Handle::from_raw_in(RawHandle(7), close, AllocHandle::global())
    };
    assert!(h.will_close());
    let shared = h.into_shared().unwrap();
    assert_eq!(CLOSED.load(Ordering::SeqCst), 0);
    let back = shared.into_local().unwrap();
    assert!(back.will_close());
    drop(back);
    assert_eq!(CLOSED.load(Ordering::SeqCst), 7);
  }
}
