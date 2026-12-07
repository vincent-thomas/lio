//! Platform [`IoBackend`](crate::backend::IoBackend) implementations (`IoUring`, `Poller`, `Iocp`, `Wasi`).

pub(crate) mod errno;
pub(crate) mod native;

#[cfg(unix)]
#[macro_use]
pub(crate) mod syscall;

#[cfg(any(unix, windows))]
pub(crate) mod sockaddr;

#[cfg(unix)]
pub(crate) mod unix_ops;
#[cfg(unix)]
pub(crate) mod unix_stat;

#[cfg(target_os = "linux")]
mod io_uring;
#[cfg(target_os = "linux")]
pub use io_uring::IoUring;

#[cfg(any(
  target_os = "linux",
  target_os = "macos",
  target_os = "ios",
  target_os = "tvos",
  target_os = "watchos",
  target_os = "freebsd",
  target_os = "dragonfly",
  target_os = "openbsd",
  target_os = "netbsd"
))]
pub(crate) mod pollingv2;
#[cfg(any(
  target_os = "linux",
  target_os = "macos",
  target_os = "ios",
  target_os = "tvos",
  target_os = "watchos",
  target_os = "freebsd",
  target_os = "dragonfly",
  target_os = "openbsd",
  target_os = "netbsd"
))]
pub use pollingv2::Poller;

#[cfg(windows)]
mod iocp;
#[cfg(windows)]
pub use iocp::Iocp;

#[cfg(target_os = "wasi")]
pub(crate) mod wasi;
#[cfg(target_os = "wasi")]
pub use wasi::Wasi;

pub(crate) fn new_default_driver<
  A: core::alloc::Allocator + Clone + 'static,
>(
  config: crate::LioConfig,
  alloc: A,
) -> crate::Result<crate::Lio> {
  #[cfg(target_os = "linux")]
  {
    match crate::Lio::new_with_config(IoUring::new(), config, alloc.clone()) {
      Ok(lio) => Ok(lio),
      Err(_) => crate::Lio::new_with_config(Poller::new(), config, alloc),
    }
  }
  #[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
  ))]
  {
    crate::Lio::new_with_config(Poller::new(), config, alloc)
  }
  #[cfg(windows)]
  {
    crate::Lio::new_with_config(Iocp::new(), config, alloc)
  }
  #[cfg(target_os = "wasi")]
  {
    crate::Lio::new_with_config(Wasi::new(), config, alloc)
  }
}
