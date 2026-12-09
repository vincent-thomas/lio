use std::ffi::CStr;
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::RawFd;

use crate::backend::sys::{
  DirEntryRef, FileMode, FileStat, FileTimeUpdate, LinkKind, OpaqueDropFn,
  OpenFlags, PathOrFd, ReadDirBuf, ReadDirResult, ShutdownHow, UnlinkKind,
  is_valid_file_offset,
};
use crate::buf::{BufSlice, BufSliceMut};
use crate::handle::{OpTarget, RawHandle};
use crate::native::{file_mode, open_flags, target_fd, to_raw_fd};
use crate::syscall::neg_errno;
use crate::unix_stat::file_stat_from_raw;

const _: () = {
  assert!(mem::size_of::<BufSlice<'_>>() == mem::size_of::<libc::iovec>());
  assert!(mem::align_of::<BufSlice<'_>>() == mem::align_of::<libc::iovec>());
  assert!(mem::size_of::<BufSliceMut<'_>>() == mem::size_of::<libc::iovec>());
  assert!(mem::align_of::<BufSliceMut<'_>>() == mem::align_of::<libc::iovec>());
};

#[inline]
pub fn as_iovecs(bufs: &[BufSlice<'_>]) -> *const libc::iovec {
  bufs.as_ptr().cast::<libc::iovec>()
}

#[inline]
pub fn as_iovecs_mut(bufs: &[BufSliceMut<'_>]) -> *const libc::iovec {
  bufs.as_ptr().cast::<libc::iovec>()
}

#[inline]
pub fn as_iovec_slice<'a>(bufs: &'a [BufSlice<'_>]) -> &'a [libc::iovec] {
  // SAFETY: `BufSlice` has identical size and alignment to `libc::iovec`.
  unsafe { std::slice::from_raw_parts(as_iovecs(bufs), bufs.len()) }
}

#[inline]
pub fn as_iovec_slice_mut<'a>(
  bufs: &'a [BufSliceMut<'_>],
) -> &'a [libc::iovec] {
  // SAFETY: `BufSliceMut` has identical size and alignment to `libc::iovec`.
  unsafe { std::slice::from_raw_parts(as_iovecs_mut(bufs), bufs.len()) }
}

#[inline]
pub fn resolve_fd(target: OpTarget) -> core::result::Result<RawFd, isize> {
  target_fd(target).map_err(|_| -(libc::ENOTSUP as isize))
}

#[inline]
pub fn ftruncate(fd: RawFd, len: u64) -> isize {
  if !is_valid_file_offset(Some(len)) {
    return -(libc::EINVAL as isize);
  }
  let Ok(len) = libc::off_t::try_from(len) else {
    return -(libc::EINVAL as isize);
  };
  syscall!(raw ftruncate(fd, len))
}

#[inline]
pub fn fsync(fd: RawFd, data_only: bool) -> isize {
  if data_only {
    #[cfg(any(
      target_os = "linux",
      target_os = "freebsd",
      target_os = "openbsd",
      target_os = "netbsd",
    ))]
    {
      syscall!(raw fdatasync(fd))
    }
    #[cfg(not(any(
      target_os = "linux",
      target_os = "freebsd",
      target_os = "openbsd",
      target_os = "netbsd",
    )))]
    {
      syscall!(raw fsync(fd))
    }
  } else {
    syscall!(raw fsync(fd))
  }
}

#[inline]
pub fn openat(
  dir: RawHandle,
  path: &CStr,
  flags: OpenFlags,
  mode: FileMode,
) -> isize {
  match open_flags(flags) {
    Ok(bits) => syscall!(raw openat(
      to_raw_fd(dir),
      path.as_ptr(),
      bits,
      libc::c_uint::from(file_mode(mode)),
    )),
    Err(err) => -(err.raw_os_error().unwrap_or(libc::EINVAL) as isize),
  }
}

