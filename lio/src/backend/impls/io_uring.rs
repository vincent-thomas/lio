#![allow(clippy::undocumented_unsafe_blocks)]

//! `lio`-provided [`IoBackend`] impl for `io_uring`.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::io;
use std::mem;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use crate::alloc::{
  AllocHandle, Arena, try_vec_resize_with, try_vec_with_capacity_in,
};
use lio_uring::{
  BufRingEntry, Completion as UringCompletion, Entry, Errno, KernelTimespec,
  LioUring, SqeFlags,
  operation::{
    Accept, AcceptMulti, AsyncCancel, Bind, Close, Connect, Fsync, FsyncFlags,
    Ftruncate, LinkAt, LinkTimeout, Listen, MkDirAt, Nop, OpenAt, Read, Readv,
    Recv, RecvMsg, RecvMulti, RenameAt, Send, SendMsg, SendZc, Shutdown,
    Socket, Statx, SymlinkAt, UnlinkAt, Write, Writev,
  },
};

use crate::backend::{
  Attempted, BufRingBackend, ChainBackend, ChainEdge, ChainStepDesc,
  DirectFdBackend, Done, IoBackend, LinkFlag, MultishotBackend, Offered, OpKey,
  PendingOp, PerOp, ProvidedBuf, ProvidedSlab, Queued, Started,
  impls::{
    iovec::{NativeIovecs, fill_iovecs},
    unix_ops,
    unix_stat::{file_type_from_dirent_dtype, file_type_from_mode},
  },
  op::{
    DirEntryRef, FileStat, FileTime, FixedSlot, LinkKind, Op, OpFd, OpTag,
    ReadDirResult, RecvFlags, StatTarget, UnlinkKind, is_valid_file_offset,
    is_valid_file_time,
  },
};

const STATX_ATIME: u32 = 0x0000_0020;
const STATX_MTIME: u32 = 0x0000_0040;
const STATX_CTIME: u32 = 0x0000_0080;
const STATX_INO: u32 = 0x0000_0100;
const STATX_BASIC_STATS: u32 = 0x0000_07ff;
/// `user_data` of cancellation requests. Their completions are not
/// operations, and no operation's key is this value: its slot would be
/// `u32::MAX - 1`.
const CANCEL_USER_DATA: u64 = u64::MAX - 1;
const DIRECT_CLOSE_SLOT_SENTINEL: u32 = u32::MAX - 2;
const _: () = assert!((CANCEL_USER_DATA as u32) != DIRECT_CLOSE_SLOT_SENTINEL);

#[inline]
const fn direct_close_user_data(slot: u32) -> u64 {
  ((slot as u64) << 32) | (DIRECT_CLOSE_SLOT_SENTINEL as u64)
}

#[inline]
const fn decode_direct_close_user_data(user_data: u64) -> Option<u32> {
  if (user_data as u32) == DIRECT_CLOSE_SLOT_SENTINEL {
    Some((user_data >> 32) as u32)
  } else {
    None
  }
}

#[inline]
fn assert_op_user_data(key: OpKey) {
  let raw = key.as_u64();
  assert_ne!(raw, CANCEL_USER_DATA);
  assert!(decode_direct_close_user_data(raw).is_none());
}
/// How long dropping the backend waits for cancelled operations to finish.
/// Requests parked on readiness (accept, socket reads) are cancelled at
/// once; this only bounds I/O a kernel worker is still busy with.
const DRAIN_GRACE: Duration = Duration::from_millis(500);
const LINUX_DIRENT64_NAME_OFFSET: usize = 19;
type CurrentDirent<'a> = (u64, u8, usize, &'a [u8]);

#[cfg(test)]
mod deferred_tests;
#[cfg(test)]
mod single_socket_tests;
#[cfg(test)]
mod try_tests;

/// Owned resources an in-flight ring request must keep alive until completion.
#[derive(Debug)]
enum PendingKeep {
  /// No owned resources (e.g. `Socket`, `Nop`).
  None,
  /// A linked timeout (`IORING_OP_LINK_TIMEOUT`), whose `-ETIME` expiry is
  /// normalized to `0` (`Ok(())`).
  LinkTimeout,
  /// An explicit `CloseDirect` request (never cancelled so slots do not leak).
  CloseDirect,
  /// Keeps a file or socket descriptor open until the kernel reports completion.
  Resource {
    _resource: crate::api::resource::Resource,
  },
  AcceptMulti {
    _resource: Option<crate::api::resource::Resource>,
  },
  RecvMulti {
    _resource: Option<crate::api::resource::Resource>,
  },
  /// Keeps the directory descriptor and path buffer alive for `OpenAt`.
  OpenAt {
    _dir_fd: crate::api::resource::Resource,
    _path: std::ffi::CString,
    direct: bool,
    sync_direct: bool,
  },
  /// Keeps directory descriptor and path buffer alive for `UnlinkAt`/`MkdirAt`.
  Path {
    _dir_fd: crate::api::resource::Resource,
    _path: std::ffi::CString,
  },
  /// Keeps descriptors and path buffers alive for `RenameAt`.
  Rename {
    _old_dir: crate::api::resource::Resource,
    _old_path: std::ffi::CString,
    _new_dir: crate::api::resource::Resource,
    _new_path: std::ffi::CString,
  },
  /// Keeps target resources alive for ring-submitted `Statx`.
  Stat {
    _target: StatTarget,
  },
}

impl PendingKeep {
  fn take(op: &mut Op, direct: bool, sync_direct: bool) -> Self {
    match mem::replace(op, Op::Nop) {
      Op::Read { fd, .. }
      | Op::Write { fd, .. }
      | Op::Recv { fd, .. }
      | Op::Send { fd, .. }
      | Op::Accept { fd, .. }
      | Op::Connect { fd, .. }
      | Op::Bind { fd, .. }
      | Op::Listen { fd, .. }
      | Op::Shutdown { fd, .. }
      | Op::Fsync { fd, .. }
      | Op::Ftruncate { fd, .. } => match fd {
        OpFd::Os(resource) => Self::Resource { _resource: resource },
        OpFd::Direct(_) => Self::None,
      },
      Op::OpenAt { dir_fd, path, .. } => {
        Self::OpenAt { _dir_fd: dir_fd, _path: path, direct, sync_direct }
      }
      Op::UnlinkAt { dir_fd, path, .. } | Op::MkdirAt { dir_fd, path, .. } => {
        Self::Path { _dir_fd: dir_fd, _path: path }
      }
      Op::RenameAt { old_dir_fd, old_path, new_dir_fd, new_path } => {
        Self::Rename {
          _old_dir: old_dir_fd,
          _old_path: old_path,
          _new_dir: new_dir_fd,
          _new_path: new_path,
        }
      }
      Op::LinkAt {
        source_dir_fd, source_path, new_dir_fd, new_path, ..
      } => Self::Rename {
        _old_dir: source_dir_fd,
        _old_path: source_path,
        _new_dir: new_dir_fd,
        _new_path: new_path,
      },
      Op::Stat { target, .. } => Self::Stat { _target: target },
      Op::Nop | Op::Socket { .. } => Self::None,
      other => {
        unreachable!("unexpected op reached io_uring pending table: {other:?}")
      }
    }
  }
}

#[derive(Debug)]
struct InFlightOp {
  keep: PendingKeep,
  lowered: LoweredState,
}

#[derive(Debug)]
struct NativeMsgState {
  iovecs: NativeIovecs,
  iov_count: usize,
  addr: Option<(libc::sockaddr_storage, libc::socklen_t)>,
  from_out: Option<std::ptr::NonNull<crate::backend::op::SocketAddrBuf>>,
  hdr: libc::msghdr,
}

impl NativeMsgState {
  fn from_recv(msg: &crate::backend::op::MsgRecv) -> Option<Self> {
    // SAFETY: `MsgRecv` points at `buf_count` live `MsgBufMut` entries for
    // the duration of lowering.
    let iovecs = unsafe { fill_iovecs(msg.bufs, msg.buf_count.get()) }?;
    let mut state = Self {
      iovecs,
      iov_count: msg.buf_count.get(),
      addr: None,
      from_out: msg.from,
      // SAFETY: `libc::msghdr` is a plain C struct and zero is a valid
      // sentinel initialization before we fill its pointer fields.
      hdr: unsafe { mem::zeroed() },
    };

    if msg.from.is_some() {
      state.addr = Some((
        // SAFETY: zeroed `sockaddr_storage` is valid scratch storage before a
        // socket syscall writes an address into it.
        unsafe { mem::zeroed::<libc::sockaddr_storage>() },
        mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
      ));
    }

    Some(state)
  }

  fn from_send(msg: &crate::backend::op::MsgSend) -> Option<Self> {
    // SAFETY: `MsgSend` points at `buf_count` live `MsgBuf` entries for the
    // duration of lowering.
    let iovecs = unsafe { fill_iovecs(msg.bufs, msg.buf_count.get()) }?;
    Some(Self {
      iovecs,
      iov_count: msg.buf_count.get(),
      addr: msg.to.map(crate::backend::impls::sockaddr::socket_addr_to_storage),
      from_out: None,
      // SAFETY: `libc::msghdr` is a plain C struct and zero is a valid
      // sentinel initialization before we fill its pointer fields.
      hdr: unsafe { mem::zeroed() },
    })
  }

  fn refresh_pointers(&mut self) {
    self.hdr.msg_iov = self.iovecs.as_mut_ptr();
    self.hdr.msg_iovlen = self.iov_count as _;

    if let Some((storage, len)) = self.addr.as_mut() {
      self.hdr.msg_name = (storage as *mut libc::sockaddr_storage).cast();
      self.hdr.msg_namelen = *len;
    } else {
      self.hdr.msg_name = std::ptr::null_mut();
      self.hdr.msg_namelen = 0;
    }
  }
}

#[derive(Debug)]
struct NativeRwState {
  iovecs: NativeIovecs,
}

#[derive(Debug)]
struct ReadDirState {
  buf: Vec<u8>,
  filled: usize,
  cursor: usize,
  eof: bool,
}

impl ReadDirState {
  fn with_capacity(cap: usize) -> Self {
    Self { buf: vec![0; cap], filled: 0, cursor: 0, eof: false }
  }

  fn ensure_capacity(&mut self, cap: usize) {
    if self.buf.len() != cap {
      self.buf.resize(cap, 0);
      self.filled = 0;
      self.cursor = 0;
    }
  }
}

impl NativeRwState {
  fn from_raws<B: crate::backend::op::ByteSpan>(
    iovecs: std::ptr::NonNull<B>,
    iov_count: usize,
  ) -> Option<Self> {
    // SAFETY: the op's descriptor array stays live through lowering.
    let iovecs = unsafe { fill_iovecs(iovecs, iov_count) }?;
    Some(Self { iovecs })
  }
}

#[derive(Debug)]
enum NativeSocketKind {
  Accept {
    out: std::ptr::NonNull<crate::backend::op::SocketAddrBuf>,
  },
  /// Address input for `bind`/`connect`; nothing to write back.
  Addr,
}

#[derive(Debug)]
struct NativeSocketState {
  storage: libc::sockaddr_storage,
  len: libc::socklen_t,
  kind: NativeSocketKind,
}

/// What `statx` reported, as a [`FileStat`](crate::backend::op::FileStat).
#[allow(
  clippy::unnecessary_cast,
  reason = "dev_t from libc::makedev is u64 on 64-bit Linux and may differ on other ABIs"
)]
fn file_stat_from_statx(
  statx: &lio_uring::statx,
) -> crate::backend::op::FileStat {
  let mask = statx.stx_mask;
  crate::backend::op::FileStat {
    file_type: file_type_from_mode(statx.stx_mode as u32),
    size: statx.stx_size,
    permissions: (statx.stx_mode as u32) & 0o7777,
    mode: statx.stx_mode as u32,
    nlink: statx.stx_nlink as u64,
    uid: statx.stx_uid,
    gid: statx.stx_gid,
    dev: Some(libc::makedev(statx.stx_dev_major, statx.stx_dev_minor) as u64),
    ino: (mask & STATX_INO != 0).then_some(statx.stx_ino),
    accessed: (mask & STATX_ATIME != 0)
      .then(|| FileTime::new(statx.stx_atime.tv_sec, statx.stx_atime.tv_nsec))
      .flatten(),
    modified: (mask & STATX_MTIME != 0)
      .then(|| FileTime::new(statx.stx_mtime.tv_sec, statx.stx_mtime.tv_nsec))
      .flatten(),
    changed: (mask & STATX_CTIME != 0)
      .then(|| FileTime::new(statx.stx_ctime.tv_sec, statx.stx_ctime.tv_nsec))
      .flatten(),
  }
}

impl NativeSocketState {
  fn from_accept(
    out: std::ptr::NonNull<crate::backend::op::SocketAddrBuf>,
  ) -> Self {
    Self {
      // SAFETY: zeroed `sockaddr_storage` is valid scratch storage before
      // `accept` writes the peer address into it.
      storage: unsafe { mem::zeroed() },
      len: mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
      kind: NativeSocketKind::Accept { out },
    }
  }

  fn from_addr(addr: &crate::backend::op::SocketAddrBuf) -> io::Result<Self> {
    let (storage, len) =
      crate::backend::impls::sockaddr::socket_addr_buf_to_storage(addr)?;
    Ok(Self { storage, len, kind: NativeSocketKind::Addr })
  }
}

#[derive(Debug)]
struct NativeStatxState {
  statx: lio_uring::statx,
  out: NonNull<FileStat>,
}

