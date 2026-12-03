//! Typed I/O operations.
//!
//! Each type here is one operation as an [`OpModel`]: polling it starts the
//! operation and produces its result. They are made by the functions in
//! [`api`](crate::api), and are opaque.
//!
//! The functions in [`api`](crate::api) return each one in an
//! [`Io`](crate::api::Io), which is what runs it and is itself a model to
//! compose with.
//!
//! # How an operation is written
//!
//! An operation is two things, next to each other in this file:
//!
//! - its type, which holds what it was asked to do until it is polled, and
//! - its method on [`Cx`], which moves the memory the operation uses into
//!   the driver, says what to submit from it, and says how the result is
//!   read back out of it.
//!
//! An operation that only submits an op pointing at no memory, and reports
//! whether it succeeded, names that op in place of a method.
//!
//! The type's `poll` calls the method. Nothing else can: the methods are
//! private to lio, so the result an operation produces is always the result
//! of what it submitted.

use crate::alloc::{AllocDeque, AllocRc};
use crate::ready;
use std::cell::RefCell;
use std::ffi::{CString, OsString};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::time::Duration;

use crate::api::Pid;
use crate::api::op::{
  Action, Completion, CompletionFlags, DirectOp, MultishotOp,
};
use crate::api::resource::{Descriptor, DirectResource, Resource};
use crate::backend::op::{
  FileMode, FileStat, FileTimeUpdate, FixedSlot, MsgBuf, MsgBufMut, MsgRecv,
  MsgSend, Op, OpFd, OpenFlags, RawBuf, RawBufMut, ReadDirBuf, ReadFlags,
  RecvFlags, SendFlags, SetTimesTarget, ShutdownHow, SockDomain, SockProto,
  SockType, SocketAddrBuf, SocketAddrFamily, SpawnSpec, StatTarget, UnlinkKind,
  WriteFlags, is_valid_file_offset, is_valid_file_time, socket_addr_from_buf,
};
use crate::driver::Attempt;
use crate::model::{Cx, Next, OpModel, OpStream, Step, Ticket};
use crate::registration::Regions;
use crate::{
  BufResult, Initialized, IoBufMutVec, IoBufVec, IoSlicesMut, RecvBuf,
};

pub use crate::backend::op::LinkKind;

// ============================================================================
// Shared pieces
// ============================================================================

pub(crate) fn os_string_from_bytes(bytes: &[u8]) -> OsString {
  #[cfg(unix)]
  {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
  }
  #[cfg(not(unix))]
  {
    OsString::from(String::from_utf8_lossy(bytes).into_owned())
  }
}

#[inline]
pub(crate) fn held<T>(value: Option<T>) -> T {
  let Some(value) = value else {
    unreachable!("an operation's memory was used twice");
  };
  value
}

pub(crate) fn nul_path_error() -> io::Error {
  io::Error::new(
    io::ErrorKind::InvalidInput,
    "path contains an interior NUL byte",
  )
}

fn offset_out_of_range_error() -> io::Error {
  io::Error::new(
    io::ErrorKind::InvalidInput,
    "file offset exceeds the largest offset the OS supports (i64::MAX)",
  )
}

fn invalid_file_time_error() -> io::Error {
  io::Error::new(
    io::ErrorKind::InvalidInput,
    "timestamp nanoseconds must be less than 1_000_000_000",
  )
}

/// Submits an operation that owns everything it names.
fn owned(op: &mut Option<Op>) -> Action<'_> {
  action_io!(held(op.take()))
}

impl Cx<'_> {
  /// Submits `op`, which must not point at memory, and reports whether it
  /// succeeded.
  #[inline]
  fn status(&mut self, op: Op) -> Ticket<io::Result<()>> {
    self.submit_owned(op, owned, |_, done| done.status())
  }

  /// Submits `op`, which must not point at memory, and takes ownership of
  /// the resource it creates.
  ///
  /// # Safety
  ///
  /// A successful `op` must report a new descriptor or handle that nothing
  /// else owns.
  #[inline]
  unsafe fn created(&mut self, op: Op) -> Ticket<io::Result<Resource>> {
    self.submit_owned(op, owned, |_, done| {
      // SAFETY: the caller promised that a successful completion of this
      // operation carries a new owned resource.
      unsafe { Resource::from_completion(&done) }
    })
  }

  /// Goes through the driver without doing anything, then produces what
  /// `out` returns: for a request that is known to be invalid, so that its
  /// error still arrives the way a result does.
  #[inline]
  pub(crate) fn refused<Out: 'static>(
    &mut self,
    out: impl FnOnce() -> Out + 'static,
  ) -> Ticket<Out> {
    fn finish<F: FnOnce() -> Out, Out>(
      out: &mut Option<F>,
      _: Completion,
    ) -> Out {
      held(out.take())()
    }
    self.submit(Some(out), |_| action_io!(Op::Nop), finish)
  }
}

#[inline]
pub(crate) fn lend_writable<B: IoBufMutVec, R>(
  buf: &mut B,
  regions: &mut Regions<R>,
  mut region: impl FnMut(NonNull<u8>, usize) -> R,
) {
  let mut writable = IoSlicesMut::new();
  buf.bufs_mut(&mut writable);
  regions.lend(writable.into_iter().map(|lent| {
    let len = lent.len();
    region(NonNull::from(lent).cast(), len)
  }));
}

#[inline]
pub(crate) fn lend_readable<B: IoBufVec, R>(
  buf: &B,
  regions: &mut Regions<R>,
  mut region: impl FnMut(*const u8, usize) -> R,
) {
  regions.lend((0..buf.buf_count()).map(|i| {
    let bytes = buf.buf(i);
    region(bytes.as_ptr(), bytes.len())
  }));
}

#[inline]
pub(crate) fn lend_msg_recv<B: IoBufMutVec>(
  buf: &mut B,
  regions: &mut Regions<MsgBufMut>,
  from: Option<&mut SocketAddrBuf>,
) -> MsgRecv {
  lend_writable(buf, regions, |ptr, len| {
    // SAFETY: the region belongs to the pinned lending payload until completion.
    unsafe { MsgBufMut::from_raw_parts(ptr, len) }
  });
  let lent = regions.lent_or(|| {
    // SAFETY: a zero-length region is never read or written.
    unsafe { MsgBufMut::from_raw_parts(NonNull::dangling(), 0) }
  });
  match from {
    Some(from) => MsgRecv::with_from(lent, NonNull::from(from)),
    None => MsgRecv::new(lent),
  }
}

#[inline]
pub(crate) fn lend_msg_send<B: IoBufVec>(
  buf: &B,
  regions: &mut Regions<MsgBuf>,
  to: Option<SocketAddr>,
) -> MsgSend {
  regions.lend((0..buf.buf_count()).map(|i| MsgBuf::from_slice(buf.buf(i))));
  let lent = regions.lent_or(|| {
    // SAFETY: a zero-length region is never read.
    unsafe { MsgBuf::from_raw_parts(NonNull::dangling(), 0) }
  });
  MsgSend::new(lent, to)
}

#[inline]
pub(crate) fn filled<B: IoBufMutVec, R>(
  mut buf: B,
  regions: &Regions<R>,
  done: &Completion,
  parts: impl Fn(&R) -> (*mut u8, usize),
) -> BufResult<usize, B> {
  let result = done.count().inspect(|&written| {
    let mut remaining = written;
    for (i, region) in regions.lent().iter().enumerate() {
      let (ptr, cap) = parts(region);
      buf.commit(i, Initialized::new(ptr, cap, remaining.min(cap)));
      remaining = remaining.saturating_sub(cap);
    }
  });
  (result, buf)
}

// ============================================================================
// Nop, Sleep, Interval
// ============================================================================

leaf!(
  /// Does nothing, through the driver.
  [] pub struct Nop() -> io::Result<()> = status Op::Nop
);

leaf!(
  /// Completes after a duration.
  [] pub struct Sleep(duration: Duration) -> io::Result<()> = cx.sleep
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn sleep(&mut self, duration: Duration) -> Ticket<io::Result<()>> {
    self.submit(
      duration,
      |duration| Action::Sleep(*duration),
      |_, done| {
        assert!(done.flags().contains(CompletionFlags::TIMER));
        if done.result() == 0 { Ok(()) } else { Err(done.os_error()) }
      },
    )
  }
}

/// Yields every time a period has passed, until it is dropped.
#[must_use = "an operation does nothing until it is run or polled"]
pub struct Interval {
  period: Duration,
  sleep: Sleep,
}

impl Interval {
  pub(crate) fn new(period: Duration) -> Self {
    Self { period, sleep: Sleep::new(period) }
  }

  pub fn period(&self) -> Duration {
    self.period
  }
}

impl OpStream for Interval {
  type Item = io::Result<()>;

  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<Self::Item> {
    let tick = ready!(self.sleep.poll(cx));
    // The next period starts when this item has been delivered.
    self.sleep = Sleep::new(self.period);
    Next::Item(tick)
  }
}

// ============================================================================
// Sockets
// ============================================================================

leaf!(
  /// Creates a socket.
  [] pub struct Socket(domain: SockDomain, ty: SockType, proto: SockProto)
    -> io::Result<Resource> = cx.socket
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn socket(
    &mut self,
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> Ticket<io::Result<Resource>> {
    // SAFETY: a successful socket completion carries a new owned socket.
    unsafe { self.created(Op::Socket { domain, ty, proto }) }
  }
}

leaf!(
  /// Accepts a connection and its peer address.
  [] pub struct Accept(listener: Descriptor)
    -> io::Result<(Resource, SocketAddr)> = cx.accept
);

/// The address of a UNIX-domain socket: a filesystem path, or unnamed.
///
/// A client that connects without binding first is unnamed, so that is what
/// [`accept_unix`](crate::api::accept_unix) usually reports for the peer.
/// Linux abstract-namespace addresses are reported as unnamed too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnixAddr {
  path: Option<PathBuf>,
}

impl UnixAddr {
  /// The filesystem path, or `None` if the address is unnamed.
  pub fn as_pathname(&self) -> Option<&Path> {
    self.path.as_deref()
  }

  /// Whether the address is unnamed.
  pub fn is_unnamed(&self) -> bool {
    self.path.is_none()
  }

  pub(crate) fn from_buf(buf: &SocketAddrBuf) -> io::Result<Self> {
    match buf.family {
      SocketAddrFamily::Unix => {
        let len = (buf.unix_path_len as usize).min(buf.unix_path.len());
        let bytes = &buf.unix_path[..len];
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let path =
          (end > 0).then(|| PathBuf::from(os_string_from_bytes(&bytes[..end])));
        Ok(Self { path })
      }
      SocketAddrFamily::Unspecified => Ok(Self { path: None }),
      SocketAddrFamily::Ipv4 | SocketAddrFamily::Ipv6 => Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "not a UNIX socket address; use `accept` for IP listeners",
      )),
    }
  }
}

leaf!(
  /// Accepts a connection on a Unix socket.
  [] pub struct AcceptUnix(listener: Descriptor)
    -> io::Result<(Resource, UnixAddr)> = cx.accept_unix
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn accept(
    &mut self,
    listener: Descriptor,
  ) -> Ticket<io::Result<(Resource, SocketAddr)>> {
    self.accept_from(listener, |peer| {
      socket_addr_from_buf(peer).map_err(|_| {
        io::Error::new(
          io::ErrorKind::Unsupported,
          "not an IP socket address; use `accept_unix` for UNIX listeners",
        )
      })
    })
  }

  #[inline]
  pub(crate) fn accept_unix(
    &mut self,
    listener: Descriptor,
  ) -> Ticket<io::Result<(Resource, UnixAddr)>> {
    self.accept_from(listener, UnixAddr::from_buf)
  }

  /// Accepts a connection, reading the peer's address with `peer`.
  fn accept_from<A: 'static>(
    &mut self,
    listener: Descriptor,
    peer: fn(&SocketAddrBuf) -> io::Result<A>,
  ) -> Ticket<io::Result<(Resource, A)>> {
    if let Err(err) = listener.validate_for(self.lio()) {
      return self.refused(move || Err(err));
    }
    self.submit(
      (listener, SocketAddrBuf::unspecified(), peer),
      |(listener, addr, _)| {
        // SAFETY: `listener` was validated on this driver, stays owned by this
        // state until completion, and `action_lent!` prevents dropping aliases.
        let fd = unsafe { listener.alias_op_fd() };
        action_lent!(Op::Accept { fd, addr: NonNull::from(addr) })
      },
      |(_, addr, peer), done| {
        // SAFETY: a successful accept completion carries a new owned socket.
        let socket = unsafe { Resource::from_completion(&done) }?;
        peer(addr).map(|peer| (socket, peer))
      },
    )
  }
}

leaf!(
  /// Connects a socket.
  [] pub struct Connect(socket: Descriptor, addr: SocketAddrBuf)
    -> io::Result<()> = cx.connect
);

leaf!(
  /// Binds a socket to an address.
  [] pub struct Bind(socket: Descriptor, addr: SocketAddrBuf)
    -> io::Result<()> = cx.bind
);

leaf!(
  /// Marks a socket as listening.
  [] pub struct Listen(socket: Descriptor, backlog: i32)
    -> io::Result<()> = cx.listen
);

