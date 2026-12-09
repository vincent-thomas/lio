pub mod fd_map;
pub mod interest;
mod os;

#[cfg(target_os = "linux")]
use os::epoll as sys;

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
use os::kqueue as sys;

#[cfg(test)]
pub mod tests;

use std::collections::{VecDeque, hash_map::Entry};
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::RawFd;
use std::time::Duration;

use crate::alloc::AllocHandle;
use crate::backend::IoBackend;
use crate::backend::sys::{
  CapFlags, Caps, Completions, Cqe, CqeFlags, DirEntryRef, Link, NetAddr, OpId,
  OpaqueDrop, OpaqueDropFn, ReadDirResult, RecvFlags, SendFlags, Submission,
  SysOp, WriteFlags, is_valid_file_offset, is_valid_file_time,
};
use crate::buf::{BufSlice, BufSliceMut};
use crate::errno::{
  decode_raw_result, from_io_error, from_os_code, monotonic_now,
};
use crate::error::{Error, Result};
use crate::handle::{OpTarget, RawCloseFn, RawHandle};
use crate::native::{
  from_raw_fd_val, os_raw_close, recv_flags, send_flags, to_raw_fd,
};
use crate::pollingv2::interest::Interest;
use crate::sockaddr::{
  self, SockLen, Storage, net_addr_from_storage, net_addr_to_storage,
};
use crate::syscall::neg_errno;
use crate::time::Instant;
use crate::unix_ops::{self, as_iovecs, as_iovecs_mut};
use crate::unix_stat::file_type_from_dirent_dtype;

pub trait ReadinessPoll {
  type NativeEvent;

  fn add(&self, fd: RawFd, key: u64, interest: Interest) -> io::Result<()>;
  fn modify(&self, fd: RawFd, key: u64, interest: Interest) -> io::Result<()>;
  fn delete(&self, fd: RawFd) -> io::Result<()>;
  fn forget(&self, fd: RawFd);
  fn wait(
    &self,
    events: &mut [Self::NativeEvent],
    timeout: Option<Duration>,
  ) -> io::Result<usize>;
  fn event_key(event: &Self::NativeEvent) -> u64;
  fn event_error(_event: &Self::NativeEvent) -> Option<i32> {
    None
  }
  fn event_interest(event: &Self::NativeEvent) -> Interest;
  fn event_bytes(_event: &Self::NativeEvent) -> Option<usize> {
    None
  }
}

pub struct Events {
  events: Vec<<sys::OsPoller as ReadinessPoll>::NativeEvent>,
}

impl Default for Events {
  fn default() -> Self {
    Self::with_capacity(512)
  }
}

impl Events {
  pub(crate) fn with_capacity(capacity: usize) -> Self {
    Self { events: Vec::with_capacity(capacity.max(16)) }
  }

  fn as_buf(&mut self) -> &mut [<sys::OsPoller as ReadinessPoll>::NativeEvent] {
    assert!(self.events.is_empty());
    let spare = self.events.spare_capacity_mut();
    // SAFETY: `OsPoller::wait` initializes the first `count` entries before `set_len`.
    unsafe {
      std::slice::from_raw_parts_mut(
        spare
          .as_mut_ptr()
          .cast::<<sys::OsPoller as ReadinessPoll>::NativeEvent>(),
        spare.len(),
      )
    }
  }

  unsafe fn set_len(&mut self, len: usize) {
    assert!(len <= self.events.capacity());
    // SAFETY: caller guarantees the first `len` elements were initialized.
    unsafe { self.events.set_len(len) };
  }

  fn len(&self) -> usize {
    self.events.len()
  }

  fn is_empty(&self) -> bool {
    self.events.is_empty()
  }

  fn pop_event(&mut self) -> Option<PoppedEvent> {
    let native_event = self.events.pop()?;
    Some(PoppedEvent {
      key: sys::OsPoller::event_key(&native_event),
      ready: sys::OsPoller::event_interest(&native_event),
      refused: sys::OsPoller::event_error(&native_event),
      bytes: sys::OsPoller::event_bytes(&native_event),
    })
  }
}

struct PoppedEvent {
  key: u64,
  ready: Interest,
  refused: Option<i32>,
  bytes: Option<usize>,
}

enum ParkedBufs {
  One(libc::iovec),
  Many(Box<[libc::iovec]>),
}

