//! Unified resource handles over OS descriptors and ring-local fixed slots.
//!
//! [`Handle`] (`!Send`) abstracts over OS descriptors ([`RawHandle`]: Unix `fd`
//! or Windows `HANDLE`), ring-registered fixed slots ([`FixedSlot`], such as
//! `io_uring` `IOSQE_FIXED_FILE`), and static sentinels (`stdin`, `stdout`,
//! `stderr`, `cwd`). In-flight operations retain a clone of their [`Handle`]
//! inside the driver slot until the kernel posts the terminal completion,
//! preventing descriptor-reuse races if the caller drops its last clone early.
//!
//! Use [`DirHandle`] for `*at` directory bases and [`SendHandle`] (`Send`) to
//! move an owned raw handle across threads without heap allocation.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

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
  #[cfg_attr(kani, kani::ensures(|res: &bool| *res == (self.0 >= Self::STDERR.0)))]
  pub const fn is_sentinel(self) -> bool {
    self.0 >= Self::STDERR.0
  }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FixedSlot(u32);

#[cfg(verus_keep_ghost)]
vstd::prelude::verus! {
impl FixedSlot {
  pub closed spec fn raw_spec(self) -> u32 {
    self.0
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl FixedSlot {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.raw_spec() == index,
    )
  )]
  #[inline]
  pub(crate) const fn from_table_index(index: u32) -> Self {
    Self(index)
  }

  /// # Safety
  ///
  /// `index` must refer to a valid fixed-file slot managed by the owning
  /// driver.
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.raw_spec() == index,
    )
  )]
  #[inline]
  pub const unsafe fn from_raw(index: u32) -> Self {
    Self(index)
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.raw_spec(),
    )
  )]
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

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FixedDropAction {
  None,
  ReleaseUnused,
  CloseAndRelease,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FixedHandleState {
  pub opened: bool,
  pub handled: bool,
  pub closed_in_ring: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl FixedHandleState {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.opened == opened,
        !ret.handled,
        !ret.closed_in_ring,
    )
  )]
  #[inline]
  pub(crate) const fn new(opened: bool) -> Self {
    Self { opened, handled: false, closed_in_ring: false }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        !ok ==> (!ret.opened && ret.handled && ret.closed_in_ring),
        (ok && !self.closed_in_ring) ==> (ret.opened && !ret.closed_in_ring && ret.handled == self.handled),
        (ok && self.closed_in_ring) ==> (ret == self),
    )
  )]
  #[inline]
  pub(crate) const fn mark_opened(self, ok: bool) -> Self {
    if ok {
      if self.closed_in_ring { self } else { Self { opened: true, ..self } }
    } else {
      Self { opened: false, handled: true, closed_in_ring: true }
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        !ret.opened,
        ret.closed_in_ring,
        ret.handled == self.handled,
    )
  )]
  #[inline]
  pub(crate) const fn mark_closed_in_ring(self) -> Self {
    Self { opened: false, closed_in_ring: true, ..self }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == !self.closed_in_ring,
    )
  )]
  #[inline]
  pub(crate) const fn can_submit(self) -> bool {
    !self.closed_in_ring
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        self.handled ==> ret == FixedDropAction::None,
        (!self.handled && self.opened) ==> ret == FixedDropAction::CloseAndRelease,
        (!self.handled && !self.opened) ==> ret == FixedDropAction::ReleaseUnused,
    )
  )]
  #[inline]
  pub(crate) const fn drop_action(self) -> FixedDropAction {
    if self.handled {
      FixedDropAction::None
    } else if self.opened {
      FixedDropAction::CloseAndRelease
    } else {
      FixedDropAction::ReleaseUnused
    }
  }
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_fixed_handle_failed_open_terminal(initial_opened: bool) {
  let s = FixedHandleState::new(initial_opened).mark_opened(false);
  let can = s.can_submit();
  let act = s.drop_action();
  assert(!can);
  assert(act == FixedDropAction::None);
  let after_ok = s.mark_opened(true);
  let can_after = after_ok.can_submit();
  assert(!can_after);
}

