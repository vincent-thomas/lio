#[allow(unused_imports)]
pub use lio_core::Handle;
#[allow(unused_imports)]
pub use lio_core::backend::{FixedSlot, OpTarget, RawCloseFn, RawHandle};

#[cfg(feature = "std")]
mod shared {
  use core::fmt;
  use std::sync::Arc;

  use lio_core::alloc::AllocHandle;
  use lio_core::backend::{RawCloseFn, RawHandle};
  use lio_core::{Error, ErrorKind, Handle, SendHandle};

  /// Thread-safe, `Arc`-backed handle that can be cloned and sent across
  /// threads.
  ///
  /// Convert back to a driver-local [`Handle`] with [`Self::into_local`] or
  /// [`Self::into_local_in`] once this is the sole remaining reference.
  #[derive(Clone)]
  pub struct SharedHandle(Arc<SendHandle>);

  impl SharedHandle {
    /// Creates a `SharedHandle` from a raw OS handle and its close callback.
    ///
    /// # Safety
    ///
    /// `raw` must be a newly owned OS handle paired with `close`.
    #[inline]
    pub unsafe fn from_raw(raw: RawHandle, close: RawCloseFn) -> Self {
      // SAFETY: caller upholds `SendHandle::from_raw` ownership contract.
      Self(Arc::new(unsafe { SendHandle::from_raw(raw, close) }))
    }

    /// Wraps a move-only [`SendHandle`] in an `Arc`-backed `SharedHandle`.
    #[inline]
    pub fn from_send(send: SendHandle) -> Self {
      Self(Arc::new(send))
    }

    /// Returns the underlying raw handle value.
    #[inline]
    pub fn raw(&self) -> RawHandle {
      self.0.raw()
    }

    /// Converts back into a thread-local [`Handle`] allocated with `alloc`.
    ///
    /// Fails with [`ErrorKind::ResourceBusy`] and returns `self` if other
    /// clones of this `SharedHandle` still exist.
    pub fn into_local_in(
      self,
      alloc: AllocHandle,
    ) -> Result<Handle, (Error, Self)> {
      match Arc::try_unwrap(self.0) {
        Ok(send) => Ok(send.into_local_in(alloc)),
        Err(arc) => Err((Error::new(ErrorKind::ResourceBusy), Self(arc))),
      }
    }

    /// Converts back into a thread-local [`Handle`] using the global allocator.
    ///
    /// Fails with [`ErrorKind::ResourceBusy`] and returns `self` if other
    /// clones of this `SharedHandle` still exist.
    #[inline]
    pub fn into_local(self) -> Result<Handle, (Error, Self)> {
      self.into_local_in(crate::alloc::global())
    }
  }

  impl fmt::Debug for SharedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.debug_tuple("SharedHandle").field(&self.raw()).finish()
    }
  }

  mod sealed {
    pub trait Sealed {}
  }

  impl sealed::Sealed for Handle {}

  /// Extension trait for promoting a local [`Handle`] into a thread-safe
  /// [`SharedHandle`].
  pub trait HandleSharedExt: sealed::Sealed + Sized {
    /// Promotes this handle into a [`SharedHandle`].
    ///
    /// Fails with [`ErrorKind::ResourceBusy`] and returns the original handle
    /// if other local clones still exist.
    fn into_shared(self) -> Result<SharedHandle, (Error, Handle)>;
  }

  impl HandleSharedExt for Handle {
    #[inline]
    fn into_shared(self) -> Result<SharedHandle, (Error, Handle)> {
      self.into_send().map(SharedHandle::from_send)
    }
  }
}

#[cfg(feature = "std")]
pub use shared::{HandleSharedExt, SharedHandle};

#[cfg(all(test, feature = "std"))]
mod tests {
  use super::*;
  use lio_core::backend::{RawCloseFn, RawHandle};
  use lio_core::{ErrorKind, Handle};

  const unsafe fn noop_close(_raw: RawHandle) {}

  #[test]
  fn shared_handle_debug_raw_and_refcount_errors() {
    // SAFETY: `noop_close` is valid for synthetic `RawHandle`.
    let close = unsafe { RawCloseFn::new(noop_close) };
    // SAFETY: `RawHandle(42)` is synthetic and paired with `noop_close`.
    let h = unsafe {
      Handle::from_raw_in(RawHandle(42), close, crate::alloc::global())
    };
    let h_clone = h.clone();
    let (err, h) = h.into_shared().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ResourceBusy);
    drop(h_clone);

    let shared = h.into_shared().unwrap();
    assert_eq!(shared.raw(), RawHandle(42));
    assert!(format!("{shared:?}").contains("SharedHandle"));
    let s2 = shared.clone();
    let (err, s_restored) = shared.into_local().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ResourceBusy);
    drop(s2);
    let local = s_restored.into_local().unwrap();
    assert_eq!(local.raw(), Some(RawHandle(42)));
  }
}
