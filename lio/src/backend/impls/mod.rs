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

#[cfg(target_os = "linux")]
pub(crate) type DefaultBackend = IoUring;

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
pub(crate) type DefaultBackend = Poller;

#[cfg(windows)]
pub(crate) type DefaultBackend = Iocp;

#[cfg(target_os = "wasi")]
pub(crate) type DefaultBackend = Wasi;

pub(crate) fn new_default_driver<
  A: core::alloc::Allocator + Clone + 'static,
>(
  config: crate::driver::LioConfig,
  alloc: A,
) -> crate::error::Result<crate::driver::Lio> {
  #[cfg(target_os = "linux")]
  {
    match crate::driver::Lio::new_with_config(
      IoUring::new(),
      config,
      alloc.clone(),
    ) {
      Ok(lio) => Ok(lio),
      Err(_) => {
        crate::driver::Lio::new_with_config(Poller::new(), config, alloc)
      }
    }
  }
  #[cfg(not(target_os = "linux"))]
  {
    crate::driver::Lio::new_with_config(DefaultBackend::new(), config, alloc)
  }
}

#[cfg(feature = "high")]
pub(crate) fn socket_name(
  socket: &crate::handle::Handle,
  peer: bool,
) -> crate::error::Result<core::net::SocketAddr> {
  #[cfg(any(unix, windows))]
  {
    sockaddr::socket_name(socket, peer)
  }
  #[cfg(target_os = "wasi")]
  {
    wasi::socket_name(socket, peer)
  }
}

#[cfg(feature = "high")]
pub(crate) fn bytes_to_os_string(bytes: &[u8]) -> std::ffi::OsString {
  #[cfg(unix)]
  {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes.to_vec())
  }
  #[cfg(not(unix))]
  {
    std::ffi::OsString::from(String::from_utf8_lossy(bytes).into_owned())
  }
}

pub(crate) fn bytes_to_path(bytes: &[u8]) -> Option<&std::path::Path> {
  #[cfg(unix)]
  {
    use std::os::unix::ffi::OsStrExt;
    Some(std::path::Path::new(std::ffi::OsStr::from_bytes(bytes)))
  }
  #[cfg(not(unix))]
  {
    core::str::from_utf8(bytes).ok().map(std::path::Path::new)
  }
}
