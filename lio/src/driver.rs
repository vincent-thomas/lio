#[cfg(feature = "backend_impls")]
use core::alloc::Allocator;

#[cfg(feature = "backend_impls")]
use lio_core::LioConfig;
use lio_core::backend::IoBackend;
#[cfg(feature = "std")]
use lio_core::{Io, IoStream};
use lio_core::{Lio, Result};

mod sealed {
  pub trait Sealed {}
}

impl sealed::Sealed for Lio {}

pub trait LioOsExt: sealed::Sealed + Sized {
  #[cfg(feature = "backend_impls")]
  fn new(capacity: usize) -> Result<Self>;

  #[cfg(feature = "backend_impls")]
  fn with_allocator<A: Allocator + Clone + 'static>(
    capacity: usize,
    alloc: A,
  ) -> Result<Self>;

  #[cfg(feature = "backend_impls")]
  fn with_config(config: LioConfig) -> Result<Self>;

  #[cfg(feature = "backend_impls")]
  fn new_with_config_default<A: Allocator + Clone + 'static>(
    config: LioConfig,
    alloc: A,
  ) -> Result<Self>;

  fn new_with_backend<B: IoBackend + 'static>(
    backend: B,
    capacity: usize,
  ) -> Result<Self>;
}

impl LioOsExt for Lio {
  #[cfg(feature = "backend_impls")]
  #[inline]
  fn new(capacity: usize) -> Result<Self> {
    Self::with_allocator(capacity, crate::alloc::global())
  }

  #[cfg(feature = "backend_impls")]
  #[inline]
  fn with_allocator<A: Allocator + Clone + 'static>(
    capacity: usize,
    alloc: A,
  ) -> Result<Self> {
    Self::new_with_config_default(LioConfig::with_capacity(capacity), alloc)
  }

  #[cfg(feature = "backend_impls")]
  #[inline]
  fn with_config(config: LioConfig) -> Result<Self> {
    Self::new_with_config_default(config, crate::alloc::global())
  }

  #[cfg(feature = "backend_impls")]
  #[inline]
  fn new_with_config_default<A: Allocator + Clone + 'static>(
    config: LioConfig,
    alloc: A,
  ) -> Result<Self> {
    lio_backends::new_default_driver(config, alloc)
  }

  #[inline]
  fn new_with_backend<B: IoBackend + 'static>(
    backend: B,
    capacity: usize,
  ) -> Result<Self> {
    Self::new_with_allocator(backend, capacity, crate::alloc::global())
  }
}

#[cfg(feature = "std")]
mod global {
  use super::{Io, IoStream, Lio};
  use core::cell::{Cell, RefCell};

  std::thread_local! {
    static GLOBAL_LIO: RefCell<Option<(u64, Lio)>> = const { RefCell::new(None) };
    static GLOBAL_EPOCH: Cell<u64> = const { Cell::new(0) };
  }

  pub struct GlobalLioGuard {
    epoch: u64,
  }

  impl Drop for GlobalLioGuard {
    fn drop(&mut self) {
      let _ = GLOBAL_LIO.try_with(|slot| {
        let mut borrow = slot.borrow_mut();
        if borrow.as_ref().is_some_and(|(e, _)| *e == self.epoch) {
          *borrow = None;
        }
      });
    }
  }

  pub fn install_global(lio: Lio) -> GlobalLioGuard {
    let epoch = GLOBAL_EPOCH.with(|e| {
      let next = e.get().wrapping_add(1);
      e.set(next);
      next
    });
    GLOBAL_LIO.with(|slot| {
      *slot.borrow_mut() = Some((epoch, lio));
    });
    GlobalLioGuard { epoch }
  }

  pub fn uninstall_global() -> Option<Lio> {
    GLOBAL_LIO.with(|slot| slot.borrow_mut().take().map(|(_, lio)| lio))
  }

  fn require_global() -> Lio {
    let Some(lio) = GLOBAL_LIO
      .with(|slot| slot.borrow().as_ref().map(|(_, lio)| lio.clone()))
    else {
      panic!(
        "no global Lio installed on this thread; call .with_lio(&lio) or lio::install_global"
      );
    };
    lio
  }

  pub trait IoGlobalExt<M> {
    fn on_global(self) -> Io<M, Lio>;
  }

  impl<M, D> IoGlobalExt<M> for Io<M, D> {
    #[inline]
    fn on_global(self) -> Io<M, Lio> {
      let lio = require_global();
      self.with_lio(&lio)
    }
  }

  pub trait IoStreamGlobalExt<S> {
    fn on_global(self) -> IoStream<S, Lio>;
  }

  impl<S, D> IoStreamGlobalExt<S> for IoStream<S, D> {
    #[inline]
    fn on_global(self) -> IoStream<S, Lio> {
      let lio = require_global();
      self.with_lio(&lio)
    }
  }
}

#[cfg(feature = "std")]
pub use global::{
  GlobalLioGuard, IoGlobalExt, IoStreamGlobalExt, install_global,
  uninstall_global,
};

#[cfg(all(test, feature = "std"))]
mod tests {
  use super::*;
  use crate::api;
  use crate::backend::Checked;
  use crate::backend::testing::ScriptedBackend;

  #[test]
  fn install_uninstall_global_and_on_global_bind_current_thread_driver() {
    let _ = uninstall_global();
    let alloc = crate::alloc::global();
    let backend = Checked::new(ScriptedBackend::auto_in(Ok(0), alloc));
    let lio = Lio::new_with_backend(backend, 8).unwrap();
    let guard = install_global(lio.clone());

    let rx = api::nop().on_global().send_local();
    lio.try_run().unwrap();
    rx.try_recv().unwrap().unwrap();

    drop(guard);
    assert!(uninstall_global().is_none());

    let stale = install_global(lio.clone());
    let active = install_global(lio);
    drop(stale);
    assert!(uninstall_global().is_some());
    drop(active);
    assert!(uninstall_global().is_none());
  }
}