#[derive(Debug, Clone, Copy)]
enum LoweredState {
  Plain,
  SingleRw {
    ptr: *mut u8,
    len: u32,
  },
  SingleMsg {
    ptr: NonNull<u8>,
    len: u32,
  },
  Rw(NonNull<NativeRwState>),
  Msg(NonNull<NativeMsgState>),
  Socket(NonNull<NativeSocketState>),
  /// Performed on this thread: see `stat_here`.
  Stat,
  /// Ring-submitted `IORING_OP_STATX` (for fixed fds or linked chains).
  Statx(NonNull<NativeStatxState>),
  /// Ring-submitted `IORING_OP_LINK_TIMEOUT` timespec in the step arena.
  LinkTimeout(NonNull<KernelTimespec>),
  /// Read in place: a `CString` keeps its bytes where they are when it
  /// moves, and the operation that holds it is kept until the kernel
  /// reports the request.
  Path,
}

impl LoweredState {
  fn lower_rw_in<B: crate::backend::op::ByteSpan>(
    iovecs: NonNull<B>,
    iov_count: usize,
    arena: &mut Arena,
    single_rw: bool,
  ) -> io::Result<Self> {
    if single_rw && iov_count == 1 {
      // SAFETY: validated single buffer descriptor stays live until completion.
      let buf = unsafe { iovecs.as_ref() };
      if buf.bytes_len() <= u32::MAX as usize {
        return Ok(Self::SingleRw {
          ptr: buf.bytes_ptr(),
          len: buf.bytes_len() as u32,
        });
      }
    }
    let state = NativeRwState::from_raws(iovecs, iov_count)
      .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    Ok(Self::Rw(NonNull::from(arena.alloc(state))))
  }

  fn lower_in(
    op: &Op,
    inline_stat: bool,
    arena: &mut Arena,
    single_socket: bool,
    single_rw: bool,
  ) -> io::Result<Self> {
    Ok(match op {
      Op::Read { iovecs, iov_count, .. } => {
        Self::lower_rw_in(*iovecs, *iov_count, arena, single_rw)?
      }
      Op::Write { iovecs, iov_count, .. } => {
        Self::lower_rw_in(*iovecs, *iov_count, arena, single_rw)?
      }
      Op::Recv { msg, .. } => {
        // SAFETY: validated message descriptors remain live until completion.
        if single_socket
          && msg.buf_count.get() == 1
          && msg.from.is_none()
          && unsafe { msg.bufs.as_ref() }.len <= u32::MAX as usize
        {
          let buf = unsafe { msg.bufs.as_ref() };
          return Ok(Self::SingleMsg { ptr: buf.ptr, len: buf.len as u32 });
        }
        let state = NativeMsgState::from_recv(msg)
          .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        Self::Msg(NonNull::from(arena.alloc(state)))
      }
      Op::Send { msg, .. } => {
        // SAFETY: validated message descriptors remain live until completion.
        if single_socket
          && msg.buf_count.get() == 1
          && msg.to.is_none()
          && unsafe { msg.bufs.as_ref() }.len <= u32::MAX as usize
        {
          let buf = unsafe { msg.bufs.as_ref() };
          return Ok(Self::SingleMsg { ptr: buf.ptr, len: buf.len as u32 });
        }
        let state = NativeMsgState::from_send(msg)
          .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        Self::Msg(NonNull::from(arena.alloc(state)))
      }
      Op::Accept { addr, .. } => Self::Socket(NonNull::from(
        arena.alloc(NativeSocketState::from_accept(*addr)),
      )),
      Op::Connect { addr, .. } | Op::Bind { addr, .. } => Self::Socket(
        NonNull::from(arena.alloc(NativeSocketState::from_addr(addr)?)),
      ),
      Op::Stat { out, .. } => {
        if inline_stat {
          Self::Stat
        } else {
          // SAFETY: zeroed `statx` is valid scratch storage before kernel writes it.
          let state =
            NativeStatxState { statx: unsafe { mem::zeroed() }, out: *out };
          Self::Statx(NonNull::from(arena.alloc(state)))
        }
      }
      Op::OpenAt { .. }
      | Op::UnlinkAt { .. }
      | Op::MkdirAt { .. }
      | Op::RenameAt { .. }
      | Op::LinkAt { .. } => Self::Path,
      _ => Self::Plain,
    })
  }

  fn create_entry(self, op: &Op, edge: ChainEdge) -> Entry {
    match self {
      Self::Plain => IoUring::create_plain_entry(op, edge.target_slot),
      Self::SingleRw { ptr, len } => match op {
        Op::Read { fd, offset, .. } => Read::new(IoUring::sqe_fd(fd), ptr, len)
          .offset(IoUring::io_offset(*offset))
          .build(),
        Op::Write { fd, offset, flags, .. } => {
          Write::new(IoUring::sqe_fd(fd), ptr.cast_const(), len)
            .offset(IoUring::io_offset(*offset))
            .rw_flags(crate::backend::native::write_flags(*flags))
            .build()
        }
        _ => unreachable!("single rw requires read/write op"),
      },
      Self::SingleMsg { ptr, len } => match op {
        Op::Recv { fd, flags, .. } => {
          Recv::new(IoUring::sqe_fd(fd), ptr.as_ptr(), len)
            .flags(crate::backend::native::recv_flags(*flags))
            .build()
        }
        Op::Send { fd, flags, .. } => {
          Send::new(IoUring::sqe_fd(fd), ptr.as_ptr(), len)
            .flags(IoUring::send_sqe_flags(*flags, edge.link))
            .build()
        }
        _ => unreachable!("single message requires send/recv op"),
      },
      Self::Rw(state) => {
        // SAFETY: `state` points into the bump arena backing this lowered op
        // and remains valid until submission finishes.
        IoUring::create_rw_entry(op, unsafe { state.as_ref() })
      }
      Self::Msg(state) => {
        // SAFETY: `state` points into the bump arena backing this lowered op
        // and remains valid until submission finishes.
        IoUring::create_msg_entry(op, edge.link, unsafe { state.as_ref() })
      }
      Self::Socket(state) => {
        // SAFETY: `state` points into the bump arena backing this lowered op
        // and remains valid until submission finishes.
        IoUring::create_socket_entry(op, edge.target_slot, unsafe {
          state.as_ref()
        })
      }
      Self::Stat => {
        unreachable!(
          "a plain stat is performed on this thread, not on the ring"
        )
      }
      Self::Statx(mut state) => {
        let Op::Stat { target, .. } = op else {
          unreachable!("statx requires stat op");
        };
        let (dir_fd, path, flags) = match target {
          StatTarget::Path { dir_fd, path, follow_symlinks } => {
            let flags =
              if *follow_symlinks { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
            (dir_fd.as_raw_fd(), path.as_ptr(), flags)
          }
          StatTarget::Fd { fd } => {
            (fd.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH)
          }
        };
        // SAFETY: `state` lives in the step arena until the op completes.
        let statx_ptr = unsafe { &raw mut state.as_mut().statx };
        Statx::new(dir_fd, path, statx_ptr)
          .flags(flags)
          .mask(STATX_BASIC_STATS)
          .build()
      }
      Self::LinkTimeout(ts) => LinkTimeout::new(ts.as_ptr()).build(),
      Self::Path => IoUring::create_path_entry(op, edge.target_slot),
    }
  }

  fn finalize(self, result: i32) {
    if result < 0 {
      return;
    }
    match self {
      Self::Statx(state) => {
        // SAFETY: `state` points to the completed `statx` buffer in the arena,
        // and `state.out` is caller-provided writable storage.
        let state = unsafe { state.as_ref() };
        unsafe { *state.out.as_ptr() = file_stat_from_statx(&state.statx) };
      }
      Self::Socket(state) => {
        // SAFETY: `state` points to the still-live lowered socket state for
        // this completion.
        let state = unsafe { state.as_ref() };
        let NativeSocketKind::Accept { out } = state.kind else {
          return;
        };
        if let Ok(addr) =
          crate::backend::impls::sockaddr::socket_addr_buf_from_storage(
            &state.storage,
            state.len,
          )
        {
          // SAFETY: `out` is caller-provided writable output storage that
          // remains valid until completion processing.
          unsafe {
            *out.as_ptr() = addr;
          }
        }
      }
      Self::Msg(state) => {
        let state = unsafe { state.as_ref() };
        if let (Some(out), Some((storage, len))) =
          (state.from_out, state.addr.as_ref())
          && let Ok(addr) =
            crate::backend::impls::sockaddr::socket_addr_buf_from_storage(
              storage, *len,
            )
        {
          unsafe {
            *out.as_ptr() = addr;
          }
        }
      }
      _ => {}
    }
  }

  fn prepare(self) {
    if let Self::Msg(mut state) = self {
      // SAFETY: `state` points into the bump arena backing this lowered op and
      // is uniquely borrowed during preparation.
      unsafe { state.as_mut() }.refresh_pointers();
    }
  }
}

/// Ring-local registered fixed-file table partitioned into:
/// - `[0 .. alloc_count)`: kernel-managed `IORING_FILE_INDEX_ALLOC` range
///   (`AcceptMulti`).
/// - `[alloc_count .. total)`: caller-managed pool (`DirectResource`,
///   `cx.chain()`).
///
/// Keeping the kernel-allocated range at the bottom prevents Linux's
/// `io_file_bitmap_set` `alloc_hint = slot + 1` update (on explicit installs
/// in `[alloc_count .. total)`) from colliding with caller-managed slots:
/// `alloc_hint >= file_alloc_end` wraps cleanly back to `0`.
struct FixedFiles {
  enabled: bool,
  alloc_range_enabled: bool,
  alloc_count: u32,
  total: u32,
  free_slots: Vec<u32, AllocHandle>,
  pending_closes: Vec<u32, AllocHandle>,
}

impl Default for FixedFiles {
  fn default() -> Self {
    Self {
      enabled: false,
      alloc_range_enabled: false,
      alloc_count: 0,
      total: 0,
      free_slots: Vec::new_in(AllocHandle::global()),
      pending_closes: Vec::new_in(AllocHandle::global()),
    }
  }
}

impl FixedFiles {
  fn init(
    &mut self,
    ring: &mut LioUring,
    cap: usize,
    fixed_files_cap: Option<usize>,
    alloc: &AllocHandle,
  ) {
    self.enabled = false;
    self.alloc_range_enabled = false;
    self.alloc_count = 0;
    self.total = 0;
    self.free_slots = Vec::new_in(alloc.clone());
    self.pending_closes = Vec::new_in(alloc.clone());

    let half = match fixed_files_cap {
      Some(0) => return,
      Some(total) => (total / 2).max(1),
      None => cap.clamp(256, 16_384),
    };
    let total = half * 2;
    let mut empty = Vec::new_in(alloc.clone());
    if try_vec_resize_with(&mut empty, total, || Ok(-1i32)).is_err() {
      return;
    }
    let Ok(mut free_slots) = try_vec_with_capacity_in(half, alloc.clone())
    else {
      return;
    };
    let Ok(pending_closes) = try_vec_with_capacity_in(total, alloc.clone())
    else {
      return;
    };
    if ring.register_files(&empty).is_ok() {
      self.enabled = true;
      self.alloc_count = half as u32;
      self.total = total as u32;
      free_slots.extend((self.alloc_count..self.total).rev());
      self.free_slots = free_slots;
      self.pending_closes = pending_closes;
      self.alloc_range_enabled =
        ring.register_file_alloc_range(0, self.alloc_count).is_ok();
    }
  }

  #[inline]
  fn alloc(&mut self) -> Option<u32> {
    self.free_slots.pop()
  }

  #[inline]
  fn release(&mut self, slot: u32) {
    if self.enabled {
      assert!(slot < self.total);
      if slot >= self.alloc_count {
        self.free_slots.push(slot);
      }
    }
  }

  fn push_close(
    &self,
    ring: &mut LioUring,
    needs_submit: &mut bool,
    slot: u32,
  ) -> bool {
    assert!(self.enabled);
    assert!(slot < self.total);
    if ring.sq_space_left() == 0 {
      if ring.submit().is_err() {
        return false;
      }
      *needs_submit = false;
    }
    let entry = Close::new(0).file_index(Some(slot)).build();
    let user_data = direct_close_user_data(slot);
    // SAFETY: a direct close references no user memory.
    if unsafe { ring.push(entry, user_data) }.is_ok() {
      *needs_submit = true;
      true
    } else {
      false
    }
  }

  fn flush_closes(&mut self, ring: &mut LioUring, needs_submit: &mut bool) {
    if !self.enabled || self.pending_closes.is_empty() {
      return;
    }
    let limit = self.pending_closes.len();
    for _ in 0..limit {
      let Some(slot) = self.pending_closes.pop() else {
        break;
      };
      if !self.push_close(ring, needs_submit, slot) {
        self.pending_closes.push(slot);
        break;
      }
    }
  }

