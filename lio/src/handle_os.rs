#[cfg(all(feature = "backend_impls", any(unix, target_os = "wasi")))]
mod unix_ext {
  use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd, RawFd};

  use crate::backend::impls::native::{
    from_raw_fd_val, os_raw_close, to_raw_fd,
  };
  use crate::handle::SharedHandle;
  use lio_core::{AsHandle, Error, FromHandle, Handle, Result};

  pub trait HandleOsExt: AsHandle + FromHandle + Sized {
    fn try_as_raw_fd(&self) -> Result<RawFd>;

    /// # Safety
    ///
    /// `fd` must be an open, uniquely owned file descriptor.
    unsafe fn from_raw_fd(fd: RawFd) -> Self;

    fn from_owned_fd(fd: OwnedFd) -> Self;

    fn from_std_file(f: std::fs::File) -> Self;

    fn from_std_tcp_stream(s: std::net::TcpStream) -> Self;

    fn from_std_tcp_listener(s: std::net::TcpListener) -> Self;

    fn from_std_udp_socket(s: std::net::UdpSocket) -> Self;
  }

  impl<T: AsHandle + FromHandle> HandleOsExt for T {
    #[inline]
    fn try_as_raw_fd(&self) -> Result<RawFd> {
      self.as_handle().raw().map(to_raw_fd).ok_or_else(Error::unsupported)
    }

    #[inline]
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
      // SAFETY: caller transfers ownership of `fd`.
      let h = unsafe {
        Handle::from_raw_in(
          from_raw_fd_val(fd),
          os_raw_close(),
          crate::alloc::global(),
        )
      };
      Self::from_handle(h)
    }

    #[inline]
    fn from_owned_fd(fd: OwnedFd) -> Self {
      // SAFETY: `into_raw_fd` transfers ownership.
      unsafe { Self::from_raw_fd(fd.into_raw_fd()) }
    }

    #[inline]
    fn from_std_file(f: std::fs::File) -> Self {
      Self::from_owned_fd(OwnedFd::from(f))
    }

    #[inline]
    fn from_std_tcp_stream(s: std::net::TcpStream) -> Self {
      Self::from_owned_fd(OwnedFd::from(s))
    }

    #[inline]
    fn from_std_tcp_listener(s: std::net::TcpListener) -> Self {
      Self::from_owned_fd(OwnedFd::from(s))
    }

    #[inline]
    fn from_std_udp_socket(s: std::net::UdpSocket) -> Self {
      Self::from_owned_fd(OwnedFd::from(s))
    }
  }

  impl FromRawFd for SharedHandle {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
      // SAFETY: caller transfers ownership of `fd`.
      unsafe { Self::from_raw(from_raw_fd_val(fd), os_raw_close()) }
    }
  }

  impl From<OwnedFd> for SharedHandle {
    fn from(fd: OwnedFd) -> Self {
      // SAFETY: `into_raw_fd` transfers ownership.
      unsafe { Self::from_raw_fd(fd.into_raw_fd()) }
    }
  }
}

#[cfg(all(feature = "backend_impls", any(unix, target_os = "wasi")))]
pub use unix_ext::HandleOsExt;

#[cfg(all(feature = "backend_impls", windows))]
mod windows_ext {
  use std::os::windows::io::{
    FromRawHandle, FromRawSocket, IntoRawHandle, IntoRawSocket, OwnedHandle,
    OwnedSocket, RawHandle as WinRawHandle, RawSocket,
  };

  use crate::backend::impls::native::{
    from_raw_handle_val, os_raw_close, to_raw_handle,
  };
  use crate::handle::SharedHandle;
  use lio_core::{AsHandle, Error, FromHandle, Handle, Result};

  pub trait HandleOsExt: AsHandle + FromHandle + Sized {
    fn try_as_raw_handle(&self) -> Result<WinRawHandle>;

    /// # Safety
    ///
    /// `h` must be an open, uniquely owned Windows handle.
    unsafe fn from_raw_handle(h: WinRawHandle) -> Self;

    /// # Safety
    ///
    /// `s` must be an open, uniquely owned Winsock socket.
    unsafe fn from_raw_socket(s: RawSocket) -> Self;

    fn from_owned_handle(h: OwnedHandle) -> Self;

    fn from_owned_socket(s: OwnedSocket) -> Self;

    fn from_std_file(f: std::fs::File) -> Self;

