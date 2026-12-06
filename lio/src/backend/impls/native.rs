use crate::alloc::AllocHandle;
#[cfg(unix)]
use crate::backend::impls::errno::from_os_code;
#[cfg(any(unix, windows))]
use crate::backend::impls::errno::last_os_error;
#[cfg(target_os = "linux")]
use crate::backend::sys::WriteFlags;
#[cfg(unix)]
use crate::backend::sys::{FileMode, OpenFlags, RecvFlags, SendFlags};
use crate::error::{Error, Result};
#[cfg(any(unix, windows))]
use crate::handle::OpTarget;
use crate::handle::{Handle, RawCloseFn, RawHandle, SharedHandle};

#[cfg(windows)]
pub(crate) const WINDOWS_CWD: windows_sys::Win32::Foundation::HANDLE =
  -100isize as windows_sys::Win32::Foundation::HANDLE;

#[cfg(any(unix, target_os = "wasi"))]
#[inline]
pub(crate) fn to_raw_fd(raw: RawHandle) -> std::os::fd::RawFd {
  match raw {
    RawHandle::CWD => libc::AT_FDCWD,
    RawHandle::INVALID => -1,
    RawHandle::STDIN => libc::STDIN_FILENO,
    RawHandle::STDOUT => libc::STDOUT_FILENO,
    RawHandle::STDERR => libc::STDERR_FILENO,
    RawHandle(v) => v as std::os::fd::RawFd,
  }
}

#[cfg(unix)]
fn next_fd_tag() -> u64 {
  use std::sync::atomic::{AtomicU32, Ordering};
  static NEXT: AtomicU32 = AtomicU32::new(1);
  loop {
    let t = NEXT.fetch_add(1, Ordering::Relaxed);
    if t != 0 && t != u32::MAX {
      return u64::from(t);
    }
  }
}

#[cfg(any(unix, target_os = "wasi"))]
#[inline]
pub(crate) fn from_raw_fd_val(fd: std::os::fd::RawFd) -> RawHandle {
  if fd == -1 {
    return RawHandle::INVALID;
  }
  #[cfg(unix)]
  {
    let tag = if size_of::<usize>() >= 8 { next_fd_tag() << 32 } else { 0 };
    RawHandle(tag | u64::from(fd as u32))
  }
  #[cfg(target_os = "wasi")]
  {
    RawHandle(u64::from(fd as u32))
  }
}

#[cfg(unix)]
#[inline]
pub(crate) fn target_fd(target: OpTarget) -> Result<std::os::fd::RawFd> {
  match target {
    OpTarget::Os(raw) => Ok(to_raw_fd(raw)),
    OpTarget::Fixed(_) => Err(Error::unsupported()),
  }
}

#[cfg(windows)]
pub(crate) fn to_raw_handle(
  raw: RawHandle,
) -> windows_sys::Win32::Foundation::HANDLE {
  use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
  use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
  };
  match raw {
    RawHandle::CWD => WINDOWS_CWD,
    RawHandle::INVALID => INVALID_HANDLE_VALUE,
    // SAFETY: querying process standard handles has no preconditions.
    RawHandle::STDIN => unsafe { GetStdHandle(STD_INPUT_HANDLE) },
    // SAFETY: querying process standard handles has no preconditions.
    RawHandle::STDOUT => unsafe { GetStdHandle(STD_OUTPUT_HANDLE) },
    // SAFETY: querying process standard handles has no preconditions.
    RawHandle::STDERR => unsafe { GetStdHandle(STD_ERROR_HANDLE) },
    RawHandle(v) => v as usize as windows_sys::Win32::Foundation::HANDLE,
  }
}

#[cfg(windows)]
#[inline]
pub(crate) fn from_raw_handle_val(
  handle: windows_sys::Win32::Foundation::HANDLE,
) -> RawHandle {
  use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
  if handle.is_null() || handle == INVALID_HANDLE_VALUE {
    RawHandle::INVALID
  } else {
    RawHandle(handle as usize as u64)
  }
}

#[cfg(windows)]
#[inline]
pub(crate) fn target_handle(
  target: OpTarget,
) -> Result<windows_sys::Win32::Foundation::HANDLE> {
  match target {
    OpTarget::Os(raw) => Ok(to_raw_handle(raw)),
    OpTarget::Fixed(_) => Err(Error::unsupported()),
  }
}

pub(crate) unsafe fn close_os_handle(raw: RawHandle) {
  #[cfg(any(unix, target_os = "wasi"))]
  {
    let fd = to_raw_fd(raw);
    if fd >= 0 {
      // SAFETY: caller owns `raw` and invokes `close_os_handle` once.
      drop(unsafe {
        <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd)
      });
    }
  }
  #[cfg(windows)]
  {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Networking::WinSock::{SOCKET, closesocket};
    let h = to_raw_handle(raw);
    if !h.is_null() && h != INVALID_HANDLE_VALUE && h != WINDOWS_CWD {
      // SAFETY: caller owns `raw` and invokes `close_os_handle` once.
      unsafe {
        if closesocket(h as SOCKET) != 0 {
          CloseHandle(h);
        }
      }
    }
  }
}

