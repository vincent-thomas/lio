#![allow(clippy::undocumented_unsafe_blocks)]

//! `lio`-provided [`IoBackend`] impl for `io_uring`.

use std::io;
use std::mem;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use bumpalo::Bump;
use lio_uring::{
  Entry, Errno, LioUring, SqeFlags,
  operation::{
    Accept, AsyncCancel, Bind, Connect, Fsync, LinkAt, Listen, MkDirAt, Nop,
    OpenAt, Readv, Recv, RecvMsg, RenameAt, Send, SendMsg, Shutdown, Socket,
    SymlinkAt, UnlinkAt, Writev,
  },
};

use crate::backend::{
  Attempted, Done, IoBackend, Offered, OpKey, PerOp, Queued, Started,
  impls::{
    iovec::fill_iovecs,
    unix_stat::{file_type_from_dirent_dtype, file_type_from_mode},
  },
  op::{DirEntryRef, LinkKind, Op, ReadDirResult, is_valid_file_offset},
};

const STATX_BASIC_STATS: u32 = 0x0000_07ff;
/// `user_data` of cancellation requests. Their completions are not
/// operations, and no operation's key is this value: its slot would be
/// `u32::MAX - 1`.
const CANCEL_USER_DATA: u64 = u64::MAX - 1;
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

/// One request the ring has: what the kernel's completion is matched to.
#[derive(Debug)]
struct PendingOp {
  /// Holds the operation's resources until the kernel reports the request.
  op: Op,
  lowered: LoweredState,
}

#[derive(Debug)]
struct NativeMsgState {
  iovecs: [libc::iovec; crate::buf::MAX_IOV_COUNT],
  iov_count: usize,
  addr: Option<(libc::sockaddr_storage, libc::socklen_t)>,
  from_out: Option<std::ptr::NonNull<crate::backend::op::SocketAddrBuf>>,
  hdr: libc::msghdr,
}

#[derive(Debug)]
struct NativePathState {
  path1: CPath,
  path2: Option<CPath>,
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
  iovecs: [libc::iovec; crate::buf::MAX_IOV_COUNT],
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

#[derive(Debug)]
struct NativeStatState {
  statx: lio_uring::statx,
  out: std::ptr::NonNull<crate::backend::op::FileStat>,
  path: Option<CPath>,
}

impl NativeStatState {
  fn new(out: std::ptr::NonNull<crate::backend::op::FileStat>) -> Self {
    // SAFETY: `statx` is a POD output struct written by the kernel before
    // being read during finalize.
    Self { statx: unsafe { mem::zeroed() }, out, path: None }
  }

  fn with_path(
    out: std::ptr::NonNull<crate::backend::op::FileStat>,
    path: CPath,
  ) -> Self {
    // SAFETY: `statx` is a POD output struct written by the kernel before
    // being read during finalize.
    Self { statx: unsafe { mem::zeroed() }, out, path: Some(path) }
  }