    fn from_std_tcp_stream(s: std::net::TcpStream) -> Self;

    fn from_std_tcp_listener(s: std::net::TcpListener) -> Self;

    fn from_std_udp_socket(s: std::net::UdpSocket) -> Self;
  }

  impl<T: AsHandle + FromHandle> HandleOsExt for T {
    #[inline]
    fn try_as_raw_handle(&self) -> Result<WinRawHandle> {
      self
        .as_handle()
        .raw()
        .map(|r| to_raw_handle(r).cast())
        .ok_or_else(Error::unsupported)
    }

    #[inline]
    unsafe fn from_raw_handle(h: WinRawHandle) -> Self {
      // SAFETY: caller transfers ownership of `h`.
      let handle = unsafe {
        Handle::from_raw_in(
          from_raw_handle_val(h.cast()),
          os_raw_close(),
          crate::alloc::global(),
        )
      };
      Self::from_handle(handle)
    }

    #[inline]
    unsafe fn from_raw_socket(s: RawSocket) -> Self {
      // SAFETY: caller transfers ownership of `s`.
      let handle = unsafe {
        Handle::from_raw_in(
          from_raw_handle_val(s as usize as _),
          os_raw_close(),
          crate::alloc::global(),
        )
      };
      Self::from_handle(handle)
    }

    #[inline]
    fn from_owned_handle(h: OwnedHandle) -> Self {
      // SAFETY: `into_raw_handle` transfers ownership.
      unsafe { Self::from_raw_handle(h.into_raw_handle()) }
    }

    #[inline]
    fn from_owned_socket(s: OwnedSocket) -> Self {
      // SAFETY: `into_raw_socket` transfers ownership.
      unsafe { Self::from_raw_socket(s.into_raw_socket()) }
    }

    #[inline]
    fn from_std_file(f: std::fs::File) -> Self {
      Self::from_owned_handle(OwnedHandle::from(f))
    }

    #[inline]
    fn from_std_tcp_stream(s: std::net::TcpStream) -> Self {
      Self::from_owned_socket(OwnedSocket::from(s))
    }

    #[inline]
    fn from_std_tcp_listener(s: std::net::TcpListener) -> Self {
      Self::from_owned_socket(OwnedSocket::from(s))
    }

    #[inline]
    fn from_std_udp_socket(s: std::net::UdpSocket) -> Self {
      Self::from_owned_socket(OwnedSocket::from(s))
    }
  }

  impl FromRawHandle for SharedHandle {
    unsafe fn from_raw_handle(h: WinRawHandle) -> Self {
      // SAFETY: caller transfers ownership of `h`.
      unsafe { Self::from_raw(from_raw_handle_val(h.cast()), os_raw_close()) }
    }
  }

  impl FromRawSocket for SharedHandle {
    unsafe fn from_raw_socket(s: RawSocket) -> Self {
      // SAFETY: caller transfers ownership of `s`.
      unsafe {
        Self::from_raw(from_raw_handle_val(s as usize as _), os_raw_close())
      }
    }
  }

  impl From<OwnedHandle> for SharedHandle {
    fn from(h: OwnedHandle) -> Self {
      // SAFETY: `into_raw_handle` transfers ownership.
      unsafe { Self::from_raw_handle(h.into_raw_handle()) }
    }
  }

  impl From<OwnedSocket> for SharedHandle {
    fn from(s: OwnedSocket) -> Self {
      // SAFETY: `into_raw_socket` transfers ownership.
      unsafe { Self::from_raw_socket(s.into_raw_socket()) }
    }
  }
}

#[cfg(all(feature = "backend_impls", windows))]
pub use windows_ext::HandleOsExt;

#[cfg(all(test, feature = "backend_impls", unix))]
mod tests {
  use super::*;
  use crate::HandleSharedExt;
  use lio_core::Handle;
  use std::os::fd::AsRawFd;

  #[test]
  fn unix_handle_os_ext_roundtrip() {
    let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
    let raw_fd = a.as_raw_fd();
    let owned: std::os::fd::OwnedFd = a.into();
    let h = Handle::from_owned_fd(owned);
    assert_eq!(h.try_as_raw_fd().unwrap(), raw_fd);

    let shared = h.into_shared().unwrap();
    let local = shared.into_local().unwrap();
    assert_eq!(local.try_as_raw_fd().unwrap(), raw_fd);
  }
}