#[inline]
pub(crate) const fn os_raw_close() -> RawCloseFn {
  // SAFETY: `close_os_handle` releases owned native OS descriptors/handles once.
  unsafe { RawCloseFn::new(close_os_handle) }
}

pub(crate) fn duplicate_raw(raw: RawHandle) -> Result<RawHandle> {
  #[cfg(unix)]
  {
    let fd = to_raw_fd(raw);
    // SAFETY: `dup` safely rejects invalid fds with `EBADF`.
    let duped = unsafe { libc::dup(fd) };
    if duped < 0 { Err(last_os_error()) } else { Ok(from_raw_fd_val(duped)) }
  }
  #[cfg(target_os = "wasi")]
  {
    let _ = raw;
    Err(Error::unsupported())
  }
  #[cfg(windows)]
  {
    use windows_sys::Win32::Foundation::{
      DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let src = to_raw_handle(raw);
    let mut out: HANDLE = std::ptr::null_mut();
    // SAFETY: duplicating within the current process writes `out` on success.
    let ok = unsafe {
      DuplicateHandle(
        GetCurrentProcess(),
        src,
        GetCurrentProcess(),
        &mut out,
        0,
        0,
        DUPLICATE_SAME_ACCESS,
      )
    };
    if ok == 0 { Err(last_os_error()) } else { Ok(from_raw_handle_val(out)) }
  }
}

impl Handle {
  pub fn try_duplicate_in(&self, alloc: AllocHandle) -> Result<Self> {
    let raw = self.raw().ok_or_else(Error::unsupported)?;
    let duped = duplicate_raw(raw)?;
    // SAFETY: `duped` is a newly duplicated OS handle owned by the caller.
    Ok(unsafe { Self::from_raw_in(duped, os_raw_close(), alloc) })
  }

  #[inline]
  pub fn try_duplicate(&self) -> Result<Self> {
    self.try_duplicate_in(AllocHandle::global())
  }
}

#[cfg(any(unix, target_os = "wasi"))]
mod unix_conv {
  use super::*;
  use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd, RawFd};

  impl Handle {
    #[inline]
    pub fn try_as_raw_fd(&self) -> Result<RawFd> {
      self.raw().map(to_raw_fd).ok_or_else(Error::unsupported)
    }
  }

  impl FromRawFd for Handle {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
      // SAFETY: caller transfers ownership of `fd`.
      unsafe {
        Self::from_raw_in(
          from_raw_fd_val(fd),
          os_raw_close(),
          AllocHandle::global(),
        )
      }
    }
  }

  impl FromRawFd for SharedHandle {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
      // SAFETY: caller transfers ownership of `fd`.
      unsafe { Self::from_raw(from_raw_fd_val(fd), os_raw_close()) }
    }
  }

  impl From<OwnedFd> for Handle {
    fn from(fd: OwnedFd) -> Self {
      // SAFETY: `into_raw_fd` transfers ownership.
      unsafe { Self::from_raw_fd(fd.into_raw_fd()) }
    }
  }

  impl From<OwnedFd> for SharedHandle {
    fn from(fd: OwnedFd) -> Self {
      // SAFETY: `into_raw_fd` transfers ownership.
      unsafe { Self::from_raw_fd(fd.into_raw_fd()) }
    }
  }

  impl From<std::fs::File> for Handle {
    fn from(f: std::fs::File) -> Self {
      OwnedFd::from(f).into()
    }
  }

  impl From<std::net::TcpStream> for Handle {
    fn from(s: std::net::TcpStream) -> Self {
      OwnedFd::from(s).into()
    }
  }

  impl From<std::net::TcpListener> for Handle {
    fn from(s: std::net::TcpListener) -> Self {
      OwnedFd::from(s).into()
    }
  }

  impl From<std::net::UdpSocket> for Handle {
    fn from(s: std::net::UdpSocket) -> Self {
      OwnedFd::from(s).into()
    }
  }
}

#[cfg(windows)]
mod windows_conv {
  use super::*;
  use std::os::windows::io::{
    FromRawHandle, FromRawSocket, IntoRawHandle, IntoRawSocket, OwnedHandle,
    OwnedSocket, RawHandle as WinRawHandle, RawSocket,
  };

  impl Handle {
    #[inline]
    pub fn try_as_raw_handle(&self) -> Result<WinRawHandle> {
      self.raw().map(|r| to_raw_handle(r).cast()).ok_or_else(Error::unsupported)
    }
  }

  impl FromRawHandle for Handle {
    unsafe fn from_raw_handle(h: WinRawHandle) -> Self {
      // SAFETY: caller transfers ownership of `h`.
      unsafe {
        Self::from_raw_in(
          from_raw_handle_val(h.cast()),
          os_raw_close(),
          AllocHandle::global(),
        )
      }
    }
  }