  fn schedule_close(
    &mut self,
    ring: &mut LioUring,
    needs_submit: &mut bool,
    slot: u32,
  ) {
    if !self.enabled {
      return;
    }
    assert!(slot < self.total);
    self.flush_closes(ring, needs_submit);
    if !self.pending_closes.is_empty()
      || !self.push_close(ring, needs_submit, slot)
    {
      assert!(self.pending_closes.len() < self.total as usize);
      self.pending_closes.push(slot);
    }
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoUringConfig {
  pub deferred_completions: bool,
  pub inline_blocking_ops: bool,
  pub speculative_nowait: bool,
  pub fixed_files_cap: Option<usize>,
}

impl Default for IoUringConfig {
  fn default() -> Self {
    Self::new()
  }
}

impl IoUringConfig {
  pub const fn new() -> Self {
    Self {
      deferred_completions: false,
      inline_blocking_ops: false,
      speculative_nowait: true,
      fixed_files_cap: None,
    }
  }

  pub const fn throughput() -> Self {
    Self {
      deferred_completions: true,
      inline_blocking_ops: true,
      speculative_nowait: true,
      fixed_files_cap: None,
    }
  }

  pub const fn deferred_completions(mut self, enabled: bool) -> Self {
    self.deferred_completions = enabled;
    self
  }

  pub const fn inline_blocking_ops(mut self, enabled: bool) -> Self {
    self.inline_blocking_ops = enabled;
    self
  }

  pub const fn speculative_nowait(mut self, enabled: bool) -> Self {
    self.speculative_nowait = enabled;
    self
  }

  pub const fn fixed_files_cap(mut self, cap: Option<usize>) -> Self {
    self.fixed_files_cap = cap;
    self
  }
}

const PROVIDED_BUF_GROUP: u16 = 0;
const PROVIDED_BUF_SIZE: usize = crate::buf::RECV_BUF_SIZE;
const PROVIDED_BUF_MIN_ENTRIES: usize = 16;
const PROVIDED_BUF_MAX_ENTRIES: usize = 256;

#[derive(Clone, Copy)]
struct ReapEvent {
  user_data: u64,
  result: i32,
  has_more: bool,
  buf_id: Option<u16>,
}

impl From<UringCompletion> for ReapEvent {
  #[inline]
  fn from(c: UringCompletion) -> Self {
    Self {
      user_data: c.user_data(),
      result: c.result(),
      has_more: c.has_more(),
      buf_id: c.buffer_id(),
    }
  }
}

struct ProvidedBufs {
  enabled: bool,
  bgid: u16,
  entries: u32,
  buf_size: usize,
  tail: u16,
  ring_ptr: *mut BufRingEntry,
  ring_layout: Option<Layout>,
  slab: Option<ProvidedSlab>,
  in_ring: Vec<bool, AllocHandle>,
  checked_out: Vec<bool, AllocHandle>,
}

impl Default for ProvidedBufs {
  fn default() -> Self {
    Self {
      enabled: false,
      bgid: PROVIDED_BUF_GROUP,
      entries: 0,
      buf_size: 0,
      tail: 0,
      ring_ptr: std::ptr::null_mut(),
      ring_layout: None,
      slab: None,
      in_ring: Vec::new_in(AllocHandle::global()),
      checked_out: Vec::new_in(AllocHandle::global()),
    }
  }
}

impl ProvidedBufs {
  fn page_size() -> usize {
    // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let size = usize::try_from(raw).unwrap_or(4096);
    if size >= 4096 && size.is_power_of_two() { size } else { 4096 }
  }

  fn populate_ring(
    ring_ptr: *mut BufRingEntry,
    slab: &ProvidedSlab,
    entries: usize,
  ) -> u16 {
    let base = slab.as_ptr() as usize as u64;
    let mask = (entries - 1) as u16;
    for i in 0..entries {
      let bid = i as u16;
      let addr = base + (i * PROVIDED_BUF_SIZE) as u64;
      let slot = (bid & mask) as usize;
      // SAFETY: `ring_ptr` has `entries` slots and tail has not been published yet.
      unsafe {
        BufRingEntry::write_slot(
          ring_ptr,
          slot,
          addr,
          PROVIDED_BUF_SIZE as u32,
          bid,
        );
      }
    }
    let tail = entries as u16;
    // SAFETY: `ring_ptr` is initialized and page-aligned.
    unsafe { BufRingEntry::store_tail(ring_ptr, tail) };
    tail
  }

  fn init(&mut self, ring: &mut LioUring, cap: usize, alloc: &AllocHandle) {
    if self.enabled {
      self.unregister(ring);
    }
    // IORING_RECV_MULTISHOT shares IORING_OP_RECV (5.6) and landed in Linux 6.0
    // alongside IORING_OP_SEND_ZC; probe both so 5.19 falls back cleanly.
    if !ring.supports_opcodes(&[RecvMulti::CODE, SendZc::CODE]) {
      return;
    }
    let entries = cap
      .clamp(PROVIDED_BUF_MIN_ENTRIES, PROVIDED_BUF_MAX_ENTRIES)
      .next_power_of_two();
    assert!(entries.is_power_of_two());
    assert!(entries <= u16::MAX as usize);

    let page_size = Self::page_size();
    let ring_bytes = (entries * mem::size_of::<BufRingEntry>())
      .max(page_size)
      .next_multiple_of(page_size);
    let Ok(layout) = Layout::from_size_align(ring_bytes, page_size) else {
      return;
    };
    // SAFETY: `ring_bytes >= page_size > 0` and `page_size` is a power of two.
    let raw = unsafe { alloc_zeroed(layout) };
    let Some(ring_nonnull) = NonNull::new(raw) else {
      return;
    };
    let ring_ptr = ring_nonnull.as_ptr().cast::<BufRingEntry>();
    let bgid = PROVIDED_BUF_GROUP;
    // SAFETY: `ring_ptr` is page-aligned for `entries` entries and kept alive until unregister.
    if unsafe {
      ring.register_buf_ring(ring_ptr as usize as u64, entries as u32, bgid)
    }
    .is_err()
    {
      // SAFETY: `raw` was allocated with `layout` above and registration failed.
      unsafe { dealloc(raw, layout) };
      return;
    }

    let slab =
      ProvidedSlab::new_zeroed_in(entries * PROVIDED_BUF_SIZE, alloc.clone());
    let tail = Self::populate_ring(ring_ptr, &slab, entries);
    let mut in_ring = Vec::with_capacity_in(entries, alloc.clone());
    in_ring.resize(entries, true);
    let mut checked_out = Vec::with_capacity_in(entries, alloc.clone());
    checked_out.resize(entries, false);

    self.enabled = true;
    self.bgid = bgid;
    self.entries = entries as u32;
    self.buf_size = PROVIDED_BUF_SIZE;
    self.tail = tail;
    self.ring_ptr = ring_ptr;
    self.ring_layout = Some(layout);
    self.slab = Some(slab);
    self.in_ring = in_ring;
    self.checked_out = checked_out;
  }

  fn unregister(&mut self, ring: &mut LioUring) {
    if !self.enabled {
      return;
    }
    let _ = ring.unregister_buf_ring(self.bgid);
    self.enabled = false;
    self.slab = None;
    self.in_ring.clear();
    self.checked_out.clear();
    if let Some(layout) = self.ring_layout.take()
      && !self.ring_ptr.is_null()
    {
      // SAFETY: `ring_ptr` was allocated with `layout` in `init` and unregistered above.
      unsafe { dealloc(self.ring_ptr.cast(), layout) };
      self.ring_ptr = std::ptr::null_mut();
    }
  }

  #[inline]
  fn has_group(&self, bgid: u16) -> bool {
    self.enabled && bgid == self.bgid
  }

  #[inline]
  fn mark_consumed(&mut self, buf_id: u16) {
    if !self.enabled {
      return;
    }
    let idx = usize::from(buf_id);
    assert!(idx < self.entries as usize);
    assert!(self.in_ring[idx]);
    self.in_ring[idx] = false;
  }

  fn take(
    &mut self,
    buf_group: u16,
    buf_id: u16,
    len: usize,
  ) -> Option<ProvidedBuf> {
    if !self.has_group(buf_group) {
      return None;
    }
    let idx = usize::from(buf_id);
    assert!(idx < self.entries as usize);
    assert!(len <= self.buf_size);
    assert!(!self.in_ring[idx]);
    assert!(!self.checked_out[idx]);
    self.checked_out[idx] = true;
    let slab = self.slab.as_ref()?.clone();
    let offset = idx * self.buf_size;
    // SAFETY: `buf_id` was consumed by the kernel, is not in the ring, and is not checked out elsewhere.
    Some(unsafe { ProvidedBuf::new(slab, offset, len, buf_group, buf_id) })
  }

  fn return_buf(&mut self, buf_group: u16, buf_id: u16) {
    if !self.has_group(buf_group) {
      return;
    }
    let idx = usize::from(buf_id);
    assert!(idx < self.entries as usize);
    assert!(!self.in_ring[idx]);
    self.checked_out[idx] = false;
    self.in_ring[idx] = true;
    let Some(slab) = self.slab.as_ref() else {
      return;
    };
    let addr = slab.as_ptr() as usize as u64 + (idx * self.buf_size) as u64;
    let mask = (self.entries - 1) as u16;
    let slot = (self.tail & mask) as usize;
    // SAFETY: `slot` is at `self.tail`, which the kernel cannot read until `store_tail` advances it.
    unsafe {
      BufRingEntry::write_slot(
        self.ring_ptr,
        slot,
        addr,
        self.buf_size as u32,
        buf_id,
      );
    }
    self.tail = self.tail.wrapping_add(1);
    // SAFETY: `ring_ptr` is initialized and page-aligned while `self.enabled` is true.
    unsafe { BufRingEntry::store_tail(self.ring_ptr, self.tail) };
  }
}

#[derive(Default)]
pub struct IoUring {
  ring: Option<LioUring>,
  needs_submit: bool,
  single_socket: bool,
  single_rw: bool,
  ftruncate_supported: bool,
  linkat_supported: bool,
  send_waitall_supported: bool,
  bind_supported: bool,
  listen_supported: bool,
  multishot_accept: bool,
  config: IoUringConfig,
  /// Ring-local fixed-file slot allocator and kernel alloc range.
  fixed: FixedFiles,
  provided_bufs: ProvidedBufs,
  chain_remaining: usize,
  chain_pushed: usize,
  /// The requests the ring has, by the key that is their `user_data`.
  pending: PerOp<InFlightOp>,
  /// Which operations are worth trying on this thread: see `try_here`.
  tries: Tries,
  alloc: AllocHandle,
}

/// The longest run of operations of one kind that `TryGate` sends straight
/// to the ring: 1 in 65 is still tried while the tries keep failing.
const TRY_BACKOFF_MAX: u16 = 64;

/// Whether the next direct try of one kind is worth making.
///
/// A try that fails is not free. Besides its system call, a read that finds
/// none of its data cached starts the kernel's readahead for it, one file at
/// a time, and the read the ring makes next finds part of that data already
/// on its way. Reading many files the page cache does not hold, nearly every
/// try fails, and the files reach the disk in more, smaller requests: a
/// search through a cold source tree took about 30% longer, with 45% more
/// disk requests for the same bytes, than with no tries at all.
///
/// So tries back off as they fail. After the n-th failure in a row the next
/// 2^(n-1) operations of the kind, up to `TRY_BACKOFF_MAX`, go straight to
/// the ring; then one is tried again. A try that succeeds ends the backoff.
#[derive(Debug, Default)]
struct TryGate {
  /// How many more operations go straight to the ring.
  skip: u16,
  /// How many went at the last failure.
  backoff: u16,
}

impl TryGate {
  /// Whether to try the next operation, or send it straight to the ring.
  fn admit(&mut self) -> bool {
    let Some(skip) = self.skip.checked_sub(1) else {
      return true;
    };
    self.skip = skip;
    false
  }

  /// How the try that was admitted went.
  fn record(&mut self, succeeded: bool) {
    if succeeded {
      self.backoff = 0;
    } else {
      self.backoff = self.backoff.saturating_mul(2).clamp(1, TRY_BACKOFF_MAX);
      self.skip = self.backoff;
    }
  }
}

/// Which reads are worth trying on this thread.
///
/// A file whose open the kernel's path cache could not serve was not looked
/// at lately, so its data is almost never cached either: its first read is
/// not tried (`ColdFiles`). That says nothing about the files around it,
/// which a backoff over all reads would hold back too when cached and cold
/// files are mixed. Opens are always tried, so that each one says which it
/// is: a failed open costs a system call, and starts no I/O.
///
/// What the opens do not tell, a `TryGate` learns: a file whose path is
/// cached and whose data is not, as after the kernel drops only page cache.
/// The read that starts a file is kept apart from the reads that go on from
/// within it. When files are cold the first fails and the rest mostly do
/// not, as the first one's readahead brought them in: sharing a gate, the
/// reads that succeed would keep ending the backoff of those that fail.
/// Writes and sends are always tried: they rarely fail.
#[derive(Debug, Default)]
struct Tries {
  /// Reads at offset 0.
  file_starts: TryGate,
  /// Reads at any other offset. A read at the file position is not tried.
  reads: TryGate,
  /// Positional writes. A write at the file position is not tried.
  writes: TryGate,
  direct_opens: TryGate,
  pending_sync_direct_opens: u32,
  submitted_sync_direct_open: bool,
  /// Files opened through the ring, until their first read.
  cold: ColdFiles,
}

impl Tries {
  /// Makes `attempt`, the try of `op`, if it is worth making, and returns
  /// its result. `None` when it was not made, or failed.
  fn make(
    &mut self,
    op: &Op,
    attempt: impl FnOnce() -> Option<isize>,
  ) -> Option<isize> {
    let gate = match op {
      Op::Read { fd: OpFd::Os(fd), offset: Some(offset), .. } => {
        if self.cold.take(fd.as_raw_fd()) {
          return None;
        }
        if *offset == 0 { &mut self.file_starts } else { &mut self.reads }
      }
      Op::Write { fd: OpFd::Os(_), offset: Some(_), .. } => &mut self.writes,
      Op::OpenAt { .. } => {
        let opened = attempt();
        if let Some(fd) = opened {
          self.opened(fd, false);
        }
        return opened;
      }
      _ => return attempt(),
    };
    if !gate.admit() {
      return None;
    }
    let result = attempt();
    gate.record(result.is_some());
    result
  }

  /// An open finished with `result`: through the ring when `cold`, which
  /// is when the kernel's path cache could not serve its try.
  fn opened(&mut self, result: isize, cold: bool) {
    self.cold.set(result, cold);
  }

  fn open_async_flag(&mut self, op: &Op, is_plain: bool) -> (bool, bool) {
    if !matches!(op, Op::OpenAt { .. }) {
      return (false, false);
    }
    if is_plain {
      return (true, false);
    }
    if self.direct_opens.backoff > 0 && self.pending_sync_direct_opens > 0 {
      return (true, false);
    }
    if self.direct_opens.admit() { (false, true) } else { (true, false) }
  }

  fn start_sync_direct_open(&mut self) {
    self.pending_sync_direct_opens += 1;
    self.submitted_sync_direct_open = true;
  }

  fn finish_sync_direct_open(&mut self) {
    assert!(self.pending_sync_direct_opens > 0);
    self.pending_sync_direct_opens -= 1;
  }

  fn record_direct_open_batch(&mut self) {
    if self.submitted_sync_direct_open {
      self.submitted_sync_direct_open = false;
      self.direct_opens.record(self.pending_sync_direct_opens == 0);
    }
  }
}

/// The descriptors of files opened through the ring that have not been read
/// since, one bit for each descriptor number.
///
/// Every open the backend makes sets or clears the bit of the number it
/// returns, so a number the kernel hands out again is not taken for the file
/// that had it before. A descriptor made some other way (a socket, one taken
/// from outside lio) may find a bit left from a file that was closed without
/// being read: its first positional read then goes to the ring untried,
/// which is slower but no less correct.
#[derive(Debug)]
struct ColdFiles {
  words: Vec<u64, AllocHandle>,
}

impl Default for ColdFiles {
  fn default() -> Self {
    Self { words: Vec::new_in(AllocHandle::global()) }
  }
}

impl ColdFiles {
  fn reset_in(&mut self, alloc: AllocHandle) {
    self.words = Vec::new_in(alloc);
  }
  /// Where `fd`'s bit is: a word and the bit in it. `None` for a value that
  /// is no descriptor.
  fn place(fd: impl TryInto<usize>) -> Option<(usize, u64)> {
    let fd = fd.try_into().ok()?;
    Some((fd / 64, 1 << (fd % 64)))
  }

  /// Marks `fd` cold, or not.
  fn set(&mut self, fd: isize, cold: bool) {
    let Some((word, bit)) = Self::place(fd) else {
      return;
    };
    if cold && word >= self.words.len() {
      self.words.resize(word + 1, 0);
    }
    let Some(word) = self.words.get_mut(word) else {
      return;
    };
    if cold {
      *word |= bit;
    } else {
      *word &= !bit;
    }
  }

  /// Whether `fd` was marked cold; it no longer is.
  fn take(&mut self, fd: std::os::fd::RawFd) -> bool {
    let Some((word, bit)) = Self::place(fd) else {
      return false;
    };
    let Some(word) = self.words.get_mut(word) else {
      return false;
    };
    let cold = *word & bit != 0;
    *word &= !bit;
    cold
  }
}

impl Drop for IoUring {
  fn drop(&mut self) {
    if self.drain_in_flight() {
      if let Some(ring) = self.ring.as_mut() {
        self.provided_bufs.unregister(ring);
      }
    } else {
      mem::forget(self.provided_bufs.slab.take());
    }
  }
}

impl IoUring {
  /// Create a backend optimized for batches of asynchronous completions.
  ///
  /// Completion work runs when the thread-local driver checks the ring rather
  /// than interrupting submissions. This can help high-depth file I/O, but
  /// may hurt small socket batches; [`Self::new`] retains the kernel default.
  /// Nonblocking waits still make progress. Kernels older than Linux 6.1 fall
  /// back to the default behavior. No polling thread or busy-wait is enabled.
  ///
  /// ```
  /// use lio::{Lio, backend::impls::IoUring};
  /// let lio = Lio::new_with_backend(IoUring::with_deferred_completions(), 256)?;
  /// # Ok::<(), std::io::Error>(())
  /// ```
  ///
  /// The backend cannot be transferred to another thread:
  /// ```compile_fail
  /// use lio::backend::impls::IoUring;
  /// let backend = IoUring::with_deferred_completions();
  /// std::thread::spawn(move || drop(backend));
  /// ```
  #[allow(clippy::field_reassign_with_default)]
  pub fn with_config(config: IoUringConfig) -> Self {
    let mut backend = Self::default();
    backend.config = config;
    backend
  }

  pub fn with_deferred_completions() -> Self {
    Self::with_config(IoUringConfig::new().deferred_completions(true))
  }

  fn create_ring_with_params(
    params: lio_uring::Params,
    mut initialize: impl FnMut(lio_uring::Params) -> Result<LioUring, Errno>,
  ) -> io::Result<LioUring> {
    let fallback =
      lio_uring::Params { sq_entries: params.sq_entries, ..Default::default() };
    let ring = initialize(params).or_else(|err| {
      // Old kernels reject unsupported setup flags. Preserve their original
      // behavior, but do not mask resource/permission failures with retries.
      if err.raw() == libc::EINVAL { initialize(fallback) } else { Err(err) }
    })?;
    Ok(ring)
  }

  #[cfg(test)]
  fn create_ring_with(
    cap: u32,
    initialize: impl FnMut(lio_uring::Params) -> Result<LioUring, Errno>,
  ) -> io::Result<LioUring> {
    let params = lio_uring::Params { sq_entries: cap, ..Default::default() }
      .deferred_taskrun();
    Self::create_ring_with_params(params, initialize)
  }

  unsafe fn drop_read_dir_state(state: *mut ()) {
    if !state.is_null() {
      // SAFETY: `state` was allocated with `Box::into_raw` for `ReadDirState`
      // and is owned by the corresponding `ReadDirBuf` opaque slot.
      unsafe {
        drop(Box::from_raw(state.cast::<ReadDirState>()));
      }
    }
  }

  pub fn new() -> Self {
    Self::with_config(IoUringConfig::new())
  }

  /// Cancels every operation still in the kernel and waits for their
  /// completions. Closing the ring alone does not wait: a request running on
  /// an io-wq worker (blocking file or pipe I/O) could still write into op
  /// memory after its owner freed it.
  ///
  /// The driver has done this already, through `cancel` and `wait`, before
  /// it drops a backend. This is for a backend dropped on its own.
  fn drain_in_flight(&mut self) -> bool {
    if self.ring.is_none() || self.pending.is_empty() {
      return true;
    }
    let mut keys = Vec::new_in(self.alloc.clone());
    keys.extend(self.pending.keys());
    for key in keys {
      let ring = self.ring();
      if ring.sq_space_left() == 0 && ring.submit().is_err() {
        break;
      }
      let entry = AsyncCancel::new(key.as_u64()).build();
      // SAFETY: a cancellation request references no memory.
      if unsafe { ring.push(entry, CANCEL_USER_DATA) }.is_err() {
        break;
      }
    }

    let deadline = Instant::now() + DRAIN_GRACE;
    // Bounded by `DRAIN_GRACE`: no pass waits past the deadline, and the
    // first pass after it stops.
    while !self.pending.is_empty() {
      let remaining = deadline.saturating_duration_since(Instant::now());
      if remaining.is_zero() || self.ring().submit().is_err() {
        break;
      }
      match self.ring().wait_timeout(remaining.min(Duration::from_millis(100)))
      {
        Ok(Some(completion)) => self.reap(completion.into(), None),
        Ok(None) => continue,
        Err(_) => break,
      }
      // Bounded by the requests in flight: each pass takes one completion,
      // and nothing is submitted until it stops.
      while let Ok(Some(completion)) = self.ring().try_wait() {
        self.reap(completion.into(), None);
      }
    }

    if !self.pending.is_empty() {
      // Some request outlived the grace period. Keep the state it points
      // into alive rather than free it under the kernel.
      mem::forget(mem::take(&mut self.pending));
      return false;
    }
    true
  }

  /// Takes one completion of the ring. `done` is `None` when the backend is
  /// being dropped: nobody is left to report to.
  #[inline]
  fn reap(&mut self, event: ReapEvent, done: Option<&mut Done<'_>>) {
    Self::reap_in(
      &mut self.pending,
      &mut self.tries,
      &mut self.fixed,
      &mut self.provided_bufs,
      event,
      done,
    );
  }

  /// [`reap`](Self::reap), with the ring borrowed elsewhere.
  #[inline]
  fn reap_in(
    pending: &mut PerOp<InFlightOp>,
    tries: &mut Tries,
    fixed: &mut FixedFiles,
    provided_bufs: &mut ProvidedBufs,
    event: ReapEvent,
    done: Option<&mut Done<'_>>,
  ) {
    if event.user_data == CANCEL_USER_DATA {
      return;
    }
    if let Some(slot) = decode_direct_close_user_data(event.user_data) {
      fixed.release(slot);
      return;
    }
    let key = OpKey::from_u64(event.user_data);
    if event.has_more {
      if !pending.contains(key) {
        if let Some(bid) = event.buf_id {
          provided_bufs.mark_consumed(bid);
          provided_bufs.return_buf(provided_bufs.bgid, bid);
        }
        return;
      }
      if let Some(done) = done {
        if let Some(bid) = event.buf_id {
          provided_bufs.mark_consumed(bid);
          // SAFETY: the kernel produced this multishot completion with `bid`.
          unsafe { done.more_buf(key, event.result as isize, bid) };
        } else {
          // SAFETY: the kernel produced this multishot completion.
          unsafe { done.more(key, event.result as isize) };
        }
      } else if let Some(bid) = event.buf_id {
        provided_bufs.mark_consumed(bid);
        provided_bufs.return_buf(provided_bufs.bgid, bid);
      }
      return;
    }
    let Some(pending) = pending.take(key) else {
      if let Some(bid) = event.buf_id {
        provided_bufs.mark_consumed(bid);
        provided_bufs.return_buf(provided_bufs.bgid, bid);
      }
      return;
    };
    pending.lowered.finalize(event.result);
    if let PendingKeep::OpenAt { direct, sync_direct, .. } = &pending.keep {
      if !*direct {
        tries.opened(event.result as isize, true);
      }
      if *sync_direct {
        tries.finish_sync_direct_open();
      }
    }
    if let Some(done) = done {
      Self::report_terminal(done, key, &pending.keep, provided_bufs, event);
    } else if let Some(bid) = event.buf_id {
      provided_bufs.mark_consumed(bid);
      provided_bufs.return_buf(provided_bufs.bgid, bid);
    }
  }

  fn report_terminal(
    done: &mut Done<'_>,
    key: OpKey,
    keep: &PendingKeep,
    provided_bufs: &mut ProvidedBufs,
    event: ReapEvent,
  ) {
    if let Some(bid) = event.buf_id {
      provided_bufs.mark_consumed(bid);
    }
    if matches!(keep, PendingKeep::LinkTimeout) && event.result == -libc::ETIME
    {
      // SAFETY: the kernel completed the timeout request and no longer accesses its state.
      unsafe { done.complete(key, 0) }
    } else if event.result == -libc::ECANCELED
      || (matches!(
        keep,
        PendingKeep::AcceptMulti { .. } | PendingKeep::RecvMulti { .. }
      ) && event.result == -libc::ENOBUFS)
    {
      if let Some(bid) = event.buf_id {
        provided_bufs.return_buf(provided_bufs.bgid, bid);
      }
      // SAFETY: the kernel cancelled the request and no longer accesses its memory.
      unsafe { done.cancelled(key, event.result as isize) }
    } else if let Some(bid) = event.buf_id {
      // SAFETY: the kernel completed the request and handed back provided buffer `bid`.
      unsafe { done.complete_buf(key, event.result as isize, bid) }
    } else {
      // SAFETY: the kernel completed the request and no longer accesses its memory.
      unsafe { done.complete(key, event.result as isize) }
    }
  }

  /// Reports an operation that never reached the ring: it was performed on
  /// this thread. `result` is that syscall's, or the error that kept the
  /// request off the ring.
  fn finish_here(done: &mut Done<'_>, key: OpKey, result: isize) {
    // SAFETY: the kernel never saw this request, so nothing but this thread
    // has its addresses, and this thread is done with them. The result is
    // the immediate syscall's own, or an error, which claims nothing.
    unsafe { done.complete(key, result) }
  }

  #[inline]
  fn ring(&mut self) -> &mut LioUring {
    let Some(ring) = self.ring.as_mut() else {
      panic!("IoUring not initialized: the driver calls init first");
    };
    ring
  }

  #[inline]
  /// The SQE offset for a read or write: io_uring takes `-1` (all bits set)
  /// as the current file position. `validate_op` has rejected offsets past
  /// `FILE_OFFSET_MAX`, so an absolute offset never reaches that value.
  fn io_offset(offset: Option<u64>) -> u64 {
    offset.unwrap_or(u64::MAX)
  }

  fn refill_read_dir_state(
    fd: std::os::fd::RawFd,
    state: &mut ReadDirState,
  ) -> io::Result<()> {
    if state.eof || state.buf.is_empty() {
      return Ok(());
    }

    state.cursor = 0;
    // SAFETY: `state.buf` is a valid writable buffer and `fd` is a live
    // directory file descriptor supplied by the caller.
    let nread = unsafe {
      libc::syscall(
        libc::SYS_getdents64,
        fd,
        state.buf.as_mut_ptr().cast::<libc::c_void>(),
        state.buf.len(),
      )
    };

    if nread < 0 {
      return Err(io::Error::last_os_error());
    }

    state.filled = nread as usize;
    state.eof = state.filled == 0;
    Ok(())
  }

  fn current_dirent(
    state: &ReadDirState,
  ) -> io::Result<Option<CurrentDirent<'_>>> {
    if state.cursor == state.filled {
      return Ok(None);
    }

    let remaining = &state.buf[state.cursor..state.filled];
    if remaining.len() < LINUX_DIRENT64_NAME_OFFSET {
      return Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "short linux_dirent64 record",
      ));
    }