pub fn stat(target: PathOrFd<'_>, out: &mut FileStat) -> isize {
  let mut raw_stat = MaybeUninit::<libc::stat>::uninit();
  let res = match target {
    PathOrFd::Path { dir, path, follow_symlinks } => {
      let flags = if follow_symlinks { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
      syscall!(raw fstatat(
        to_raw_fd(dir),
        path.as_ptr(),
        raw_stat.as_mut_ptr(),
        flags,
      ))
    }
    PathOrFd::Fd(fd) => match resolve_fd(fd) {
      Ok(fd) => syscall!(raw fstat(fd, raw_stat.as_mut_ptr())),
      Err(code) => code,
    },
  };
  if res >= 0 {
    // SAFETY: successful `fstatat`/`fstat` initialized `raw_stat`.
    *out = file_stat_from_raw(&unsafe { raw_stat.assume_init() });
  }
  res
}

#[allow(clippy::useless_conversion)]
fn to_timespec(update: FileTimeUpdate) -> Option<libc::timespec> {
  match update {
    FileTimeUpdate::Omit => {
      Some(libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT })
    }
    FileTimeUpdate::Now => {
      Some(libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW })
    }
    FileTimeUpdate::At(time) => {
      if time.nanos >= 1_000_000_000 {
        return None;
      }
      let tv_sec = libc::time_t::try_from(time.secs).ok()?;
      Some(libc::timespec { tv_sec, tv_nsec: time.nanos.into() })
    }
  }
}

