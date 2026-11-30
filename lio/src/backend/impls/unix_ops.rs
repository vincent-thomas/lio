//! The operations every Unix backend makes the same way, with one system
//! call on the calling thread.
//!
//! Each returns what the operation reports: its value, or a negated errno.

use std::ffi::{CStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::ptr::NonNull;

use crate::api::resource::Resource;
use crate::backend::native::file_mode;
use crate::backend::op::{
  DirEntryRef, FileMode, LinkKind, Op, OpaqueDropFn, ReadDirResult, SpawnSpec,
  UnlinkKind,
};

/// An error's errno, negated as an operation reports it.
fn neg_errno(err: &io::Error) -> isize {
  -(err.raw_os_error().unwrap_or(libc::EIO) as isize)
}

#[inline]
pub(crate) fn unlinkat(dir: &Resource, path: &CStr, kind: UnlinkKind) -> isize {
  let flags = match kind {
    UnlinkKind::File => 0,
    UnlinkKind::Directory => libc::AT_REMOVEDIR,
  };
  syscall!(raw unlinkat(dir.as_raw_fd(), path.as_ptr(), flags))
}

#[inline]
pub(crate) fn mkdirat(dir: &Resource, path: &CStr, mode: FileMode) -> isize {
  syscall!(raw mkdirat(dir.as_raw_fd(), path.as_ptr(), file_mode(mode)))
}

#[inline]
pub(crate) fn renameat(
  old_dir: &Resource,
  old_path: &CStr,
  new_dir: &Resource,
  new_path: &CStr,
) -> isize {
  syscall!(raw renameat(
    old_dir.as_raw_fd(),
    old_path.as_ptr(),
    new_dir.as_raw_fd(),
    new_path.as_ptr(),
  ))
}

#[inline]
pub(crate) fn linkat(
  kind: LinkKind,
  source_dir: &Resource,
  source_path: &CStr,
  new_dir: &Resource,
  new_path: &CStr,
) -> isize {
  match kind {
    LinkKind::Hard => syscall!(raw linkat(
      source_dir.as_raw_fd(),
      source_path.as_ptr(),
      new_dir.as_raw_fd(),
      new_path.as_ptr(),
      0,
    )),
    LinkKind::Soft => syscall!(raw symlinkat(
      source_path.as_ptr(),
      new_dir.as_raw_fd(),
      new_path.as_ptr(),
    )),
  }
}

/// Reads the link at `path` into the `len` bytes at `buf`, which the
/// operation keeps writable until it is reported.
#[inline]
pub(crate) fn readlinkat(
  dir: &Resource,
  path: &CStr,
  buf: NonNull<u8>,
  len: usize,
) -> isize {
  syscall!(raw readlinkat(
    dir.as_raw_fd(),
    path.as_ptr(),
    buf.as_ptr().cast::<libc::c_char>(),
    len,
  ))
}

/// Writes the working directory to `out`, the operation's output storage.
pub(crate) fn getcwd(out: NonNull<OsString>) -> isize {
  match std::env::current_dir() {
    Ok(cwd) => {
      // SAFETY: `out` points to operation-owned output storage.
      unsafe { out.as_ptr().write(cwd.into_os_string()) };
      0
    }
    Err(err) => neg_errno(&err),
  }
}

/// Starts `spec`'s program and returns its process id.
pub(crate) fn spawn(spec: &SpawnSpec) -> isize {
  unsafe extern "C" {
    static mut environ: *mut *mut libc::c_char;
  }

  let mut argv_ptrs: Vec<*mut libc::c_char> = spec
    .args
    .iter()
    .map(|arg| arg.as_ptr().cast_mut())
    .chain(std::iter::once(std::ptr::null_mut()))
    .collect();
  let mut env_ptrs = spec.env.as_ref().map(|env| {
    env
      .iter()
      .map(|var| var.as_ptr().cast_mut())
      .chain(std::iter::once(std::ptr::null_mut()))
      .collect::<Vec<_>>()
  });

  let mut pid: libc::pid_t = 0;
  let envp = env_ptrs
    .as_mut()
    .map(|vars| vars.as_mut_ptr().cast_const())
    .unwrap_or_else(|| {
      // SAFETY: `environ` is libc's process-global environment vector.
      // Mutating it while another thread reads it is ruled out by the
      // contract of `std::env::set_var`/`remove_var`, which are
      // `unsafe` in Rust 2024 for exactly this reason.
      unsafe { environ as *const *mut libc::c_char }
    });
  // SAFETY: native C strings and pointer arrays remain alive for this call.
  let result = unsafe {
    libc::posix_spawn(
      &mut pid,
      spec.program.as_ptr(),
      std::ptr::null(),
      std::ptr::null(),
      argv_ptrs.as_mut_ptr().cast_const(),
      envp,
    )
  };
  if result != 0 { -(result as isize) } else { pid as isize }
}

/// Reads a batch of `op`'s directory entries with the backend's `read`, into
/// the operation's storage, and stores the batch's result in its `out`.
///
/// # Panics
///
/// If `op` is not a `ReadDir`.
#[inline]
pub(crate) fn read_dir(
  op: &Op,
  read: impl FnOnce(
    RawFd,
    &mut *mut (),
    &mut Option<OpaqueDropFn>,
    &mut [u8],
    &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult>,
) -> isize {
  let Op::ReadDir {
    fd,
    raw_buf,
    raw_cap,
    entries,
    entries_cap,
    opaque,
    opaque_drop,
    out,
  } = op
  else {
    unreachable!("read_dir is given a ReadDir operation");
  };
  // SAFETY: the operation keeps `raw_buf` (`raw_cap` writable bytes),
  // `entries` (`entries_cap` writable refs), its backend state slots and
  // `out` valid and unaliased until it is reported.
  let (raw, entries, opaque, opaque_drop) = unsafe {
    (
      std::slice::from_raw_parts_mut(raw_buf.as_ptr(), *raw_cap),
      std::slice::from_raw_parts_mut(entries.as_ptr(), *entries_cap),
      &mut *opaque.as_ptr(),
      &mut *opaque_drop.as_ptr(),
    )
  };
  match read(fd.as_raw_fd(), opaque, opaque_drop, raw, entries) {
    Ok(result) => {
      // SAFETY: as above.
      unsafe { *out.as_ptr() = result };
      0
    }
    Err(err) => neg_errno(&err),
  }
}