    // SAFETY: `remaining.len() >= LINUX_DIRENT64_NAME_OFFSET` above guarantees
    // these unaligned field loads are within bounds of the current dirent.
    let ino =
      unsafe { std::ptr::read_unaligned(remaining.as_ptr().cast::<u64>()) };
    // SAFETY: `remaining` still points at the current dirent and byte 16 is
    // within bounds for a valid `linux_dirent64` header.
    let reclen = unsafe {
      std::ptr::read_unaligned(remaining.as_ptr().add(16).cast::<u16>())
    } as usize;
    let dtype = remaining[18];

    if reclen < LINUX_DIRENT64_NAME_OFFSET || reclen > remaining.len() {
      return Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid linux_dirent64 reclen",
      ));
    }

    let name_field = &remaining[LINUX_DIRENT64_NAME_OFFSET..reclen];
    // SAFETY: `name_field` is a valid byte slice; `memchr` reads at most its
    // length and returns either null or a pointer inside the slice.
    let name_len = unsafe {
      let nul = libc::memchr(name_field.as_ptr().cast(), 0, name_field.len());
      if nul.is_null() {
        name_field.len()
      } else {
        nul.cast::<u8>().offset_from(name_field.as_ptr()) as usize
      }
    };
    Ok(Some((ino, dtype, reclen, &name_field[..name_len])))
  }

  #[inline]
  fn is_dot_entry(name: &[u8]) -> bool {
    match name.len() {
      1 => name[0] == b'.',
      2 => name[0] == b'.' && name[1] == b'.',
      _ => false,
    }
  }

  fn read_dir_entries(
    fd: std::os::fd::RawFd,
    opaque: &mut *mut (),
    opaque_drop: &mut Option<crate::backend::op::OpaqueDropFn>,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    let had_persistent_state = !opaque.is_null();
    let mut local_state =
      (!had_persistent_state).then(|| ReadDirState::with_capacity(raw.len()));

    let state = if let Some(state) = local_state.as_mut() {
      state
    } else {
      // SAFETY: `opaque` and `opaque_drop` are managed together and point to a
      // previously allocated `ReadDirState`.
      unsafe { &mut *opaque.cast::<ReadDirState>() }
    };
    state.ensure_capacity(raw.len());
    let result = Self::read_dir_fill(fd, state, raw, out);

    match result {
      Ok(entries) => {
        if entries.eof {
          if had_persistent_state {
            *opaque = std::ptr::null_mut();
            *opaque_drop = None;
            // SAFETY: `opaque` points to a `ReadDirState` allocated with
            // `Box::into_raw`; clearing it here prevents double-drop.
            unsafe {
              drop(Box::from_raw(state));
            }
          }
          Ok(entries)
        } else {
          if let Some(state) = local_state.take() {
            let ptr = Box::into_raw(Box::new(state));
            *opaque = ptr.cast();
            // SAFETY: `drop_read_dir_state` frees the state this backend allocated.
            *opaque_drop = Some(unsafe {
              crate::backend::op::OpaqueDrop::new(Self::drop_read_dir_state)
            });
          }
          Ok(entries)
        }
      }
      Err(err) => {
        if had_persistent_state && !(*opaque).is_null() {
          // SAFETY: `opaque` points to a `ReadDirState` allocated with
          // `Box::into_raw`; clearing it here prevents double-drop.
          unsafe {
            drop(Box::from_raw((*opaque).cast::<ReadDirState>()));
          }
          *opaque = std::ptr::null_mut();
          *opaque_drop = None;
        }
        Err(err)
      }
    }
  }

  /// Copies the directory's next entries into `out` and their names into
  /// `raw`, refilling `state` from the kernel as it runs dry. It only reads
  /// and advances `state`: whether `state` is kept or freed afterwards is
  /// `read_dir_entries`'s to decide.
  fn read_dir_fill(
    fd: std::os::fd::RawFd,
    state: &mut ReadDirState,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    assert!(state.cursor <= state.filled, "cursor past the records read");
    let mut written = 0usize;
    let mut raw_written = 0usize;
    // Bounded by the directory: every pass that does not stop consumes one
    // record, and the kernel hands out each record once.
    loop {
      if written == out.len() || raw_written == raw.len() {
        break;
      }

      if state.cursor == state.filled {
        Self::refill_read_dir_state(fd, state)?;
        if state.cursor == state.filled {
          break;
        }
      }

      let Some((ino, dtype, reclen, name)) = Self::current_dirent(state)?
      else {
        break;
      };
      // `current_dirent` refuses a shorter record: each one moves the
      // cursor forward.
      assert!(reclen >= LINUX_DIRENT64_NAME_OFFSET);
      let name_len = name.len();

      if Self::is_dot_entry(name) {
        state.cursor += reclen;
        continue;
      }

      if raw_written + name_len > raw.len() {
        break;
      }
      // SAFETY: bounds were checked above and source/destination do not
      // overlap because `name` points into `state.buf`, not `raw`.
      unsafe {
        std::ptr::copy_nonoverlapping(
          name.as_ptr(),
          raw.as_mut_ptr().add(raw_written),
          name_len,
        );
      }
      out[written] = DirEntryRef {
        name_offset: raw_written as u32,
        name_len: name_len as u16,
        file_type: file_type_from_dirent_dtype(dtype),
        ino: Some(ino),
      };
      raw_written += name_len;
      written += 1;
      state.cursor += reclen;
    }
    Ok(ReadDirResult {
      entries: written,
      raw_written,
      eof: state.eof && state.cursor == state.filled,
    })
  }

  fn validate_op(op: &Op) -> Option<isize> {
    match op {
      Op::Read { offset, .. } | Op::Write { offset, .. }
        if !is_valid_file_offset(*offset) =>
      {
        Some(-(libc::EINVAL as isize))
      }
      Op::Ftruncate { len, .. } if !is_valid_file_offset(Some(*len)) => {
        Some(-(libc::EINVAL as isize))
      }
      Op::SetTimes { accessed, modified, .. }
        if !is_valid_file_time(*accessed) || !is_valid_file_time(*modified) =>
      {
        Some(-(libc::EINVAL as isize))
      }
      Op::Connect { addr, .. } | Op::Bind { addr, .. } => {
        crate::backend::impls::sockaddr::socket_addr_buf_to_storage(addr)
          .err()
          .and_then(|err| err.raw_os_error())
          .map(|errno| -(errno as isize))
      }
      Op::Socket { domain, ty, proto } => {
        crate::backend::impls::sockaddr::socket_to_raw(*domain, *ty, *proto)
          .err()
          .map(|errno| -(errno as isize))
      }
      Op::OpenAt { flags, .. } => crate::backend::native::open_flags(*flags)
        .err()
        .map(|errno| -(errno as isize)),
      _ => None,
    }
  }

  #[inline]
  fn sqe_fd(fd: &OpFd) -> std::os::fd::RawFd {
    match fd {
      OpFd::Os(resource) => resource.as_raw_fd(),
      OpFd::Direct(slot) => slot.raw() as std::os::fd::RawFd,
    }
  }

  #[inline]
  fn link_sqe_flags(link: LinkFlag) -> SqeFlags {
    match link {
      LinkFlag::None => SqeFlags::NONE,
      LinkFlag::Soft => SqeFlags::IO_LINK,
      LinkFlag::Hard => SqeFlags::IO_HARDLINK,
    }
  }

  fn sqe_flags_for(op: &Op, link: LinkFlag, async_flag: bool) -> SqeFlags {
    let mut flags = Self::link_sqe_flags(link);
    if op.has_direct_fd() {
      flags = flags | SqeFlags::FIXED_FILE;
    }
    if async_flag {
      flags = flags | SqeFlags::ASYNC;
    }
    flags
  }

  fn create_path_entry(op: &Op, target_slot: Option<FixedSlot>) -> Entry {
    match op {
      Op::OpenAt { dir_fd, path, flags, mode } => {
        // Direct fixed files have no process fd table entry, so the kernel
        // rejects `O_CLOEXEC` with `EINVAL` when `file_index` is set.
        let mut raw_flags =
          crate::backend::native::open_flags(*flags).unwrap_or(0);
        let mut open = OpenAt::new(dir_fd.as_raw_fd(), path.as_ptr());
        if let Some(slot) = target_slot {
          raw_flags &= !libc::O_CLOEXEC;
          open = open.file_index(Some(slot.raw()));
        }
        open
          .flags(raw_flags)
          .mode(crate::backend::native::file_mode(*mode))
          .build()
      }
      Op::UnlinkAt { dir_fd, path, kind } => {
        let flags = match kind {
          UnlinkKind::File => 0,
          UnlinkKind::Directory => libc::AT_REMOVEDIR,
        };
        UnlinkAt::new(dir_fd.as_raw_fd(), path.as_ptr()).flags(flags).build()
      }
      Op::MkdirAt { dir_fd, path, mode } => {
        MkDirAt::new(dir_fd.as_raw_fd(), path.as_ptr())
          .mode(crate::backend::native::file_mode(*mode))
          .build()
      }
      Op::RenameAt { old_dir_fd, old_path, new_dir_fd, new_path } => {
        RenameAt::new(
          old_dir_fd.as_raw_fd(),
          old_path.as_ptr(),
          new_dir_fd.as_raw_fd(),
          new_path.as_ptr(),
        )
        .build()
      }
      Op::LinkAt { kind, source_dir_fd, source_path, new_dir_fd, new_path } => {
        match kind {
          LinkKind::Hard => LinkAt::new(
            source_dir_fd.as_raw_fd(),
            source_path.as_ptr(),
            new_dir_fd.as_raw_fd(),
            new_path.as_ptr(),
          )
          .build(),
          LinkKind::Soft => SymlinkAt::new(
            new_dir_fd.as_raw_fd(),
            source_path.as_ptr(),
            new_path.as_ptr(),
          )
          .build(),
        }
      }
      _ => unreachable!("unexpected path op reached io_uring ring"),
    }
  }

  fn create_plain_entry(op: &Op, target_slot: Option<FixedSlot>) -> Entry {
    match op {
      Op::Nop => Nop::new().build(),
      Op::Socket { domain, ty, proto } => {
        let Ok((domain, ty, proto)) =
          crate::backend::impls::sockaddr::socket_to_raw(*domain, *ty, *proto)
        else {
          unreachable!("socket op must be validated before entry creation");
        };
        let mut sock = Socket::new(domain, ty, proto);
        if let Some(slot) = target_slot {
          sock = sock.file_index(Some(slot.raw()));
        }
        sock.build()
      }
      Op::Listen { fd, backlog } => {
        Listen::new(Self::sqe_fd(fd), *backlog).build()
      }
      Op::Shutdown { fd, how } => {
        let how = match how {
          crate::backend::op::ShutdownHow::Read => libc::SHUT_RD,
          crate::backend::op::ShutdownHow::Write => libc::SHUT_WR,
          crate::backend::op::ShutdownHow::Both => libc::SHUT_RDWR,
        };
        Shutdown::new(Self::sqe_fd(fd), how).build()
      }
      Op::Fsync { fd, data_only } => {
        let mut entry = Fsync::new(Self::sqe_fd(fd));
        if *data_only {
          entry = entry.flags(FsyncFlags::DATASYNC);
        }
        entry.build()
      }
      Op::Ftruncate { fd, len } => {
        Ftruncate::new(Self::sqe_fd(fd), *len).build()
      }
      Op::OpenAt { .. }
      | Op::UnlinkAt { .. }
      | Op::RenameAt { .. }
      | Op::MkdirAt { .. }
      | Op::LinkAt { .. }
      | Op::Stat { .. }
      | Op::ReadlinkAt { .. }
      | Op::GetCwd { .. }
      | Op::ReadDir { .. }
      | Op::Bind { .. }
      | Op::SetTimes { .. }
      | Op::Read { .. }
      | Op::Write { .. }
      | Op::Recv { .. }
      | Op::Send { .. }
      | Op::Accept { .. }
      | Op::Connect { .. } => {
        unreachable!("non-plain op must not use plain entry creation")
      }
      #[cfg(unix)]
      Op::Spawn { .. } => {
        unreachable!("immediate-only op must not build an io_uring entry")
      }
    }
  }

  fn create_rw_entry(op: &Op, native_rw: &NativeRwState) -> Entry {
    match op {
      Op::Read { fd, iov_count, offset, .. } => Readv::new(
        Self::sqe_fd(fd),
        native_rw.iovecs.as_ptr(),
        *iov_count as u32,
      )
      .offset(Self::io_offset(*offset))
      .build(),
      Op::Write { fd, iov_count, offset, flags, .. } => Writev::new(
        Self::sqe_fd(fd),
        native_rw.iovecs.as_ptr(),
        *iov_count as u32,
      )
      .offset(Self::io_offset(*offset))
      .rw_flags(crate::backend::native::write_flags(*flags))
      .build(),
      _ => unreachable!("rw entry requires read/write op"),
    }
  }

  #[inline]
  fn send_sqe_flags(
    flags: crate::backend::op::SendFlags,
    link: LinkFlag,
  ) -> i32 {
    let mut os_flags = crate::backend::native::send_flags(flags);
    // Soft-linked sends use MSG_WAITALL so io_uring completes the full write
    // or fails the link on a short send, matching SeqRunner's breaks_soft_link.
    if matches!(link, LinkFlag::Soft) {
      os_flags |= libc::MSG_WAITALL;
    }
    os_flags
  }

  fn create_msg_entry(
    op: &Op,
    link: LinkFlag,
    native_msg: &NativeMsgState,
  ) -> Entry {
    match op {
      Op::Recv { fd, flags, .. } => RecvMsg::new(
        Self::sqe_fd(fd),
        (&native_msg.hdr as *const libc::msghdr).cast_mut(),
      )
      .flags(crate::backend::native::recv_flags(*flags) as u32)
      .build(),
      Op::Send { fd, flags, .. } => {
        SendMsg::new(Self::sqe_fd(fd), &native_msg.hdr)
          .flags(Self::send_sqe_flags(*flags, link) as u32)
          .build()
      }
      _ => unreachable!("msg entry requires recv/send op"),
    }
  }

  fn create_socket_entry(
    op: &Op,
    target_slot: Option<FixedSlot>,
    native_socket: &NativeSocketState,
  ) -> Entry {
    match op {
      Op::Accept { fd, .. } => {
        let mut accept = Accept::new(
          Self::sqe_fd(fd),
          (&native_socket.storage as *const libc::sockaddr_storage)
            .cast_mut()
            .cast(),
          (&native_socket.len as *const libc::socklen_t).cast_mut(),
        );
        if let Some(slot) = target_slot {
          accept = accept.file_index(Some(slot.raw()));
        }
        accept.build()
      }
      Op::Connect { fd, .. } => Connect::new(
        Self::sqe_fd(fd),
        (&native_socket.storage as *const libc::sockaddr_storage).cast(),
        native_socket.len,
      )
      .build(),
      Op::Bind { fd, .. } => Bind::new(
        Self::sqe_fd(fd),
        (&native_socket.storage as *const libc::sockaddr_storage).cast(),
        native_socket.len,
      )
      .build(),
      _ => unreachable!("socket entry requires accept/connect/bind op"),
    }
  }

  /// Performs a stat on this thread, into `state`, and returns the
  /// operation's result.
  ///
  /// The kernel never completes a `statx` request as it is submitted: it
  /// hands every one to a worker thread, which costs tens of microseconds
  /// where the system call itself takes well under one. So a stat is made
  /// here, like the other path operations that are. A lookup of something
  /// the kernel has not cached waits on this thread.
  fn stat_here(op: &Op) -> isize {
    let Op::Stat { target, out } = op else {
      unreachable!("stat_here is given a stat op")
    };
    let (dir, path, flags) = match target {
      crate::backend::op::StatTarget::Path {
        dir_fd,
        path,
        follow_symlinks,
      } => {
        let flags =
          if *follow_symlinks { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        (dir_fd.as_raw_fd(), path.as_ptr(), flags)
      }
      crate::backend::op::StatTarget::Fd { fd } => {
        (fd.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH)
      }
    };
    let mut statx = mem::MaybeUninit::<lio_uring::statx>::uninit();
    // SAFETY: `path` is a NUL-terminated string that outlives the call, and
    // `statx` is writable storage of the size the kernel fills.
    let result = unsafe {
      libc::syscall(
        libc::SYS_statx,
        dir,
        path,
        flags,
        STATX_BASIC_STATS,
        statx.as_mut_ptr(),
      )
    };
    if result < 0 {
      return -(crate::backend::impls::syscall::last_os_error_code() as isize);
    }
    // SAFETY: a successful `statx` filled `statx`, and `out` is the
    // operation's output storage, valid until it is reported.
    unsafe { *out.as_ptr() = file_stat_from_statx(statx.assume_init_ref()) };
    0
  }

  /// Makes a path operation's system call on this thread, if it is one the
  /// kernel never completes as it is submitted, and returns its result.
  ///
  /// Like `statx`, the ring hands every unlink, mkdir, rename and link to a
  /// worker thread, and so every open that may create or truncate. Each is
  /// made here instead, as `stat_here` makes a stat, and waits on this
  /// thread when the file system has to. `None` is an open of something
  /// that exists, which `try_here` asks for without waiting.
  fn path_here(op: &Op) -> Option<isize> {
    Some(match op {
      Op::OpenAt { dir_fd, path, flags, mode } => {
        // Invalid flags were rejected by `validate_op`.
        let flags = crate::backend::native::open_flags(*flags).ok()?;
        if flags & (libc::O_CREAT | libc::O_TRUNC) == 0 {
          return None;
        }
        let mode = libc::c_uint::from(crate::backend::native::file_mode(*mode));
        syscall!(raw openat(dir_fd.as_raw_fd(), path.as_ptr(), flags, mode))
      }
      Op::UnlinkAt { dir_fd, path, kind } => {
        unix_ops::unlinkat(dir_fd, path, *kind)
      }
      Op::MkdirAt { dir_fd, path, mode } => {
        unix_ops::mkdirat(dir_fd, path, *mode)
      }
      Op::RenameAt { old_dir_fd, old_path, new_dir_fd, new_path } => {
        unix_ops::renameat(old_dir_fd, old_path, new_dir_fd, new_path)
      }
      Op::LinkAt { kind, source_dir_fd, source_path, new_dir_fd, new_path } => {
        unix_ops::linkat(
          *kind,
          source_dir_fd,
          source_path,
          new_dir_fd,
          new_path,
        )
      }
      _ => return None,
    })
  }

  /// Makes the operation's system call on this thread, in a form that
  /// cannot wait, and returns its result if it had one.
  ///
  /// A request on the ring that the kernel can finish at once is finished
  /// as it is submitted, on this thread too, but only after the ring's own
  /// bookkeeping on both sides. Asking directly for only what needs no
  /// waiting does the same work without it: a read of cached file data
  /// (`RWF_NOWAIT`), a write the page cache can take, a send a socket has
  /// room for (`MSG_DONTWAIT`), an open of a path the kernel has cached
  /// (`RESOLVE_CACHED`).
  ///
  /// A receive is not tried here. It is usually submitted before its data
  /// arrives, and then the direct call is one more system call that fails
  /// before the request goes on the ring anyway; the kernel tries the
  /// receive itself in the `io_uring_enter` that submits it. Measured on
  /// loopback (`benches/vs_runtimes.rs`), trying receives here made a batch
  /// of 32 TCP transfers 10% slower, and UDP 15%. A send that is tried here
  /// usually succeeds, and is faster than taking a slot on the ring.
  ///
  /// A read that fails because its data is not cached costs more than it
  /// saves, so reads are tried only as `tries` admits.
  ///
  /// `None` means the kernel would have had to wait, cannot promise not to,
  /// or failed, or the try was not made: the request then goes on the ring,
  /// which reports whatever there is to report.
  fn try_here(
    tries: &mut Tries,
    op: &Op,
    lowered: LoweredState,
  ) -> Option<isize> {
    tries.make(op, || Self::try_now(op, lowered))
  }

  /// The try `try_here` makes when it is admitted.
  fn try_now(op: &Op, lowered: LoweredState) -> Option<isize> {
    match (op, lowered) {
      (
        Op::Read { fd: OpFd::Os(fd), offset: Some(offset), .. },
        LoweredState::SingleRw { ptr, len },
      ) => {
        let one = libc::iovec { iov_base: ptr.cast(), iov_len: len as usize };
        Self::read_here(fd.as_raw_fd(), &[one], *offset)
      }
      (
        Op::Read { fd: OpFd::Os(fd), offset: Some(offset), .. },
        LoweredState::Rw(state),
      ) => {
        // SAFETY: `state` points into the step arena, which outlives this
        // call.
        let iovecs = unsafe { state.as_ref().iovecs.as_slice() };
        Self::read_here(fd.as_raw_fd(), iovecs, *offset)
      }
      (
        Op::Write { fd: OpFd::Os(fd), offset: Some(offset), flags, .. },
        LoweredState::SingleRw { ptr, len },
      ) => {
        let one = libc::iovec { iov_base: ptr.cast(), iov_len: len as usize };
        Self::write_here(fd.as_raw_fd(), &[one], *offset, *flags)
      }
      (
        Op::Write { fd: OpFd::Os(fd), offset: Some(offset), flags, .. },
        LoweredState::Rw(state),
      ) => {
        // SAFETY: as above.
        let iovecs = unsafe { state.as_ref().iovecs.as_slice() };
        Self::write_here(fd.as_raw_fd(), iovecs, *offset, *flags)
      }
      (
        Op::Send { fd: OpFd::Os(fd), flags, .. },
        LoweredState::SingleMsg { ptr, len },
      ) => {
        let flags =
          crate::backend::native::send_flags(*flags) | libc::MSG_DONTWAIT;
        // SAFETY: `ptr` is the operation's buffer of `len` bytes, valid
        // until the operation is reported.
        let sent = unsafe {
          libc::send(fd.as_raw_fd(), ptr.as_ptr().cast(), len as usize, flags)
        };
        (sent >= 0).then_some(sent)
      }
      (Op::OpenAt { dir_fd, path, flags, .. }, LoweredState::Path) => {
        // Invalid flags were rejected by `validate_op`.
        let flags = crate::backend::native::open_flags(*flags).ok()?;
        // SAFETY: `open_how` is plain data, valid when zeroed.
        let mut how: libc::open_how = unsafe { mem::zeroed() };
        how.flags = flags as u64;
        how.resolve = libc::RESOLVE_CACHED;
        // SAFETY: the path is a NUL-terminated string, and `how` is the
        // size passed.
        let opened = unsafe {
          libc::syscall(
            libc::SYS_openat2,
            dir_fd.as_raw_fd(),
            path.as_ptr(),
            &raw const how,
            mem::size_of::<libc::open_how>(),
          )
        };
        (opened >= 0).then_some(opened as isize)
      }
      _ => None,
    }
  }

  /// What this thread can do for the operation itself: `path_here`, then
  /// `try_here`.
  fn net_here(op: &Op) -> Option<isize> {
    Some(match op {
      Op::Socket { domain, ty, proto } => {
        let (domain, ty, proto) =
          crate::backend::impls::sockaddr::socket_to_raw(*domain, *ty, *proto)
            .ok()?;
        syscall!(raw socket(domain, ty | libc::SOCK_CLOEXEC, proto))
      }
      Op::Bind { fd: OpFd::Os(fd), addr } => {
        let (storage, len) =
          crate::backend::impls::sockaddr::socket_addr_buf_to_storage(addr)
            .ok()?;
        syscall!(raw bind(fd.as_raw_fd(), (&raw const storage).cast(), len))
      }
      Op::Listen { fd: OpFd::Os(fd), backlog } => {
        syscall!(raw listen(fd.as_raw_fd(), *backlog))
      }
      _ => return None,
    })
  }

  fn here(
    tries: &mut Tries,
    op: &Op,
    lowered: LoweredState,
    config: IoUringConfig,
  ) -> Option<isize> {
    if config.inline_blocking_ops
      && let LoweredState::Path = lowered
      && let Some(result) = Self::path_here(op)
    {
      if let Op::OpenAt { .. } = op {
        tries.opened(result, false);
      }
      return Some(result);
    }
    if config.inline_blocking_ops
      && let Some(result) = Self::net_here(op)
    {
      return Some(result);
    }
    if config.speculative_nowait {
      Self::try_here(tries, op, lowered)
    } else {
      None
    }
  }

  /// A positional read of what the page cache holds. `None` when the rest
  /// would have had to wait.
  fn read_here(
    fd: std::os::fd::RawFd,
    iovecs: &[libc::iovec],
    offset: u64,
  ) -> Option<isize> {
    let wanted: usize = iovecs.iter().map(|region| region.iov_len).sum();
    let read = Self::rw_nowait(
      libc::SYS_preadv2,
      fd,
      iovecs.as_ptr(),
      iovecs.len(),
      offset,
      0,
    )?;
    if read == wanted || read == 0 {
      return Some(read as isize);
    }
    // Short of what was asked: either the file ends here, or the rest is
    // not cached. One more byte tells which. A read that stops before the
    // end of a file is left to the ring, which does not.
    let mut byte = 0u8;
    let probe = libc::iovec { iov_base: (&raw mut byte).cast(), iov_len: 1 };
    let rest = Self::rw_nowait(
      libc::SYS_preadv2,
      fd,
      &probe,
      1,
      offset + read as u64,
      0,
    );
    (rest == Some(0)).then_some(read as isize)
  }

  /// A positional write the kernel can take without waiting.
  fn write_here(
    fd: std::os::fd::RawFd,
    iovecs: &[libc::iovec],
    offset: u64,
    flags: crate::backend::op::WriteFlags,
  ) -> Option<isize> {
    Self::rw_nowait(
      libc::SYS_pwritev2,
      fd,
      iovecs.as_ptr(),
      iovecs.len(),
      offset,
      crate::backend::native::write_flags(flags),
    )
    .map(|written| written as isize)
  }

  /// `preadv2` or `pwritev2` with `RWF_NOWAIT`. `None` when the call failed,
  /// which includes when it would have had to wait.
  fn rw_nowait(
    call: libc::c_long,
    fd: std::os::fd::RawFd,
    iovecs: *const libc::iovec,
    count: usize,
    offset: u64,
    flags: libc::c_int,
  ) -> Option<usize> {
    // The kernel takes the offset as two words. On a 64-bit target the
    // first holds all of it.
    let low = offset as libc::c_long;
    let high =
      offset.checked_shr(libc::c_long::BITS).unwrap_or(0) as libc::c_long;
    // SAFETY: `iovecs` points to `count` regions that stay valid for this
    // call, which reads or writes only within them.
    let moved = unsafe {
      libc::syscall(
        call,
        fd,
        iovecs,
        count as libc::c_int,
        low,
        high,
        flags | libc::RWF_NOWAIT,
      )
    };
    usize::try_from(moved).ok()
  }

  /// Drains all completions currently visible in the CQ ring, then enters
  /// via `try_wait` only while `sq.kflags` signals CQ overflow or pending
  /// task work (or when the ring uses `IOPOLL` without `SQPOLL`).
  fn drain_ring(&mut self, done: &mut Done<'_>) -> io::Result<usize> {
    let mut total = 0;
    loop {
      let Self { ring, pending, tries, fixed, provided_bufs, .. } = self;
      let Some(ring) = ring.as_mut() else {
        unreachable!("IoUring: draining with no ring");
      };
      let drained = ring.drain_ready(|completion| {
        Self::reap_in(
          pending,
          tries,
          fixed,
          provided_bufs,
          completion.into(),
          Some(&mut *done),
        );
      });
      total += drained;
      if !ring.cq_needs_enter() {
        break;
      }
      let Some(completion) = ring.try_wait()? else {
        break;
      };
      total += 1;
      self.reap(completion.into(), Some(&mut *done));
    }
    self.tries.record_direct_open_batch();
    Ok(total)
  }

  /// Makes the system call of an operation that never goes on the ring.
  fn execute_immediate(
    op: &Op,
    ftruncate_supported: bool,
    linkat_supported: bool,
  ) -> Option<isize> {
    Some(match op {
      Op::ReadlinkAt { dir_fd, path, buf, buf_len } => {
        unix_ops::readlinkat(dir_fd, path, *buf, *buf_len)
      }
      Op::GetCwd { out } => unix_ops::getcwd(*out),
      Op::ReadDir { .. } => unix_ops::read_dir(op, Self::read_dir_entries),
      Op::Spawn { spec } => unix_ops::spawn(spec),
      Op::Ftruncate { fd: OpFd::Os(fd), len } if !ftruncate_supported => {
        unix_ops::ftruncate(fd, *len)
      }
      Op::LinkAt { kind, source_dir_fd, source_path, new_dir_fd, new_path }
        if !linkat_supported =>
      {
        unix_ops::linkat(
          *kind,
          source_dir_fd,
          source_path,
          new_dir_fd,
          new_path,
        )
      }
      Op::SetTimes { target, accessed, modified } => {
        unix_ops::set_times(target, *accessed, *modified)
      }
      _ => return None,
    })
  }

  /// The `iovec` of an operation's one region, which `attempt` lowers on
  /// the stack rather than into the operation's native state.
  ///
  /// # Safety
  ///
  /// `region` points to a live region for as long as the returned `iovec`
  /// is used.
  #[inline]
  unsafe fn attempt_iovec<B: crate::backend::op::ByteSpan>(
    region: NonNull<B>,
  ) -> libc::iovec {
    // SAFETY: the caller keeps the region live.
    let region = unsafe { region.as_ref() };
    libc::iovec {
      iov_base: region.bytes_ptr().cast(),
      iov_len: region.bytes_len(),
    }
  }

  /// `attempt`'s try of a read or write over more than one region: the
  /// `iovec`s are lowered on the stack, no arena, and live only for the try.
  #[inline]
  fn attempt_rw<B: crate::backend::op::ByteSpan>(
    tries: &mut Tries,
    op: &Op,
    iovecs: NonNull<B>,
    iov_count: usize,
  ) -> Option<isize> {
    assert!(matches!(op, Op::Read { .. } | Op::Write { .. }));
    NativeRwState::from_raws(iovecs, iov_count).and_then(|mut state| {
      Self::try_here(tries, op, LoweredState::Rw(NonNull::from(&mut state)))
    })
  }

  /// Tries a single-buffer send with `MSG_DONTWAIT`, avoiding `NativeMsgState`.
  #[inline]
  fn attempt_send_one(
    fd: &crate::api::resource::Resource,
    msg: &crate::backend::op::MsgSend,
    flags: crate::backend::op::SendFlags,
  ) -> Option<isize> {
    assert_eq!(msg.buf_count.get(), 1);
    // SAFETY: the message's one buffer stays live until this call returns.
    let buf = unsafe { msg.bufs.as_ref() };
    let os_flags =
      crate::backend::native::send_flags(flags) | libc::MSG_DONTWAIT;
    let sent = match msg.to {
      None => {
        // SAFETY: `buf.ptr` is valid for reads of `buf.len` bytes.
        unsafe {
          libc::send(fd.as_raw_fd(), buf.ptr.as_ptr().cast(), buf.len, os_flags)
        }
      }
      Some(addr) => {
        let (storage, addr_len) =
          crate::backend::impls::sockaddr::socket_addr_to_storage(addr);
        // SAFETY: `buf.ptr` is valid for reads of `buf.len` bytes and
        // `storage` holds a valid socket address of length `addr_len`.
        unsafe {
          libc::sendto(
            fd.as_raw_fd(),
            buf.ptr.as_ptr().cast(),
            buf.len,
            os_flags,
            (&raw const storage).cast(),
            addr_len,
          )
        }
      }
    };
    (sent >= 0).then_some(sent)
  }
  fn flush_pending_closes(&mut self) {
    let Self { ring, fixed, needs_submit, .. } = self;
    if let Some(ring) = ring.as_mut() {
      fixed.flush_closes(ring, needs_submit);
    }
  }

  fn wait_indefinite(&mut self, done: &mut Done<'_>) -> io::Result<()> {
    loop {
      self.flush_pending_closes();
      if self.needs_submit {
        loop {
          match self.ring().submit_and_wait(1) {
            Ok(_) => break,
            Err(err) if err.raw() == libc::EINTR => continue,
            Err(err) => return Err(err.into()),
          }
        }
        self.needs_submit = false;
        self.flush_pending_closes();
      }
      if self.drain_ring(done)? == 0 {
        let completion = self.ring().wait()?;
        self.reap(completion.into(), Some(&mut *done));
        self.drain_ring(done)?;
      }
      if done.waiting() > 0 || self.pending.is_empty() {
        break;
      }
    }
    Ok(())
  }

  fn finish_chain_step(&mut self) {
    assert!(self.chain_remaining > 0);
    self.chain_remaining -= 1;
    self.chain_pushed += 1;
    if self.chain_remaining == 0 {
      self.chain_pushed = 0;
    }
  }

  fn push_raw_sqe(
    &mut self,
    key: OpKey,
    entry: Entry,
    flags: SqeFlags,
    in_flight: InFlightOp,
    in_chain: bool,
    done: &mut Done<'_>,
  ) -> bool {
    assert_op_user_data(key);
    let ring = self.ring();
    if !in_chain && ring.sq_space_left() == 0 {
      if let Err(err) = ring.submit() {
        Self::finish_here(done, key, -(err.raw() as isize));
        return false;
      }
      self.needs_submit = false;
    }
    let ring = self.ring();
    // SAFETY: the entry points into the operation's memory and step arena,
    // which remain valid until `key` is reported through `Done`.
    if let Err(err) =
      unsafe { ring.push_with_flags(entry, key.as_u64(), flags) }
    {
      Self::finish_here(done, key, -(err.raw() as isize));
      return false;
    }
    self.pending.insert(key, in_flight);
    self.needs_submit = true;
    if in_chain {
      self.finish_chain_step();
    }
    true
  }

  fn skip_refused_chain_step(&mut self) {
    if self.chain_pushed > 0 {
      self.ring().clear_last_sqe_link_flags();
      self.chain_pushed = 0;
    }
    self.chain_remaining = self.chain_remaining.saturating_sub(1);
  }

  fn finish_plain_now(
    &mut self,
    op: &Op,
    lowered: LoweredState,
    attempted: bool,
  ) -> Option<isize> {
    if matches!(op, Op::Nop) {
      return Some(0);
    }
    if matches!(lowered, LoweredState::Stat) {
      return Some(Self::stat_here(op));
    }
    if !attempted
      && let Some(result) =
        Self::here(&mut self.tries, op, lowered, self.config)
    {
      return Some(result);
    }
    Self::execute_immediate(op, self.ftruncate_supported, self.linkat_supported)
  }

  fn start_op(
    &mut self,
    queued: Queued<'_>,
    edge: ChainEdge,
    in_chain: bool,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    let uses_direct = queued.as_op().has_direct_fd();
    if (uses_direct || edge.target_slot.is_some()) && !self.fixed.enabled {
      if in_chain {
        self.skip_refused_chain_step();
      }
      return queued.refuse(-(libc::ENOTSUP as isize));
    }
    let inline_stat = !in_chain && self.config.inline_blocking_ops;
    let lowered = LoweredState::lower_in(
      queued.as_op(),
      inline_stat,
      step_arena,
      self.single_socket,
      self.single_rw,
    );
    let refused = match &lowered {
      Err(err) => Some(crate::backend::impls::syscall::neg_errno(err)),
      Ok(_) => Self::validate_op(queued.as_op()),
    };
    let (Ok(lowered), None) = (lowered, refused) else {
      if in_chain {
        self.skip_refused_chain_step();
      }
      return queued.refuse(refused.unwrap_or(-(libc::EIO as isize)));
    };

    let plain = !in_chain && edge.target_slot.is_none() && !uses_direct;
    let attempted = queued.was_attempted();
    let (started, key, op) = queued.begin();
    if plain && let Some(result) = self.finish_plain_now(op, lowered, attempted)
    {
      Self::finish_here(done, key, result);
      return started;
    }

    lowered.prepare();
    let (async_flag, sync_direct_open) = self.tries.open_async_flag(op, plain);
    let flags = Self::sqe_flags_for(op, edge.link, async_flag);
    let entry = lowered.create_entry(op, edge);
    let keep =
      PendingKeep::take(op, edge.target_slot.is_some(), sync_direct_open);
    if self.push_raw_sqe(
      key,
      entry,
      flags,
      InFlightOp { keep, lowered },
      in_chain,
      done,
    ) && sync_direct_open
    {
      self.tries.start_sync_direct_open();
    }
    started
  }

  fn step_linkable(&self, step: ChainStepDesc, has_next: bool) -> bool {
    if (step.uses_direct || step.creates_direct) && !self.fixed.enabled {
      return false;
    }
    match step.op {
      OpTag::Send => {
        !(has_next && matches!(step.link, LinkFlag::Soft))
          || self.send_waitall_supported
      }
      // Linux 6.12's `io_uring/fs.c` (`io_unlinkat`, `io_mkdirat`,
      // `io_renameat`) does not set `REQ_F_FAIL` on error, so an outgoing
      // soft link (`IOSQE_IO_LINK`) would fail to cancel the successor.
      OpTag::UnlinkAt | OpTag::MkdirAt | OpTag::RenameAt => {
        !(has_next && matches!(step.link, LinkFlag::Soft))
      }
      // `IORING_OP_STATX` rejects `IOSQE_FIXED_FILE` with `EBADF` and does
      // not set `REQ_F_FAIL` on soft links on Linux 6.12.
      OpTag::Stat => {
        !step.uses_direct && !(has_next && matches!(step.link, LinkFlag::Soft))
      }
      OpTag::Ftruncate => self.ftruncate_supported,
      OpTag::Bind => self.bind_supported,
      OpTag::Listen => self.listen_supported,
      OpTag::ReadDir
      | OpTag::ReadlinkAt
      | OpTag::GetCwd
      | OpTag::Spawn
      | OpTag::LinkAt
      | OpTag::SetTimes => false,
      _ => true,
    }
  }

  fn reserve_sqes(&mut self, len: usize) -> bool {
    self.flush_pending_closes();
    let Some(ring) = self.ring.as_mut() else {
      return false;
    };
    if ring.sq_space_left() >= len {
      return true;
    }
    if ring.submit().is_err() {
      return false;
    }
    self.needs_submit = false;
    ring.sq_space_left() >= len
  }
  fn attempt_speculative(&mut self, op: &Op) -> Option<isize> {
    if !self.config.speculative_nowait {
      return None;
    }
    match op {
      Op::Read {
        fd: OpFd::Os(fd),
        iovecs,
        iov_count: 1,
        offset: Some(offset),
        ..
      } if Self::validate_op(op).is_none() => {
        // SAFETY: the op's one region stays live until this call returns.
        let one = unsafe { Self::attempt_iovec(*iovecs) };
        self.tries.make(op, || Self::read_here(fd.as_raw_fd(), &[one], *offset))
      }
      Op::Write {
        fd: OpFd::Os(fd),
        iovecs,
        iov_count: 1,
        offset: Some(offset),
        flags,
      } if Self::validate_op(op).is_none() => {
        // SAFETY: as above.
        let one = unsafe { Self::attempt_iovec(*iovecs) };
        self.tries.make(op, || {
          Self::write_here(fd.as_raw_fd(), &[one], *offset, *flags)
        })
      }
      Op::Read {
        fd: OpFd::Os(_), iovecs, iov_count, offset: Some(_), ..
      } if Self::validate_op(op).is_none() => {
        Self::attempt_rw(&mut self.tries, op, *iovecs, *iov_count)
      }
      Op::Write {
        fd: OpFd::Os(_), iovecs, iov_count, offset: Some(_), ..
      } if Self::validate_op(op).is_none() => {
        Self::attempt_rw(&mut self.tries, op, *iovecs, *iov_count)
      }
      Op::Send { fd: OpFd::Os(fd), msg, flags } if msg.buf_count.get() == 1 => {
        Self::attempt_send_one(fd, msg, *flags)
      }
      _ => None,
    }
  }
}