impl ParkedBufs {
  fn from_slices(bufs: &[BufSlice<'_>]) -> Self {
    if bufs.len() == 1 {
      Self::One(libc::iovec {
        iov_base: bufs[0].as_ptr().cast_mut().cast(),
        iov_len: bufs[0].len(),
      })
    } else {
      let vec: Vec<libc::iovec> = bufs
        .iter()
        .map(|b| libc::iovec {
          iov_base: b.as_ptr().cast_mut().cast(),
          iov_len: b.len(),
        })
        .collect();
      Self::Many(vec.into_boxed_slice())
    }
  }

  fn from_slices_mut(bufs: &[BufSliceMut<'_>]) -> Self {
    if bufs.len() == 1 {
      Self::One(libc::iovec {
        iov_base: bufs[0].as_mut_ptr().cast(),
        iov_len: bufs[0].len(),
      })
    } else {
      let vec: Vec<libc::iovec> = bufs
        .iter()
        .map(|b| libc::iovec {
          iov_base: b.as_mut_ptr().cast(),
          iov_len: b.len(),
        })
        .collect();
      Self::Many(vec.into_boxed_slice())
    }
  }

  fn as_slice(&self) -> &[libc::iovec] {
    match self {
      Self::One(one) => std::slice::from_ref(one),
      Self::Many(many) => many,
    }
  }
}

enum ParkedOp {
  Read {
    raw: RawHandle,
    bufs: ParkedBufs,
    offset: Option<u64>,
  },
  Write {
    raw: RawHandle,
    bufs: ParkedBufs,
    offset: Option<u64>,
    flags: WriteFlags,
  },
  Recv {
    raw: RawHandle,
    bufs: ParkedBufs,
    from: Option<*mut Option<NetAddr>>,
    flags: RecvFlags,
  },
  Send {
    raw: RawHandle,
    bufs: ParkedBufs,
    to: Option<NetAddr>,
    flags: SendFlags,
  },
  Accept {
    raw: RawHandle,
    peer: Option<*mut Option<NetAddr>>,
  },
  AcceptMulti {
    raw: RawHandle,
  },
  Connect {
    raw: RawHandle,
  },
}

impl ParkedOp {
  fn waits_on(&self) -> (RawHandle, Interest) {
    match self {
      Self::Read { raw, .. }
      | Self::Recv { raw, .. }
      | Self::Accept { raw, .. }
      | Self::AcceptMulti { raw } => (*raw, Interest::READ),
      Self::Write { raw, .. }
      | Self::Send { raw, .. }
      | Self::Connect { raw } => (*raw, Interest::WRITE),
    }
  }

  fn consumed(&self, result: isize) -> Option<usize> {
    let read = usize::try_from(result).ok()?;
    match self {
      Self::Read { offset: None, .. } => Some(read),
      Self::Recv { flags, .. } if !flags.contains(RecvFlags::PEEK) => {
        Some(read)
      }
      _ => None,
    }
  }
}

pub struct Registration {
  owner: RawHandle,
  pub(crate) key: u64,
  pub(crate) watched: Interest,
  pub(crate) unreported: Interest,
  speculate: Interest,
  read_misses: u8,
  read_skip: u8,
  readers: VecDeque<OpId>,
  writers: VecDeque<OpId>,
}

impl Registration {
  fn new(owner: RawHandle, key: u64) -> Self {
    Self {
      owner,
      key,
      watched: Interest::NONE,
      unreported: Interest::NONE,
      speculate: Interest::NONE,
      read_misses: 0,
      read_skip: 0,
      readers: VecDeque::new(),
      writers: VecDeque::new(),
    }
  }

  fn is_for(&self, raw: RawHandle) -> bool {
    self.owner == raw || !(self.readers.is_empty() && self.writers.is_empty())
  }

  fn queue(&mut self, interest: Interest) -> &mut VecDeque<OpId> {
    if interest.is_writable() { &mut self.writers } else { &mut self.readers }
  }
}

fn registration_key(fd: RawFd, generation: u32) -> u64 {
  u64::from(fd as u32) | (u64::from(generation) << 32)
}

fn key_fd(key: u64) -> Option<RawFd> {
  RawFd::try_from(key as u32).ok()
}

const SPIN_MAX: Duration = Duration::from_micros(50);
const EAGAIN_NEG: isize = -(libc::EAGAIN as isize);
const EWOULDBLOCK_NEG: isize = -(libc::EWOULDBLOCK as isize);

fn wait_nonblocking_eintr(
  sys: &sys::OsPoller,
  events: &mut Events,
) -> io::Result<usize> {
  loop {
    match sys.wait(events.as_buf(), Some(Duration::ZERO)) {
      Ok(n) => return Ok(n),
      Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
      Err(err) => return Err(err),
    }
  }
}

fn look_then_sleep(
  sys: &sys::OsPoller,
  events: &mut Events,
  spin: &mut Duration,
  timeout: Option<Duration>,
) -> io::Result<()> {
  if timeout == Some(Duration::ZERO) {
    let count = wait_nonblocking_eintr(sys, events)?;
    // SAFETY: `sys.wait` initialized `count` entries.
    unsafe { events.set_len(count) };
    return Ok(());
  }
  let started = std::time::Instant::now();
  let look = timeout.map_or(*spin, |t| t.min(*spin));
  let mut count = 0;
  if !look.is_zero() {
    loop {
      count = wait_nonblocking_eintr(sys, events)?;
      if count > 0 || started.elapsed() >= look {
        break;
      }
    }
  }
  if count == 0 {
    loop {
      let left = timeout.map(|t| t.saturating_sub(started.elapsed()));
      match sys.wait(events.as_buf(), left) {
        Ok(n) => {
          count = n;
          break;
        }
        Err(err) if err.kind() == io::ErrorKind::Interrupted => {
          if left == Some(Duration::ZERO) {
            break;
          }
        }
        Err(err) => return Err(err),
      }
    }
  }
  let took = started.elapsed();
  *spin = if count > 0 && took <= SPIN_MAX {
    (took + took / 2).min(SPIN_MAX)
  } else {
    Duration::ZERO
  };
  // SAFETY: `sys.wait` initialized `count` entries.
  unsafe { events.set_len(count) };
  Ok(())
}

fn clear_errno() {
  #[cfg(any(target_os = "linux", target_os = "dragonfly"))]
  // SAFETY: returns this thread's writable errno slot.
  let errno = unsafe { libc::__errno_location() };
  #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
  // SAFETY: returns this thread's writable errno slot.
  let errno = unsafe { libc::__error() };
  #[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
  // SAFETY: returns this thread's writable errno slot.
  let errno = unsafe { libc::__errno() };
  // SAFETY: `errno` points to this thread's errno variable.
  unsafe { *errno = 0 };
}

#[inline]
fn would_block(result: isize) -> bool {
  result == EAGAIN_NEG || result == EWOULDBLOCK_NEG
}

#[inline]
fn complete_raw(
  done: &mut Completions<'_>,
  id: OpId,
  raw_res: isize,
  creates_fd: bool,
) {
  let result = if creates_fd && raw_res >= 0 {
    Ok(from_raw_fd_val(raw_res as RawFd).0 as usize)
  } else {
    decode_raw_result(raw_res)
  };
  done.push(Cqe { id, result, flags: CqeFlags::empty(), aux: 0 });
}

#[derive(Default)]
pub struct Poller {
  sys: Option<sys::OsPoller>,
  events: Events,
  parked: Vec<Option<ParkedOp>>,
  parked_count: usize,
  pub(crate) registrations: fd_map::FdMap<Registration>,
  generation: u32,
  spin: Duration,
  immediate_ready: bool,
}

impl Poller {
  pub fn new() -> Self {
    Self::default()
  }

  fn set_parked(&mut self, id: OpId, op: ParkedOp) {
    let idx = id.0 as usize;
    if idx >= self.parked.len() {
      self.parked.resize_with(idx + 1, || None);
    }
    if self.parked[idx].replace(op).is_none() {
      self.parked_count += 1;
    }
  }

  fn take_parked(&mut self, id: OpId) -> Option<ParkedOp> {
    let slot = self.parked.get_mut(id.0 as usize)?;
    let op = slot.take()?;
    self.parked_count -= 1;
    Some(op)
  }

  fn get_parked_mut(&mut self, id: OpId) -> Option<&mut ParkedOp> {
    self.parked.get_mut(id.0 as usize)?.as_mut()
  }

  #[cfg(test)]
  pub(crate) fn parked_len(&self) -> usize {
    self.parked_count
  }

  fn set_fd_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = syscall!(fcntl(fd, libc::F_GETFD))?;
    syscall!(fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC))?;
    Ok(())
  }

  fn set_fd_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = syscall!(fcntl(fd, libc::F_GETFL))?;
    syscall!(fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    Ok(())
  }

  fn configure_socket_fd(fd: RawFd) -> io::Result<()> {
    Self::set_fd_cloexec(fd)?;
    Self::set_fd_nonblocking(fd)?;
    Ok(())
  }