fn verify_fixed_handle_closed_in_ring_never_recloses(initial_opened: bool) {
  let s = FixedHandleState::new(initial_opened).mark_closed_in_ring();
  let can = s.can_submit();
  let act = s.drop_action();
  assert(!can);
  assert(act != FixedDropAction::CloseAndRelease);
  let after_ok = s.mark_opened(true);
  let can_after = after_ok.can_submit();
  let act_after = after_ok.drop_action();
  assert(!can_after);
  assert(act_after != FixedDropAction::CloseAndRelease);
}
}

#[allow(clippy::redundant_pub_crate, clippy::wildcard_imports)]
#[cfg_attr(verus_keep_ghost, verifier::external)]
mod imp {
  use super::*;
  pub struct RawCloseFn(unsafe fn(RawHandle));

  impl Copy for RawCloseFn {}

  #[allow(clippy::expl_impl_clone_on_copy)]
  impl Clone for RawCloseFn {
    #[inline]
    fn clone(&self) -> Self {
      *self
    }
  }

  unsafe fn noop_raw_close(_raw: RawHandle) {}

  impl RawCloseFn {
    #[inline]
    pub const fn noop() -> Self {
      Self(noop_raw_close)
    }

    /// # Safety
    ///
    /// `close` must safely release an owned `RawHandle` produced by the same
    /// backend when invoked once on final drop, from any thread (including via
    /// [`SendHandle`]).
    #[inline]
    pub const unsafe fn new(close: unsafe fn(RawHandle)) -> Self {
      Self(close)
    }