impl IoBackend for IoUring {
  fn attempt(&mut self, offered: Offered<'_>) -> Attempted {
    let op = offered.as_op();
    let result = match op {
      Op::Nop => Some(0),
      Op::Stat { .. } if self.config.inline_blocking_ops => {
        Some(Self::stat_here(op))
      }
      Op::OpenAt { .. }
        if (self.config.inline_blocking_ops
          || self.config.speculative_nowait)
          && Self::validate_op(op).is_none() =>
      {
        Self::here(&mut self.tries, op, LoweredState::Path, self.config)
      }
      Op::UnlinkAt { .. }
      | Op::MkdirAt { .. }
      | Op::RenameAt { .. }
      | Op::LinkAt { .. }
        if self.config.inline_blocking_ops =>
      {
        Self::here(&mut self.tries, op, LoweredState::Path, self.config)
      }
      Op::Socket { .. } | Op::Bind { .. } | Op::Listen { .. }
        if self.config.inline_blocking_ops =>
      {
        Self::net_here(op)
      }
      Op::ReadDir { .. } | Op::ReadlinkAt { .. } | Op::GetCwd { .. } => {
        Self::execute_immediate(
          op,
          self.ftruncate_supported,
          self.linkat_supported,
        )
      }
      Op::Ftruncate { fd: OpFd::Os(_), .. }
        if !self.ftruncate_supported && Self::validate_op(op).is_none() =>
      {
        Self::execute_immediate(op, false, self.linkat_supported)
      }
      Op::LinkAt { .. } if !self.linkat_supported => {
        Self::execute_immediate(op, self.ftruncate_supported, false)
      }
      Op::SetTimes { .. } if Self::validate_op(op).is_none() => {
        Self::execute_immediate(
          op,
          self.ftruncate_supported,
          self.linkat_supported,
        )
      }
      _ => self.attempt_speculative(op),
    };
    match result {
      // SAFETY: the kernel never saw a request, so nothing but this thread
      // had the operation's addresses, and this thread is done with them.
      // The result is the system call's own.
      Some(result) => unsafe { offered.finish(result) },
      None => offered.decline(),
    }
  }