  #[inline]
  fn dirent_ino(entry: *const libc::dirent) -> u64 {
    #[cfg(any(
      target_os = "linux",
      target_os = "macos",
      target_os = "ios",
      target_os = "tvos",
      target_os = "watchos"
    ))]
    // SAFETY: `entry` is a live `libc::dirent` pointer from `readdir`.
    unsafe {
      (*entry).d_ino
    }
    #[cfg(any(
      target_os = "freebsd",
      target_os = "dragonfly",
      target_os = "openbsd",
      target_os = "netbsd"
    ))]
    // SAFETY: `entry` is a live `libc::dirent` pointer from `readdir`.
    unsafe {
      (*entry).d_fileno
    }
  }

  unsafe fn drop_readdir_state(state: *mut ()) {
    if !state.is_null() {
      // SAFETY: `state` was opened via `fdopendir` and owned by `ReadDirBuf`.
      unsafe {
        libc::closedir(state.cast());
      }
    }
  }

  fn read_dir_entries_readdir(
    fd: RawFd,
    opaque: &mut *mut (),
    opaque_drop: &mut Option<OpaqueDropFn>,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    let dir = if opaque.is_null() {
      let dir = Self::read_dir_open(fd)?;
      *opaque = dir.cast();
      // SAFETY: `drop_readdir_state` closes the `DIR*` stream once on drop.
      *opaque_drop = Some(unsafe { OpaqueDrop::new(Self::drop_readdir_state) });
      dir
    } else {
      opaque.cast()
    };
    match Self::read_dir_batch(dir, raw, out) {
      Ok(entries) => {
        if entries.eof {
          let close_res = syscall!(closedir(dir));
          *opaque = std::ptr::null_mut();
          *opaque_drop = None;
          let _ = close_res?;
        }
        Ok(entries)
      }
      Err(err) => {
        let _ = syscall!(raw closedir(dir));
        *opaque = std::ptr::null_mut();
        *opaque_drop = None;
        Err(err)
      }
    }
  }

  fn read_dir_open(fd: RawFd) -> io::Result<*mut libc::DIR> {
    let dup_fd = syscall!(dup(fd))?;
    // SAFETY: `dup_fd` is a fresh duplicated directory descriptor.
    let dir = unsafe { libc::fdopendir(dup_fd) };
    if dir.is_null() {
      let err = io::Error::last_os_error();
      let _ = syscall!(close(dup_fd));
      return Err(err);
    }
    Ok(dir)
  }

  fn read_dir_batch(
    dir: *mut libc::DIR,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    let mut written = 0usize;
    let mut raw_written = 0usize;
    while written < out.len() {
      let tight = raw.len() - raw_written < mem::size_of::<libc::dirent>();
      let pos = if tight { Some(Self::read_dir_tell(dir)?) } else { None };
      let Some(entry) = Self::read_dir_next(dir)? else {
        return Ok(ReadDirResult { entries: written, raw_written, eof: true });
      };
      // SAFETY: `readdir` returned a valid `dirent` with NUL-terminated `d_name`.
      let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }
        .to_bytes();
      if name == b"." || name == b".." {
        continue;
      }
      if raw_written + name.len() > raw.len() {
        if let Some(pos) = pos {
          // SAFETY: `pos` came from `telldir(dir)` on the same stream.
          unsafe { libc::seekdir(dir, pos) };
        }
        break;
      }
      raw[raw_written..raw_written + name.len()].copy_from_slice(name);
      out[written] = DirEntryRef {
        name_offset: raw_written as u32,
        name_len: name.len() as u16,
        // SAFETY: `entry` is valid for this iteration.
        file_type: file_type_from_dirent_dtype(unsafe { (*entry).d_type }),
        ino: Some(Self::dirent_ino(entry)),
      };
      raw_written += name.len();
      written += 1;
    }
    Ok(ReadDirResult { entries: written, raw_written, eof: false })
  }

  fn read_dir_tell(dir: *mut libc::DIR) -> io::Result<libc::c_long> {
    // SAFETY: `dir` is a valid open `DIR*`.
    let pos = unsafe { libc::telldir(dir) };
    if pos < 0 { Err(io::Error::last_os_error()) } else { Ok(pos) }
  }

  fn read_dir_next(
    dir: *mut libc::DIR,
  ) -> io::Result<Option<*const libc::dirent>> {
    clear_errno();
    // SAFETY: `dir` is a valid open `DIR*`.
    let entry = unsafe { libc::readdir(dir) };
    if !entry.is_null() {
      return Ok(Some(entry.cast_const()));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error().unwrap_or(0) == 0 { Ok(None) } else { Err(err) }
  }

  fn do_read_iovecs(
    fd: RawFd,
    iovecs: &[libc::iovec],
    offset: Option<u64>,
  ) -> isize {
    if !is_valid_file_offset(offset) {
      return -(libc::EINVAL as isize);
    }
    let Ok(off) = offset.map(libc::off_t::try_from).transpose() else {
      return -(libc::EINVAL as isize);
    };
    if iovecs.len() == 1 {
      let one = &iovecs[0];
      return off.map_or_else(
        || syscall!(raw read(fd, one.iov_base, one.iov_len)),
        |o| syscall!(raw pread(fd, one.iov_base, one.iov_len, o)),
      );
    }
    off.map_or_else(
      || syscall!(raw readv(fd, iovecs.as_ptr(), iovecs.len() as i32)),
      |o| syscall!(raw preadv(fd, iovecs.as_ptr(), iovecs.len() as i32, o)),
    )
  }

  fn do_write_iovecs(
    fd: RawFd,
    iovecs: &[libc::iovec],
    offset: Option<u64>,
    flags: WriteFlags,
  ) -> isize {
    if !is_valid_file_offset(offset) {
      return -(libc::EINVAL as isize);
    }
    let Ok(off) = offset.map(libc::off_t::try_from).transpose() else {
      return -(libc::EINVAL as isize);
    };
    #[cfg(target_os = "linux")]
    {
      if off.is_none() && flags.is_empty() && iovecs.len() == 1 {
        let one = &iovecs[0];
        return syscall!(raw write(fd, one.iov_base, one.iov_len));
      }
      syscall!(raw pwritev2(
        fd,
        iovecs.as_ptr(),
        iovecs.len() as i32,
        off.unwrap_or(-1),
        crate::native::write_flags(flags),
      ))
    }
    #[cfg(not(target_os = "linux"))]
    {
      Self::do_write_bsd(fd, iovecs, off, flags)
    }
  }

  #[cfg(not(target_os = "linux"))]
  fn do_write_bsd(
    fd: RawFd,
    iovecs: &[libc::iovec],
    offset: Option<libc::off_t>,
    flags: WriteFlags,
  ) -> isize {
    let write_off = if flags.contains(WriteFlags::APPEND) {
      let mut st = MaybeUninit::<libc::stat>::uninit();
      let rc = syscall!(raw fstat(fd, st.as_mut_ptr())?);
      assert_eq!(rc, 0);
      // SAFETY: successful `fstat` initialized `st`.
      Some(unsafe { st.assume_init() }.st_size)
    } else {
      offset
    };
    let res = match (write_off, iovecs.len()) {
      (None, 1) => {
        syscall!(raw write(fd, iovecs[0].iov_base, iovecs[0].iov_len)?)
      }
      (Some(o), 1) => {
        syscall!(raw pwrite(fd, iovecs[0].iov_base, iovecs[0].iov_len, o)?)
      }
      (None, _) => {
        syscall!(raw writev(fd, iovecs.as_ptr(), iovecs.len() as i32)?)
      }
      (Some(o), _) => {
        syscall!(raw pwritev(fd, iovecs.as_ptr(), iovecs.len() as i32, o)?)
      }
    };
    if flags.contains(WriteFlags::SYNC) {
      let _ = syscall!(raw fsync(fd)?);
    } else if flags.contains(WriteFlags::DSYNC) {
      #[cfg(any(target_os = "macos", target_os = "ios"))]
      let _ = syscall!(raw fcntl(fd, libc::F_FULLFSYNC)?);
      #[cfg(not(any(target_os = "macos", target_os = "ios")))]
      let _ = syscall!(raw fdatasync(fd)?);
    }
    res
  }

  fn exec_recv_iovecs(
    fd: RawFd,
    iovecs: &[libc::iovec],
    from_out: Option<*mut Option<NetAddr>>,
    flags: RecvFlags,
    extra_flags: i32,
  ) -> isize {
    let os_flags = recv_flags(flags) | extra_flags;
    if iovecs.len() == 1 {
      let one = &iovecs[0];
      let Some(out) = from_out else {
        return syscall!(raw recv(fd, one.iov_base, one.iov_len, os_flags));
      };
      let mut storage = sockaddr::zeroed_storage();
      let mut len = mem::size_of::<Storage>() as SockLen;
      let res = syscall!(raw recvfrom(
        fd,
        one.iov_base,
        one.iov_len,
        os_flags,
        (&raw mut storage).cast(),
        &raw mut len,
      ));
      if res >= 0
        && len > 0
        && let Ok(addr) = net_addr_from_storage(&storage, len)
      {
        // SAFETY: `out` points to live operation-owned output storage.
        unsafe { *out = Some(addr) };
      }
      return res;
    }
    let mut storage = sockaddr::zeroed_storage();
    let len = mem::size_of::<Storage>() as SockLen;
    let mut hdr: libc::msghdr =
      // SAFETY: `msghdr` is a plain C struct valid when zeroed.
      unsafe { mem::zeroed() };
    hdr.msg_iov = iovecs.as_ptr().cast_mut();
    hdr.msg_iovlen = iovecs.len() as _;
    if from_out.is_some() {
      hdr.msg_name = (&raw mut storage).cast();
      hdr.msg_namelen = len;
    }
    let res = syscall!(raw recvmsg(fd, &raw mut hdr, os_flags));
    if res >= 0
      && let Some(out) = from_out
      && hdr.msg_namelen > 0
      && let Ok(addr) = net_addr_from_storage(&storage, hdr.msg_namelen)
    {
      // SAFETY: `out` points to live operation-owned output storage.
      unsafe { *out = Some(addr) };
    }
    res
  }

  fn exec_send_iovecs(
    fd: RawFd,
    iovecs: &[libc::iovec],
    to: Option<NetAddr>,
    flags: SendFlags,
    extra_flags: i32,
  ) -> isize {
    let os_flags = send_flags(flags) | extra_flags;
    if iovecs.len() == 1 {
      let one = &iovecs[0];
      let Some(addr) = to else {
        return syscall!(raw send(fd, one.iov_base, one.iov_len, os_flags));
      };
      let (storage, len) = match net_addr_to_storage(addr) {
        Ok(pair) => pair,
        Err(err) => {
          return -(err.raw_os_error().unwrap_or(libc::EINVAL) as isize);
        }
      };
      return syscall!(raw sendto(
        fd,
        one.iov_base,
        one.iov_len,
        os_flags,
        (&raw const storage).cast(),
        len,
      ));
    }
    let mut addr_pair = match to.map(net_addr_to_storage).transpose() {
      Ok(pair) => pair,
      Err(err) => {
        return -(err.raw_os_error().unwrap_or(libc::EINVAL) as isize);
      }
    };
    let mut hdr: libc::msghdr =
      // SAFETY: `msghdr` is a plain C struct valid when zeroed.
      unsafe { mem::zeroed() };
    hdr.msg_iov = iovecs.as_ptr().cast_mut();
    hdr.msg_iovlen = iovecs.len() as _;
    if let Some((storage, len)) = addr_pair.as_mut() {
      hdr.msg_name = std::ptr::from_mut::<Storage>(storage).cast();
      hdr.msg_namelen = *len;
    }
    syscall!(raw sendmsg(fd, &raw const hdr, os_flags))
  }

  fn exec_accept(fd: RawFd, peer_out: Option<*mut Option<NetAddr>>) -> isize {
    let mut storage = sockaddr::zeroed_storage();
    let mut len = mem::size_of::<Storage>() as SockLen;
    let res = syscall!(raw accept(
      fd,
      (&raw mut storage).cast(),
      &raw mut len,
    ));
    if res < 0 {
      return res;
    }
    let accepted = res as RawFd;
    if let Err(err) = Self::configure_socket_fd(accepted) {
      let _ = syscall!(raw close(accepted));
      return neg_errno(&err);
    }
    if let Some(out) = peer_out
      && len > 0
      && let Ok(peer) = net_addr_from_storage(&storage, len)
    {
      // SAFETY: `out` points to live operation-owned output storage.
      unsafe { *out = Some(peer) };
    }
    res
  }

  fn exec_connect_result(fd: RawFd) -> isize {
    let mut err: i32 = 0;
    let mut len = mem::size_of::<i32>() as libc::socklen_t;
    let rc = syscall!(raw getsockopt(
      fd,
      libc::SOL_SOCKET,
      libc::SO_ERROR,
      (&raw mut err).cast(),
      &raw mut len,
    ));
    if rc < 0 {
      rc
    } else if err == 0 {
      0
    } else {
      -(err as isize)
    }
  }

  fn exec_parked(op: &mut ParkedOp) -> isize {
    match op {
      ParkedOp::Read { raw, bufs, offset } => {
        Self::do_read_iovecs(to_raw_fd(*raw), bufs.as_slice(), *offset)
      }
      ParkedOp::Write { raw, bufs, offset, flags } => {
        Self::do_write_iovecs(to_raw_fd(*raw), bufs.as_slice(), *offset, *flags)
      }
      ParkedOp::Recv { raw, bufs, from, flags } => Self::exec_recv_iovecs(
        to_raw_fd(*raw),
        bufs.as_slice(),
        *from,
        *flags,
        0,
      ),
      ParkedOp::Send { raw, bufs, to, flags } => {
        Self::exec_send_iovecs(to_raw_fd(*raw), bufs.as_slice(), *to, *flags, 0)
      }
      ParkedOp::Accept { raw, peer } => {
        Self::exec_accept(to_raw_fd(*raw), *peer)
      }
      ParkedOp::AcceptMulti { raw } => Self::exec_accept(to_raw_fd(*raw), None),
      ParkedOp::Connect { raw } => Self::exec_connect_result(to_raw_fd(*raw)),
    }
  }

  #[cfg(target_vendor = "apple")]
  fn fifo_end_unseen(fd: RawFd) -> bool {
    let mut path = [0 as libc::c_char; libc::PATH_MAX as usize];
    if syscall!(raw fcntl(fd, libc::F_GETPATH, path.as_mut_ptr())) < 0 {
      return false;
    }
    let flags = syscall!(raw fcntl(fd, libc::F_GETFL));
    flags >= 0 && flags & libc::O_NONBLOCK as isize == 0
  }

  #[cfg(not(target_vendor = "apple"))]
  fn fifo_end_unseen(_fd: RawFd) -> bool {
    false
  }

  fn is_regular_or_blocking_fifo(fd: RawFd, is_read: bool) -> bool {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    if syscall!(raw fstat(fd, st.as_mut_ptr())) < 0 {
      return false;
    }
    // SAFETY: successful `fstat` initialized `st`.
    let mode = unsafe { st.assume_init() }.st_mode & libc::S_IFMT;
    mode == libc::S_IFREG
      || (is_read && mode == libc::S_IFIFO && Self::fifo_end_unseen(fd))
  }

  fn check_read_event_due(
    &self,
    raw: RawHandle,
    may_speculate: bool,
  ) -> (bool, bool) {
    let fd = to_raw_fd(raw);
    match self.registrations.get(&fd) {
      Some(reg)
        if reg.is_for(raw)
          && reg.watched.contains(Interest::READ)
          && !reg.unreported.contains(Interest::READ) =>
      {
        if may_speculate && reg.speculate.contains(Interest::READ) {
          (false, reg.read_misses > 0)
        } else {
          (true, false)
        }
      }
      _ => (false, false),
    }
  }

  fn record_not_ready(&mut self, raw: RawHandle, interest: Interest) {
    let fd = to_raw_fd(raw);
    if let Some(reg) = self.registrations.get_mut(&fd)
      && reg.is_for(raw)
    {
      reg.unreported = reg.unreported.without(interest);
      if interest.is_readable() && reg.speculate.contains(interest) {
        reg.speculate = reg.speculate.without(interest);
        reg.read_misses = (reg.read_misses + 1).min(6);
        reg.read_skip = (1u8 << reg.read_misses) - 1;
      }
    }
  }

  fn reset_read_backoff(&mut self, raw: RawHandle) {
    let fd = to_raw_fd(raw);
    if let Some(reg) = self.registrations.get_mut(&fd)
      && reg.is_for(raw)
    {
      reg.read_misses = 0;
    }
  }

  fn watch(
    sys: &sys::OsPoller,
    fd: RawFd,
    registration: &mut Registration,
    interest: Interest,
  ) -> io::Result<()> {
    let wanted = registration.watched | interest;
    if registration.watched.is_none() {
      match sys.add(fd, registration.key, wanted) {
        Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {
          sys.modify(fd, registration.key, wanted)?;
        }
        res => res?,
      }
    } else {
      sys.modify(fd, registration.key, wanted)?;
    }
    registration.watched = wanted;
    Ok(())
  }

  fn park(&mut self, id: OpId, op: ParkedOp, done: &mut Completions<'_>) {
    let (raw, interest) = op.waits_on();
    let fd = to_raw_fd(raw);
    self.set_parked(id, op);
    let Some(sys) = self.sys.as_ref() else {
      panic!("Poller::init must be called before submit");
    };
    let registration = match self.registrations.entry(fd) {
      Entry::Occupied(entry) if entry.get().is_for(raw) => entry.into_mut(),
      entry => {
        self.generation = self.generation.wrapping_add(1);
        let fresh =
          Registration::new(raw, registration_key(fd, self.generation));
        match entry {
          Entry::Occupied(mut entry) => {
            sys.forget(fd);
            entry.insert(fresh);
            entry.into_mut()
          }
          Entry::Vacant(entry) => entry.insert(fresh),
        }
      }
    };

    let unwatched = !registration.watched.contains(interest);
    let unreported = registration.unreported.contains(interest);
    registration.queue(interest).push_back(id);
    if !unwatched && !unreported {
      return;
    }
    registration.unreported = registration.unreported.without(interest);
    let Err(err) = Self::watch(sys, fd, registration, interest) else {
      return;
    };

    registration.queue(interest).pop_back();
    let empty = registration.watched.is_none()
      && registration.readers.is_empty()
      && registration.writers.is_empty();
    if empty {
      self.registrations.remove(&fd);
    }
    if let Some(mut parked_op) = self.take_parked(id) {
      let is_accept = matches!(
        parked_op,
        ParkedOp::Accept { .. } | ParkedOp::AcceptMulti { .. }
      );
      let mut res = Self::exec_parked(&mut parked_op);
      if would_block(res) {
        res = neg_errno(&err);
      }
      self.immediate_ready = true;
      complete_raw(done, id, res, is_accept);
    }
  }

  fn submit_one(
    &mut self,
    sub: &Submission<'_>,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    if sub.target_slot.is_some() {
      self.immediate_ready = true;
      done.push(Cqe::err(sub.id, Error::unsupported()));
      return Some(false);
    }
    match &sub.op {
      SysOp::Nop => {
        self.immediate_ready = true;
        done.push(Cqe::ok(sub.id, 0));
        Some(true)
      }
      SysOp::Read { fd, bufs, offset, .. } => {
        self.submit_read(sub.id, *fd, bufs, *offset, done)
      }
      SysOp::Write { fd, bufs, offset, flags } => {
        self.submit_write(sub.id, *fd, bufs, *offset, *flags, done)
      }
      SysOp::Recv { fd, bufs, from, flags } => {
        let from_ptr = from.as_ref().map(lio_core::backend::OutMut::as_mut_ptr);
        self.submit_recv(sub.id, *fd, bufs, from_ptr, *flags, done)
      }
      SysOp::Send { fd, bufs, to, flags } => {
        self.submit_send(sub.id, *fd, bufs, *to, *flags, done)
      }
      SysOp::Accept { fd, peer } => {
        let peer_ptr = peer.as_ref().map(lio_core::backend::OutMut::as_mut_ptr);
        self.submit_accept(sub.id, *fd, peer_ptr, done)
      }
      SysOp::AcceptMulti { fd, allocate_fixed } => {
        self.submit_accept_multi(sub.id, *fd, *allocate_fixed, done)
      }
      SysOp::Connect { fd, addr } => {
        self.submit_connect(sub.id, *fd, *addr, done)
      }
      other => Some(self.submit_immediate(sub.id, other, done)),
    }
  }

  fn submit_immediate(
    &mut self,
    id: OpId,
    op: &SysOp<'_>,
    done: &mut Completions<'_>,
  ) -> bool {
    let (raw_res, creates_fd) = match op {
      SysOp::Fsync { fd, data_only } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => (unix_ops::fsync(raw_fd, *data_only), false),
        Err(code) => (code, false),
      },
      SysOp::Ftruncate { fd, len } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => (unix_ops::ftruncate(raw_fd, *len), false),
        Err(code) => (code, false),
      },
      SysOp::Socket { domain, ty, proto } => {
        (Self::exec_socket(*domain, *ty, *proto), true)
      }
      SysOp::Bind { fd, addr } => (Self::exec_bind(*fd, *addr), false),
      SysOp::Listen { fd, backlog } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => (syscall!(raw listen(raw_fd, *backlog)), false),
        Err(code) => (code, false),
      },
      SysOp::Shutdown { fd, how } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => (unix_ops::shutdown(raw_fd, *how), false),
        Err(code) => (code, false),
      },
      SysOp::ReadDir { fd, buf } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => {
          // SAFETY: `buf` is uniquely owned by this submission until CQE.
          let buf_mut = unsafe { &mut *buf.as_mut_ptr() };
          (
            unix_ops::read_dir(raw_fd, buf_mut, Self::read_dir_entries_readdir),
            false,
          )
        }
        Err(code) => (code, false),
      },
      SysOp::Spawn { program, args, env } => {
        (unix_ops::spawn(program, args, *env), false)
      }
      other => Self::exec_path_immediate(other),
    };
    self.immediate_ready = true;
    complete_raw(done, id, raw_res, creates_fd);
    raw_res >= 0
  }

  fn exec_path_immediate(op: &SysOp<'_>) -> (isize, bool) {
    match op {
      SysOp::OpenAt { dir, path, flags, mode } => {
        (unix_ops::openat(*dir, path, *flags, *mode), true)
      }
      SysOp::Stat { target, out } => {
        // SAFETY: `out` is uniquely owned by this submission until CQE.
        let out_mut = unsafe { &mut *out.as_mut_ptr() };
        (unix_ops::stat(*target, out_mut), false)
      }
      SysOp::ReadlinkAt { dir, path, buf } => {
        (unix_ops::readlinkat(*dir, path, buf), false)
      }
      SysOp::GetCwd { buf } => (unix_ops::getcwd(buf), false),
      SysOp::MkdirAt { dir, path, mode } => {
        (unix_ops::mkdirat(*dir, path, *mode), false)
      }
      SysOp::UnlinkAt { dir, path, kind } => {
        (unix_ops::unlinkat(*dir, path, *kind), false)
      }
      SysOp::RenameAt { old_dir, old_path, new_dir, new_path } => {
        (unix_ops::renameat(*old_dir, old_path, *new_dir, new_path), false)
      }
      SysOp::LinkAt { kind, source_dir, source_path, new_dir, new_path } => (
        unix_ops::linkat(*kind, *source_dir, source_path, *new_dir, new_path),
        false,
      ),
      SysOp::SetTimes { target, accessed, modified } => {
        if !is_valid_file_time(*accessed) || !is_valid_file_time(*modified) {
          (-(libc::EINVAL as isize), false)
        } else {
          (unix_ops::set_times(*target, *accessed, *modified), false)
        }
      }
      SysOp::SockName { fd, peer, out } => {
        (crate::sockaddr::exec_sock_name(*fd, *peer, out.as_mut_ptr()), false)
      }
      SysOp::CloseFixed { .. }
      | SysOp::LinkTimeout { .. }
      | SysOp::RecvMulti { .. } => (-(libc::ENOTSUP as isize), false),
      _ => unreachable!("readiness op routed separately"),
    }
  }

  fn exec_socket(
    domain: crate::backend::sys::SockDomain,
    ty: crate::backend::sys::SockType,
    proto: crate::backend::sys::SockProto,
  ) -> isize {
    let (d, t, p) = match sockaddr::socket_to_raw(domain, ty, proto) {
      Ok(triple) => triple,
      Err(err) => {
        return -(err.raw_os_error().unwrap_or(libc::EINVAL) as isize);
      }
    };
    let res = syscall!(raw socket(d, t, p));
    if res < 0 {
      return res;
    }
    let fd = res as RawFd;
    if let Err(err) = Self::configure_socket_fd(fd) {
      let _ = syscall!(raw close(fd));
      return neg_errno(&err);
    }
    res
  }

  fn exec_bind(fd: OpTarget, addr: NetAddr) -> isize {
    let Ok(raw_fd) = unix_ops::resolve_fd(fd) else {
      return -(libc::ENOTSUP as isize);
    };
    match net_addr_to_storage(addr) {
      Ok((storage, len)) => syscall!(raw bind(
        raw_fd,
        (&raw const storage).cast(),
        len,
      )),
      Err(err) => -(err.raw_os_error().unwrap_or(libc::EINVAL) as isize),
    }
  }

  fn submit_read(
    &mut self,
    id: OpId,
    target: OpTarget,
    bufs: &[BufSliceMut<'_>],
    offset: Option<u64>,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    let OpTarget::Os(raw) = target else {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    };
    if !is_valid_file_offset(offset) {
      self.immediate_ready = true;
      complete_raw(done, id, -(libc::EINVAL as isize), false);
      return Some(false);
    }
    let fd = to_raw_fd(raw);
    let immediate =
      offset.is_some() || Self::is_regular_or_blocking_fifo(fd, true);
    if immediate {
      // SAFETY: `BufSliceMut` has identical layout to `libc::iovec`.
      let iov =
        unsafe { std::slice::from_raw_parts(as_iovecs_mut(bufs), bufs.len()) };
      let res = Self::do_read_iovecs(fd, iov, offset);
      self.immediate_ready = true;
      complete_raw(done, id, res, false);
      return Some(res >= 0);
    }
    if !self.check_read_event_due(raw, false).0 {
      let flags = syscall!(raw fcntl(fd, libc::F_GETFL));
      if flags >= 0 && (flags & libc::O_NONBLOCK as isize) != 0 {
        // SAFETY: `BufSliceMut` has identical layout to `libc::iovec`.
        let iov = unsafe {
          std::slice::from_raw_parts(as_iovecs_mut(bufs), bufs.len())
        };
        let res = Self::do_read_iovecs(fd, iov, None);
        if !would_block(res) {
          self.immediate_ready = true;
          complete_raw(done, id, res, false);
          return Some(res >= 0);
        }
        self.record_not_ready(raw, Interest::READ);
      }
    }
    self.park(
      id,
      ParkedOp::Read { raw, bufs: ParkedBufs::from_slices_mut(bufs), offset },
      done,
    );
    None
  }

  fn submit_write(
    &mut self,
    id: OpId,
    target: OpTarget,
    bufs: &[BufSlice<'_>],
    offset: Option<u64>,
    flags: WriteFlags,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    let OpTarget::Os(raw) = target else {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    };
    if !is_valid_file_offset(offset) {
      self.immediate_ready = true;
      complete_raw(done, id, -(libc::EINVAL as isize), false);
      return Some(false);
    }
    let fd = to_raw_fd(raw);
    if offset.is_some() || Self::is_regular_or_blocking_fifo(fd, false) {
      // SAFETY: `BufSlice` has identical layout to `libc::iovec`.
      let iov =
        unsafe { std::slice::from_raw_parts(as_iovecs(bufs), bufs.len()) };
      let res = Self::do_write_iovecs(fd, iov, offset, flags);
      self.immediate_ready = true;
      complete_raw(done, id, res, false);
      return Some(res >= 0);
    }
    let fl = syscall!(raw fcntl(fd, libc::F_GETFL));
    if fl >= 0 && (fl & libc::O_NONBLOCK as isize) != 0 {
      // SAFETY: `BufSlice` has identical layout to `libc::iovec`.
      let iov =
        unsafe { std::slice::from_raw_parts(as_iovecs(bufs), bufs.len()) };
      let res = Self::do_write_iovecs(fd, iov, None, flags);
      if !would_block(res) {
        self.immediate_ready = true;
        complete_raw(done, id, res, false);
        return Some(res >= 0);
      }
      self.record_not_ready(raw, Interest::WRITE);
    }
    self.park(
      id,
      ParkedOp::Write {
        raw,
        bufs: ParkedBufs::from_slices(bufs),
        offset,
        flags,
      },
      done,
    );
    None
  }

  fn submit_recv(
    &mut self,
    id: OpId,
    target: OpTarget,
    bufs: &[BufSliceMut<'_>],
    from: Option<*mut Option<NetAddr>>,
    flags: RecvFlags,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    let OpTarget::Os(raw) = target else {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    };
    let (due, had_backoff) = self.check_read_event_due(raw, true);
    if !due {
      // SAFETY: `BufSliceMut` has identical layout to `libc::iovec`.
      let iov =
        unsafe { std::slice::from_raw_parts(as_iovecs_mut(bufs), bufs.len()) };
      let res = Self::exec_recv_iovecs(
        to_raw_fd(raw),
        iov,
        from,
        flags,
        libc::MSG_DONTWAIT,
      );
      if !would_block(res) {
        if had_backoff {
          self.reset_read_backoff(raw);
        }
        self.immediate_ready = true;
        complete_raw(done, id, res, false);
        return Some(res >= 0);
      }
      self.record_not_ready(raw, Interest::READ);
    }
    self.park(
      id,
      ParkedOp::Recv {
        raw,
        bufs: ParkedBufs::from_slices_mut(bufs),
        from,
        flags,
      },
      done,
    );
    None
  }

  fn submit_send(
    &mut self,
    id: OpId,
    target: OpTarget,
    bufs: &[BufSlice<'_>],
    to: Option<NetAddr>,
    flags: SendFlags,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    let OpTarget::Os(raw) = target else {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    };
    let fd = to_raw_fd(raw);
    let can_attempt = if bufs.len() == 1 {
      true
    } else {
      let fl = syscall!(raw fcntl(fd, libc::F_GETFL));
      fl >= 0 && (fl & libc::O_NONBLOCK as isize) != 0
    };
    if can_attempt {
      // SAFETY: `BufSlice` has identical layout to `libc::iovec`.
      let iov =
        unsafe { std::slice::from_raw_parts(as_iovecs(bufs), bufs.len()) };
      let mut res =
        Self::exec_send_iovecs(fd, iov, to, flags, libc::MSG_DONTWAIT);
      if !would_block(res) {
        if bufs.len() == 1 && res > 0 && (res as usize) < bufs[0].len() {
          let fl = syscall!(raw fcntl(fd, libc::F_GETFL));
          if fl >= 0 && (fl & libc::O_NONBLOCK as isize) == 0 {
            res =
              Self::finish_blocking_send(fd, &bufs[0], res as usize, to, flags);
          }
        }
        self.immediate_ready = true;
        complete_raw(done, id, res, false);
        return Some(res >= 0);
      }
      self.record_not_ready(raw, Interest::WRITE);
    }
    self.park(
      id,
      ParkedOp::Send { raw, bufs: ParkedBufs::from_slices(bufs), to, flags },
      done,
    );
    None
  }

  fn finish_blocking_send(
    fd: RawFd,
    buf: &BufSlice<'_>,
    mut sent: usize,
    to: Option<NetAddr>,
    flags: SendFlags,
  ) -> isize {
    let os_flags = send_flags(flags);
    let addr_pair = match to.map(net_addr_to_storage).transpose() {
      Ok(pair) => pair,
      Err(err) => {
        return -(err.raw_os_error().unwrap_or(libc::EINVAL) as isize);
      }
    };
    while sent < buf.len() {
      // SAFETY: `sent < buf.len()` stays within `buf`.
      let rest = unsafe { buf.as_ptr().add(sent) };
      let rem = buf.len() - sent;
      let more = match addr_pair.as_ref() {
        None => syscall!(raw send(fd, rest.cast(), rem, os_flags)),
        Some((st, len)) => syscall!(raw sendto(
          fd,
          rest.cast(),
          rem,
          os_flags,
          std::ptr::from_ref::<Storage>(st).cast(),
          *len,
        )),
      };
      if more <= 0 {
        break;
      }
      sent += more as usize;
    }
    sent as isize
  }

  fn submit_accept(
    &mut self,
    id: OpId,
    target: OpTarget,
    peer: Option<*mut Option<NetAddr>>,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    let OpTarget::Os(raw) = target else {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    };
    let fd = to_raw_fd(raw);
    let fl = syscall!(raw fcntl(fd, libc::F_GETFL));
    if fl >= 0
      && (fl & libc::O_NONBLOCK as isize) != 0
      && !self.check_read_event_due(raw, false).0
    {
      let res = Self::exec_accept(fd, peer);
      if !would_block(res) {
        self.immediate_ready = true;
        complete_raw(done, id, res, true);
        return Some(res >= 0);
      }
      self.record_not_ready(raw, Interest::READ);
    }
    self.park(id, ParkedOp::Accept { raw, peer }, done);
    None
  }

  fn submit_accept_multi(
    &mut self,
    id: OpId,
    target: OpTarget,
    allocate_fixed: bool,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    if allocate_fixed {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    }
    let OpTarget::Os(raw) = target else {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    };
    let fd = to_raw_fd(raw);
    let fl = syscall!(raw fcntl(fd, libc::F_GETFL));
    if fl >= 0
      && (fl & libc::O_NONBLOCK as isize) == 0
      && let Err(err) = Self::set_fd_nonblocking(fd)
    {
      self.immediate_ready = true;
      complete_raw(done, id, neg_errno(&err), false);
      return Some(false);
    }
    loop {
      let res = Self::exec_accept(fd, None);
      if would_block(res) {
        self.record_not_ready(raw, Interest::READ);
        break;
      }
      if res < 0 {
        self.immediate_ready = true;
        complete_raw(done, id, res, false);
        return Some(false);
      }
      self.immediate_ready = true;
      done.push(Cqe {
        id,
        result: Ok(from_raw_fd_val(res as RawFd).0 as usize),
        flags: CqeFlags::MORE,
        aux: 0,
      });
    }
    self.park(id, ParkedOp::AcceptMulti { raw }, done);
    None
  }

  fn submit_connect(
    &mut self,
    id: OpId,
    target: OpTarget,
    addr: NetAddr,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    let OpTarget::Os(raw) = target else {
      self.immediate_ready = true;
      done.push(Cqe::err(id, Error::unsupported()));
      return Some(false);
    };
    let (storage, len) = match net_addr_to_storage(addr) {
      Ok(pair) => pair,
      Err(err) => {
        self.immediate_ready = true;
        done.push(Cqe::err(id, err));
        return Some(false);
      }
    };
    let fd = to_raw_fd(raw);
    let res = syscall!(raw connect(
      fd,
      (&raw const storage).cast(),
      len,
    ));
    if res != -(libc::EINPROGRESS as isize) {
      self.immediate_ready = true;
      complete_raw(done, id, res, false);
      return Some(res >= 0);
    }
    self.park(id, ParkedOp::Connect { raw }, done);
    None
  }

  fn serve_accept_multi(
    id: OpId,
    raw: RawHandle,
    done: &mut Completions<'_>,
  ) -> bool {
    let fd = to_raw_fd(raw);
    loop {
      let res = Self::exec_accept(fd, None);
      if would_block(res) {
        return false;
      }
      if res < 0 {
        complete_raw(done, id, res, false);
        return true;
      }
      done.push(Cqe {
        id,
        result: Ok(from_raw_fd_val(res as RawFd).0 as usize),
        flags: CqeFlags::MORE,
        aux: 0,
      });
    }
  }

  fn serve(
    registration: &mut Registration,
    interest: Interest,
    bytes: Option<usize>,
    parked: &mut [Option<ParkedOp>],
    parked_count: &mut usize,
    done: &mut Completions<'_>,
  ) {
    let Registration { readers, writers, unreported, .. } = registration;
    let queue = if interest.is_writable() { writers } else { readers };
    let mut left = bytes.filter(|_| interest.is_readable());

    for _ in 0..queue.len() {
      let Some(&id) = queue.front() else {
        break;
      };
      let Some(slot) = parked.get_mut(id.0 as usize) else {
        queue.pop_front();
        continue;
      };
      let Some(op) = slot.as_mut() else {
        queue.pop_front();
        continue;
      };
      if let ParkedOp::AcceptMulti { raw } = op {
        if !Self::serve_accept_multi(id, *raw, done) {
          *unreported = unreported.without(interest);
          return;
        }
        queue.pop_front();
        *slot = None;
        *parked_count -= 1;
        continue;
      }

      let res = Self::exec_parked(op);
      if would_block(res) {
        *unreported = unreported.without(interest);
        return;
      }
      left = match (left, op.consumed(res)) {
        (Some(rem), Some(read)) => Some(rem.saturating_sub(read)),
        _ => None,
      };
      let is_accept = matches!(op, ParkedOp::Accept { .. });
      queue.pop_front();
      *slot = None;
      *parked_count -= 1;
      complete_raw(done, id, res, is_accept);
    }

    if left != Some(0) {
      *unreported |= interest;
    }
  }

  fn wait_event(
    &mut self,
    event: PoppedEvent,
    nonblocking: bool,
    done: &mut Completions<'_>,
  ) {
    let PoppedEvent { key, ready, refused, bytes } = event;
    let Some(fd) = key_fd(key) else {
      return;
    };
    let Some(registration) = self.registrations.get_mut(&fd) else {
      return;
    };
    if registration.key != key {
      return;
    }
    if let Some(errno) = refused {
      self.wait_refused(fd, errno, done);
      return;
    }
    let readers = ready.is_readable()
      || (registration.writers.is_empty() && !registration.readers.is_empty());
    let writers = ready.is_writable()
      || (registration.readers.is_empty() && !registration.writers.is_empty());
    let bytes = bytes.filter(|_| ready.is_readable());
    if readers {
      let had_readers = !registration.readers.is_empty();
      Self::serve(
        registration,
        Interest::READ,
        bytes,
        &mut self.parked,
        &mut self.parked_count,
        done,
      );
      if nonblocking && had_readers && registration.readers.is_empty() {
        if registration.read_skip > 0 {
          registration.read_skip -= 1;
        } else {
          registration.speculate |= Interest::READ;
        }
      }
    }
    if writers {
      Self::serve(
        registration,
        Interest::WRITE,
        None,
        &mut self.parked,
        &mut self.parked_count,
        done,
      );
    }
  }

  fn wait_refused(
    &mut self,
    fd: RawFd,
    errno: i32,
    done: &mut Completions<'_>,
  ) {
    let Some(registration) = self.registrations.remove(&fd) else {
      return;
    };
    if let Some(sys) = self.sys.as_ref() {
      let _ = sys.delete(fd);
    }
    for id in registration.readers.into_iter().chain(registration.writers) {
      if let Some(mut op) = self.take_parked(id) {
        let is_accept =
          matches!(op, ParkedOp::Accept { .. } | ParkedOp::AcceptMulti { .. });
        let mut res = Self::exec_parked(&mut op);
        if would_block(res) {
          res = -(errno as isize);
        }
        complete_raw(done, id, res, is_accept);
      }
    }
  }
}

impl IoBackend for Poller {
  fn init(&mut self, cap: usize, _alloc: AllocHandle) -> Result<()> {
    self.sys = Some(sys::OsPoller::new().map_err(from_io_error)?);
    self.events = Events::with_capacity(cap.clamp(16, 4096));
    self.parked.clear();
    self.parked.resize_with(cap, || None);
    self.parked_count = 0;
    self.registrations.clear();
    self.immediate_ready = false;
    Ok(())
  }

  #[inline]
  fn now(&self) -> Instant {
    monotonic_now()
  }

  #[inline]
  fn raw_close(&self) -> RawCloseFn {
    os_raw_close()
  }

  #[inline]
  fn capabilities(&self) -> Caps {
    Caps { flags: CapFlags::ACCEPT_MULTI, ..Caps::NONE }
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let mut abort_soft_chain = false;
    for sub in batch {
      if abort_soft_chain {
        self.immediate_ready = true;
        done.push(Cqe::err(sub.id, from_os_code(libc::ECANCELED)));
        if sub.link == Link::None {
          abort_soft_chain = false;
        }
        continue;
      }
      let outcome = self.submit_one(sub, done);
      let _ = self.get_parked_mut(sub.id);
      if sub.link == Link::Soft && outcome == Some(false) {
        abort_soft_chain = true;
      }
    }
    Ok(())
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let had_immediate = mem::replace(&mut self.immediate_ready, false);
    if had_immediate && self.parked_count == 0 {
      return Ok(());
    }
    let nonblocking = timeout == Some(Duration::ZERO);
    let Some(sys) = self.sys.as_ref() else {
      panic!("Poller::init must be called before wait");
    };
    look_then_sleep(sys, &mut self.events, &mut self.spin, timeout)
      .map_err(from_io_error)?;
    for _ in 0..self.events.len() {
      if let Some(ev) = self.events.pop_event() {
        self.wait_event(ev, nonblocking, done);
      }
    }
    assert!(self.events.is_empty());
    Ok(())
  }

  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
    let Some(op) = self.take_parked(id) else {
      return;
    };
    let (raw, interest) = op.waits_on();
    if let Some(reg) = self.registrations.get_mut(&to_raw_fd(raw)) {
      reg.queue(interest).retain(|waiting| *waiting != id);
    }
    self.immediate_ready = true;
    done.push(Cqe::err(id, from_os_code(libc::ECANCELED)));
  }
}