    /// # Safety
    ///
    /// `raw` must be an owned `RawHandle` paired with `self` and closed at most
    /// once (or a sentinel handle, which is ignored).
    #[inline]
    pub unsafe fn call(self, raw: RawHandle) {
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

  pub type FixedReleaseFn =
    unsafe fn(driver_ptr: *mut (), slot: FixedSlot, opened: bool);

  pub struct DriverLease {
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

  pub struct FixedInner {
    slot: FixedSlot,
    state: Cell<FixedHandleState>,
    owned_by_table: bool,
    lease: AllocRc<DriverLease>,
  }

  impl Drop for FixedInner {
    fn drop(&mut self) {
      let s = self.state.get();
      let opened = match crate::driver::fixed_table::decide_fixed_drop(
        s.opened,
        s.handled,
        self.owned_by_table,
      ) {
        crate::driver::fixed_table::FixedDropAction::None => return,
        crate::driver::fixed_table::FixedDropAction::QueueClose => true,
        crate::driver::fixed_table::FixedDropAction::ReturnUnused => false,
      };
      let ptr = self.lease.driver_ptr.get();
      if !ptr.is_null() {
        // SAFETY: `ptr` points to the live owning driver until `detach` clears it.
        unsafe {
          (self.lease.release_fixed)(ptr, self.slot, opened);
        };
      }
    }
  }

  enum HandleRepr {
    Static(RawHandle),
    Os(AllocRc<OsInner>),
    Fixed(AllocRc<FixedInner>),
    Deferred(AllocRc<RefCell<Option<Handle>>>),
  }

  impl Clone for HandleRepr {
    #[inline]
    fn clone(&self) -> Self {
      match self {
        Self::Static(r) => Self::Static(*r),
        Self::Os(r) => Self::Os(r.clone()),
        Self::Fixed(r) => Self::Fixed(r.clone()),
        Self::Deferred(r) => Self::Deferred(r.clone()),
      }
    }
  }

  pub struct Handle {
    repr: HandleRepr,
    _not_send: PhantomData<*const ()>,
  }

  impl Clone for Handle {
    #[inline]
    fn clone(&self) -> Self {
      Self { repr: self.repr.clone(), _not_send: PhantomData }
    }
  }

  impl Handle {
    #[inline]
    pub const fn cwd() -> Self {
      Self { repr: HandleRepr::Static(RawHandle::CWD), _not_send: PhantomData }
    }

    #[inline]
    pub const fn stdin() -> Self {
      Self {
        repr: HandleRepr::Static(RawHandle::STDIN),
        _not_send: PhantomData,
      }
    }

    #[inline]
    pub const fn stdout() -> Self {
      Self {
        repr: HandleRepr::Static(RawHandle::STDOUT),
        _not_send: PhantomData,
      }
    }

    #[inline]
    pub const fn stderr() -> Self {
      Self {
        repr: HandleRepr::Static(RawHandle::STDERR),
        _not_send: PhantomData,
      }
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
      owned_by_table: bool,
      lease: AllocRc<DriverLease>,
      alloc: AllocHandle,
    ) -> Self {
      Self {
        repr: HandleRepr::Fixed(AllocRc::new_in(
          FixedInner {
            slot,
            state: Cell::new(FixedHandleState::new(opened)),
            owned_by_table,
            lease,
          },
          alloc,
        )),
        _not_send: PhantomData,
      }
    }

    #[inline]
    pub(crate) fn mark_fixed_opened(&self, ok: bool) {
      match &self.repr {
        HandleRepr::Fixed(inner) => {
          inner.state.set(inner.state.get().mark_opened(ok));
        }
        HandleRepr::Deferred(slot) => {
          if let Some(inner) = slot.borrow().as_ref() {
            inner.mark_fixed_opened(ok);
          }
        }
        HandleRepr::Static(_) | HandleRepr::Os(_) => {}
      }
    }

    #[inline]
    pub(crate) fn mark_closed_in_ring(&self) {
      match &self.repr {
        HandleRepr::Fixed(inner) => {
          inner.state.set(inner.state.get().mark_closed_in_ring());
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
    ) -> (Self, AllocRc<RefCell<Option<Self>>>) {
      let slot = AllocRc::new_in(RefCell::new(None), alloc);
      let h = Self {
        repr: HandleRepr::Deferred(slot.clone()),
        _not_send: PhantomData,
      };
      (h, slot)
    }

    #[inline]
    pub fn target(&self) -> OpTarget {
      match &self.repr {
        HandleRepr::Static(raw) => OpTarget::Os(*raw),
        HandleRepr::Os(inner) => OpTarget::Os(inner.raw),
        HandleRepr::Fixed(inner) => OpTarget::Fixed(inner.slot),
        HandleRepr::Deferred(slot) => slot
          .borrow()
          .as_ref()
          .map_or(OpTarget::Os(RawHandle::INVALID), Self::target),
      }
    }

    #[inline]
    pub(crate) fn checked_target(
      &self,
      driver_ptr: *const (),
    ) -> Result<OpTarget> {
      match &self.repr {
        HandleRepr::Static(raw) => {
          if *raw == RawHandle::INVALID {
            Err(Error::with_reason(ErrorKind::InvalidInput, Reason::Closed))
          } else {
            Ok(OpTarget::Os(*raw))
          }
        }
        HandleRepr::Os(inner) => Ok(OpTarget::Os(inner.raw)),
        HandleRepr::Fixed(inner) => {
          if !inner.state.get().can_submit() {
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
        HandleRepr::Deferred(slot) => slot.borrow().as_ref().map_or_else(
          || Err(Error::with_reason(ErrorKind::InvalidInput, Reason::Closed)),
          |inner| inner.checked_target(driver_ptr),
        ),
      }
    }

    #[inline]
    pub fn is_fixed(&self) -> bool {
      match &self.repr {
        HandleRepr::Fixed(_) => true,
        HandleRepr::Deferred(s) => {
          s.borrow().as_ref().is_some_and(Self::is_fixed)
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
        HandleRepr::Deferred(s) => s.borrow().as_ref().and_then(Self::raw),
      }
    }

    #[inline]
    pub fn fixed_slot(&self) -> Option<FixedSlot> {
      match &self.repr {
        HandleRepr::Fixed(inner) => Some(inner.slot),
        HandleRepr::Static(_) | HandleRepr::Os(_) => None,
        HandleRepr::Deferred(s) => {
          s.borrow().as_ref().and_then(Self::fixed_slot)
        }
      }
    }

    #[inline]
    pub fn count(&self) -> usize {
      match &self.repr {
        HandleRepr::Static(_) => 1,
        HandleRepr::Os(inner) => AllocRc::strong_count(inner),
        HandleRepr::Fixed(inner) => AllocRc::strong_count(inner),
        HandleRepr::Deferred(s) => {
          let outer = AllocRc::strong_count(s);
          s.borrow().as_ref().map_or(outer, |inner| outer + inner.count() - 1)
        }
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
          !inner.lease.driver_ptr.get().is_null()
            && inner.state.get().drop_action()
              == FixedDropAction::CloseAndRelease
            && AllocRc::strong_count(inner) == 1
        }
        HandleRepr::Deferred(s) => {
          AllocRc::strong_count(s) == 1
            && s.borrow().as_ref().is_some_and(Self::will_close)
        }
      }
    }

    pub fn into_send(self) -> core::result::Result<SendHandle, (Error, Self)> {
      match self.repr {
        HandleRepr::Static(raw) => Ok(SendHandle { raw, close: None }),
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
            Ok(SendHandle { raw: inner.raw, close: inner.close })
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

  pub struct SendHandle {
    raw: RawHandle,
    close: Option<RawCloseFn>,
  }

  impl Drop for SendHandle {
    fn drop(&mut self) {
      if let Some(close) = self.close {
        // SAFETY: `SendHandle` uniquely owns `self.raw` and drops at most once.
        unsafe { close.call(self.raw) };
      }
    }
  }

  impl SendHandle {
    /// # Safety
    ///
    /// `raw` must be a newly owned handle paired with `close`.
    #[inline]
    pub const unsafe fn from_raw(raw: RawHandle, close: RawCloseFn) -> Self {
      Self { raw, close: Some(close) }
    }

    /// # Safety
    ///
    /// `raw` must either be a sentinel or remain valid for every use without
    /// being closed by `SendHandle`.
    #[inline]
    pub const unsafe fn borrow_raw(raw: RawHandle) -> Self {
      Self { raw, close: None }
    }

    #[inline]
    pub const fn raw(&self) -> RawHandle {
      self.raw
    }

    #[inline]
    pub const fn close_fn(&self) -> Option<RawCloseFn> {
      self.close
    }

    #[inline]
    pub fn into_raw(self) -> (RawHandle, Option<RawCloseFn>) {
      let this = ManuallyDrop::new(self);
      (this.raw, this.close)
    }

    pub fn into_local_in(self, alloc: AllocHandle) -> Handle {
      let (raw, close) = self.into_raw();
      close.map_or_else(
        // SAFETY: `close == None` comes from a static/borrowed handle.
        || unsafe { Handle::borrow_raw(raw) },
        // SAFETY: `raw` was uniquely owned by `self` and paired with `close`.
        |close| unsafe { Handle::from_raw_in(raw, close, alloc) },
      )
    }
  }

  impl fmt::Debug for SendHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.debug_tuple("SendHandle").field(&self.raw).finish()
    }
  }

  pub struct DirHandle(Handle);

  impl Clone for DirHandle {
    #[inline]
    fn clone(&self) -> Self {
      Self(self.0.clone())
    }
  }

  impl DirHandle {
    #[inline]
    pub const fn cwd() -> Self {
      Self(Handle::cwd())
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
}
pub use imp::*;

#[cfg(test)]
mod tests {
  use super::*;
  use alloc_crate::format;
  use core::sync::atomic::{AtomicUsize, Ordering};

  static SENTINEL_CLOSED: AtomicUsize = AtomicUsize::new(0);
  static CLOSED: AtomicUsize = AtomicUsize::new(0);

  unsafe fn record_sentinel_close(raw: RawHandle) {
    SENTINEL_CLOSED.fetch_add(raw.0 as usize, Ordering::SeqCst);
  }

  unsafe fn record_close(raw: RawHandle) {
    CLOSED.fetch_add(raw.0 as usize, Ordering::SeqCst);
  }

  unsafe fn record_fixed(ptr: *mut (), slot: FixedSlot, opened: bool) {
    // SAFETY: `ptr` points to a live `Cell<(u32, bool, usize)>` on the stack.
    let out = unsafe { &*(ptr as *const Cell<(u32, bool, usize)>) };
    out.set((slot.as_raw(), opened, out.get().2 + 1));
  }

  #[test]
  fn static_os_and_shared_handles_manage_lifetimes_and_traits() {
    SENTINEL_CLOSED.store(0, Ordering::SeqCst);
    assert_eq!(RawHandle::CWD.0, u64::MAX);
    assert_eq!(RawHandle::INVALID.0, u64::MAX - 1);
    assert_eq!(RawHandle::STDIN.0, u64::MAX - 2);
    assert_eq!(RawHandle::STDOUT.0, u64::MAX - 3);
    assert_eq!(RawHandle::STDERR.0, u64::MAX - 4);
    assert!(RawHandle::STDERR.is_sentinel());
    assert!(!RawHandle(RawHandle::STDERR.0 - 1).is_sentinel());

    // SAFETY: `record_sentinel_close` records the handle id without side effects.
    let close = unsafe { RawCloseFn::new(record_sentinel_close) };
    assert_eq!(close, close);
    assert_ne!(close, RawCloseFn::noop());
    assert_eq!(format!("{close:?}"), "RawCloseFn");
    // SAFETY: sentinels must be ignored by `RawCloseFn::call`.
    unsafe { close.call(RawHandle::STDERR) };
    assert_eq!(SENTINEL_CLOSED.load(Ordering::SeqCst), 0);

    assert_eq!(Handle::cwd().raw(), Some(RawHandle::CWD));
    assert_eq!(Handle::stdin().raw(), Some(RawHandle::STDIN));
    assert_eq!(Handle::stdout().raw(), Some(RawHandle::STDOUT));
    assert_eq!(Handle::stderr().raw(), Some(RawHandle::STDERR));
    assert_eq!(Handle::invalid().raw(), Some(RawHandle::INVALID));
  }

  #[test]
  fn os_and_send_handles_manage_lifetimes_and_traits() {
    let alloc = crate::alloc::test_alloc();
    CLOSED.store(0, Ordering::SeqCst);
    // SAFETY: `record_close` records the handle id without side effects.
    let close = unsafe { RawCloseFn::new(record_close) };
    let st = Handle::stdin();
    let _st2 = st.clone();
    assert_eq!(st.count(), 1);
    assert!(!st.is_fixed());
    assert_eq!(st.fixed_slot(), None);
    assert!(format!("{st:?}").contains("Handle::Static"));
    let st_back = st.into_send().unwrap().into_local_in(alloc.clone());
    assert!(!st_back.will_close());

    // SAFETY: `RawHandle(7)` is a synthetic handle paired with `record_close`.
    let h = unsafe { Handle::from_raw_in(RawHandle(7), close, alloc.clone()) };
    assert_eq!(h.target(), OpTarget::Os(RawHandle(7)));
    assert_eq!(h.raw(), Some(RawHandle(7)));
    assert_eq!(h.fixed_slot(), None);
    assert_eq!(h.count(), 1);
    assert!(h.will_close());
    assert!(format!("{h:?}").contains("Handle::Os"));
    let h_dup = h.clone();
    assert_eq!(h.count(), 2);
    assert!(!h.will_close());
    let (busy_err, h) = h.into_send().unwrap_err();
    assert_eq!(busy_err.kind(), ErrorKind::ResourceBusy);
    drop(h_dup);

    let sent = h.into_send().unwrap();
    assert_eq!(sent.raw(), RawHandle(7));
    assert_eq!(sent.close_fn(), Some(close));
    assert!(format!("{sent:?}").contains("SendHandle"));
    assert_eq!(CLOSED.load(Ordering::SeqCst), 0);
    let back = sent.into_local_in(alloc);
    let dir = <&Handle as AsDirHandle>::to_dir_handle(&&back).unwrap();
    assert_eq!(dir.raw(), RawHandle(7));
    assert!(format!("{dir:?}").contains("DirHandle"));
    assert_eq!(
      <&DirHandle as AsDirHandle>::to_dir_handle(&&dir).unwrap().raw(),
      RawHandle(7)
    );
    assert_eq!(dir.to_dir_handle().unwrap().raw(), RawHandle(7));
    assert_eq!(back.to_dir_handle().unwrap().raw(), RawHandle(7));
    assert_eq!(AsHandle::as_handle(&dir).raw(), Some(RawHandle(7)));
    assert_eq!(AsHandle::as_handle(&&dir).raw(), Some(RawHandle(7)));
    assert_eq!(AsHandle::as_handle(&&back).raw(), Some(RawHandle(7)));
    let back2 = Handle::from_handle(dir.into_handle()).into_handle();
    drop(back);
    assert_eq!(CLOSED.load(Ordering::SeqCst), 0);
    drop(back2);
    assert_eq!(CLOSED.load(Ordering::SeqCst), 7);

    // SAFETY: `RawHandle(5)` is synthetic and paired with `record_close`.
    let sh2 = unsafe { SendHandle::from_raw(RawHandle(5), close) };
    drop(sh2);
    assert_eq!(CLOSED.load(Ordering::SeqCst), 12);

    // SAFETY: `RawHandle(9)` is synthetic and decomposed via `into_raw`.
    let sh3 = unsafe { SendHandle::borrow_raw(RawHandle(9)) };
    assert_eq!(sh3.into_raw(), (RawHandle(9), None));
    assert_eq!(CLOSED.load(Ordering::SeqCst), 12);
  }

  #[test]
  fn fixed_and_deferred_handles_track_lease_and_state() {
    let alloc = crate::alloc::test_alloc();
    let state = Cell::new((0u32, false, 0usize));
    let ptr = (&raw const state).cast_mut().cast::<()>();
    let other: u8 = 0;
    let foreign_ptr = (&raw const other).cast::<()>();
    let lease =
      AllocRc::new_in(DriverLease::new(ptr, record_fixed), alloc.clone());
    assert!(lease.matches(ptr));
    assert!(!lease.matches(foreign_ptr));

    // SAFETY: test slot index 3.
    let slot3 = unsafe { FixedSlot::from_raw(3) };
    let fh =
      Handle::from_fixed_in(slot3, false, true, lease.clone(), alloc.clone());
    assert!(fh.is_fixed());
    assert_eq!(fh.raw(), None);
    assert_eq!(fh.fixed_slot(), Some(slot3));
    assert_eq!(fh.target(), OpTarget::Fixed(slot3));
    assert!(!fh.will_close());
    assert!(format!("{fh:?}").contains("Handle::Fixed"));
    assert!(fh.to_dir_handle().is_err());
    assert_eq!(fh.checked_target(ptr).unwrap(), OpTarget::Fixed(slot3));
    assert_eq!(
      fh.checked_target(foreign_ptr).unwrap_err().reason(),
      Some(Reason::ForeignDriver)
    );
    fh.mark_fixed_opened(true);
    assert!(fh.will_close());
    let fh_clone = fh.clone();
    assert_eq!(fh.count(), 2);
    assert!(!fh.will_close());
    drop(fh_clone);
    let (ferr, fh) = fh.into_send().unwrap_err();
    assert_eq!(ferr.kind(), ErrorKind::Unsupported);
    drop(fh);
    assert_eq!(state.get(), (3, true, 1));

    // SAFETY: test slot index 4.
    let slot4 = unsafe { FixedSlot::from_raw(4) };
    let (def, def_slot) = Handle::deferred_in(alloc.clone());
    assert_eq!(def.target(), OpTarget::Os(RawHandle::INVALID));
    assert_eq!(def.count(), 2);
    assert!(!def.is_fixed());
    assert!(!def.will_close());
    assert_eq!(format!("{def:?}"), "Handle::Deferred");
    assert_eq!(
      def.checked_target(ptr).unwrap_err().reason(),
      Some(Reason::Closed)
    );
    let inner = Handle::from_fixed_in(slot4, true, true, lease.clone(), alloc);
    *def_slot.borrow_mut() = Some(inner);
    drop(def_slot);
    assert!(def.is_fixed());
    assert_eq!(def.fixed_slot(), Some(slot4));
    assert_eq!(def.target(), OpTarget::Fixed(slot4));
    assert!(def.will_close());
    def.mark_closed_in_ring();
    assert!(!def.will_close());
    assert_eq!(
      def.checked_target(ptr).unwrap_err().reason(),
      Some(Reason::Closed)
    );
    let (derr, def) = def.into_send().unwrap_err();
    assert_eq!(derr.kind(), ErrorKind::Unsupported);
    lease.detach();
    assert!(!lease.matches(ptr));
    drop(def);
    assert_eq!(state.get().2, 1);
  }

  #[test]
  fn deferred_handle_count_and_will_close_track_outer_clones() {
    let alloc = crate::alloc::test_alloc();
    let state = Cell::new((0u32, false, 0usize));
    let ptr = (&raw const state).cast_mut().cast::<()>();
    let lease =
      AllocRc::try_new_in(DriverLease::new(ptr, record_fixed), alloc.clone())
        .unwrap();
    // SAFETY: test slot index 5.
    let slot5 = unsafe { FixedSlot::from_raw(5) };
    let (def, def_slot) = Handle::deferred_in(alloc.clone());
    assert_eq!(def.count(), 2);
    assert!(!def.will_close());

    let inner = Handle::from_fixed_in(slot5, true, true, lease, alloc);
    *def_slot.borrow_mut() = Some(inner);
    assert_eq!(def.count(), 2);
    assert!(!def.will_close());
    drop(def_slot);

    assert_eq!(def.count(), 1);
    assert!(def.will_close());
    let def_dup = def.clone();
    assert_eq!(def.count(), 2);
    assert!(!def.will_close());
    drop(def_dup);
    assert_eq!(def.count(), 1);
    assert!(def.will_close());
    drop(def);
    assert_eq!(state.get(), (5, true, 1));
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof_for_contract(RawHandle::is_sentinel)]
  fn verify_raw_handle_is_sentinel_contract() {
    let h = RawHandle(kani::any());
    let _ = h.is_sentinel();
  }

  #[kani::proof]
  fn driver_lease_matches_and_detach() {
    unsafe fn noop_release(_driver: *mut (), _slot: FixedSlot, _opened: bool) {}

    let mut dummy: u8 = 0;
    let mut other: u8 = 0;
    let ptr = (&raw mut dummy).cast::<()>();
    let other_ptr = (&raw mut other).cast::<()>();

    let lease = DriverLease::new(ptr, noop_release);
    assert!(lease.matches(ptr));
    assert!(!lease.matches(other_ptr));
    assert!(!lease.matches(core::ptr::null()));

    lease.detach();
    assert!(!lease.matches(ptr));
  }

  #[kani::proof]
  fn handle_owned_clone_and_drop() {
    let raw_val: u64 = kani::any();
    kani::assume(raw_val < RawHandle::STDERR.0);
    let raw = RawHandle(raw_val);
    let alloc = crate::alloc::test_alloc();

    // SAFETY: `RawCloseFn::noop()` performs no OS syscall on drop.
    let h1 = unsafe { Handle::from_raw_in(raw, RawCloseFn::noop(), alloc) };
    let h2 = h1.clone();
    assert_eq!(h1.raw(), Some(raw));
    assert_eq!(h2.raw(), Some(raw));
    drop(h1);
    assert_eq!(h2.raw(), Some(raw));
    drop(h2);
  }
}