pub fn set_times(
  target: PathOrFd<'_>,
  accessed: FileTimeUpdate,
  modified: FileTimeUpdate,
) -> isize {
  let (Some(atime), Some(mtime)) =
    (to_timespec(accessed), to_timespec(modified))
  else {
    return -(libc::EINVAL as isize);
  };
  let times = [atime, mtime];
  match target {
    PathOrFd::Fd(fd) => match resolve_fd(fd) {
      Ok(fd) => syscall!(raw futimens(fd, times.as_ptr())),
      Err(code) => code,
    },
    PathOrFd::Path { dir, path, follow_symlinks } => {
      let flags = if follow_symlinks { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
      syscall!(raw utimensat(
        to_raw_fd(dir),
        path.as_ptr(),
        times.as_ptr(),
        flags,
      ))
    }
  }
}

#[inline]
pub fn unlinkat(dir: RawHandle, path: &CStr, kind: UnlinkKind) -> isize {
  let flags = match kind {
    UnlinkKind::File => 0,
    UnlinkKind::Directory => libc::AT_REMOVEDIR,
  };
  syscall!(raw unlinkat(to_raw_fd(dir), path.as_ptr(), flags))
}

#[inline]
pub fn mkdirat(dir: RawHandle, path: &CStr, mode: FileMode) -> isize {
  syscall!(raw mkdirat(to_raw_fd(dir), path.as_ptr(), file_mode(mode)))
}

#[inline]
pub fn renameat(
  old_dir: RawHandle,
  old_path: &CStr,
  new_dir: RawHandle,
  new_path: &CStr,
) -> isize {
  syscall!(raw renameat(
    to_raw_fd(old_dir),
    old_path.as_ptr(),
    to_raw_fd(new_dir),
    new_path.as_ptr(),
  ))
}

#[inline]
pub fn linkat(
  kind: LinkKind,
  source_dir: RawHandle,
  source_path: &CStr,
  new_dir: RawHandle,
  new_path: &CStr,
) -> isize {
  match kind {
    LinkKind::Hard => syscall!(raw linkat(
      to_raw_fd(source_dir),
      source_path.as_ptr(),
      to_raw_fd(new_dir),
      new_path.as_ptr(),
      0,
    )),
    LinkKind::Soft => syscall!(raw symlinkat(
      source_path.as_ptr(),
      to_raw_fd(new_dir),
      new_path.as_ptr(),
    )),
  }
}

#[inline]
pub fn readlinkat(dir: RawHandle, path: &CStr, buf: &BufSliceMut<'_>) -> isize {
  syscall!(raw readlinkat(
    to_raw_fd(dir),
    path.as_ptr(),
    buf.as_mut_ptr().cast::<libc::c_char>(),
    buf.len(),
  ))
}

pub fn getcwd(buf: &BufSliceMut<'_>) -> isize {
  if buf.is_empty() {
    return -(libc::EINVAL as isize);
  }
  // SAFETY: `buf` points to `buf.len()` writable bytes.
  let ptr = unsafe { libc::getcwd(buf.as_mut_ptr().cast(), buf.len()) };
  if ptr.is_null() {
    -(crate::syscall::last_os_error_code() as isize)
  } else {
    // SAFETY: `getcwd` writes a NUL-terminated string into `buf` on success.
    let cstr = unsafe { CStr::from_ptr(ptr.cast_const()) };
    cstr.to_bytes().len() as isize
  }
}

#[inline]
pub fn shutdown(fd: RawFd, how: ShutdownHow) -> isize {
  let how = match how {
    ShutdownHow::Read => libc::SHUT_RD,
    ShutdownHow::Write => libc::SHUT_WR,
    ShutdownHow::Both => libc::SHUT_RDWR,
  };
  syscall!(raw shutdown(fd, how))
}

#[cfg(target_os = "macos")]
fn default_environ() -> *const *mut libc::c_char {
  unsafe extern "C" {
    fn _NSGetEnviron() -> *mut *mut *mut libc::c_char;
  }
  // SAFETY: `_NSGetEnviron` returns a valid pointer to the process's `environ`.
  unsafe { (*_NSGetEnviron()).cast_const() }
}

#[cfg(not(target_os = "macos"))]
fn default_environ() -> *const *mut libc::c_char {
  unsafe extern "C" {
    static mut environ: *mut *mut libc::c_char;
  }
  // SAFETY: `environ` is libc's process-global environment vector.
  unsafe { environ.cast_const() }
}

pub fn spawn(program: &CStr, args: &[&CStr], env: Option<&[&CStr]>) -> isize {
  let mut argv_ptrs: Vec<*mut libc::c_char> = args
    .iter()
    .map(|arg| arg.as_ptr().cast_mut())
    .chain(std::iter::once(std::ptr::null_mut()))
    .collect();
  let mut env_ptrs = env.map(|vars| {
    vars
      .iter()
      .map(|var| var.as_ptr().cast_mut())
      .chain(std::iter::once(std::ptr::null_mut()))
      .collect::<Vec<_>>()
  });

  let mut pid: libc::pid_t = 0;
  let envp = env_ptrs
    .as_mut()
    .map_or_else(default_environ, |vars| vars.as_mut_ptr().cast_const());
  // SAFETY: C strings and pointer arrays stay valid for the duration of `posix_spawn`.
  let rc = unsafe {
    libc::posix_spawn(
      &raw mut pid,
      program.as_ptr(),
      std::ptr::null(),
      std::ptr::null(),
      argv_ptrs.as_mut_ptr().cast_const(),
      envp,
    )
  };
  if rc != 0 { -(rc as isize) } else { pid as isize }
}

pub fn read_dir(
  fd: RawFd,
  buf: &mut ReadDirBuf,
  read: impl FnOnce(
    RawFd,
    &mut *mut (),
    &mut Option<OpaqueDropFn>,
    &mut [u8],
    &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult>,
) -> isize {
  // SAFETY: `read` maintains the pairing between `opaque` and `opaque_drop`.
  let (opaque, opaque_drop, raw, entries) = unsafe { buf.parts_mut() };
  match read(fd, opaque, opaque_drop, raw, entries) {
    Ok(res) => {
      buf.result = res;
      res.entries as isize
    }
    Err(err) => neg_errno(&err),
  }
}