  impl FromRawSocket for Handle {
    unsafe fn from_raw_socket(s: RawSocket) -> Self {
      // SAFETY: caller transfers ownership of `s`.
      unsafe {
        Self::from_raw_in(
          from_raw_handle_val(s as usize as _),
          os_raw_close(),
          AllocHandle::global(),
        )
      }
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

  impl From<OwnedHandle> for Handle {
    fn from(h: OwnedHandle) -> Self {
      // SAFETY: `into_raw_handle` transfers ownership.
      unsafe { Self::from_raw_handle(h.into_raw_handle()) }
    }
  }

  impl From<OwnedSocket> for Handle {
    fn from(s: OwnedSocket) -> Self {
      // SAFETY: `into_raw_socket` transfers ownership.
      unsafe { Self::from_raw_socket(s.into_raw_socket()) }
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

  impl From<std::fs::File> for Handle {
    fn from(f: std::fs::File) -> Self {
      OwnedHandle::from(f).into()
    }
  }

  impl From<std::net::TcpStream> for Handle {
    fn from(s: std::net::TcpStream) -> Self {
      OwnedSocket::from(s).into()
    }
  }

  impl From<std::net::TcpListener> for Handle {
    fn from(s: std::net::TcpListener) -> Self {
      OwnedSocket::from(s).into()
    }
  }

  impl From<std::net::UdpSocket> for Handle {
    fn from(s: std::net::UdpSocket) -> Self {
      OwnedSocket::from(s).into()
    }
  }
}

#[cfg(unix)]
pub(crate) fn open_flags(flags: OpenFlags) -> Result<i32> {
  let mut bits = match (flags.reads(), flags.writes()) {
    (true, false) => libc::O_RDONLY,
    (false, true) => libc::O_WRONLY,
    (true, true) => libc::O_RDWR,
    (false, false) => return Err(from_os_code(libc::EINVAL)),
  } | libc::O_CLOEXEC;
  for (flag, native) in [
    (OpenFlags::APPEND, libc::O_APPEND),
    (OpenFlags::CREATE, libc::O_CREAT),
    (OpenFlags::TRUNCATE, libc::O_TRUNC),
    (OpenFlags::EXCLUSIVE, libc::O_EXCL),
    (OpenFlags::DIRECTORY, libc::O_DIRECTORY),
    (OpenFlags::NOFOLLOW, libc::O_NOFOLLOW),
  ] {
    if flags.contains(flag) {
      bits |= native;
    }
  }
  Ok(bits)
}

#[cfg(unix)]
pub(crate) fn file_mode(mode: FileMode) -> libc::mode_t {
  let mut bits = 0;
  for (flag, native) in [
    (FileMode::OWNER_READ, libc::S_IRUSR),
    (FileMode::OWNER_WRITE, libc::S_IWUSR),
    (FileMode::OWNER_EXECUTE, libc::S_IXUSR),
    (FileMode::GROUP_READ, libc::S_IRGRP),
    (FileMode::GROUP_WRITE, libc::S_IWGRP),
    (FileMode::GROUP_EXECUTE, libc::S_IXGRP),
    (FileMode::OTHER_READ, libc::S_IROTH),
    (FileMode::OTHER_WRITE, libc::S_IWOTH),
    (FileMode::OTHER_EXECUTE, libc::S_IXOTH),
    (FileMode::SET_USER_ID, libc::S_ISUID),
    (FileMode::SET_GROUP_ID, libc::S_ISGID),
    (FileMode::STICKY, libc::S_ISVTX),
  ] {
    if mode.contains(flag) {
      bits |= native;
    }
  }
  bits
}

#[cfg(unix)]
pub(crate) fn recv_flags(flags: RecvFlags) -> i32 {
  let mut bits = 0;
  for (flag, native) in
    [(RecvFlags::PEEK, libc::MSG_PEEK), (RecvFlags::OOB, libc::MSG_OOB)]
  {
    if flags.contains(flag) {
      bits |= native;
    }
  }
  bits
}

#[cfg(unix)]
pub(crate) fn send_flags(flags: SendFlags) -> i32 {
  let mut bits = libc::MSG_NOSIGNAL;
  for (flag, native) in [
    (SendFlags::OOB, libc::MSG_OOB),
    (SendFlags::DONTROUTE, libc::MSG_DONTROUTE),
  ] {
    if flags.contains(flag) {
      bits |= native;
    }
  }
  bits
}

#[cfg(target_os = "linux")]
pub(crate) fn write_flags(flags: WriteFlags) -> i32 {
  let mut bits = 0;
  for (flag, native) in [
    (WriteFlags::DSYNC, libc::RWF_DSYNC),
    (WriteFlags::SYNC, libc::RWF_SYNC),
    (WriteFlags::APPEND, libc::RWF_APPEND),
  ] {
    if flags.contains(flag) {
      bits |= native;
    }
  }
  bits
}
