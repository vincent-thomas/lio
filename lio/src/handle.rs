#[allow(unused_imports)]
pub(crate) use lio_core::Handle;
#[allow(unused_imports)]
pub(crate) use lio_core::backend::{
  FixedSlot, OpTarget, RawCloseFn, RawHandle,
};

#[cfg(feature = "std")]
mod shared {
  use core::fmt;
  use std::sync::Arc;

  use lio_core::alloc::AllocHandle;
  use lio_core::backend::{RawCloseFn, RawHandle};
  use lio_core::{Error, ErrorKind, Handle, SendHandle};

  #[derive(Clone)]
  pub struct SharedHandle(Arc<SendHandle>);

  impl SharedHandle {
    /// # Safety
    ///
    /// `raw` must be a newly owned OS handle paired with `close`.
    #[inline]
    pub unsafe fn from_raw(raw: RawHandle, close: RawCloseFn) -> Self {
      // SAFETY: caller upholds `SendHandle::from_raw` ownership contract.
      Self(Arc::new(unsafe { SendHandle::from_raw(raw, close) }))
    }

    #[inline]
    pub fn from_send(send: SendHandle) -> Self {
      Self(Arc::new(send))
    }

    #[inline]
    pub fn raw(&self) -> RawHandle {
      self.0.raw()
    }

    pub fn into_local_in(
      self,
      alloc: AllocHandle,
    ) -> core::result::Result<Handle, (Error, Self)> {
      match Arc::try_unwrap(self.0) {
        Ok(send) => Ok(send.into_local_in(alloc)),
        Err(arc) => Err((Error::new(ErrorKind::ResourceBusy), Self(arc))),
      }
    }

    #[inline]
    pub fn into_local(self) -> core::result::Result<Handle, (Error, Self)> {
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

  pub trait HandleSharedExt: sealed::Sealed + Sized {
    fn into_shared(self)
    -> core::result::Result<SharedHandle, (Error, Handle)>;
  }

  impl HandleSharedExt for Handle {
    #[inline]
    fn into_shared(
      self,
    ) -> core::result::Result<SharedHandle, (Error, Handle)> {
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

  unsafe fn noop_close(_raw: RawHandle) {}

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