  fn init(&mut self, cap: usize) -> io::Result<()> {
    self.init_in(cap, AllocHandle::global())
  }

  fn init_in(&mut self, cap: usize, alloc: AllocHandle) -> io::Result<()> {
    let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
    let pending = PerOp::try_new_in(cap, alloc.clone()).map_err(oom)?;
    let base =
      lio_uring::Params { sq_entries: cap as u32, ..Default::default() };
    let params = if self.config.deferred_completions {
      base.deferred_taskrun()
    } else {
      base.coop_taskrun()
    };
    let mut ring =
      Self::create_ring_with_params(params, LioUring::with_params)?;
    self.single_socket = ring.supports_opcodes(&[Send::CODE, Recv::CODE]);
    self.single_rw = ring.supports_opcodes(&[Read::CODE, Write::CODE]);
    self.ftruncate_supported = ring.supports_opcodes(&[Ftruncate::CODE]);
    self.linkat_supported =
      ring.supports_opcodes(&[LinkAt::CODE, SymlinkAt::CODE]);
    // MSG_WAITALL short-send link failure landed in Linux 5.18; IORING_OP_SOCKET
    // landed in 5.19 and serves as a probeable floor.
    self.send_waitall_supported = ring.supports_opcodes(&[Socket::CODE]);
    self.bind_supported = ring.supports_opcodes(&[Bind::CODE]);
    self.listen_supported = ring.supports_opcodes(&[Listen::CODE]);
    self.multishot_accept =
      ring.supports_opcodes(&[AcceptMulti::CODE, Socket::CODE]);
    self.fixed.init(&mut ring, cap, self.config.fixed_files_cap, &alloc);
    self.provided_bufs.init(&mut ring, cap, &alloc);
    self.tries.cold.reset_in(alloc.clone());
    self.ring = Some(ring);
    self.needs_submit = false;
    self.chain_remaining = 0;
    self.chain_pushed = 0;
    self.pending = pending;
    self.alloc = alloc;
    Ok(())
  }