leaf!(
  /// Shuts down part of a connection.
  [] pub struct Shutdown(socket: Descriptor, how: ShutdownHow)
    -> io::Result<()> = cx.shutdown
);

impl Cx<'_> {
  #[inline]
  fn status_descriptor(
    &mut self,
    desc: Descriptor,
    build: impl FnOnce(OpFd) -> Op + 'static,
  ) -> Ticket<io::Result<()>> {
    if let Err(err) = desc.validate_for(self.lio()) {
      return self.refused(move || Err(err));
    }
    self.submit(
      (desc, Some(build)),
      |(desc, build)| {
        // SAFETY: `desc` was validated on this driver, stays owned by this
        // state until completion, and `action_lent!` prevents dropping aliases.
        let fd = unsafe { desc.alias_op_fd() };
        action_lent!(held(build.take())(fd))
      },
      |_, done| done.status(),
    )
  }

  #[inline]
  pub(crate) fn connect(
    &mut self,
    socket: Descriptor,
    addr: SocketAddrBuf,
  ) -> Ticket<io::Result<()>> {
    self.status_descriptor(socket, move |fd| Op::Connect { fd, addr })
  }

  #[inline]
  pub(crate) fn bind(
    &mut self,
    socket: Descriptor,
    addr: SocketAddrBuf,
  ) -> Ticket<io::Result<()>> {
    self.status_descriptor(socket, move |fd| Op::Bind { fd, addr })
  }

  #[inline]
  pub(crate) fn listen(
    &mut self,
    socket: Descriptor,
    backlog: i32,
  ) -> Ticket<io::Result<()>> {
    self.status_descriptor(socket, move |fd| Op::Listen { fd, backlog })
  }

  #[inline]
  pub(crate) fn shutdown(
    &mut self,
    socket: Descriptor,
    how: ShutdownHow,
  ) -> Ticket<io::Result<()>> {
    self.status_descriptor(socket, move |fd| Op::Shutdown { fd, how })
  }
}

leaf!(
  /// Receives from a socket into an owned buffer.
  [B: IoBufMutVec] pub struct Recv<B>(
    socket: Descriptor,
    buf: B,
    flags: RecvFlags,
  ) -> BufResult<usize, B> = cx.recv
);

leaf!(
  /// Receives a datagram and the address it came from.
  [B: IoBufMutVec] pub struct RecvFrom<B>(
    socket: Descriptor,
    buf: B,
    flags: RecvFlags,
  ) -> (io::Result<usize>, B, Option<SocketAddr>) = cx.recv_from
);

/// The memory of a receive, besides the regions it lends: the buffer, and
/// where the sender's address goes.
struct Receiving<B> {
  socket: Descriptor,
  buf: Option<B>,
  flags: RecvFlags,
  from: Option<SocketAddrBuf>,
}

impl<B: IoBufMutVec> Receiving<B> {
  fn new(
    socket: Descriptor,
    buf: B,
    flags: RecvFlags,
    with_from: bool,
  ) -> Self {
    Self {
      socket,
      buf: Some(buf),
      flags,
      from: with_from.then(SocketAddrBuf::unspecified),
    }
  }

  fn recv<'a>(&'a mut self, regions: &'a mut Regions<MsgBufMut>) -> Action<'a> {
    let msg =
      lend_msg_recv(held(self.buf.as_mut()), regions, self.from.as_mut());
    // SAFETY: `self.socket` was validated on this driver, stays owned until
    // completion, and `action_lent!` prevents dropping aliases.
    let fd = unsafe { self.socket.alias_op_fd() };
    action_lent!(Op::Recv { fd, msg, flags: self.flags })
  }

  fn received(
    &mut self,
    regions: &Regions<MsgBufMut>,
    done: &Completion,
  ) -> BufResult<usize, B> {
    filled(held(self.buf.take()), regions, done, |region| {
      (region.ptr.as_ptr(), region.len)
    })
  }
}

impl Cx<'_> {
  #[inline]
  pub(crate) fn recv<B: IoBufMutVec>(
    &mut self,
    socket: Descriptor,
    buf: B,
    flags: RecvFlags,
  ) -> Ticket<BufResult<usize, B>> {
    if let Err(err) = socket.validate_for(self.lio()) {
      return self.refused(move || (Err(err), buf));
    }
    self.submit_lending(
      Receiving::new(socket, buf, flags, false),
      Receiving::recv,
      |recv, regions, done| recv.received(regions, &done),
    )
  }

  #[inline]
  pub(crate) fn recv_from<B: IoBufMutVec>(
    &mut self,
    socket: Descriptor,
    buf: B,
    flags: RecvFlags,
  ) -> Ticket<(io::Result<usize>, B, Option<SocketAddr>)> {
    if let Err(err) = socket.validate_for(self.lio()) {
      return self.refused(move || (Err(err), buf, None));
    }
    self.submit_lending(
      Receiving::new(socket, buf, flags, true),
      Receiving::recv,
      |recv, regions, done| {
        let (result, buf) = recv.received(regions, &done);
        let from = result
          .as_ref()
          .ok()
          .and(recv.from.as_ref())
          .and_then(|from| socket_addr_from_buf(from).ok());
        (result, buf, from)
      },
    )
  }
}

leaf!(
  /// Sends an owned buffer on a socket.
  [B: IoBufVec + 'static] pub struct Send<B>(
    socket: Descriptor,
    buf: B,
    to: Option<SocketAddr>,
    flags: SendFlags,
  ) -> BufResult<usize, B> = cx.send
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn send<B: IoBufVec + 'static>(
    &mut self,
    socket: Descriptor,
    buf: B,
    to: Option<SocketAddr>,
    flags: SendFlags,
  ) -> Ticket<BufResult<usize, B>> {
    if let Err(err) = socket.validate_for(self.lio()) {
      return self.refused(move || (Err(err), buf));
    }
    self.submit_lending(
      (socket, Some(buf), to, flags),
      |(socket, buf, to, flags), regions: &mut Regions<MsgBuf>| {
        let msg = lend_msg_send(held(buf.as_ref()), regions, *to);
        // SAFETY: `socket` was validated on this driver, stays owned until
        // completion, and `action_lent!` prevents dropping aliases.
        let fd = unsafe { socket.alias_op_fd() };
        action_lent!(Op::Send { fd, msg, flags: *flags })
      },
      |(_, buf, ..), _, done| (done.count(), held(buf.take())),
    )
  }
}

// ============================================================================
// Files
// ============================================================================

leaf!(
  /// Reads into an owned buffer. Produces the byte count and the buffer.
  [B: IoBufMutVec] pub struct Read<B>(
    file: Descriptor,
    buf: B,
    offset: Option<u64>,
  ) -> BufResult<usize, B> = cx.read
);

impl Cx<'_> {
  /// Reads at `offset`, or from the current position when `None`.
  ///
  /// An offset past [`FILE_OFFSET_MAX`] submits no read and fails with
  /// `InvalidInput`.
  ///
  /// [`FILE_OFFSET_MAX`]: crate::backend::op::FILE_OFFSET_MAX
  #[inline]
  pub(crate) fn read<B: IoBufMutVec>(
    &mut self,
    file: Descriptor,
    buf: B,
    offset: Option<u64>,
  ) -> Ticket<BufResult<usize, B>> {
    if !is_valid_file_offset(offset) {
      return self.refused(move || (Err(offset_out_of_range_error()), buf));
    }
    if let Err(err) = file.validate_for(self.lio()) {
      return self.refused(move || (Err(err), buf));
    }
    self.submit_lending(
      (file, Some(buf), offset),
      |(file, buf, offset), regions: &mut Regions<RawBufMut<'static>>| {
        lend_writable(held(buf.as_mut()), regions, |ptr, len| {
          // SAFETY: the region is this operation's buffer, which stays
          // valid in place until the result is read.
          unsafe { RawBufMut::from_raw_parts(ptr.as_ptr(), len) }
        });
        // SAFETY: `file` was validated on this driver, stays owned until
        // completion, and `action_lent!` prevents dropping aliases.
        let fd = unsafe { file.alias_op_fd() };
        action_lent!(Op::Read {
          fd,
          iovecs: regions.as_ptr().cast(),
          iov_count: regions.count(),
          offset: *offset,
          flags: ReadFlags::empty(),
        })
      },
      |(_, buf, _), regions, done| {
        filled(held(buf.take()), regions, &done, |region| {
          (region.ptr, region.len)
        })
      },
    )
  }
}

leaf!(
  /// Writes an owned buffer. Produces the byte count and the buffer.
  [B: IoBufVec + 'static] pub struct Write<B>(
    file: Descriptor,
    buf: B,
    offset: Option<u64>,
  ) -> BufResult<usize, B> = cx.write
);

impl Cx<'_> {
  /// Writes at `offset`, or at the current position when `None`.
  ///
  /// An offset past [`FILE_OFFSET_MAX`] submits no write and fails with
  /// `InvalidInput`.
  ///
  /// [`FILE_OFFSET_MAX`]: crate::backend::op::FILE_OFFSET_MAX
  #[inline]
  pub(crate) fn write<B: IoBufVec + 'static>(
    &mut self,
    file: Descriptor,
    buf: B,
    offset: Option<u64>,
  ) -> Ticket<BufResult<usize, B>> {
    if !is_valid_file_offset(offset) {
      return self.refused(move || (Err(offset_out_of_range_error()), buf));
    }
    if let Err(err) = file.validate_for(self.lio()) {
      return self.refused(move || (Err(err), buf));
    }
    self.submit_lending(
      (file, Some(buf), offset),
      |(file, buf, offset), regions: &mut Regions<RawBuf<'static>>| {
        lend_readable(held(buf.as_ref()), regions, |ptr, len| {
          // SAFETY: the bytes are this operation's buffer, which stays
          // valid in place until the result is read.
          unsafe { RawBuf::from_raw_parts(ptr.cast_mut(), len) }
        });
        // SAFETY: `file` was validated on this driver, stays owned until
        // completion, and `action_lent!` prevents dropping aliases.
        let fd = unsafe { file.alias_op_fd() };
        action_lent!(Op::Write {
          fd,
          iovecs: regions.as_ptr().cast(),
          iov_count: regions.count(),
          offset: *offset,
          flags: WriteFlags::empty(),
        })
      },
      |(_, buf, _), _, done| (done.count(), held(buf.take())),
    )
  }
}

leaf!(
  /// Flushes a file to disk.
  [] pub struct Fsync(file: Descriptor, data_only: bool)
    -> io::Result<()> = cx.fsync
);

leaf!(
  /// Truncates or extends an open file to `len` bytes.
  [] pub struct Ftruncate(file: Descriptor, len: u64)
    -> io::Result<()> = cx.ftruncate
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn fsync(
    &mut self,
    file: Descriptor,
    data_only: bool,
  ) -> Ticket<io::Result<()>> {
    self.status_descriptor(file, move |fd| Op::Fsync { fd, data_only })
  }

  #[inline]
  pub(crate) fn ftruncate(
    &mut self,
    file: Descriptor,
    len: u64,
  ) -> Ticket<io::Result<()>> {
    if !is_valid_file_offset(Some(len)) {
      return self.refused(|| Err(offset_out_of_range_error()));
    }
    self.status_descriptor(file, move |fd| Op::Ftruncate { fd, len })
  }
}

