use crate::ErrorKindStdExt;
use crate::error::{Error, ErrorKind};
use crate::time::Instant;

#[cfg(any(unix, target_os = "wasi"))]
#[allow(unreachable_patterns)]
pub(crate) fn from_os_code(code: i32) -> Error {
  if code <= 0 {
    return Error::new(ErrorKind::Other);
  }
  #[cfg(target_os = "linux")]
  if code == libc::ETIME {
    return Error::from_os(ErrorKind::TimedOut, code);
  }
  let kind = match code {
    libc::ECANCELED => ErrorKind::Cancelled,
    libc::EOPNOTSUPP
    | libc::ENOTSUP
    | libc::ENOSYS
    | libc::EAFNOSUPPORT
    | libc::EPROTONOSUPPORT => ErrorKind::Unsupported,
    libc::EBADF | libc::ENOTSOCK | libc::EDESTADDRREQ => {
      ErrorKind::InvalidInput
    }
    _ => ErrorKind::from_io_error_kind(
      std::io::Error::from_raw_os_error(code).kind(),
    ),
  };
  Error::from_os(kind, code)
}

#[cfg(windows)]
pub(crate) fn from_os_code(code: i32) -> Error {
  use windows_sys::Win32::Foundation::{
    ERROR_INVALID_HANDLE, ERROR_NOT_SUPPORTED, ERROR_OPERATION_ABORTED,
    WAIT_TIMEOUT,
  };
  use windows_sys::Win32::Networking::WinSock as ws;

  if code <= 0 {
    return Error::new(ErrorKind::Other);
  }
  let kind = match code {
    c if c == ERROR_OPERATION_ABORTED as i32
      || c == ws::WSA_OPERATION_ABORTED =>
    {
      ErrorKind::Cancelled
    }
    c if c == ERROR_NOT_SUPPORTED as i32
      || c == ws::WSAEOPNOTSUPP
      || c == ws::WSAEAFNOSUPPORT
      || c == ws::WSAEPROTONOSUPPORT =>
    {
      ErrorKind::Unsupported
    }
    c if c == ERROR_INVALID_HANDLE as i32
      || c == ws::WSAENOTSOCK
      || c == ws::WSAEBADF =>
    {
      ErrorKind::InvalidInput
    }
    c if c == WAIT_TIMEOUT as i32 || c == ws::WSAETIMEDOUT => {
      ErrorKind::TimedOut
    }
    _ => ErrorKind::from_io_error_kind(
      std::io::Error::from_raw_os_error(code).kind(),
    ),
  };
  Error::from_os(kind, code)
}

#[cfg(target_os = "linux")]
#[inline]
pub(crate) fn last_os_error() -> Error {
  match std::io::Error::last_os_error().raw_os_error() {
    Some(code) if code > 0 => from_os_code(code),
    _ => Error::new(ErrorKind::Other),
  }
}

#[inline]
pub(crate) fn decode_raw_result(res: isize) -> crate::error::Result<usize> {
  if res >= 0 { Ok(res as usize) } else { Err(from_os_code((-res) as i32)) }
}

pub(crate) fn monotonic_now() -> Instant {
  #[cfg(unix)]
  {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is valid writable storage for `clock_gettime`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    assert_eq!(rc, 0);
    let secs = (ts.tv_sec.max(0) as u64).saturating_mul(1_000_000_000);
    Instant::from_nanos(secs.saturating_add(ts.tv_nsec.max(0) as u64))
  }
  #[cfg(target_os = "wasi")]
  {
    Instant::from_nanos(lio_wasi::wasip3::clocks::monotonic_clock::now())
  }
  #[cfg(windows)]
  {
    use std::sync::OnceLock;
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(std::time::Instant::now);
    let nanos = epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
    Instant::from_nanos(nanos)
  }
}