  fn start(
    &mut self,
    queued: Queued<'_>,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    self.start_op(queued, ChainEdge::default(), false, step_arena, done)
  }

  fn cancel(&mut self, key: OpKey, _done: &mut Done<'_>) {
    let Some(entry) = self.pending.get(key) else {
      return;
    };
    if matches!(entry.keep, PendingKeep::CloseDirect) {
      return;
    }
    let ring = self.ring();
    if ring.sq_space_left() == 0 && ring.submit().is_err() {
      return;
    }
    let entry = AsyncCancel::new(key.as_u64()).build();
    // SAFETY: a cancellation request references no memory.
    if unsafe { ring.push(entry, CANCEL_USER_DATA) }.is_ok() {
      self.needs_submit = true;
    }
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Done<'_>,
  ) -> io::Result<()> {
    self.flush_pending_closes();
    if done.waiting() > 0 {
      return Ok(());
    }

    match timeout {
      None => self.wait_indefinite(done)?,
      Some(d) if d.is_zero() => {
        if self.needs_submit {
          self.ring().submit()?;
          self.needs_submit = false;
          self.flush_pending_closes();
        }
        self.drain_ring(done)?;
      }
      Some(d) => {
        let first = self.ring().submit_and_wait_timeout(d)?;
        self.needs_submit = false;
        self.flush_pending_closes();
        if let Some(completion) = first {
          self.reap(completion.into(), Some(&mut *done));
          self.drain_ring(done)?;
        } else {
          self.tries.record_direct_open_batch();
        }
      }
    }

    Ok(())
  }