leaf!(
  /// Updates a file's access and modification timestamps.
  [] pub struct SetTimes(
    target: SetTimesTarget,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> io::Result<()> = cx.set_times
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn set_times(
    &mut self,
    target: SetTimesTarget,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Ticket<io::Result<()>> {
    if !is_valid_file_time(accessed) || !is_valid_file_time(modified) {
      return self.refused(|| Err(invalid_file_time_error()));
    }
    self.status(Op::SetTimes { target, accessed, modified })
  }
}

leaf!(
  /// Opens a file relative to a directory.
  [] pub struct OpenAt(
    dir: Resource,
    path: CString,
    flags: OpenFlags,
    mode: FileMode,
  ) -> io::Result<Resource> = cx.openat
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn openat(
    &mut self,
    dir: Resource,
    path: CString,
    flags: OpenFlags,
    mode: FileMode,
  ) -> Ticket<io::Result<Resource>> {
    // SAFETY: a successful open completion carries a new owned descriptor.
    unsafe { self.created(Op::OpenAt { dir_fd: dir, path, flags, mode }) }
  }
}

/// What a [`Stat`] looks at.
pub(crate) enum StatOf {
  Path {
    dir: Resource,
    path: CString,
    follow_symlinks: bool,
  },
  File(Resource),
  /// A path that could not be a path: fails with [`nul_path_error`].
  #[cfg_attr(not(feature = "high"), allow(dead_code))]
  InvalidPath,
}

leaf!(
  /// Reads a file's metadata.
  [] pub struct Stat(of: StatOf) -> io::Result<FileStat> = cx.stat
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn stat(&mut self, of: StatOf) -> Ticket<io::Result<FileStat>> {
    let target = match of {
      StatOf::Path { dir, path, follow_symlinks } => {
        StatTarget::Path { dir_fd: dir, path, follow_symlinks }
      }
      StatOf::File(fd) => StatTarget::Fd { fd },
      StatOf::InvalidPath => return self.refused(|| Err(nul_path_error())),
    };
    // Offered to the backend first, with the result on the stack: a stat
    // never waits on a descriptor, so it is nearly always performed here
    // and never has a slot.
    let mut out = FileStat::zeroed();
    let op = Op::Stat { target, out: NonNull::from(&mut out) };
    let attempted = match self.offer(&op) {
      Attempt::Done(done) => return self.finished(done.status().map(|()| out)),
      Attempt::Declined => true,
      Attempt::NotOffered => false,
    };
    let Op::Stat { target, .. } = op else {
      unreachable!("a stat that was just built");
    };
    self.submit_offered(
      (Some(target), FileStat::zeroed()),
      |(target, out)| {
        action_io!(Op::Stat {
          target: held(target.take()),
          out: NonNull::from(out),
        })
      },
      |(_, out), done| done.status().map(|()| *out),
      attempted,
    )
  }
}

leaf!(
  /// Reads directory entries into a buffer.
  [] pub struct ReadDir(dir: Resource, buf: ReadDirBuf)
    -> io::Result<ReadDirBuf> = cx.read_dir
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn read_dir(
    &mut self,
    dir: Resource,
    buf: ReadDirBuf,
  ) -> Ticket<io::Result<ReadDirBuf>> {
    self.submit_repeatable(
      (dir, buf),
      |(dir, buf)| {
        action_lent!(Op::ReadDir {
          // SAFETY: the alias is kept from being dropped by `action_lent!`,
          // and the model holds `dir` for as long as the action.
          fd: unsafe { dir.alias() },
          raw_buf: NonNull::from(buf.raw.as_mut_slice()).cast(),
          raw_cap: buf.raw.len(),
          entries: NonNull::from(buf.entries.as_mut_slice()).cast(),
          entries_cap: buf.entries.len(),
          opaque: NonNull::from(&mut buf.opaque),
          opaque_drop: NonNull::from(&mut buf.opaque_drop),
          out: NonNull::from(&mut buf.result),
        })
      },
      |(_, buf), done| done.status().map(|()| std::mem::take(buf)),
    )
  }
}

leaf!(
  /// Removes a file or an empty directory.
  [] pub struct UnlinkAt(dir: Resource, path: CString, kind: UnlinkKind)
    -> io::Result<()> = status Op::UnlinkAt { dir_fd: dir, path, kind }
);

leaf!(
  /// Renames a file.
  [] pub struct RenameAt(
    old_dir: Resource,
    old_path: CString,
    new_dir: Resource,
    new_path: CString,
  ) -> io::Result<()> = status Op::RenameAt {
    old_dir_fd: old_dir,
    old_path,
    new_dir_fd: new_dir,
    new_path,
  }
);

leaf!(
  /// Creates a directory.
  [] pub struct MkdirAt(dir: Resource, path: CString, mode: FileMode)
    -> io::Result<()> = status Op::MkdirAt { dir_fd: dir, path, mode }
);

leaf!(
  /// Creates a hard or symbolic link.
  [] pub struct LinkAt(
    source_dir: Resource,
    source_path: CString,
    new_dir: Resource,
    new_path: CString,
    kind: LinkKind,
  ) -> io::Result<()> = status Op::LinkAt {
    kind,
    source_dir_fd: source_dir,
    source_path,
    new_dir_fd: new_dir,
    new_path,
  }
);

leaf!(
  /// Reads the target of a symbolic link into an owned buffer.
  [B: IoBufMutVec] pub struct ReadlinkAt<B>(dir: Resource, path: CString, buf: B)
    -> BufResult<usize, B> = cx.readlinkat
);

impl Cx<'_> {
  /// # Panics
  ///
  /// When the operation is submitted, if `buf` has no writable region.
  #[inline]
  pub(crate) fn readlinkat<B: IoBufMutVec>(
    &mut self,
    dir: Resource,
    path: CString,
    buf: B,
  ) -> Ticket<BufResult<usize, B>> {
    self.submit(
      (dir, Some(path), Some(buf), NonNull::<u8>::dangling(), 0usize),
      |(dir, path, buf, lent, lent_len)| {
        let mut regions = IoSlicesMut::new();
        held(buf.as_mut()).bufs_mut(&mut regions);
        let Some(region) = regions.into_iter().next() else {
          panic!("readlink needs a buffer with at least one region");
        };
        *lent_len = region.len();
        *lent = NonNull::from(region).cast();
        action_io!(Op::ReadlinkAt {
          dir_fd: dir.clone(),
          path: held(path.take()),
          buf: *lent,
          buf_len: *lent_len,
        })
      },
      |(_, _, buf, lent, lent_len), done| {
        let mut buf = held(buf.take());
        let result = done.count().inspect(|&len| {
          let len = len.min(*lent_len);
          // The backend wrote the first `len` bytes of the region it was
          // lent.
          buf.commit(0, Initialized::new(lent.as_ptr(), *lent_len, len));
        });
        (result, buf)
      },
    )
  }
}

leaf!(
  /// Reads the current working directory into an owned buffer.
  [B: IoBufMutVec] pub struct GetCwd<B>(buf: B) -> BufResult<usize, B> = cx.getcwd
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn getcwd<B: IoBufMutVec>(
    &mut self,
    buf: B,
  ) -> Ticket<BufResult<usize, B>> {
    self.submit(
      (Some(buf), OsString::new()),
      |(_, cwd)| action_io!(Op::GetCwd { out: NonNull::from(cwd) }),
      |(buf, cwd), done| {
        let mut buf = held(buf.take());
        let result = done.status().and_then(|()| {
          let bytes = cwd.as_encoded_bytes();
          let mut regions = IoSlicesMut::new();
          buf.bufs_mut(&mut regions);
          let first = regions.into_iter().next();
          match first {
            Some(region) if bytes.len() <= region.len() => {
              let ptr = region.as_mut_ptr().cast::<u8>();
              let region_len = region.len();
              for (dst, src) in region.iter_mut().zip(bytes) {
                dst.write(*src);
              }
              buf.commit(0, Initialized::new(ptr, region_len, bytes.len()));
              Ok(bytes.len())
            }
            _ => Err(io::Error::from_raw_os_error(
              crate::backend::native::BUFFER_TOO_SMALL,
            )),
          }
        });
        (result, buf)
      },
    )
  }
}

// ============================================================================
// Processes
// ============================================================================

leaf!(
  /// Starts a process.
  [] pub struct Spawn(
    program: CString,
    args: Vec<CString>,
    env: Option<Vec<CString>>,
  ) -> io::Result<Pid> = cx.spawn
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn spawn(
    &mut self,
    program: CString,
    args: Vec<CString>,
    env: Option<Vec<CString>>,
  ) -> Ticket<io::Result<Pid>> {
    let spec = SpawnSpec { program, args, env };
    self.submit(Some(Op::Spawn { spec }), owned, |_, done| {
      done.status().map(|()| Pid::from_raw(done.result() as i64))
    })
  }
}

// ============================================================================
// Direct (fixed-file) operations & multishot accept
// ============================================================================

leaf!(
  /// Opens a file into a ring-local [`DirectResource`] (or OS fallback).
  [] pub struct OpenAtDirect(
    dir: Resource,
    path: CString,
    flags: OpenFlags,
    mode: FileMode,
  ) -> io::Result<DirectResource> = cx.openat_direct
);

leaf!(
  /// Accepts a connection into a ring-local [`DirectResource`] (or OS fallback).
  [] pub struct AcceptDirect(listener: Descriptor)
    -> io::Result<(DirectResource, SocketAddr)> = cx.accept_direct
);

leaf!(
  /// Creates a socket into a ring-local [`DirectResource`] (or OS fallback).
  [] pub struct SocketDirect(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> io::Result<DirectResource> = cx.socket_direct
);

leaf!(
  /// Asynchronously closes a [`DirectResource`] if this handle is its last
  /// owner.
  [] pub struct CloseDirect(res: DirectResource)
    -> io::Result<()> = cx.close_direct
);

impl Cx<'_> {
  #[inline]
  pub(crate) fn openat_direct(
    &mut self,
    dir: Resource,
    path: CString,
    flags: OpenFlags,
    mode: FileMode,
  ) -> Ticket<io::Result<DirectResource>> {
    if let Some(slot) = self.lio().alloc_fixed_slot() {
      let lio = self.lio().downgrade();
      return self.submit_direct(
        (Some(Op::OpenAt { dir_fd: dir, path, flags, mode }), slot, lio),
        |(op, slot, _)| DirectOp::Create(borrowed_op!(held(op.take())), *slot),
        |(_, slot, lio), done| {
          if done.result() >= 0 {
            Ok(DirectResource::from_fixed_slot(*slot, lio.clone()))
          } else {
            if let Some(lio) = lio.upgrade() {
              lio.release_fixed_slot(*slot);
            }
            Err(done.os_error())
          }
        },
      );
    }
    let op = Op::OpenAt { dir_fd: dir, path, flags, mode };
    self.submit_owned(op, owned, |_, done| {
      // SAFETY: a successful open completion carries a new owned descriptor.
      unsafe { Resource::from_completion(&done) }.map(DirectResource::from_os)
    })
  }

  #[inline]
  pub(crate) fn accept_direct(
    &mut self,
    listener: Descriptor,
  ) -> Ticket<io::Result<(DirectResource, SocketAddr)>> {
    if let Err(err) = listener.validate_for(self.lio()) {
      return self.refused(move || Err(err));
    }
    if let Some(slot) = self.lio().alloc_fixed_slot() {
      let lio = self.lio().downgrade();
      return self.submit_direct(
        (listener, SocketAddrBuf::unspecified(), slot, lio),
        |(listener, addr, slot, _)| {
          // SAFETY: `listener` was validated on this driver, stays owned until
          // completion, and `borrowed_lent!` prevents dropping aliases.
          let fd = unsafe { listener.alias_op_fd() };
          DirectOp::Create(
            borrowed_lent!(Op::Accept { fd, addr: NonNull::from(addr) }),
            *slot,
          )
        },
        |(_, addr, slot, lio), done| {
          if done.result() < 0 {
            if let Some(lio) = lio.upgrade() {
              lio.release_fixed_slot(*slot);
            }
            return Err(done.os_error());
          }
          let res = DirectResource::from_fixed_slot(*slot, lio.clone());
          let peer = socket_addr_from_buf(addr).map_err(|_| {
            io::Error::new(
              io::ErrorKind::Unsupported,
              "not an IP socket address",
            )
          })?;
          Ok((res, peer))
        },
      );
    }
    self.submit(
      (listener, SocketAddrBuf::unspecified()),
      |(listener, addr)| {
        // SAFETY: `listener` was validated on this driver, stays owned until
        // completion, and `action_lent!` prevents dropping aliases.
        let fd = unsafe { listener.alias_op_fd() };
        action_lent!(Op::Accept { fd, addr: NonNull::from(addr) })
      },
      |(_, addr), done| {
        // SAFETY: a successful accept completion carries a new owned socket.
        let res = unsafe { Resource::from_completion(&done) }?;
        let peer = socket_addr_from_buf(addr).map_err(|_| {
          io::Error::new(io::ErrorKind::Unsupported, "not an IP socket address")
        })?;
        Ok((DirectResource::from_os(res), peer))
      },
    )
  }

  #[inline]
  pub(crate) fn socket_direct(
    &mut self,
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> Ticket<io::Result<DirectResource>> {
    if let Some(slot) = self.lio().alloc_fixed_slot() {
      let lio = self.lio().downgrade();
      return self.submit_direct(
        (Some(Op::Socket { domain, ty, proto }), slot, lio),
        |(op, slot, _)| DirectOp::Create(borrowed_op!(held(op.take())), *slot),
        |(_, slot, lio), done| {
          if done.result() >= 0 {
            Ok(DirectResource::from_fixed_slot(*slot, lio.clone()))
          } else {
            if let Some(lio) = lio.upgrade() {
              lio.release_fixed_slot(*slot);
            }
            Err(done.os_error())
          }
        },
      );
    }
    self.submit_owned(Op::Socket { domain, ty, proto }, owned, |_, done| {
      // SAFETY: a successful socket completion carries a new owned socket.
      unsafe { Resource::from_completion(&done) }.map(DirectResource::from_os)
    })
  }

  #[inline]
  pub(crate) fn close_direct(
    &mut self,
    res: DirectResource,
  ) -> Ticket<io::Result<()>> {
    let slot_opt = match res.take_fixed_for_close_on(self.lio()) {
      Ok(slot_opt) => slot_opt,
      Err(err) => return self.refused(move || Err(err)),
    };
    let Some((slot, lio)) = slot_opt else {
      return self.finished(Ok(()));
    };
    self.submit_direct(
      (slot, lio),
      |(slot, _)| DirectOp::Close(*slot),
      |(slot, lio), done| {
        if let Some(lio) = lio.upgrade() {
          lio.release_fixed_slot(*slot);
        }
        done.status()
      },
    )
  }
}

fn is_transient_accept_error(err: &io::Error) -> bool {
  matches!(
    err.kind(),
    io::ErrorKind::ConnectionAborted
      | io::ErrorKind::ConnectionReset
      | io::ErrorKind::Interrupted
      | io::ErrorKind::WouldBlock
  )
}

struct AcceptMultiQueue<T> {
  ready: AllocDeque<T>,
}

enum AcceptMultiMode<T, F> {
  Idle,
  Multi {
    queue: AllocRc<RefCell<AcceptMultiQueue<T>>>,
    ticket: Option<Ticket<Option<io::Error>>>,
  },
  Fallback(F),
  Ended,
}

trait AcceptMultiKind: 'static {
  type Item: 'static;
  type Fallback: OpModel<Item = io::Result<(Self::Item, SocketAddr)>>;
  const DIRECT: bool;

  fn new_fallback(listener: Descriptor) -> Self::Fallback;

  fn accept_completion(
    done: &Completion,
    lio: &crate::driver::WeakLio,
  ) -> io::Result<Self::Item>;

  fn close_abandoned(done: &Completion, lio: &crate::driver::WeakLio);
}

struct OsAcceptKind;

impl AcceptMultiKind for OsAcceptKind {
  type Item = Resource;
  type Fallback = Accept;
  const DIRECT: bool = false;

  fn new_fallback(listener: Descriptor) -> Accept {
    Accept::new(listener)
  }

  fn accept_completion(
    done: &Completion,
    _lio: &crate::driver::WeakLio,
  ) -> io::Result<Resource> {
    // SAFETY: a successful non-direct accept completion carries a new owned socket.
    unsafe { Resource::from_completion(done) }
  }

  fn close_abandoned(done: &Completion, _lio: &crate::driver::WeakLio) {
    // SAFETY: a successful non-direct accept completion carries a new owned socket.
    let _ = unsafe { Resource::from_completion(done) };
  }
}

struct DirectAcceptKind;

impl AcceptMultiKind for DirectAcceptKind {
  type Item = DirectResource;
  type Fallback = AcceptDirect;
  const DIRECT: bool = true;

  fn new_fallback(listener: Descriptor) -> AcceptDirect {
    AcceptDirect::new(listener)
  }

  fn accept_completion(
    done: &Completion,
    lio: &crate::driver::WeakLio,
  ) -> io::Result<DirectResource> {
    assert!(done.result() >= 0);
    // SAFETY: kernel-allocated fixed slot returned by multishot accept.
    let slot = unsafe { FixedSlot::from_raw(done.result() as u32) };
    Ok(DirectResource::from_fixed_slot(slot, lio.clone()))
  }

  fn close_abandoned(done: &Completion, lio: &crate::driver::WeakLio) {
    assert!(done.result() >= 0);
    if let Some(lio) = lio.upgrade() {
      // SAFETY: kernel-allocated fixed slot returned by multishot accept.
      let slot = unsafe { FixedSlot::from_raw(done.result() as u32) };
      lio.close_fixed_slot(slot);
    }
  }
}

struct AcceptMultiState<K: AcceptMultiKind> {
  listener: Descriptor,
  mode: AcceptMultiMode<K::Item, K::Fallback>,
}

impl<K: AcceptMultiKind> AcceptMultiState<K> {
  fn new(listener: Descriptor) -> Self {
    Self { listener, mode: AcceptMultiMode::Idle }
  }

  fn arm_multi(
    listener: &Descriptor,
    queue: &AllocRc<RefCell<AcceptMultiQueue<K::Item>>>,
    cx: &mut Cx<'_>,
  ) -> Ticket<Option<io::Error>> {
    let fd = match listener.owned_op_fd(cx.lio()) {
      Ok(fd) => fd,
      Err(err) => return cx.refused(move || Some(err)),
    };
    let weak_lio = cx.lio().downgrade();
    cx.submit_multishot(
      (listener.clone(), Some(fd), AllocRc::clone(queue), weak_lio),
      |(_, fd, _, _)| MultishotOp::Accept {
        fd: held(fd.take()),
        direct: K::DIRECT,
      },
      |(_, _, queue, lio), done| {
        let more = done.flags().contains(CompletionFlags::MORE);
        if AllocRc::strong_count(queue) == 1 {
          if done.result() >= 0 {
            K::close_abandoned(&done, lio);
          }
          return None;
        }
        if done.result() >= 0 {
          match K::accept_completion(&done, lio) {
            Ok(res) => {
              queue.borrow_mut().ready.push_back(res);
              None
            }
            Err(err) if !more => Some(err),
            Err(_) => None,
          }
        } else if !more {
          Some(done.os_error())
        } else {
          None
        }
      },
    )
  }

  fn poll_multi(&mut self, cx: &mut Cx<'_>) -> Next<io::Result<K::Item>> {
    let AcceptMultiMode::Multi { queue, ticket } = &mut self.mode else {
      unreachable!("poll_multi requires Multi mode");
    };

    if let Some(conn) = queue.borrow_mut().ready.pop_front() {
      return Next::Item(Ok(conn));
    }

    if let Some(t) = ticket.as_mut() {
      match t.poll_with_cancelled(cx) {
        crate::model::Step::Pending => {
          return match queue.borrow_mut().ready.pop_front() {
            Some(conn) => Next::Item(Ok(conn)),
            None => Next::Pending,
          };
        }
        crate::model::Step::Done((terminal_err, cancelled)) => {
          *ticket = None;
          if let Some(conn) = queue.borrow_mut().ready.pop_front() {
            assert!(terminal_err.is_none());
            return Next::Item(Ok(conn));
          }
          if !cancelled && let Some(err) = terminal_err {
            if !is_transient_accept_error(&err) {
              self.mode = AcceptMultiMode::Ended;
            }
            return Next::Item(Err(err));
          }
        }
      }
    }

    let mut new_ticket = Self::arm_multi(&self.listener, queue, cx);
    match new_ticket.poll_with_cancelled(cx) {
      crate::model::Step::Pending => {
        *ticket = Some(new_ticket);
        match queue.borrow_mut().ready.pop_front() {
          Some(conn) => Next::Item(Ok(conn)),
          None => Next::Pending,
        }
      }
      crate::model::Step::Done((terminal_err, cancelled)) => {
        if let Some(conn) = queue.borrow_mut().ready.pop_front() {
          assert!(terminal_err.is_none());
          return Next::Item(Ok(conn));
        }
        if !cancelled && let Some(err) = terminal_err {
          if !is_transient_accept_error(&err) {
            self.mode = AcceptMultiMode::Ended;
          }
          return Next::Item(Err(err));
        }
        self.mode = AcceptMultiMode::Ended;
        Next::End
      }
    }
  }

  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<io::Result<K::Item>> {
    if matches!(self.mode, AcceptMultiMode::Idle) {
      if cx.lio().supports_multishot_accept(K::DIRECT) {
        let alloc = cx.lio().alloc_handle();
        let queue = AllocRc::new_in(
          RefCell::new(AcceptMultiQueue {
            ready: AllocDeque::new_in(alloc.clone()),
          }),
          alloc,
        );
        let ticket = Self::arm_multi(&self.listener, &queue, cx);
        self.mode = AcceptMultiMode::Multi { queue, ticket: Some(ticket) };
      } else {
        self.mode =
          AcceptMultiMode::Fallback(K::new_fallback(self.listener.clone()));
      }
    }

    match &mut self.mode {
      AcceptMultiMode::Idle => unreachable!("mode initialized above"),
      AcceptMultiMode::Ended => Next::End,
      AcceptMultiMode::Fallback(accept) => {
        let res = ready!(accept.poll(cx)).map(|(conn, _addr)| conn);
        let keep_going = match &res {
          Ok(_) => true,
          Err(err) => is_transient_accept_error(err),
        };
        if keep_going {
          *accept = K::new_fallback(self.listener.clone());
        } else {
          self.mode = AcceptMultiMode::Ended;
        }
        Next::Item(res)
      }
      AcceptMultiMode::Multi { .. } => self.poll_multi(cx),
    }
  }
}

/// Continuously accepts incoming connections into OS [`Resource`] handles,
/// using `io_uring` multishot accept where supported and falling back to
/// repeated [`Accept`] operations elsewhere.
#[must_use = "a stream does nothing until it is started or polled"]
pub struct AcceptMulti(AcceptMultiState<OsAcceptKind>);

impl AcceptMulti {
  pub(crate) fn new(listener: Descriptor) -> Self {
    Self(AcceptMultiState::new(listener))
  }
}

impl OpStream for AcceptMulti {
  type Item = io::Result<Resource>;

  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<Self::Item> {
    self.0.poll_next(cx)
  }
}

/// Continuously accepts incoming connections into ring-local
/// [`DirectResource`] handles.
///
/// On Linux `io_uring` (5.19+), submits a single multishot
/// `IORING_OP_ACCEPT` with `IORING_ACCEPT_MULTISHOT | IORING_FILE_INDEX_ALLOC`
/// and automatically re-arms if the kernel terminates multishot delivery.
/// On all other backends, transparently falls back to repeated
/// [`accept_direct`](crate::api::accept_direct) calls.
#[must_use = "a stream does nothing until it is started or polled"]
pub struct AcceptMultiDirect(AcceptMultiState<DirectAcceptKind>);

impl AcceptMultiDirect {
  pub(crate) fn new(listener: Descriptor) -> Self {
    Self(AcceptMultiState::new(listener))
  }
}

impl OpStream for AcceptMultiDirect {
  type Item = io::Result<DirectResource>;

  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<Self::Item> {
    self.0.poll_next(cx)
  }
}

struct RecvMultiQueue {
  ready: AllocDeque<io::Result<RecvBuf>>,
  eof: bool,
}

enum RecvMultiMode {
  Idle,
  Multi {
    buf_group: u16,
    queue: AllocRc<RefCell<RecvMultiQueue>>,
    ticket: Option<Ticket<Option<io::Error>>>,
    fallback_once: bool,
  },
  MultiFallback {
    buf_group: u16,
    queue: AllocRc<RefCell<RecvMultiQueue>>,
    recv: Recv<Vec<u8>>,
  },
  Fallback(Option<Recv<Vec<u8>>>),
  Ended,
}

#[must_use = "a stream does nothing until it is started or polled"]
pub struct RecvMulti {
  socket: Descriptor,
  flags: RecvFlags,
  mode: RecvMultiMode,
}

impl RecvMulti {
  pub(crate) fn new(socket: Descriptor, flags: RecvFlags) -> Self {
    Self { socket, flags, mode: RecvMultiMode::Idle }
  }

  fn return_buf(
    buf_group: u16,
    buf_id: Option<u16>,
    lio: &crate::driver::WeakLio,
  ) {
    if let Some(bid) = buf_id
      && let Some(lio) = lio.upgrade()
    {
      lio.return_provided_buf(buf_group, bid);
    }
  }

  fn complete_multi(
    buf_group: u16,
    queue: &AllocRc<RefCell<RecvMultiQueue>>,
    lio: &crate::driver::WeakLio,
    done: Completion,
  ) -> Option<io::Error> {
    let more = done.flags().contains(CompletionFlags::MORE);
    let result = done.result();
    let buf_id = done.buf_id();
    if AllocRc::strong_count(queue) == 1 {
      Self::return_buf(buf_group, buf_id, lio);
      return None;
    }
    if result > 0 {
      let Some(bid) = buf_id else {
        queue.borrow_mut().ready.push_back(Err(io::Error::other(
          "multishot recv completed without a provided buffer",
        )));
        return None;
      };
      let Some(lio_strong) = lio.upgrade() else {
        queue.borrow_mut().ready.push_back(Err(io::Error::other(
          "multishot recv driver dropped before buffer takeover",
        )));
        return None;
      };
      if let Some(buf) =
        lio_strong.take_provided_buf(buf_group, bid, result as usize)
      {
        queue
          .borrow_mut()
          .ready
          .push_back(Ok(RecvBuf::from_provided(buf, lio.clone())));
      } else {
        lio_strong.return_provided_buf(buf_group, bid);
        queue.borrow_mut().ready.push_back(Err(io::Error::other(
          "multishot recv provided buffer unavailable",
        )));
      }
      None
    } else if result == 0 {
      Self::return_buf(buf_group, buf_id, lio);
      queue.borrow_mut().eof = true;
      None
    } else {
      Self::return_buf(buf_group, buf_id, lio);
      if !more { Some(done.os_error()) } else { None }
    }
  }

  fn arm_multi(
    socket: &Descriptor,
    buf_group: u16,
    flags: RecvFlags,
    queue: &AllocRc<RefCell<RecvMultiQueue>>,
    cx: &mut Cx<'_>,
  ) -> Ticket<Option<io::Error>> {
    let fd = match socket.owned_op_fd(cx.lio()) {
      Ok(fd) => fd,
      Err(err) => return cx.refused(move || Some(err)),
    };
    let weak_lio = cx.lio().downgrade();
    cx.submit_multishot(
      (
        socket.clone(),
        Some(fd),
        buf_group,
        flags,
        AllocRc::clone(queue),
        weak_lio,
      ),
      |(_, fd, buf_group, flags, _, _)| MultishotOp::Recv {
        fd: held(fd.take()),
        buf_group: *buf_group,
        flags: *flags,
      },
      |(_, _, buf_group, _, queue, lio), done| {
        Self::complete_multi(*buf_group, queue, lio, done)
      },
    )
  }

  fn take_queued(
    queue: &RefCell<RecvMultiQueue>,
  ) -> Option<Next<io::Result<RecvBuf>>> {
    let mut q = queue.borrow_mut();
    if let Some(item) = q.ready.pop_front() {
      return Some(Next::Item(item));
    }
    if q.eof {
      return Some(Next::End);
    }
    None
  }

  fn finish_multi_done(
    &mut self,
    terminal_err: Option<io::Error>,
    cancelled: bool,
    end_on_empty: bool,
  ) -> Option<Next<io::Result<RecvBuf>>> {
    let RecvMultiMode::Multi { queue, .. } = &self.mode else {
      unreachable!("finish_multi_done requires Multi mode");
    };
    if let Some(next) = Self::take_queued(queue) {
      if matches!(next, Next::End | Next::Item(Err(_))) {
        self.mode = RecvMultiMode::Ended;
      } else {
        assert!(terminal_err.is_none());
      }
      return Some(next);
    }
    if !cancelled && let Some(err) = terminal_err {
      self.mode = RecvMultiMode::Ended;
      return Some(Next::Item(Err(err)));
    }
    if end_on_empty {
      self.mode = RecvMultiMode::Ended;
      return Some(Next::End);
    }
    None
  }

  fn enter_multi_fallback(
    &mut self,
    cx: &mut Cx<'_>,
  ) -> Next<io::Result<RecvBuf>> {
    let RecvMultiMode::Multi { buf_group, queue, .. } = &self.mode else {
      unreachable!("enter_multi_fallback requires Multi mode");
    };
    let buf_group = *buf_group;
    let queue = AllocRc::clone(queue);
    let buf = cx.lio().take_recv_buf();
    let recv = Recv::new(self.socket.clone(), buf, self.flags);
    self.mode = RecvMultiMode::MultiFallback { buf_group, queue, recv };
    self.poll_multi_fallback(cx)
  }

  fn poll_multi_fallback(
    &mut self,
    cx: &mut Cx<'_>,
  ) -> Next<io::Result<RecvBuf>> {
    let RecvMultiMode::MultiFallback { buf_group, queue, recv } =
      &mut self.mode
    else {
      unreachable!("poll_multi_fallback requires MultiFallback mode");
    };
    let (res, buf) = ready!(recv.poll(cx));
    let buf_group = *buf_group;
    let queue = AllocRc::clone(queue);
    match res {
      Ok(0) => {
        cx.lio().recycle_recv_buf(buf);
        self.mode = RecvMultiMode::Ended;
        Next::End
      }
      Ok(_) => {
        self.mode = RecvMultiMode::Multi {
          buf_group,
          queue,
          ticket: None,
          fallback_once: false,
        };
        Next::Item(Ok(RecvBuf::from_pooled(buf, cx.lio().downgrade())))
      }
      Err(err) => {
        cx.lio().recycle_recv_buf(buf);
        self.mode = RecvMultiMode::Ended;
        Next::Item(Err(err))
      }
    }
  }

  fn take_queued_or_end(&mut self) -> Option<Next<io::Result<RecvBuf>>> {
    let RecvMultiMode::Multi { queue, .. } = &self.mode else {
      unreachable!("take_queued_or_end requires Multi mode");
    };
    let next = Self::take_queued(queue)?;
    if matches!(next, Next::End | Next::Item(Err(_))) {
      self.mode = RecvMultiMode::Ended;
    }
    Some(next)
  }

  fn poll_multi(&mut self, cx: &mut Cx<'_>) -> Next<io::Result<RecvBuf>> {
    if let Some(next) = self.take_queued_or_end() {
      return next;
    }

    let RecvMultiMode::Multi { ticket, fallback_once, .. } = &mut self.mode
    else {
      unreachable!("poll_multi requires Multi mode");
    };
    if let Some(t) = ticket.as_mut() {
      match t.poll_with_cancelled(cx) {
        Step::Pending => {
          return self.take_queued_or_end().unwrap_or(Next::Pending);
        }
        Step::Done((terminal_err, cancelled)) => {
          *ticket = None;
          if cancelled {
            *fallback_once = true;
          }
          if let Some(next) =
            self.finish_multi_done(terminal_err, cancelled, false)
          {
            return next;
          }
        }
      }
    }

    let RecvMultiMode::Multi { buf_group, queue, ticket, fallback_once } =
      &mut self.mode
    else {
      unreachable!("poll_multi requires Multi mode");
    };
    if *fallback_once {
      return self.enter_multi_fallback(cx);
    }

    let mut new_ticket =
      Self::arm_multi(&self.socket, *buf_group, self.flags, queue, cx);
    match new_ticket.poll_with_cancelled(cx) {
      Step::Pending => {
        *ticket = Some(new_ticket);
        self.take_queued_or_end().unwrap_or(Next::Pending)
      }
      Step::Done((terminal_err, cancelled)) => {
        if cancelled {
          *fallback_once = true;
          if let Some(next) =
            self.finish_multi_done(terminal_err, cancelled, false)
          {
            return next;
          }
          return self.enter_multi_fallback(cx);
        }
        self
          .finish_multi_done(terminal_err, cancelled, true)
          .unwrap_or(Next::End)
      }
    }
  }
}

impl Drop for RecvMulti {
  fn drop(&mut self) {
    match &mut self.mode {
      RecvMultiMode::Multi { queue, .. }
      | RecvMultiMode::MultiFallback { queue, .. } => {
        queue.borrow_mut().ready.clear();
      }
      _ => {}
    }
  }
}

impl OpStream for RecvMulti {
  type Item = io::Result<RecvBuf>;

  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<Self::Item> {
    if matches!(self.mode, RecvMultiMode::Idle) {
      if let Some(buf_group) = cx.lio().supports_multishot_recv() {
        let alloc = cx.lio().alloc_handle();
        let queue = AllocRc::new_in(
          RefCell::new(RecvMultiQueue {
            ready: AllocDeque::new_in(alloc.clone()),
            eof: false,
          }),
          alloc,
        );
        let ticket =
          Self::arm_multi(&self.socket, buf_group, self.flags, &queue, cx);
        self.mode = RecvMultiMode::Multi {
          buf_group,
          queue,
          ticket: Some(ticket),
          fallback_once: false,
        };
      } else {
        self.mode = RecvMultiMode::Fallback(None);
      }
    }

    match &mut self.mode {
      RecvMultiMode::Idle => unreachable!("mode initialized above"),
      RecvMultiMode::Ended => Next::End,
      RecvMultiMode::Fallback(slot) => {
        let recv = slot.get_or_insert_with(|| {
          let buf = cx.lio().take_recv_buf();
          Recv::new(self.socket.clone(), buf, self.flags)
        });
        let (res, buf) = ready!(recv.poll(cx));
        *slot = None;
        match res {
          Ok(0) => {
            cx.lio().recycle_recv_buf(buf);
            self.mode = RecvMultiMode::Ended;
            Next::End
          }
          Ok(_) => {
            Next::Item(Ok(RecvBuf::from_pooled(buf, cx.lio().downgrade())))
          }
          Err(err) => {
            cx.lio().recycle_recv_buf(buf);
            self.mode = RecvMultiMode::Ended;
            Next::Item(Err(err))
          }
        }
      }
      RecvMultiMode::Multi { .. } => self.poll_multi(cx),
      RecvMultiMode::MultiFallback { .. } => self.poll_multi_fallback(cx),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Lio;
  use crate::api::io::Io;
  use crate::backend::op::socket_addr_into_buf;
  use crate::backend::testing::{Checked, POISON, ScriptedBackend};
  use crate::model;
  use std::cell::RefCell;
  use std::collections::VecDeque;
  use std::rc::Rc;

  const EIO: isize = -5;

  type Item<M> = <M as OpModel>::Item;

  /// Runs the operation `make` builds twice, on its own through [`Io`] and
  /// polled as a model, and finishes each with `result`. Returns what each
  /// run submitted and produced, which must not depend on how it ran.
  fn run<M>(make: impl Fn() -> M, result: isize) -> Vec<(Op, Item<M>)>
  where
    M: OpModel + 'static,
    Item<M>: 'static,
  {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 1).unwrap();
    let items = Rc::new(RefCell::new(Vec::new()));
    let mut submitted = Vec::new();
    for polled in [false, true] {
      let sink = Rc::clone(&items);
      if polled {
        let _task =
          model::spawn(&lio, make(), move |item| sink.borrow_mut().push(item));
      } else {
        Io::from_op(make())
          .with_lio(&lio)
          .when_done(move |item| sink.borrow_mut().push(item));
      }
      lio.try_run().unwrap();
      let in_flight = backend.in_flight();
      assert_eq!(in_flight.len(), 1, "one operation, one submission");
      submitted.push(backend.op(in_flight[0]).unwrap());
      backend.complete(in_flight[0], result);
      lio.try_run().unwrap();
      assert!(!lio.is_full(), "the slot is free again");
    }
    let items = std::mem::take(&mut *items.borrow_mut());
    assert_eq!(items.len(), 2, "each run produced one item");
    submitted.into_iter().zip(items).collect()
  }

  fn file() -> Resource {
    Resource::stdin()
  }

  fn desc() -> Descriptor {
    Descriptor::Os(Resource::stdin())
  }

  fn path(name: &str) -> CString {
    CString::new(name).unwrap()
  }

  fn addr() -> SocketAddr {
    "127.0.0.1:4000".parse().unwrap()
  }

  /// An operation that only reports success: `make` must submit what
  /// `submits` accepts, and turn a result into `Ok(())` or its OS error.
  fn reports_status<M>(make: impl Fn() -> M, submits: impl Fn(&Op) -> bool)
  where
    M: OpModel<Item = io::Result<()>> + 'static,
  {
    for (op, item) in run(&make, 0) {
      assert!(submits(&op), "unexpected submission: {op:?}");
      item.unwrap();
    }
    for (_, item) in run(&make, EIO) {
      assert_eq!(item.unwrap_err().raw_os_error(), Some(5));
    }
  }

  #[test]
  fn operations_that_report_status_submit_their_op() {
    reports_status(Nop::new, |op| matches!(op, Op::Nop));
    reports_status(
      || Connect::new(desc(), socket_addr_into_buf(addr())),
      |op| matches!(op, Op::Connect { addr: to, .. } if socket_addr_from_buf(to).ok() == Some(addr())),
    );
    reports_status(
      || Bind::new(desc(), socket_addr_into_buf(addr())),
      |op| matches!(op, Op::Bind { addr: at, .. } if socket_addr_from_buf(at).ok() == Some(addr())),
    );
    reports_status(
      || Listen::new(desc(), 7),
      |op| matches!(op, Op::Listen { backlog: 7, .. }),
    );
    reports_status(
      || Shutdown::new(desc(), ShutdownHow::Write),
      |op| matches!(op, Op::Shutdown { how: ShutdownHow::Write, .. }),
    );
    reports_status(
      || Fsync::new(desc(), false),
      |op| matches!(op, Op::Fsync { data_only: false, .. }),
    );
    reports_status(
      || Fsync::new(desc(), true),
      |op| matches!(op, Op::Fsync { data_only: true, .. }),
    );
    reports_status(
      || Ftruncate::new(desc(), 128),
      |op| matches!(op, Op::Ftruncate { len: 128, .. }),
    );
    reports_status(
      || UnlinkAt::new(file(), path("gone"), UnlinkKind::File),
      |op| matches!(op, Op::UnlinkAt { path, kind: UnlinkKind::File, .. } if path.as_bytes() == b"gone"),
    );
    reports_status(
      || RenameAt::new(file(), path("old"), file(), path("new")),
      |op| matches!(op, Op::RenameAt { old_path, new_path, .. } if old_path.as_bytes() == b"old" && new_path.as_bytes() == b"new"),
    );
    reports_status(
      || MkdirAt::new(file(), path("dir"), FileMode::empty()),
      |op| matches!(op, Op::MkdirAt { path, .. } if path.as_bytes() == b"dir"),
    );
    reports_status(
      || LinkAt::new(file(), path("from"), file(), path("to"), LinkKind::Soft),
      |op| matches!(op, Op::LinkAt { kind: LinkKind::Soft, source_path, new_path, .. } if source_path.as_bytes() == b"from" && new_path.as_bytes() == b"to"),
    );
  }

  #[test]
  fn set_times_submits_fd_and_path_targets() {
    reports_status(
      || {
        SetTimes::new(
          SetTimesTarget::Fd { fd: file() },
          FileTimeUpdate::Now,
          FileTimeUpdate::Omit,
        )
      },
      |op| {
        matches!(
          op,
          Op::SetTimes {
            target: SetTimesTarget::Fd { .. },
            accessed: FileTimeUpdate::Now,
            modified: FileTimeUpdate::Omit,
          }
        )
      },
    );
    reports_status(
      || {
        SetTimes::new(
          SetTimesTarget::Path {
            dir_fd: file(),
            path: path("t"),
            follow_symlinks: false,
          },
          FileTimeUpdate::At(crate::backend::op::FileTime {
            secs: 42,
            nanos: 123,
          }),
          FileTimeUpdate::Now,
        )
      },
      |op| {
        matches!(
          op,
          Op::SetTimes {
            target: SetTimesTarget::Path { path, follow_symlinks: false, .. },
            accessed: FileTimeUpdate::At(crate::backend::op::FileTime {
              secs: 42,
              nanos: 123,
            }),
            modified: FileTimeUpdate::Now,
          } if path.as_bytes() == b"t"
        )
      },
    );
  }

  #[test]
  fn socket_and_openat_own_the_resource_they_create() {
    let socket =
      || Socket::new(SockDomain::IPV4, SockType::STREAM, SockProto::TCP);
    for (op, item) in run(socket, 9) {
      assert!(matches!(op, Op::Socket { .. }));
      item.unwrap();
    }
    for (_, item) in run(socket, EIO) {
      assert_eq!(item.unwrap_err().raw_os_error(), Some(5));
    }

    let open =
      || OpenAt::new(file(), path("f"), OpenFlags::READ, FileMode::empty());
    for (op, item) in run(open, 9) {
      assert!(matches!(op, Op::OpenAt { path, .. } if path.as_bytes() == b"f"));
      item.unwrap();
    }
    for (_, item) in run(open, EIO) {
      assert_eq!(item.unwrap_err().raw_os_error(), Some(5));
    }
  }

  #[test]
  fn read_returns_the_buffer_with_only_the_written_bytes() {
    let read = || Read::new(desc(), Vec::<u8>::with_capacity(8), Some(40));
    for (op, (result, buf)) in run(read, 3) {
      assert!(matches!(op, Op::Read { iov_count: 1, offset: Some(40), .. }));
      assert_eq!(result.unwrap(), 3);
      assert_eq!(buf, [POISON; 3]);
    }
    for (_, (result, buf)) in run(read, EIO) {
      assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
      assert!(buf.is_empty());
    }
  }

  #[test]
  fn read_fills_several_regions_in_order() {
    let read = || {
      let bufs = (Vec::<u8>::with_capacity(4), Vec::<u8>::with_capacity(4));
      Read::new(desc(), bufs, None)
    };
    for (op, (result, (first, second))) in run(read, 6) {
      assert!(matches!(op, Op::Read { iov_count: 2, offset: None, .. }));
      assert_eq!(result.unwrap(), 6);
      assert_eq!((first.len(), second.len()), (4, 2));
    }
  }

  #[test]
  fn an_offset_the_os_cannot_take_submits_nothing_and_fails() {
    let past = Some(u64::MAX);
    for (op, (result, buf)) in
      run(|| Read::new(desc(), Vec::<u8>::with_capacity(8), past), 0)
    {
      assert!(matches!(op, Op::Nop), "no read was submitted");
      assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
      assert!(buf.is_empty());
    }
    for (op, (result, buf)) in run(|| Write::new(desc(), vec![1u8; 4], past), 0)
    {
      assert!(matches!(op, Op::Nop), "no write was submitted");
      assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
      assert_eq!(buf, [1; 4]);
    }
    for (op, result) in run(|| Ftruncate::new(desc(), u64::MAX), 0) {
      assert!(matches!(op, Op::Nop), "no ftruncate was submitted");
      assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
    let bad_time = FileTimeUpdate::At(crate::backend::op::FileTime {
      secs: 0,
      nanos: 1_000_000_000,
    });
    for (op, result) in run(
      || {
        SetTimes::new(
          SetTimesTarget::Fd { fd: file() },
          bad_time,
          FileTimeUpdate::Omit,
        )
      },
      0,
    ) {
      assert!(matches!(op, Op::Nop), "no set_times was submitted");
      assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
    for (op, result) in run(
      || {
        SetTimes::new(
          SetTimesTarget::Fd { fd: file() },
          FileTimeUpdate::Omit,
          bad_time,
        )
      },
      0,
    ) {
      assert!(matches!(op, Op::Nop), "no set_times was submitted");
      assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
  }

  #[test]
  fn write_returns_the_count_and_the_buffer() {
    let write = || Write::new(desc(), vec![1u8; 4], Some(2));
    for (op, (result, buf)) in run(write, 3) {
      assert!(matches!(op, Op::Write { iov_count: 1, offset: Some(2), .. }));
      assert_eq!(result.unwrap(), 3);
      assert_eq!(buf, [1; 4]);
    }
    for (_, (result, buf)) in run(write, EIO) {
      assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
      assert_eq!(buf, [1; 4]);
    }
    let two = || Write::new(desc(), (vec![1u8; 2], vec![2u8; 2]), None);
    for (op, (result, _)) in run(two, 4) {
      assert!(matches!(op, Op::Write { iov_count: 2, .. }));
      assert_eq!(result.unwrap(), 4);
    }
  }

  #[test]
  fn recv_returns_the_buffer_with_only_the_received_bytes() {
    let recv =
      || Recv::new(desc(), Vec::<u8>::with_capacity(8), RecvFlags::PEEK);
    for (op, (result, buf)) in run(recv, 3) {
      let Op::Recv { msg, flags, .. } = op else {
        panic!("recv must submit a recv");
      };
      assert_eq!(msg.buf_count.get(), 1);
      assert_eq!(flags, RecvFlags::PEEK);
      assert_eq!(result.unwrap(), 3);
      assert_eq!(buf, [POISON; 3]);
    }
    for (_, (result, buf)) in run(recv, EIO) {
      assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
      assert!(buf.is_empty());
    }
  }

  #[test]
  fn recv_from_reports_no_sender_when_none_was_written() {
    let recv =
      || RecvFrom::new(desc(), Vec::<u8>::with_capacity(8), RecvFlags::empty());
    for (op, (result, buf, from)) in run(recv, 2) {
      assert!(matches!(op, Op::Recv { .. }));
      assert_eq!(result.unwrap(), 2);
      assert_eq!(buf.len(), 2);
      assert_eq!(from, None, "the scripted backend writes no address");
    }
    for (_, (result, _, from)) in run(recv, EIO) {
      assert!(result.is_err());
      assert_eq!(from, None);
    }
  }

  #[test]
  fn send_returns_the_count_and_the_buffer() {
    let send =
      || Send::new(desc(), b"hello".to_vec(), Some(addr()), SendFlags::OOB);
    for (op, (result, buf)) in run(send, 5) {
      let Op::Send { msg, flags, .. } = op else {
        panic!("send must submit a send");
      };
      assert_eq!(msg.buf_count.get(), 1);
      assert_eq!(flags, SendFlags::OOB);
      assert_eq!(result.unwrap(), 5);
      assert_eq!(buf, b"hello");
    }
    for (_, (result, buf)) in run(send, EIO) {
      assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
      assert_eq!(buf, b"hello");
    }
  }

  #[test]
  fn empty_buffer_collections_submit_one_empty_region() {
    let send =
      || Send::new(desc(), Vec::<Vec<u8>>::new(), None, SendFlags::empty());
    for (op, _) in run(send, 0) {
      let Op::Send { msg, .. } = op else { panic!("send must submit a send") };
      assert_eq!(msg.buf_count.get(), 1);
    }
    let recv = || Recv::new(desc(), Vec::<Vec<u8>>::new(), RecvFlags::empty());
    for (op, (result, bufs)) in run(recv, 0) {
      let Op::Recv { msg, .. } = op else { panic!("recv must submit a recv") };
      assert_eq!(msg.buf_count.get(), 1);
      assert_eq!(result.unwrap(), 0);
      assert!(bufs.is_empty());
    }
  }

  #[test]
  fn accept_reads_the_peer_address_for_its_family() {
    // The scripted backend writes no address, which is what an unnamed UNIX
    // peer looks like and what no IP peer does.
    for (op, item) in run(|| AcceptUnix::new(desc()), 9) {
      assert!(matches!(op, Op::Accept { .. }));
      let (_socket, peer) = item.unwrap();
      assert!(peer.is_unnamed());
    }
    for (op, item) in run(|| Accept::new(desc()), 9) {
      assert!(matches!(op, Op::Accept { .. }));
      assert_eq!(item.unwrap_err().kind(), io::ErrorKind::Unsupported);
    }
    for (_, item) in run(|| Accept::new(desc()), EIO) {
      assert_eq!(item.unwrap_err().raw_os_error(), Some(5));
    }
  }

  #[test]
  fn unix_addresses_are_read_from_their_buffer() {
    let mut buf = SocketAddrBuf::unspecified();
    assert!(UnixAddr::from_buf(&buf).unwrap().is_unnamed());

    buf.family = SocketAddrFamily::Unix;
    buf.unix_path[..4].copy_from_slice(b"sock");
    buf.unix_path_len = 4;
    let named = UnixAddr::from_buf(&buf).unwrap();
    assert_eq!(named.as_pathname(), Some(Path::new("sock")));
    assert!(!named.is_unnamed());

    buf.unix_path_len = 0;
    assert!(UnixAddr::from_buf(&buf).unwrap().is_unnamed());

    let ip = socket_addr_into_buf(addr());
    let err = UnixAddr::from_buf(&ip).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
  }

  #[test]
  fn stat_looks_at_a_path_or_a_file() {
    let by_path = || {
      Stat::new(StatOf::Path {
        dir: file(),
        path: path("f"),
        follow_symlinks: true,
      })
    };
    for (op, item) in run(by_path, 0) {
      assert!(matches!(
        op,
        Op::Stat { target: StatTarget::Path { path, follow_symlinks: true, .. }, .. } if path.as_bytes() == b"f"
      ));
      item.unwrap();
    }
    for (op, item) in run(|| Stat::new(StatOf::File(file())), EIO) {
      assert!(matches!(op, Op::Stat { target: StatTarget::Fd { .. }, .. }));
      assert_eq!(item.unwrap_err().raw_os_error(), Some(5));
    }
    for (op, item) in run(|| Stat::new(StatOf::InvalidPath), 0) {
      assert!(matches!(op, Op::Nop), "no stat was submitted");
      assert_eq!(item.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
  }

  #[test]
  fn read_dir_returns_its_buffer() {
    let read_dir = || ReadDir::new(file(), ReadDirBuf::default());
    for (op, item) in run(read_dir, 0) {
      assert!(matches!(op, Op::ReadDir { .. }));
      item.unwrap();
    }
    for (_, item) in run(read_dir, EIO) {
      assert_eq!(item.unwrap_err().raw_os_error(), Some(5));
    }
  }

  #[test]
  fn readlinkat_returns_the_buffer_with_only_the_written_bytes() {
    let readlink =
      || ReadlinkAt::new(file(), path("link"), Vec::<u8>::with_capacity(8));
    for (op, (result, buf)) in run(readlink, 3) {
      assert!(
        matches!(op, Op::ReadlinkAt { path, buf_len: 8, .. } if path.as_bytes() == b"link")
      );
      assert_eq!(result.unwrap(), 3);
      assert_eq!(buf, [POISON; 3]);
    }
    for (_, (result, buf)) in run(readlink, EIO) {
      assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
      assert!(buf.is_empty());
    }
  }

  #[test]
  fn getcwd_copies_the_directory_into_the_buffer() {
    let getcwd = || GetCwd::new(Vec::<u8>::with_capacity(8));
    // The scripted backend writes no directory: an empty one fits.
    for (op, (result, buf)) in run(getcwd, 0) {
      assert!(matches!(op, Op::GetCwd { .. }));
      assert_eq!(result.unwrap(), 0);
      assert!(buf.is_empty());
    }
    for (_, (result, _)) in run(getcwd, EIO) {
      assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
    }
  }

  #[test]
  fn spawn_reports_the_process_it_started() {
    let spawn =
      || Spawn::new(path("/bin/true"), vec![path("true")], Some(vec![]));
    for (op, item) in run(spawn, 1234) {
      let Op::Spawn { spec } = op else { panic!("spawn must submit a spawn") };
      assert_eq!(spec.program.as_bytes(), b"/bin/true");
      assert_eq!(spec.args, [path("true")]);
      assert_eq!(spec.env, Some(vec![]));
      assert_eq!(item.unwrap().as_raw(), 1234);
    }
    for (_, item) in run(spawn, EIO) {
      assert_eq!(item.unwrap_err().raw_os_error(), Some(5));
    }
  }

  #[test]
  fn sleep_and_interval_wait_on_the_driver_s_clock() {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 2).unwrap();
    crate::time::pause(&lio);
    let ticks = Rc::new(RefCell::new(Vec::new()));

    for polled in [false, true] {
      let sink = Rc::clone(&ticks);
      let sleep = Sleep::new(Duration::from_millis(5));
      if polled {
        let _task =
          model::spawn(&lio, sleep, move |tick| sink.borrow_mut().push(tick));
      } else {
        Io::from_op(sleep)
          .with_lio(&lio)
          .when_done(move |tick| sink.borrow_mut().push(tick));
      }
    }
    lio.try_run().unwrap();
    assert!(ticks.borrow().is_empty(), "no time has passed");
    assert!(backend.pushed().is_empty(), "a sleep is not backend work");
    lio.advance_time_by_ticks(10);
    lio.try_run().unwrap();
    assert_eq!(ticks.borrow().len(), 2);

    let sink = Rc::clone(&ticks);
    let interval = Interval::new(Duration::from_millis(5));
    assert_eq!(interval.period(), Duration::from_millis(5));
    let task = model::spawn_stream(&lio, interval, move |tick| {
      sink.borrow_mut().push(tick)
    });
    for _ in 0..3 {
      lio.advance_time_by_ticks(10);
      lio.try_run().unwrap();
    }
    assert_eq!(ticks.borrow().len(), 5, "one tick per period");
    task.cancel();
    lio.advance_time_by_ticks(10);
    lio.try_run().unwrap();
    assert_eq!(ticks.borrow().len(), 5, "a cancelled interval stops");
    assert!(ticks.borrow().iter().all(|tick| tick.is_ok()));
    assert!(!lio.is_full());
  }

  #[derive(Default)]
  struct MockAcceptState {
    multishot_os: bool,
    multishot_direct: bool,
    defer_cancel: bool,
    resource_close: Option<crate::api::resource::ResourceClose>,
    started: usize,
    started_direct: Vec<Option<bool>>,
    in_flight: Vec<crate::backend::OpKey>,
    events: VecDeque<(isize, bool, bool)>,
    closed_slots: Vec<FixedSlot>,
  }

  #[derive(Clone)]
  struct MockAcceptBackend(Rc<RefCell<MockAcceptState>>);

  impl MockAcceptBackend {
    fn new(multishot: bool) -> Self {
      Self::with_caps(multishot, multishot)
    }

    fn with_caps(multishot_os: bool, multishot_direct: bool) -> Self {
      Self(Rc::new(RefCell::new(MockAcceptState {
        multishot_os,
        multishot_direct,
        ..Default::default()
      })))
    }

    fn push_event(&self, result: isize, more: bool, cancelled: bool) {
      self.0.borrow_mut().events.push_back((result, more, cancelled));
    }

    fn started(&self) -> usize {
      self.0.borrow().started
    }

    fn started_direct(&self) -> Vec<Option<bool>> {
      self.0.borrow().started_direct.clone()
    }
  }

  impl crate::backend::IoBackend for MockAcceptBackend {
    fn init(&mut self, _cap: usize) -> io::Result<()> {
      Ok(())
    }

    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      self
        .0
        .borrow()
        .resource_close
        .unwrap_or_else(crate::api::resource::ResourceClose::noop)
    }

    fn start(
      &mut self,
      queued: crate::backend::Queued<'_>,
      _step_arena: &mut crate::alloc::Arena,
      _done: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key, _) = queued.begin();
      let mut state = self.0.borrow_mut();
      state.started += 1;
      state.started_direct.push(None);
      state.in_flight.push(key);
      started
    }

    fn cancel(
      &mut self,
      key: crate::backend::OpKey,
      done: &mut crate::backend::Done<'_>,
    ) {
      let mut state = self.0.borrow_mut();
      if state.defer_cancel {
        return;
      }
      if let Some(pos) = state.in_flight.iter().position(|&k| k == key) {
        state.in_flight.remove(pos);
        // SAFETY: mock backend owns no user memory.
        unsafe { done.cancelled(key, -125) };
      }
    }

    fn wait(
      &mut self,
      _timeout: Option<Duration>,
      done: &mut crate::backend::Done<'_>,
    ) -> io::Result<()> {
      let mut state = self.0.borrow_mut();
      while let Some((result, more, cancelled)) = state.events.pop_front() {
        let Some(&key) = state.in_flight.first() else {
          state.events.push_front((result, more, cancelled));
          break;
        };
        if more {
          // SAFETY: mock backend owns no user memory.
          unsafe { done.more(key, result) };
        } else {
          state.in_flight.remove(0);
          // SAFETY: mock backend owns no user memory.
          unsafe {
            if cancelled {
              done.cancelled(key, result);
            } else {
              done.complete(key, result);
            }
          }
        }
      }
      Ok(())
    }

    fn direct_fds(
      &mut self,
    ) -> Option<&mut dyn crate::backend::DirectFdBackend> {
      Some(self)
    }

    fn multishot(
      &mut self,
    ) -> Option<&mut dyn crate::backend::MultishotBackend> {
      let state = self.0.borrow();
      let enabled = state.multishot_os || state.multishot_direct;
      drop(state);
      enabled.then_some(self)
    }
  }

  impl crate::backend::DirectFdBackend for MockAcceptBackend {
    fn alloc_slot(&mut self) -> Option<FixedSlot> {
      None
    }

    fn release_slot(&mut self, _: FixedSlot) {}

    fn schedule_close(&mut self, slot: FixedSlot) {
      self.0.borrow_mut().closed_slots.push(slot);
    }

    fn start_create(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: FixedSlot,
      _: &mut crate::alloc::Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      op.refuse(-1)
    }

    fn start_close(
      &mut self,
      pending: crate::backend::PendingOp,
      _: FixedSlot,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      pending.refuse(-1)
    }
  }

  impl crate::backend::MultishotBackend for MockAcceptBackend {
    fn supports_accept(&mut self, direct: bool) -> bool {
      let state = self.0.borrow();
      if direct { state.multishot_direct } else { state.multishot_os }
    }

    fn start_accept_multi(
      &mut self,
      pending: crate::backend::PendingOp,
      _fd: OpFd,
      direct: bool,
      _done: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key) = pending.begin();
      let mut state = self.0.borrow_mut();
      state.started += 1;
      state.started_direct.push(Some(direct));
      state.in_flight.push(key);
      started
    }
  }

  #[test]
  fn accept_multi_os_rearms_and_closes_abandoned_resource_after_drop() {
    thread_local! {
      static CLOSED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    }
    fn record_close(raw: crate::api::resource::RawResource) {
      CLOSED.with(|closed| closed.borrow_mut().push(raw as usize));
    }

    CLOSED.with(|closed| closed.borrow_mut().clear());
    let backend = MockAcceptBackend::with_caps(true, false);
    {
      let mut state = backend.0.borrow_mut();
      state.defer_cancel = true;
      state.resource_close =
        Some(crate::api::resource::ResourceClose::with(record_close));
    }
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let stream = AcceptMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
    );
    let task = model::spawn_stream(&lio, stream, |_| {});
    assert_eq!(backend.started_direct(), vec![Some(false)]);

    task.cancel();
    backend.push_event(42, true, false);
    backend.push_event(-125, false, true);
    lio.try_run().unwrap();

    CLOSED.with(|closed| assert_eq!(*closed.borrow(), vec![42]));
  }

  fn transient_errno() -> isize {
    for code in 1..20_000i32 {
      if is_transient_accept_error(&io::Error::from_raw_os_error(code)) {
        return -(code as isize);
      }
    }
    panic!("platform has no transient accept errno");
  }

  #[test]
  fn accept_multi_rearms_after_transient_error_in_multi_and_fallback_modes() {
    let transient = transient_errno();

    let backend = MockAcceptBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);
    let stream = AcceptMultiDirect::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
    );
    let task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item);
    });
    backend.push_event(transient, false, false);
    lio.try_run().unwrap();
    assert_eq!(backend.started(), 2);
    backend.push_event(10, false, false);
    lio.try_run().unwrap();
    assert_eq!(seen.borrow().len(), 2);
    assert!(seen.borrow()[0].is_err());
    assert!(seen.borrow()[1].is_ok());
    task.cancel();
    lio.try_run().unwrap();

    let fb = MockAcceptBackend::new(false);
    let lio_fb = Lio::new_with_backend(Checked::new(fb.clone()), 4).unwrap();
    let seen_fb = Rc::new(RefCell::new(Vec::new()));
    let sink_fb = Rc::clone(&seen_fb);
    let stream_fb = AcceptMultiDirect::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
    );
    let task_fb = model::spawn_stream(&lio_fb, stream_fb, move |item| {
      sink_fb.borrow_mut().push(item);
    });
    fb.push_event(transient, false, false);
    lio_fb.try_run().unwrap();
    assert_eq!(fb.started(), 2);
    assert_eq!(seen_fb.borrow().len(), 1);
    assert!(seen_fb.borrow()[0].is_err());
    task_fb.cancel();
    lio_fb.try_run().unwrap();
  }

  #[test]
  fn accept_multi_direct_rearms_silently_on_cancelled_terminal_cqe() {
    let backend = MockAcceptBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = AcceptMultiDirect::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
    );
    let task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item);
    });
    assert_eq!(backend.started(), 1);

    backend.push_event(10, true, false);
    backend.push_event(-125, false, true);
    lio.try_run().unwrap();

    assert_eq!(backend.started(), 2);
    assert_eq!(seen.borrow().len(), 1);
    assert!(seen.borrow()[0].is_ok());

    backend.push_event(11, false, false);
    lio.try_run().unwrap();

    assert_eq!(backend.started(), 3);
    assert_eq!(seen.borrow().len(), 2);
    assert!(seen.borrow()[1].is_ok());

    task.cancel();
    lio.try_run().unwrap();
  }

  #[test]
  fn accept_multi_direct_ends_stream_on_real_terminal_error() {
    let backend = MockAcceptBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = AcceptMultiDirect::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
    );
    let _task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item);
    });
    assert_eq!(backend.started(), 1);

    backend.push_event(10, true, false);
    backend.push_event(EIO, false, false);
    lio.try_run().unwrap();

    assert_eq!(backend.started(), 1);
    let results = seen.borrow();
    assert_eq!(results.len(), 2);
    assert!(results[0].is_ok());
    assert_eq!(results[1].as_ref().unwrap_err().raw_os_error(), Some(5));
    drop(results);

    lio.try_run().unwrap();
    assert_eq!(backend.started(), 1);
  }

  #[test]
  fn accept_multi_direct_fallback_ends_stream_on_error() {
    let backend = MockAcceptBackend::new(false);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = AcceptMultiDirect::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
    );
    let _task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item);
    });
    assert_eq!(backend.started(), 1);

    backend.push_event(EIO, false, false);
    lio.try_run().unwrap();

    assert_eq!(backend.started(), 1);
    let results = seen.borrow();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].as_ref().unwrap_err().raw_os_error(), Some(5));
  }

  const MOCK_SLOT_SIZE: usize = 64;
  const MOCK_SLOTS: usize = 4;

  struct MockRecvEvent {
    result: isize,
    more: bool,
    cancelled: bool,
    buf_id: Option<u16>,
    payload: Option<Vec<u8>>,
  }

  struct MockRecvInFlight {
    key: crate::backend::OpKey,
    buf: Option<(*mut u8, usize)>,
  }

  struct MockRecvState {
    multishot: bool,
    defer_cancel: bool,
    fail_take_buf: bool,
    started: usize,
    slab: crate::backend::ProvidedSlab,
    in_flight: Vec<MockRecvInFlight>,
    events: VecDeque<MockRecvEvent>,
    returned: Vec<(u16, u16)>,
    recv_ptrs: Vec<usize>,
  }

  #[derive(Clone)]
  struct MockRecvBackend(Rc<RefCell<MockRecvState>>);

  impl MockRecvBackend {
    fn new(multishot: bool) -> Self {
      Self(Rc::new(RefCell::new(MockRecvState {
        multishot,
        defer_cancel: false,
        fail_take_buf: false,
        started: 0,
        slab: crate::backend::ProvidedSlab::new_zeroed(
          MOCK_SLOTS * MOCK_SLOT_SIZE,
        ),
        in_flight: Vec::new(),
        events: VecDeque::new(),
        returned: Vec::new(),
        recv_ptrs: Vec::new(),
      })))
    }

    fn set_defer_cancel(&self, defer: bool) {
      self.0.borrow_mut().defer_cancel = defer;
    }

    fn set_fail_take_buf(&self, fail: bool) {
      self.0.borrow_mut().fail_take_buf = fail;
    }

    fn push_multi_no_buf(&self, len: isize, more: bool) {
      self.0.borrow_mut().events.push_back(MockRecvEvent {
        result: len,
        more,
        cancelled: false,
        buf_id: None,
        payload: None,
      });
    }

    fn push_multi(&self, bid: u16, payload: &[u8], more: bool) {
      self.0.borrow_mut().events.push_back(MockRecvEvent {
        result: payload.len() as isize,
        more,
        cancelled: false,
        buf_id: Some(bid),
        payload: Some(payload.to_vec()),
      });
    }

    fn push_terminal(
      &self,
      result: isize,
      cancelled: bool,
      buf_id: Option<u16>,
      payload: Option<&[u8]>,
    ) {
      self.0.borrow_mut().events.push_back(MockRecvEvent {
        result,
        more: false,
        cancelled,
        buf_id,
        payload: payload.map(<[u8]>::to_vec),
      });
    }

    fn started(&self) -> usize {
      self.0.borrow().started
    }

    fn returned(&self) -> Vec<(u16, u16)> {
      self.0.borrow().returned.clone()
    }

    fn recv_ptrs(&self) -> Vec<usize> {
      self.0.borrow().recv_ptrs.clone()
    }
  }

  impl crate::backend::IoBackend for MockRecvBackend {
    fn init(&mut self, _cap: usize) -> io::Result<()> {
      Ok(())
    }

    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      crate::api::resource::ResourceClose::noop()
    }

    fn start(
      &mut self,
      op: crate::backend::Queued<'_>,
      _step_arena: &mut crate::alloc::Arena,
      _done: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key, op) = op.begin();
      let buf = match op {
        Op::Recv { msg, .. } => {
          // SAFETY: `msg.bufs` points to at least one live `MsgBufMut`.
          let first = unsafe { msg.bufs.as_ref() };
          let ptr = first.as_ptr();
          self.0.borrow_mut().recv_ptrs.push(ptr as usize);
          Some((ptr, first.len()))
        }
        _ => None,
      };
      let mut state = self.0.borrow_mut();
      state.started += 1;
      state.in_flight.push(MockRecvInFlight { key, buf });
      started
    }

    fn cancel(
      &mut self,
      key: crate::backend::OpKey,
      done: &mut crate::backend::Done<'_>,
    ) {
      let mut state = self.0.borrow_mut();
      if state.defer_cancel {
        return;
      }
      if let Some(pos) = state.in_flight.iter().position(|e| e.key == key) {
        state.in_flight.remove(pos);
        // SAFETY: mock backend owns no user memory after removing `key`.
        unsafe { done.cancelled(key, -125) };
      }
    }

    fn wait(
      &mut self,
      _timeout: Option<Duration>,
      done: &mut crate::backend::Done<'_>,
    ) -> io::Result<()> {
      let mut state = self.0.borrow_mut();
      while let Some(ev) = state.events.pop_front() {
        let Some(first) = state.in_flight.first() else {
          state.events.push_front(ev);
          break;
        };
        let key = first.key;
        let fallback_buf = first.buf;
        if let Some(payload) = &ev.payload {
          if let Some(bid) = ev.buf_id {
            let offset = usize::from(bid) * MOCK_SLOT_SIZE;
            // SAFETY: slot `bid` is within `slab` and owned by the mock kernel.
            unsafe {
              std::ptr::copy_nonoverlapping(
                payload.as_ptr(),
                state.slab.as_ptr().add(offset),
                payload.len(),
              );
            }
          } else if let Some((ptr, cap)) = fallback_buf {
            assert!(payload.len() <= cap);
            // SAFETY: `ptr` is the caller's live `Recv` buffer.
            unsafe {
              std::ptr::copy_nonoverlapping(
                payload.as_ptr(),
                ptr,
                payload.len(),
              );
            }
          }
        }
        if ev.more {
          // SAFETY: multishot op stays in flight; `buf_id` belongs to this CQE.
          unsafe {
            match ev.buf_id {
              Some(bid) => done.more_buf(key, ev.result, bid),
              None => done.more(key, ev.result),
            }
          }
        } else {
          state.in_flight.remove(0);
          // SAFETY: op finished; mock backend no longer accesses its buffers.
          unsafe {
            if ev.cancelled {
              done.cancelled(key, ev.result);
            } else if let Some(bid) = ev.buf_id {
              done.complete_buf(key, ev.result, bid);
            } else {
              done.complete(key, ev.result);
            }
          }
        }
      }
      Ok(())
    }

    fn buf_rings(&mut self) -> Option<&mut dyn crate::backend::BufRingBackend> {
      let enabled = self.0.borrow().multishot;
      enabled.then_some(self)
    }
  }

  impl crate::backend::BufRingBackend for MockRecvBackend {
    fn default_buf_group(&mut self) -> u16 {
      0
    }

    fn take_buf(
      &mut self,
      buf_group: u16,
      buf_id: u16,
      len: usize,
    ) -> Option<crate::backend::ProvidedBuf> {
      let state = self.0.borrow();
      if state.fail_take_buf {
        return None;
      }
      let offset = usize::from(buf_id) * MOCK_SLOT_SIZE;
      // SAFETY: slot `buf_id` was filled before this CQE and stays exclusively
      // read by the returned `ProvidedBuf` until `return_buf`.
      Some(unsafe {
        crate::backend::ProvidedBuf::new(
          state.slab.clone(),
          offset,
          len,
          buf_group,
          buf_id,
        )
      })
    }

    fn return_buf(&mut self, buf_group: u16, buf_id: u16) {
      self.0.borrow_mut().returned.push((buf_group, buf_id));
    }

    fn start_recv_multi(
      &mut self,
      pending: crate::backend::PendingOp,
      _fd: OpFd,
      _buf_group: u16,
      _flags: RecvFlags,
      _done: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key) = pending.begin();
      let mut state = self.0.borrow_mut();
      state.started += 1;
      state.in_flight.push(MockRecvInFlight { key, buf: None });
      started
    }
  }

  #[test]
  fn recv_multi_delivers_multiple_provided_buffers_and_returns_on_drop() {
    let backend = MockRecvBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen: Rc<RefCell<Vec<io::Result<RecvBuf>>>> =
      Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let _task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item);
    });
    assert_eq!(backend.started(), 1);

    backend.push_multi(0, b"hello", true);
    backend.push_multi(1, b" world", true);
    lio.try_run().unwrap();

    backend.push_multi(2, b"!", true);
    backend.push_terminal(0, false, None, None);
    lio.try_run().unwrap();

    assert_eq!(backend.started(), 1);
    assert!(backend.returned().is_empty());

    let mut bufs: Vec<RecvBuf> =
      seen.borrow_mut().drain(..).map(|r| r.unwrap()).collect();
    assert_eq!(bufs.len(), 3);
    assert_eq!(&*bufs[0], b"hello");
    assert_eq!(bufs[0].as_ref(), b"hello");
    assert_eq!(bufs[0].as_slice(), b"hello");
    assert_eq!(bufs[0].len(), 5);
    assert!(!bufs[0].is_empty());
    assert!(format!("{:?}", bufs[0]).contains("RecvBuf"));

    let buf2 = bufs.pop().unwrap();
    let buf1 = bufs.pop().unwrap();
    let buf0 = bufs.pop().unwrap();

    drop(buf0);
    assert_eq!(backend.returned(), vec![(0, 0)]);

    let owned = buf1.into_vec();
    assert_eq!(owned, b" world");
    assert_eq!(backend.returned(), vec![(0, 0), (0, 1)]);

    drop(buf2);
    assert_eq!(backend.returned(), vec![(0, 0), (0, 1), (0, 2)]);
  }

  #[test]
  fn recv_buf_outlives_lio_safely() {
    let backend = MockRecvBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let held: Rc<RefCell<Option<RecvBuf>>> = Rc::new(RefCell::new(None));
    let sink = Rc::clone(&held);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let task = model::spawn_stream(&lio, stream, move |item| {
      *sink.borrow_mut() = Some(item.unwrap());
    });
    backend.push_multi(0, b"survives", true);
    lio.try_run().unwrap();

    let buf = held.borrow_mut().take().unwrap();
    task.cancel();
    lio.try_run().unwrap();
    drop(lio);

    assert_eq!(buf.as_slice(), b"survives");
    assert_eq!(buf.len(), 8);
    drop(buf);
  }

  #[test]
  fn recv_multi_falls_back_to_pooled_recv_on_enobufs_then_resumes_multishot() {
    let backend = MockRecvBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen: Rc<RefCell<Vec<Vec<u8>>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item.unwrap().into_vec());
    });
    assert_eq!(backend.started(), 1);
    assert!(backend.recv_ptrs().is_empty());

    backend.push_multi(0, b"chunk1", true);
    backend.push_terminal(-105, true, None, None);
    lio.try_run().unwrap();
    assert_eq!(backend.started(), 2);
    assert_eq!(backend.recv_ptrs().len(), 1);
    assert_eq!(*seen.borrow(), vec![b"chunk1".to_vec()]);
    assert_eq!(backend.returned(), vec![(0, 0)]);

    backend.push_terminal(6, false, None, Some(b"pooled"));
    lio.try_run().unwrap();
    assert_eq!(backend.started(), 3);
    assert_eq!(backend.recv_ptrs().len(), 1);
    assert_eq!(*seen.borrow(), vec![b"chunk1".to_vec(), b"pooled".to_vec()]);

    backend.push_multi(1, b"chunk2", false);
    lio.try_run().unwrap();
    assert_eq!(backend.started(), 4);
    assert_eq!(
      *seen.borrow(),
      vec![b"chunk1".to_vec(), b"pooled".to_vec(), b"chunk2".to_vec()]
    );
    assert_eq!(backend.returned(), vec![(0, 0), (0, 1)]);

    task.cancel();
    lio.try_run().unwrap();
  }

  #[test]
  fn recv_multi_drains_queued_buffers_before_eof_and_error() {
    let backend = MockRecvBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen: Rc<RefCell<Vec<io::Result<Vec<u8>>>>> =
      Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let _task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item.map(RecvBuf::into_vec));
    });

    backend.push_multi(0, b"last", true);
    backend.push_terminal(0, false, Some(1), None);
    lio.try_run().unwrap();

    assert_eq!(backend.started(), 1);
    assert_eq!(seen.borrow().len(), 1);
    assert_eq!(seen.borrow()[0].as_ref().unwrap(), b"last");
    assert_eq!(backend.returned(), vec![(0, 0), (0, 1)]);

    let backend_err = MockRecvBackend::new(true);
    let lio_err =
      Lio::new_with_backend(Checked::new(backend_err.clone()), 4).unwrap();
    let seen_err: Rc<RefCell<Vec<io::Result<Vec<u8>>>>> =
      Rc::new(RefCell::new(Vec::new()));
    let sink_err = Rc::clone(&seen_err);
    let stream_err = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let _task_err = model::spawn_stream(&lio_err, stream_err, move |item| {
      sink_err.borrow_mut().push(item.map(RecvBuf::into_vec));
    });

    backend_err.push_multi(0, b"before-err", true);
    backend_err.push_terminal(EIO, false, Some(2), None);
    lio_err.try_run().unwrap();

    assert_eq!(backend_err.started(), 1);
    let results = seen_err.borrow();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].as_ref().unwrap(), b"before-err");
    assert_eq!(results[1].as_ref().unwrap_err().raw_os_error(), Some(5));
    assert_eq!(backend_err.returned(), vec![(0, 0), (0, 2)]);
  }

  #[test]
  fn recv_multi_fallback_recycles_pooled_buffers_and_ends_on_eof_or_error() {
    let backend = MockRecvBackend::new(false);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen: Rc<RefCell<Vec<Vec<u8>>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let _task = model::spawn_stream(&lio, stream, move |item| {
      let buf = item.unwrap();
      sink.borrow_mut().push(buf.as_slice().to_vec());
    });
    assert_eq!(backend.started(), 1);

    backend.push_terminal(3, false, None, Some(b"one"));
    lio.try_run().unwrap();
    backend.push_terminal(3, false, None, Some(b"two"));
    lio.try_run().unwrap();
    backend.push_terminal(5, false, None, Some(b"three"));
    lio.try_run().unwrap();
    backend.push_terminal(0, false, None, None);
    lio.try_run().unwrap();

    assert_eq!(
      *seen.borrow(),
      vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
    );
    let ptrs = backend.recv_ptrs();
    assert_eq!(ptrs.len(), 4);
    assert_eq!(ptrs[0], ptrs[1]);
    assert_eq!(ptrs[1], ptrs[2]);
    assert_eq!(ptrs[2], ptrs[3]);

    let backend_err = MockRecvBackend::new(false);
    let lio_err =
      Lio::new_with_backend(Checked::new(backend_err.clone()), 4).unwrap();
    let got_err: Rc<RefCell<Vec<io::Result<Vec<u8>>>>> =
      Rc::new(RefCell::new(Vec::new()));
    let sink_err = Rc::clone(&got_err);
    let stream_err = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let _task_err = model::spawn_stream(&lio_err, stream_err, move |item| {
      sink_err.borrow_mut().push(item.map(RecvBuf::into_vec));
    });
    backend_err.push_terminal(4, false, None, Some(b"move"));
    lio_err.try_run().unwrap();
    backend_err.push_terminal(EIO, false, None, None);
    lio_err.try_run().unwrap();

    let results = got_err.borrow();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].as_ref().unwrap(), b"move");
    assert_eq!(results[1].as_ref().unwrap_err().raw_os_error(), Some(5));
  }

  #[test]
  fn recv_multi_drop_returns_queued_and_racing_buffers() {
    let backend = MockRecvBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen: Rc<RefCell<Vec<Vec<u8>>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item.unwrap().into_vec());
    });
    backend.push_multi(0, b"first", true);
    lio.try_run().unwrap();
    assert_eq!(backend.returned(), vec![(0, 0)]);

    backend.set_defer_cancel(true);
    task.cancel();
    backend.push_multi(1, b"racing", false);
    lio.try_run().unwrap();
    assert_eq!(backend.returned(), vec![(0, 0), (0, 1)]);
  }

  #[test]
  fn recv_multi_returns_buf_and_errors_when_take_provided_buf_fails() {
    let backend = MockRecvBackend::new(true);
    backend.set_fail_take_buf(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen: Rc<RefCell<Vec<io::Result<Vec<u8>>>>> =
      Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let _task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item.map(RecvBuf::into_vec));
    });

    backend.push_multi(3, b"payload", true);
    lio.try_run().unwrap();

    assert_eq!(backend.returned(), vec![(0, 3)]);
    let results = seen.borrow();
    assert_eq!(results.len(), 1);
    assert!(results[0].is_err());
  }

  #[test]
  fn recv_multi_errors_when_positive_completion_lacks_buf_id() {
    let backend = MockRecvBackend::new(true);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let seen: Rc<RefCell<Vec<io::Result<Vec<u8>>>>> =
      Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);

    let stream = RecvMulti::new(
      crate::api::resource::AsDescriptor::to_descriptor(&file()),
      RecvFlags::empty(),
    );
    let _task = model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item.map(RecvBuf::into_vec));
    });

    backend.push_multi_no_buf(5, true);
    lio.try_run().unwrap();

    let results = seen.borrow();
    assert_eq!(results.len(), 1);
    assert!(results[0].is_err());
  }
}