  fn finalize(&self) {
    let file_type = file_type_from_mode(self.statx.stx_mode as u32);

    // SAFETY: `out` was provided by the caller as writable output storage and
    // remains valid until the operation is finalized.
    unsafe {
      *self.out.as_ptr() = crate::backend::op::FileStat {
        file_type,
        size: self.statx.stx_size,
        permissions: (self.statx.stx_mode as u32) & 0o7777,
        mode: self.statx.stx_mode as u32,
        nlink: self.statx.stx_nlink as u64,
        uid: self.statx.stx_uid,
        gid: self.statx.stx_gid,
      };
    }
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

/// A NUL-terminated path the operation holds.
#[derive(Debug, Clone, Copy)]
struct CPath(NonNull<libc::c_char>);

impl CPath {
  fn as_ptr(self) -> *const libc::c_char {
    self.0.as_ptr()
  }
}

#[derive(Debug, Clone, Copy)]
enum LoweredState {
  Plain,
  SingleMsg { ptr: NonNull<u8>, len: u32 },
  Rw(NonNull<NativeRwState>),
  Msg(NonNull<NativeMsgState>),
  Socket(NonNull<NativeSocketState>),
  Stat(NonNull<NativeStatState>),
  Path(NonNull<NativePathState>),
}

impl LoweredState {
  /// Where the kernel reads `path`: in place. A `CString` keeps its bytes
  /// where they are when it moves, and the operation that holds it is kept
  /// until the kernel reports the request.
  fn c_path(path: &std::ffi::CStr) -> CPath {
    CPath(NonNull::from(path).cast())
  }

  fn lower_in(op: &Op, arena: &Bump, single_socket: bool) -> io::Result<Self> {
    Ok(match op {
      Op::Read { iovecs, iov_count, .. } => {
        let state = NativeRwState::from_raws(*iovecs, *iov_count)
          .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        Self::Rw(NonNull::from(arena.alloc(state)))
      }
      Op::Write { iovecs, iov_count, .. } => {
        let state = NativeRwState::from_raws(*iovecs, *iov_count)
          .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        Self::Rw(NonNull::from(arena.alloc(state)))
      }
      Op::Recv { msg, .. } => {
        // The non-vectored opcode needs no native msghdr or iovec storage.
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
        // Keep addressed and oversized messages on the general sendmsg path.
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
      // The kernel copies the address at submission time, so it has to live
      // in the arena rather than on the stack of `create_entry`.
      Op::Connect { addr, .. } | Op::Bind { addr, .. } => Self::Socket(
        NonNull::from(arena.alloc(NativeSocketState::from_addr(addr)?)),
      ),
      Op::Stat { target, out } => {
        let state = match target {
          crate::backend::op::StatTarget::Path { path, .. } => {
            let path_cstr = Self::c_path(path);
            NativeStatState::with_path(*out, path_cstr)
          }
          crate::backend::op::StatTarget::Fd { .. } => {
            NativeStatState::new(*out)
          }
        };
        Self::Stat(NonNull::from(arena.alloc(state)))
      }
      Op::OpenAt { path, .. }
      | Op::UnlinkAt { path, .. }
      | Op::MkdirAt { path, .. } => {
        let path1 = Self::c_path(path);
        Self::Path(NonNull::from(
          arena.alloc(NativePathState { path1, path2: None }),
        ))
      }
      Op::RenameAt { old_path, new_path, .. }
      | Op::LinkAt { source_path: old_path, new_path, .. } => {
        let path1 = Self::c_path(old_path);
        let path2 = Some(Self::c_path(new_path));
        Self::Path(NonNull::from(arena.alloc(NativePathState { path1, path2 })))
      }
      _ => Self::Plain,
    })
  }

  fn create_entry(self, op: &Op) -> Entry {
    match self {
      Self::Plain => IoUring::create_plain_entry(op),
      Self::SingleMsg { ptr, len } => match op {
        Op::Recv { fd, flags, .. } => {
          Recv::new(fd.as_raw_fd(), ptr.as_ptr(), len)
            .flags(crate::backend::native::recv_flags(*flags))
            .build()
        }
        Op::Send { fd, flags, .. } => {
          Send::new(fd.as_raw_fd(), ptr.as_ptr(), len)
            .flags(crate::backend::native::send_flags(*flags))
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
        IoUring::create_msg_entry(op, unsafe { state.as_ref() })
      }
      Self::Socket(state) => {
        // SAFETY: `state` points into the bump arena backing this lowered op
        // and remains valid until submission finishes.
        IoUring::create_socket_entry(op, unsafe { state.as_ref() })
      }
      Self::Stat(_) => {
        unreachable!("a stat is performed on this thread, not on the ring")
      }
      Self::Path(state) => {
        // SAFETY: `state` points into the bump arena backing this lowered op
        // and remains valid until submission finishes.
        IoUring::create_path_entry(op, unsafe { state.as_ref() })
      }
    }
  }

  fn finalize(self, result: i32) {
    if result < 0 {
      return;
    }
    match self {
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

#[derive(Default)]
pub struct IoUring {
  ring: Option<LioUring>,
  needs_submit: bool,
  single_socket: bool,
  deferred_completions: bool,
  /// The requests the ring has, by the key that is their `user_data`.
  pending: PerOp<PendingOp>,
  profile: Option<IoUringProfile>,
  /// What an operation is lowered to while it is attempted: nothing in it
  /// outlives the attempt.
  scratch: Bump,
  /// Which operations are worth trying on this thread: see `try_here`.
  tries: Tries,
}

/// The longest run of operations of one kind that `TryGate` sends straight
/// to the ring: 1 in 65 is still tried while the tries keep failing.
const MAX_TRY_BACKOFF: u16 = 64;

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
/// 2^(n-1) operations of the kind, up to `MAX_TRY_BACKOFF`, go straight to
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
      self.backoff = self.backoff.saturating_mul(2).clamp(1, MAX_TRY_BACKOFF);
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
      Op::Read { fd, offset: Some(offset), .. } => {
        if self.cold.take(fd.as_raw_fd()) {
          return None;
        }
        if *offset == 0 { &mut self.file_starts } else { &mut self.reads }
      }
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
#[derive(Debug, Default)]
struct ColdFiles {
  words: Vec<u64>,
}

impl ColdFiles {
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

#[derive(Debug, Default)]
struct IoUringProfile {
  started_ops: usize,
  refused_ops: usize,
  nop_ops: usize,
  immediate_ops: usize,
  submitted_ops: usize,
  lower_time: Duration,
  immediate_time: Duration,
  push_time: Duration,
}

impl Drop for IoUring {
  fn drop(&mut self) {
    self.drain_in_flight();
    let Some(profile) = &self.profile else {
      return;
    };
    eprintln!(
      "io_uring-profile started_ops={} refused_ops={} nop_ops={} immediate_ops={} submitted_ops={} lower_ms={:.3} immediate_ms={:.3} push_ms={:.3}",
      profile.started_ops,
      profile.refused_ops,
      profile.nop_ops,
      profile.immediate_ops,
      profile.submitted_ops,
      profile.lower_time.as_secs_f64() * 1000.0,
      profile.immediate_time.as_secs_f64() * 1000.0,
      profile.push_time.as_secs_f64() * 1000.0,
    );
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
  pub fn with_deferred_completions() -> Self {
    let mut backend = Self::default();
    backend.deferred_completions = true;
    backend
  }

  fn create_ring_with(
    cap: u32,
    mut initialize: impl FnMut(lio_uring::Params) -> Result<LioUring, Errno>,
  ) -> io::Result<LioUring> {
    let params = lio_uring::Params { sq_entries: cap, ..Default::default() };
    // The driver is thread-local. Defer completion work until it explicitly
    // checks the ring, so a batch submission is not interrupted per completion.
    let ring =
      initialize(params.clone().deferred_taskrun()).or_else(|err| {
        // Old kernels reject unsupported setup flags. Preserve their original
        // behavior, but do not mask resource/permission failures with retries.
        if err.raw() == libc::EINVAL { initialize(params) } else { Err(err) }
      })?;
    Ok(ring)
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
    Self::default()
  }

  /// Cancels every operation still in the kernel and waits for their
  /// completions. Closing the ring alone does not wait: a request running on
  /// an io-wq worker (blocking file or pipe I/O) could still write into op
  /// memory after its owner freed it.
  ///
  /// The driver has done this already, through `cancel` and `wait`, before
  /// it drops a backend. This is for a backend dropped on its own.
  fn drain_in_flight(&mut self) {
    if self.ring.is_none() || self.pending.is_empty() {
      return;
    }
    let keys: Vec<OpKey> = self.pending.keys().collect();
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
    while !self.pending.is_empty() {
      let remaining = deadline.saturating_duration_since(Instant::now());
      if remaining.is_zero() || self.ring().submit().is_err() {
        break;
      }
      match self.ring().wait_timeout(remaining.min(Duration::from_millis(100)))
      {
        Ok(Some(completion)) => {
          self.reap(completion.user_data(), completion.result(), None)
        }
        Ok(None) => continue,
        Err(_) => break,
      }
      while let Ok(Some(completion)) = self.ring().try_wait() {
        self.reap(completion.user_data(), completion.result(), None);
      }
    }

    if !self.pending.is_empty() {
      // Some request outlived the grace period. Keep the state it points
      // into alive rather than free it under the kernel.
      mem::forget(mem::take(&mut self.pending));
    }
  }

  /// Takes one completion of the ring. `done` is `None` when the backend is
  /// being dropped: nobody is left to report to.
  #[inline]
  fn reap(&mut self, user_data: u64, result: i32, done: Option<&mut Done<'_>>) {
    Self::reap_in(&mut self.pending, &mut self.tries, user_data, result, done);
  }

  /// [`reap`](Self::reap), with the ring borrowed elsewhere.
  #[inline]
  fn reap_in(
    pending: &mut PerOp<PendingOp>,
    tries: &mut Tries,
    user_data: u64,
    result: i32,
    done: Option<&mut Done<'_>>,
  ) {
    if user_data == CANCEL_USER_DATA {
      // The cancelled operation reports through its own completion.
      return;
    }
    let key = OpKey::from_u64(user_data);
    let Some(pending) = pending.take(key) else {
      return;
    };
    pending.lowered.finalize(result);
    // Only an open whose try failed goes on the ring: see `Tries`.
    if let Op::OpenAt { .. } = pending.op {
      tries.opened(result as isize, true);
    }
    let Some(done) = done else {
      return;
    };
    // SAFETY: this is the request's own completion, so the kernel is done
    // with its memory, and the result is the kernel's. The kernel reports
    // a request it stopped with `ECANCELED`, and nothing else that way.
    unsafe {
      if result == -libc::ECANCELED {
        done.cancelled(key, result as isize)
      } else {
        done.complete(key, result as isize)
      }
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
  /// `MAX_FILE_OFFSET`, so an absolute offset never reaches that value.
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
    let result = (|| {
      let mut written = 0usize;
      let mut raw_written = 0usize;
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
    })();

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

  fn validate_op(op: &Op) -> Option<isize> {
    match op {
      Op::Read { offset, .. } | Op::Write { offset, .. }
        if !is_valid_file_offset(*offset) =>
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

  fn create_path_entry(op: &Op, state: &NativePathState) -> Entry {
    match op {
      Op::OpenAt { dir_fd, flags, mode, .. } => {
        OpenAt::new(dir_fd.as_raw_fd(), state.path1.as_ptr())
          // Invalid flags were rejected by `validate_op`.
          .flags(crate::backend::native::open_flags(*flags).unwrap_or(0))
          .mode(crate::backend::native::file_mode(*mode))
          .build()
      }
      Op::UnlinkAt { dir_fd, kind, .. } => {
        let flags = match kind {
          crate::backend::op::UnlinkKind::File => 0,
          crate::backend::op::UnlinkKind::Directory => libc::AT_REMOVEDIR,
        };
        UnlinkAt::new(dir_fd.as_raw_fd(), state.path1.as_ptr())
          .flags(flags)
          .build()
      }
      Op::RenameAt { old_dir_fd, new_dir_fd, .. } => {
        let Some(path2) = state.path2.as_ref() else {
          unreachable!("RenameAt must have path2");
        };
        RenameAt::new(
          old_dir_fd.as_raw_fd(),
          state.path1.as_ptr(),
          new_dir_fd.as_raw_fd(),
          path2.as_ptr(),
        )
        .build()
      }
      Op::MkdirAt { dir_fd, mode, .. } => {
        MkDirAt::new(dir_fd.as_raw_fd(), state.path1.as_ptr())
          .mode(crate::backend::native::file_mode(*mode))
          .build()
      }
      Op::LinkAt { kind, source_dir_fd, new_dir_fd, .. } => {
        let Some(path2) = state.path2.as_ref() else {
          unreachable!("LinkAt must have path2");
        };
        match kind {
          LinkKind::Hard => LinkAt::new(
            source_dir_fd.as_raw_fd(),
            state.path1.as_ptr(),
            new_dir_fd.as_raw_fd(),
            path2.as_ptr(),
          )
          .build(),
          LinkKind::Soft => SymlinkAt::new(
            new_dir_fd.as_raw_fd(),
            state.path1.as_ptr(),
            path2.as_ptr(),
          )
          .build(),
        }
      }
      _ => unreachable!("create_path_entry called with non-path operation"),
    }
  }

  fn create_plain_entry(op: &Op) -> Entry {
    match op {
      Op::Nop => Nop::new().build(),
      Op::OpenAt { .. }
      | Op::UnlinkAt { .. }
      | Op::RenameAt { .. }
      | Op::MkdirAt { .. }
      | Op::LinkAt { .. } => {
        unreachable!("path operations must use create_path_entry")
      }
      Op::Socket { domain, ty, proto } => {
        let Ok((domain, ty, proto)) =
          crate::backend::impls::sockaddr::socket_to_raw(*domain, *ty, *proto)
        else {
          unreachable!("socket op must be validated before entry creation");
        };
        Socket::new(domain, ty, proto).build()
      }
      Op::Stat { .. } => {
        unreachable!("lowered stat op must not use plain entry creation")
      }
      Op::ReadlinkAt { .. } | Op::GetCwd { .. } | Op::ReadDir { .. } => {
        unreachable!("immediate-only op must not build an io_uring entry")
      }
      #[cfg(unix)]
      Op::Spawn { .. } => {
        unreachable!("immediate-only op must not build an io_uring entry")
      }
      Op::Bind { .. } => {
        unreachable!("bind must build its entry from lowered socket state")
      }
      Op::Listen { fd, backlog } => {
        Listen::new(fd.as_raw_fd(), *backlog).build()
      }
      Op::Shutdown { fd, how } => {
        let how = match how {
          crate::backend::op::ShutdownHow::Read => libc::SHUT_RD,
          crate::backend::op::ShutdownHow::Write => libc::SHUT_WR,
          crate::backend::op::ShutdownHow::Both => libc::SHUT_RDWR,
        };
        Shutdown::new(fd.as_raw_fd(), how).build()
      }
      Op::Fsync { fd } => Fsync::new(fd.as_raw_fd()).build(),
      Op::Read { .. }
      | Op::Write { .. }
      | Op::Recv { .. }
      | Op::Send { .. }
      | Op::Accept { .. }
      | Op::Connect { .. } => {
        unreachable!("lowered op must not use plain entry creation")
      }
    }
  }

  fn create_rw_entry(op: &Op, native_rw: &NativeRwState) -> Entry {
    match op {
      // `ReadFlags` has no flags yet, so there are none to apply.
      Op::Read { fd, iov_count, offset, .. } => {
        Readv::new(fd.as_raw_fd(), native_rw.iovecs.as_ptr(), *iov_count as u32)
          .offset(Self::io_offset(*offset))
          .build()
      }
      Op::Write { fd, iov_count, offset, flags, .. } => Writev::new(
        fd.as_raw_fd(),
        native_rw.iovecs.as_ptr(),
        *iov_count as u32,
      )
      .offset(Self::io_offset(*offset))
      .rw_flags(crate::backend::native::write_flags(*flags))
      .build(),
      _ => unreachable!("rw entry requires read/write op"),
    }
  }

  fn create_msg_entry(op: &Op, native_msg: &NativeMsgState) -> Entry {
    match op {
      Op::Recv { fd, flags, .. } => RecvMsg::new(
        fd.as_raw_fd(),
        (&native_msg.hdr as *const libc::msghdr).cast_mut(),
      )
      .flags(crate::backend::native::recv_flags(*flags) as u32)
      .build(),
      Op::Send { fd, flags, .. } => {
        SendMsg::new(fd.as_raw_fd(), &native_msg.hdr)
          .flags(crate::backend::native::send_flags(*flags) as u32)
          .build()
      }
      _ => unreachable!("msg entry requires recv/send op"),
    }
  }

  fn create_socket_entry(op: &Op, native_socket: &NativeSocketState) -> Entry {
    match op {
      Op::Accept { fd, .. } => Accept::new(
        fd.as_raw_fd(),
        (&native_socket.storage as *const libc::sockaddr_storage)
          .cast_mut()
          .cast(),
        (&native_socket.len as *const libc::socklen_t).cast_mut(),
      )
      .build(),
      Op::Connect { fd, .. } => Connect::new(
        fd.as_raw_fd(),
        (&native_socket.storage as *const libc::sockaddr_storage).cast(),
        native_socket.len,
      )
      .build(),
      Op::Bind { fd, .. } => Bind::new(
        fd.as_raw_fd(),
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
  fn stat_here(op: &Op, state: &mut NativeStatState) -> isize {
    let Op::Stat { target, .. } = op else {
      unreachable!("stat state belongs to a stat op")
    };
    let (dir, path, flags) = match target {
      crate::backend::op::StatTarget::Path {
        dir_fd, follow_symlinks, ..
      } => {
        let Some(path) = state.path.as_ref() else {
          unreachable!("path-based stat must have path cstring");
        };
        let flags =
          if *follow_symlinks { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        (dir_fd.as_raw_fd(), path.as_ptr(), flags)
      }
      crate::backend::op::StatTarget::Fd { fd } => {
        (fd.as_raw_fd(), c"".as_ptr(), libc::AT_EMPTY_PATH)
      }
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call, and
    // `state.statx` is writable storage of the size the kernel fills.
    let result = unsafe {
      libc::syscall(
        libc::SYS_statx,
        dir,
        path,
        flags,
        STATX_BASIC_STATS,
        &raw mut state.statx,
      )
    };
    if result < 0 {
      return -(crate::backend::impls::syscall::last_os_error_code() as isize);
    }
    state.finalize();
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
  fn path_here(op: &Op, state: &NativePathState) -> Option<isize> {
    let path1 = state.path1.as_ptr();
    // Each call below is given NUL-terminated paths from the arena `state`
    // is in, which outlives it.
    let result = match op {
      Op::OpenAt { dir_fd, flags, mode, .. } => {
        // Invalid flags were rejected by `validate_op`.
        let flags = crate::backend::native::open_flags(*flags).ok()?;
        if flags & (libc::O_CREAT | libc::O_TRUNC) == 0 {
          return None;
        }
        let mode = libc::c_uint::from(crate::backend::native::file_mode(*mode));
        // SAFETY: the path is NUL-terminated and outlives the call.
        unsafe { libc::openat(dir_fd.as_raw_fd(), path1, flags, mode) }
      }
      Op::UnlinkAt { dir_fd, kind, .. } => {
        let flags = match kind {
          crate::backend::op::UnlinkKind::File => 0,
          crate::backend::op::UnlinkKind::Directory => libc::AT_REMOVEDIR,
        };
        // SAFETY: the path is NUL-terminated and outlives the call.
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), path1, flags) }
      }
      Op::MkdirAt { dir_fd, mode, .. } => {
        let mode = crate::backend::native::file_mode(*mode);
        // SAFETY: the path is NUL-terminated and outlives the call.
        unsafe { libc::mkdirat(dir_fd.as_raw_fd(), path1, mode) }
      }
      Op::RenameAt { old_dir_fd, new_dir_fd, .. } => {
        let Some(path2) = state.path2.as_ref() else {
          unreachable!("RenameAt must have path2");
        };
        // SAFETY: both paths are NUL-terminated and outlive the call.
        unsafe {
          libc::renameat(
            old_dir_fd.as_raw_fd(),
            path1,
            new_dir_fd.as_raw_fd(),
            path2.as_ptr(),
          )
        }
      }
      Op::LinkAt { kind, source_dir_fd, new_dir_fd, .. } => {
        let Some(path2) = state.path2.as_ref() else {
          unreachable!("LinkAt must have path2");
        };
        match kind {
          // SAFETY: both paths are NUL-terminated and outlive the call.
          LinkKind::Hard => unsafe {
            libc::linkat(
              source_dir_fd.as_raw_fd(),
              path1,
              new_dir_fd.as_raw_fd(),
              path2.as_ptr(),
              0,
            )
          },
          // SAFETY: both paths are NUL-terminated and outlive the call.
          LinkKind::Soft => unsafe {
            libc::symlinkat(path1, new_dir_fd.as_raw_fd(), path2.as_ptr())
          },
        }
      }
      _ => return None,
    };
    Some(if result < 0 {
      -(crate::backend::impls::syscall::last_os_error_code() as isize)
    } else {
      result as isize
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
        Op::Read { fd, iov_count, offset: Some(offset), .. },
        LoweredState::Rw(state),
      ) => {
        // SAFETY: `state` points into the step arena, which outlives this
        // call.
        let iovecs = unsafe { &state.as_ref().iovecs };
        Self::read_here(fd.as_raw_fd(), &iovecs[..*iov_count], *offset)
      }
      (
        Op::Write { fd, iov_count, offset, flags, .. },
        LoweredState::Rw(state),
      ) => {
        // SAFETY: as above.
        let iovecs = unsafe { &state.as_ref().iovecs };
        Self::write_here(fd.as_raw_fd(), &iovecs[..*iov_count], *offset, *flags)
      }
      (Op::Send { fd, flags, .. }, LoweredState::SingleMsg { ptr, len }) => {
        let flags =
          crate::backend::native::send_flags(*flags) | libc::MSG_DONTWAIT;
        // SAFETY: `ptr` is the operation's buffer of `len` bytes, valid
        // until the operation is reported.
        let sent = unsafe {
          libc::send(fd.as_raw_fd(), ptr.as_ptr().cast(), len as usize, flags)
        };
        (sent >= 0).then_some(sent)
      }
      (Op::OpenAt { dir_fd, flags, .. }, LoweredState::Path(state)) => {
        // Invalid flags were rejected by `validate_op`.
        let flags = crate::backend::native::open_flags(*flags).ok()?;
        // SAFETY: `open_how` is plain data, valid when zeroed.
        let mut how: libc::open_how = unsafe { mem::zeroed() };
        how.flags = flags as u64;
        how.resolve = libc::RESOLVE_CACHED;
        // SAFETY: `state` points into the step arena, its path is a
        // NUL-terminated string, and `how` is the size passed.
        let opened = unsafe {
          libc::syscall(
            libc::SYS_openat2,
            dir_fd.as_raw_fd(),
            state.as_ref().path1.as_ptr(),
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
  fn here(tries: &mut Tries, op: &Op, lowered: LoweredState) -> Option<isize> {
    if let LoweredState::Path(state) = &lowered {
      // SAFETY: `state` points into an arena that outlives this call.
      if let Some(result) = Self::path_here(op, unsafe { state.as_ref() }) {
        if let Op::OpenAt { .. } = op {
          tries.opened(result, false);
        }
        return Some(result);
      }
    }
    Self::try_here(tries, op, lowered)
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

  /// A write the kernel can take without waiting.
  fn write_here(
    fd: std::os::fd::RawFd,
    iovecs: &[libc::iovec],
    offset: Option<u64>,
    flags: crate::backend::op::WriteFlags,
  ) -> Option<isize> {
    Self::rw_nowait(
      libc::SYS_pwritev2,
      fd,
      iovecs.as_ptr(),
      iovecs.len(),
      Self::io_offset(offset),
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

  fn execute_immediate(op: &Op) -> Option<io::Result<isize>> {
    match op {
      Op::ReadlinkAt { dir_fd, path, buf, buf_len } => {
        let path_cstr = path;
        // SAFETY: pointers come directly from validated op arguments and remain
        // valid for the duration of this synchronous syscall.
        let result = unsafe {
          libc::readlinkat(
            dir_fd.as_raw_fd(),
            path_cstr.as_ptr(),
            buf.as_ptr().cast::<libc::c_char>(),
            *buf_len,
          )
        };
        Some(if result < 0 {
          Err(io::Error::last_os_error())
        } else {
          Ok(result as isize)
        })
      }
      Op::GetCwd { out } => Some(match std::env::current_dir() {
        Ok(cwd) => {
          // SAFETY: `out` points to operation-owned output storage.
          unsafe { out.as_ptr().write(cwd.into_os_string()) };
          Ok(0)
        }
        Err(err) => Err(err),
      }),
      Op::ReadDir {
        fd,
        raw_buf,
        raw_cap,
        entries,
        entries_cap,
        opaque,
        opaque_drop,
        out,
      } => {
        // SAFETY: `raw_buf` points to `raw_cap` writable bytes owned by the
        // caller for the duration of this synchronous immediate operation.
        let raw =
          unsafe { std::slice::from_raw_parts_mut(raw_buf.as_ptr(), *raw_cap) };
        // SAFETY: `entries` points to `entries_cap` writable `DirEntryRef`
        // slots owned by the caller for the duration of this call.
        let entries = unsafe {
          std::slice::from_raw_parts_mut(entries.as_ptr(), *entries_cap)
        };
        // SAFETY: `opaque` is an out-parameter pointing to caller-owned state
        // storage used to persist `ReadDirState` across calls.
        let opaque = unsafe { &mut *opaque.as_ptr() };
        // SAFETY: `opaque_drop` is an out-parameter paired with `opaque` and
        // points to caller-owned storage for the drop hook.
        let opaque_drop = unsafe { &mut *opaque_drop.as_ptr() };
        Some(
          match Self::read_dir_entries(
            fd.as_raw_fd(),
            opaque,
            opaque_drop,
            raw,
            entries,
          ) {
            Ok(result) => {
              // SAFETY: `out` points to caller-provided writable output
              // storage for the immediate result.
              unsafe {
                *out.as_ptr() = result;
              }
              Ok(0)
            }
            Err(err) => Err(err),
          },
        )
      }
      #[cfg(unix)]
      Op::Spawn { spec } => {
        unsafe extern "C" {
          static mut environ: *mut *mut libc::c_char;
        }

        let path = &spec.program;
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
            path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            argv_ptrs.as_mut_ptr().cast_const(),
            envp,
          )
        };
        Some(if result != 0 {
          Err(io::Error::from_raw_os_error(result))
        } else {
          Ok(pid as isize)
        })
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
      // What `try_here` and `stat_here` perform. An operation that is not
      // valid is left for `start` to refuse.
      // One region, the common case, is lowered to one `iovec` on the
      // stack.
      Op::Read { fd, iovecs, iov_count: 1, offset: Some(offset), .. }
        if Self::validate_op(op).is_none() =>
      {
        use crate::backend::op::ByteSpan;
        // SAFETY: the op's one region stays live until this call returns.
        let region = unsafe { iovecs.as_ref() };
        let one = libc::iovec {
          iov_base: region.bytes_ptr().cast(),
          iov_len: region.bytes_len(),
        };
        self.tries.make(op, || Self::read_here(fd.as_raw_fd(), &[one], *offset))
      }
      Op::Write { fd, iovecs, iov_count: 1, offset, flags }
        if Self::validate_op(op).is_none() =>
      {
        use crate::backend::op::ByteSpan;
        // SAFETY: as above.
        let region = unsafe { iovecs.as_ref() };
        let one = libc::iovec {
          iov_base: region.bytes_ptr().cast(),
          iov_len: region.bytes_len(),
        };
        Self::write_here(fd.as_raw_fd(), &[one], *offset, *flags)
      }
      // More are lowered on the stack too: no arena.
      Op::Read { iovecs, iov_count, offset: Some(_), .. }
        if Self::validate_op(op).is_none() =>
      {
        NativeRwState::from_raws(*iovecs, *iov_count).and_then(|mut state| {
          Self::try_here(
            &mut self.tries,
            op,
            LoweredState::Rw(NonNull::from(&mut state)),
          )
        })
      }
      Op::Write { iovecs, iov_count, .. }
        if Self::validate_op(op).is_none() =>
      {
        NativeRwState::from_raws(*iovecs, *iov_count).and_then(|mut state| {
          Self::try_here(
            &mut self.tries,
            op,
            LoweredState::Rw(NonNull::from(&mut state)),
          )
        })
      }
      // A receive is not: see `try_here`.
      Op::Send { .. }
      | Op::OpenAt { .. }
      | Op::UnlinkAt { .. }
      | Op::MkdirAt { .. }
      | Op::RenameAt { .. }
      | Op::LinkAt { .. }
      | Op::Stat { .. }
        if Self::validate_op(op).is_none() =>
      {
        self.scratch.reset();
        match LoweredState::lower_in(op, &self.scratch, self.single_socket) {
          Ok(LoweredState::Stat(mut state)) => {
            // SAFETY: `state` points into the scratch arena, which this
            // call does not reset again, and nothing else refers to it.
            Some(Self::stat_here(op, unsafe { state.as_mut() }))
          }
          Ok(lowered) => Self::here(&mut self.tries, op, lowered),
          Err(_) => None,
        }
      }
      // What `start` performs with a system call of its own, which never
      // goes on the ring.
      Op::ReadDir { .. } | Op::ReadlinkAt { .. } | Op::GetCwd { .. } => {
        Self::execute_immediate(op).map(|result| match result {
          Ok(value) => value,
          Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
        })
      }
      _ => None,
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
    self.ring = Some(if self.deferred_completions {
      Self::create_ring_with(cap as u32, LioUring::with_params)?
    } else {
      LioUring::new(cap as u32)?
    });
    self.single_socket =
      self.ring().supports_opcodes(&[Send::CODE, Recv::CODE]);
    self.needs_submit = false;
    self.pending = PerOp::new(cap);
    self.profile =
      std::env::var_os("LIO_PROFILE").map(|_| IoUringProfile::default());
    Ok(())
  }

  fn start(
    &mut self,
    queued: Queued<'_>,
    step_bump: &mut Bump,
    done: &mut Done<'_>,
  ) -> Started {
    let profiling = self.profile.is_some();
    if let Some(profile) = self.profile.as_mut() {
      profile.started_ops += 1;
    }

    let lower_started = profiling.then(Instant::now);
    let lowered =
      LoweredState::lower_in(queued.as_op(), step_bump, self.single_socket);
    if let (Some(started), Some(profile)) = (lower_started, &mut self.profile) {
      profile.lower_time += started.elapsed();
    }
    let refused = match &lowered {
      Err(err) => Some(-(err.raw_os_error().unwrap_or(libc::EIO) as isize)),
      Ok(_) => Self::validate_op(queued.as_op()),
    };
    let (Ok(lowered), None) = (lowered, refused) else {
      if let Some(profile) = self.profile.as_mut() {
        profile.refused_ops += 1;
      }
      return queued.refuse(refused.unwrap_or(-(libc::EIO as isize)));
    };

    // What was tried when it was offered need not be tried again.
    let attempted = queued.was_attempted();
    let (started, key, op) = queued.begin();
    if matches!(op, Op::Nop) {
      if let Some(profile) = self.profile.as_mut() {
        profile.nop_ops += 1;
      }
      Self::finish_here(done, key, 0);
      return started;
    }

    if let LoweredState::Stat(mut state) = lowered {
      if let Some(profile) = self.profile.as_mut() {
        profile.immediate_ops += 1;
      }
      // SAFETY: `state` points into the step arena, which outlives this
      // call, and nothing else refers to it.
      let result = Self::stat_here(op, unsafe { state.as_mut() });
      Self::finish_here(done, key, result);
      return started;
    }

    if !attempted && let Some(result) = Self::here(&mut self.tries, op, lowered)
    {
      if let Some(profile) = self.profile.as_mut() {
        profile.immediate_ops += 1;
      }
      Self::finish_here(done, key, result);
      return started;
    }

    let immediate_started = profiling.then(Instant::now);
    let immediate = Self::execute_immediate(op);
    if let (Some(started), Some(profile)) =
      (immediate_started, &mut self.profile)
    {
      profile.immediate_time += started.elapsed();
    }
    if let Some(result) = immediate {
      if let Some(profile) = self.profile.as_mut() {
        profile.immediate_ops += 1;
      }
      let result = match result {
        Ok(value) => value,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
      };
      Self::finish_here(done, key, result);
      return started;
    }

    let push_started = profiling.then(Instant::now);
    lowered.prepare();
    // An open reaches the ring only when its try missed the kernel's path
    // cache (see `Tries`). The ring would look in that cache again before
    // handing the open to a worker thread; this hands it over at once.
    let flags = match op {
      Op::OpenAt { .. } => SqeFlags::ASYNC,
      _ => SqeFlags::NONE,
    };
    let ring = self.ring();
    // SAFETY: the entry points into the operation's memory and into its
    // step arena. Both stay in place until the key is reported, which
    // happens when the kernel's completion for it is reaped.
    let push = |ring: &mut LioUring| unsafe {
      ring.push_with_flags(lowered.create_entry(op), key.as_u64(), flags)
    };
    // A full queue is submitted to make room, and the request pushed again.
    let pushed = push(ring).or_else(|_| ring.submit().and_then(|_| push(ring)));
    if let Err(err) = pushed {
      // The request never reached the ring. It is reported with the error,
      // like one performed here, so that it neither stays in flight with
      // nobody to report it nor takes the rest of the batch down with it.
      Self::finish_here(done, key, -(err.raw() as isize));
      return started;
    }
    // Kept until the kernel reports the request.
    let op = mem::replace(op, Op::Nop);
    self.pending.insert(key, PendingOp { op, lowered });
    self.needs_submit = true;
    if let Some(profile) = self.profile.as_mut() {
      profile.submitted_ops += 1;
      if let Some(started) = push_started {
        profile.push_time += started.elapsed();
      }
    }
    started
  }

  fn cancel(&mut self, key: OpKey, _done: &mut Done<'_>) {
    if !self.pending.contains(key) {
      return;
    }
    // The kernel may be using the op's buffers: it stays pending, and its
    // own completion (`-ECANCELED`, or its result if it won the race)
    // finishes it as usual.
    let ring = self.ring();
    if ring.sq_space_left() == 0 && ring.submit().is_err() {
      return; // The operation completes on its own instead.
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
    // What was performed at `start` is ready already: the ring is not
    // looked at until the driver has taken that.
    if done.waiting() > 0 {
      return Ok(());
    }

    let first = match timeout {
      None => {
        if self.needs_submit {
          self.ring().submit_and_wait(1)?;
          self.needs_submit = false;
          Some(self.ring().wait()?)
        } else {
          Some(self.ring().wait()?)
        }
      }
      Some(d) if d.is_zero() => {
        if self.needs_submit {
          self.ring().submit()?;
          self.needs_submit = false;
        }
        self.ring().try_wait()?
      }
      Some(d) => {
        // One system call for both, where submitting and then waiting
        // would be two. Without anything to submit it is a timed wait.
        let first = self.ring().submit_and_wait_timeout(d)?;
        self.needs_submit = false;
        first
      }
    };

    if let Some(completion) = first {
      self.reap(completion.user_data(), completion.result(), Some(&mut *done));
      loop {
        // What the ring holds is read in place, then `try_wait` brings in
        // what the kernel held back, if anything, until nothing is left.
        let Self { ring, pending, tries, .. } = self;
        let Some(ring) = ring.as_mut() else {
          unreachable!("IoUring: a completion came from no ring");
        };
        ring.drain_ready(|completion| {
          Self::reap_in(
            pending,
            tries,
            completion.user_data(),
            completion.result(),
            Some(&mut *done),
          );
        });
        let Some(completion) = ring.try_wait()? else { break };
        self.reap(
          completion.user_data(),
          completion.result(),
          Some(&mut *done),
        );
      }
    }

    Ok(())
  }

  fn resource_close(&self) -> crate::api::resource::ResourceClose {
    crate::api::resource::ResourceClose::native()
  }
}