  fn resource_close(&self) -> crate::api::resource::ResourceClose {
    crate::api::resource::ResourceClose::native()
  }

  fn direct_fds(&mut self) -> Option<&mut dyn DirectFdBackend> {
    self.fixed.enabled.then_some(self)
  }

  fn chains(&mut self) -> Option<&mut dyn ChainBackend> {
    self.ring.is_some().then_some(self)
  }

  fn multishot(&mut self) -> Option<&mut dyn MultishotBackend> {
    self.ring.is_some().then_some(self)
  }

  fn buf_rings(&mut self) -> Option<&mut dyn BufRingBackend> {
    self.provided_bufs.enabled.then_some(self)
  }
}

impl DirectFdBackend for IoUring {
  fn alloc_slot(&mut self) -> Option<FixedSlot> {
    // SAFETY: `FixedFiles::alloc` hands out an unused registered fixed slot
    // owned by this ring until released or scheduled for close.
    self.fixed.alloc().map(|raw| unsafe { FixedSlot::from_raw(raw) })
  }

  fn release_slot(&mut self, slot: FixedSlot) {
    self.fixed.release(slot.raw());
  }

  fn schedule_close(&mut self, slot: FixedSlot) {
    let Self { ring, fixed, needs_submit, .. } = self;
    if let Some(ring) = ring.as_mut() {
      fixed.schedule_close(ring, needs_submit, slot.raw());
    }
  }

  fn start_create(
    &mut self,
    op: Queued<'_>,
    target_slot: FixedSlot,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    let edge =
      ChainEdge { link: LinkFlag::None, target_slot: Some(target_slot) };
    self.start_op(op, edge, false, step_arena, done)
  }

  fn start_close(
    &mut self,
    pending: PendingOp,
    slot: FixedSlot,
    done: &mut Done<'_>,
  ) -> Started {
    if !self.fixed.enabled {
      return pending.refuse(-(libc::ENOTSUP as isize));
    }
    let (started, key) = pending.begin();
    let entry = Close::new(0).file_index(Some(slot.raw())).build();
    self.push_raw_sqe(
      key,
      entry,
      SqeFlags::NONE,
      InFlightOp {
        keep: PendingKeep::CloseDirect,
        lowered: LoweredState::Plain,
      },
      false,
      done,
    );
    started
  }
}

impl ChainBackend for IoUring {
  fn prepare_chain(&mut self, steps: &[ChainStepDesc]) -> bool {
    if self.ring.is_none() || self.chain_remaining != 0 {
      return false;
    }
    let mut sqes = 0usize;
    for (idx, &step) in steps.iter().enumerate() {
      let has_next = idx + 1 < steps.len();
      if !self.step_linkable(step, has_next) {
        return false;
      }
      sqes += 1 + usize::from(step.has_timeout);
    }
    if !self.reserve_sqes(sqes) {
      return false;
    }
    self.chain_remaining = sqes;
    self.chain_pushed = 0;
    true
  }

  fn start_chained(
    &mut self,
    op: Queued<'_>,
    edge: ChainEdge,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    self.start_op(op, edge, true, step_arena, done)
  }

  fn start_link_timeout(
    &mut self,
    pending: PendingOp,
    duration: Duration,
    link: LinkFlag,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    let (started, key) = pending.begin();
    let ts = KernelTimespec {
      tv_sec: duration.as_secs().min(i64::MAX as u64) as i64,
      tv_nsec: i64::from(duration.subsec_nanos()),
    };
    let ts = NonNull::from(step_arena.alloc(ts));
    let entry = LinkTimeout::new(ts.as_ptr()).build();
    self.push_raw_sqe(
      key,
      entry,
      Self::link_sqe_flags(link),
      InFlightOp {
        keep: PendingKeep::LinkTimeout,
        lowered: LoweredState::LinkTimeout(ts),
      },
      true,
      done,
    );
    started
  }

  fn start_close_direct(
    &mut self,
    pending: PendingOp,
    slot: FixedSlot,
    link: LinkFlag,
    done: &mut Done<'_>,
  ) -> Started {
    if !self.fixed.enabled {
      self.abort_chain();
      return pending.refuse(-(libc::ENOTSUP as isize));
    }
    let (started, key) = pending.begin();
    let entry = Close::new(0).file_index(Some(slot.raw())).build();
    self.push_raw_sqe(
      key,
      entry,
      Self::link_sqe_flags(link),
      InFlightOp {
        keep: PendingKeep::CloseDirect,
        lowered: LoweredState::Plain,
      },
      true,
      done,
    );
    started
  }

  fn abort_chain(&mut self) {
    if self.chain_remaining > 0 {
      if self.chain_pushed > 0 {
        self.ring().clear_last_sqe_link_flags();
      }
      self.chain_remaining = 0;
      self.chain_pushed = 0;
    }
  }
}

impl MultishotBackend for IoUring {
  fn supports_accept(&mut self, direct: bool) -> bool {
    if direct {
      self.multishot_accept
        && self.fixed.enabled
        && self.fixed.alloc_range_enabled
    } else {
      self.multishot_accept
    }
  }

  fn start_accept_multi(
    &mut self,
    pending: PendingOp,
    fd: OpFd,
    direct: bool,
    done: &mut Done<'_>,
  ) -> Started {
    let uses_direct = fd.as_direct().is_some();
    if !self.supports_accept(direct) || (uses_direct && !self.fixed.enabled) {
      return pending.refuse(-(libc::ENOTSUP as isize));
    }
    let (started, key) = pending.begin();
    let entry =
      AcceptMulti::new(Self::sqe_fd(&fd)).allocate_file_index(direct).build();
    let flags = if uses_direct { SqeFlags::FIXED_FILE } else { SqeFlags::NONE };
    let keep = PendingKeep::AcceptMulti { _resource: fd.into_os() };
    self.push_raw_sqe(
      key,
      entry,
      flags,
      InFlightOp { keep, lowered: LoweredState::Plain },
      false,
      done,
    );
    started
  }
}

impl BufRingBackend for IoUring {
  fn default_buf_group(&mut self) -> u16 {
    self.provided_bufs.bgid
  }

  fn take_buf(
    &mut self,
    buf_group: u16,
    buf_id: u16,
    len: usize,
  ) -> Option<ProvidedBuf> {
    self.provided_bufs.take(buf_group, buf_id, len)
  }

  fn return_buf(&mut self, buf_group: u16, buf_id: u16) {
    self.provided_bufs.return_buf(buf_group, buf_id);
  }

  fn start_recv_multi(
    &mut self,
    pending: PendingOp,
    fd: OpFd,
    buf_group: u16,
    flags: RecvFlags,
    done: &mut Done<'_>,
  ) -> Started {
    let uses_direct = fd.as_direct().is_some();
    if !self.provided_bufs.has_group(buf_group)
      || (uses_direct && !self.fixed.enabled)
    {
      return pending.refuse(-(libc::ENOTSUP as isize));
    }
    let (started, key) = pending.begin();
    let entry = RecvMulti::new(Self::sqe_fd(&fd), buf_group)
      .flags(crate::backend::native::recv_flags(flags))
      .build();
    let sqe_flags =
      if uses_direct { SqeFlags::FIXED_FILE } else { SqeFlags::NONE };
    let keep = PendingKeep::RecvMulti { _resource: fd.into_os() };
    self.push_raw_sqe(
      key,
      entry,
      sqe_flags,
      InFlightOp { keep, lowered: LoweredState::Plain },
      false,
      done,
    );
    started
  }
}
