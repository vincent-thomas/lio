#[cfg(target_os = "linux")]
use crate::backend::sys::WriteFlags;
#[cfg(unix)]
use crate::backend::sys::{FileMode, OpenFlags, RecvFlags, SendFlags};
#[cfg(unix)]
use crate::errno::from_os_code;
#[cfg(any(unix, windows))]
use crate::error::{Error, Result};
#[cfg(any(unix, windows))]
use crate::handle::OpTarget;
use crate::handle::{RawCloseFn, RawHandle};

#[cfg(windows)]
pub(crate) const WINDOWS_CWD: windows_sys::Win32::Foundation::HANDLE =
  -100isize as windows_sys::Win32::Foundation::HANDLE;

#[cfg(any(unix, target_os = "wasi"))]
#[inline]
pub fn to_raw_fd(raw: RawHandle) -> std::os::fd::RawFd {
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
pub fn from_raw_fd(fd: std::os::fd::RawFd) -> RawHandle {
  from_raw_fd_val(fd)
}

#[cfg(any(unix, target_os = "wasi"))]
#[inline]
pub fn from_raw_fd_val(fd: std::os::fd::RawFd) -> RawHandle {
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
pub fn target_fd(target: OpTarget) -> Result<std::os::fd::RawFd> {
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
    RawHandle::STDIN | RawHandle::STDOUT | RawHandle::STDERR => {
      let id = match raw {
        RawHandle::STDIN => STD_INPUT_HANDLE,
        RawHandle::STDOUT => STD_OUTPUT_HANDLE,
        _ => STD_ERROR_HANDLE,
      };
      // SAFETY: querying process standard handles has no preconditions.
      unsafe { GetStdHandle(id) }
    }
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
pub fn to_raw_std_handle(raw: RawHandle) -> std::os::windows::io::RawHandle {
  to_raw_handle(raw).cast()
}

#[cfg(windows)]
#[inline]
pub fn from_raw_std_handle(
  handle: std::os::windows::io::RawHandle,
) -> RawHandle {
  from_raw_handle_val(handle.cast())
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

pub unsafe fn close_os_handle(raw: RawHandle) {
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
pub const fn os_raw_close() -> RawCloseFn {
  // SAFETY: `close_os_handle` releases owned native OS descriptors/handles once.
  unsafe { RawCloseFn::new(close_os_handle) }
}

#[cfg(unix)]
pub fn open_flags(flags: OpenFlags) -> Result<i32> {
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
  if flags.contains(OpenFlags::DIRECT) {
    #[cfg(any(
      target_os = "linux",
      target_os = "android",
      target_os = "freebsd",
      target_os = "netbsd",
      target_os = "dragonfly"
    ))]
    {
      bits |= libc::O_DIRECT;
    }
    #[cfg(not(any(
      target_os = "linux",
      target_os = "android",
      target_os = "freebsd",
      target_os = "netbsd",
      target_os = "dragonfly"
    )))]
    {
      return Err(from_os_code(libc::ENOTSUP));
    }
  }
  if flags.contains(OpenFlags::NOATIME) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
      bits |= libc::O_NOATIME;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
      return Err(from_os_code(libc::ENOTSUP));
    }
  }
  Ok(bits)
}

#[cfg(unix)]
pub fn file_mode(mode: FileMode) -> libc::mode_t {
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
pub fn recv_flags(flags: RecvFlags) -> i32 {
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
pub fn send_flags(flags: SendFlags) -> i32 {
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
