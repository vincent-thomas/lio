//! lio's low-level I/O API.
//!
//! This module contains all the syscall-oriented I/O operations provided by lio.
//! Each function maps directly to a system call and returns an [`Io`]: the
//! operation, not yet started.
//!
//! # Design Philosophy
//!
//! The API is designed to be:
//! - **Explicit**: Direct syscall mapping with minimal abstraction.
//! - **Zero-copy**: Buffers are moved into operations and returned on completions.
//! - **Flexible**: Multiple completion modes (async, blocking, channels, callbacks).
//! - **Type-safe**: Resources are reference-counted and automatically cleaned up.
//!
//! ## Running
//!
//! An [`Io`] is run in any of these ways:
//! - Async/await: `.await` it (runtime-independent).
//! - [A callback](io::Io::when_done).
//! - Channels: [get a receiver](io::Io::send) *or*
//!   [send with your own](io::Io::send_with).
//!
//! It uses the driver installed for the thread, or the one
//! [`with_lio`](io::Io::with_lio) names.
//!
//! ## Composing
//!
//! An [`Io`] is also an [`OpModel`](crate::model::OpModel): it goes
//! straight into a [`Join`](crate::model::Join) or a model of your own,
//! which polls it. [`run`] makes an `Io` of a model of your own, so it is run the
//! same way, and [`run_stream`] does that for a stream. [`join!`](crate::join!)
//! runs several at once.
//!
//! # Buffer Ownership
//!
//! Operations that use buffers ([`read`], [`write`](write()), [`recv`], [`send`]) take
//! ownership of the buffer and return it along with the result. This enables
//! zero-copy I/O while ensuring memory safety.
//!
//! # See Also
//!
//! - [`Io`] - An operation or model, and the ways to run it
//! - [`Resource`](crate::api::resource::Resource) - Reference-counted file descriptor wrapper
//! - [`crate::buf`] - Buffer types and pooling

pub mod io;
mod oneshot;
pub(crate) mod op;
pub mod ops;
pub mod pid;
pub mod resource;

pub use crate::backend::op::{
  DirEntryRef, DirEntryView, FileMode, FileStat, FileTime, FileTimeUpdate,
  FileType, OpenFlags, ReadDirBuf, ReadDirResult, ReadFlags, RecvFlags,
  SendFlags, SetTimesTarget, ShutdownHow, SockDomain, SockProto, SockType,
  UnlinkKind, WriteFlags,
};
pub use crate::buf::RecvBuf;
pub use io::{
  Driver, Installed, Io, IoStream, Items, Receiver, StreamReceiver,
};
pub use ops::UnixAddr;
pub use pid::Pid;

use crate::backend::op::socket_addr_into_buf;
use crate::{IoBufMutVec, IoBufVec};
use resource::{AsDescriptor, AsResource, DirectResource};
use std::net::SocketAddr;
use std::time::Duration;

/// Runs a model of your own, the way lio's operations are run.
///
/// Nothing happens until the returned [`Io`] is consumed: `.await` it, or
/// use [`when_done`](Io::when_done) or [`send`](Io::send).
///
/// ```
/// use lio::api::{self, ops};
/// use lio::backend::testing::ScriptedBackend;
/// use lio::model::{Cx, OpModel, Step};
///
/// /// Two nops, one after the other.
/// struct TwoNops(u8, api::Io<ops::Nop>);
///
/// impl OpModel for TwoNops {
///   type Item = std::io::Result<()>;
///
///   fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
///     loop {
///       if let Err(err) = lio::ready!(self.1.poll(cx)) {
///         return Step::Done(Err(err));
///       }
///       self.0 += 1;
///       if self.0 == 2 {
///         return Step::Done(Ok(()));
///       }
///       self.1 = api::nop();
///     }
///   }
/// }
///
/// let lio = lio::Lio::new_with_backend(ScriptedBackend::auto(0), 4).unwrap();
/// api::run(TwoNops(0, api::nop()))
///   .with_lio(&lio)
///   .when_done(|result| result.unwrap());
/// while lio.try_run().unwrap() > 0 {}
/// ```
pub fn run<M: crate::model::OpModel>(model: M) -> Io<M> {
  Io::from_op(model)
}

/// Runs a stream of your own, the way lio's streams are run.
///
/// Nothing happens until the returned [`IoStream`] is consumed:
/// [`start`](IoStream::start) it for a handle to take items from, or use
/// [`send`](IoStream::send) or [`send_with`](IoStream::send_with).
pub fn run_stream<S: crate::model::OpStream>(stream: S) -> IoStream<S> {
  IoStream::from_op(stream)
}

/// A no-op operation useful for driving and testing the runtime.
#[inline]
pub fn nop() -> Io<ops::Nop> {
  Io::from_op(ops::Nop::new())
}

/// Completes after the specified duration elapses.
#[inline]
pub fn sleep(duration: Duration) -> Io<ops::Sleep> {
  Io::from_op(ops::Sleep::new(duration))
}

/// Runs an interval of said duration.
#[inline]
pub fn interval(duration: Duration) -> IoStream<ops::Interval> {
  IoStream::from_op(ops::Interval::new(duration))
}

/// Creates a new socket resource.
#[inline]
pub fn socket(
  domain: SockDomain,
  ty: SockType,
  proto: SockProto,
) -> Io<ops::Socket> {
  Io::from_op(ops::Socket::new(domain, ty, proto))
}

/// Creates a new ring-local [`DirectResource`] socket (falling back to an OS
/// socket on backends without a fixed-file table).
#[inline]
pub fn socket_direct(
  domain: SockDomain,
  ty: SockType,
  proto: SockProto,
) -> Io<ops::SocketDirect> {
  Io::from_op(ops::SocketDirect::new(domain, ty, proto))
}

/// Asynchronously closes a [`DirectResource`] if this handle is its last
/// reference.
#[inline]
pub fn close(res: DirectResource) -> Io<ops::CloseDirect> {
  Io::from_op(ops::CloseDirect::new(res))
}

/// Reads into one or more owned buffers.
#[inline]
pub fn read<B>(res: &impl AsDescriptor, buf: B) -> Io<ops::Read<B>>
where
  B: IoBufMutVec + 'static,
{
  Io::from_op(ops::Read::new(res.to_descriptor(), buf, None))
}

/// Reads into one or more owned buffers from a fixed offset.
///
/// Operating systems address files with signed 64-bit offsets, so an
/// `offset` above `i64::MAX` completes with
/// [`InvalidInput`](std::io::ErrorKind::InvalidInput) without reading.
#[inline]
pub fn read_at<B>(
  res: &impl AsDescriptor,
  buf: B,
  offset: u64,
) -> Io<ops::Read<B>>
where
  B: IoBufMutVec + 'static,
{
  Io::from_op(ops::Read::new(res.to_descriptor(), buf, Some(offset)))
}

/// Writes one or more owned buffers.
///
/// Equivalent to the [`write(2)`](https://man7.org/linux/man-pages/man2/write.2.html) syscall.
#[inline]
pub fn write<B>(res: &impl AsDescriptor, buf: B) -> Io<ops::Write<B>>
where
  B: IoBufVec + 'static,
{
  Io::from_op(ops::Write::new(res.to_descriptor(), buf, None))
}

/// Writes one or more owned buffers at a fixed offset.
///
/// Equivalent to the [`pwrite(2)`](https://man7.org/linux/man-pages/man2/pwrite.2.html) syscall.
///
/// Operating systems address files with signed 64-bit offsets, so an
/// `offset` above `i64::MAX` completes with
/// [`InvalidInput`](std::io::ErrorKind::InvalidInput) without writing.
#[inline]
pub fn write_at<B>(
  res: &impl AsDescriptor,
  buf: B,
  offset: u64,
) -> Io<ops::Write<B>>
where
  B: IoBufVec + 'static,
{
  Io::from_op(ops::Write::new(res.to_descriptor(), buf, Some(offset)))
}

/// Synchronizes a resource to stable storage (data and metadata).
///
/// Equivalent to the `fsync(2)` syscall.
#[inline]
pub fn fsync(res: &impl AsDescriptor) -> Io<ops::Fsync> {
  Io::from_op(ops::Fsync::new(res.to_descriptor(), false))
}

/// Synchronizes a resource's data to stable storage.
///
/// Equivalent to the `fdatasync(2)` syscall where the platform distinguishes
/// it from `fsync(2)`.
#[inline]
pub fn fdatasync(res: &impl AsDescriptor) -> Io<ops::Fsync> {
  Io::from_op(ops::Fsync::new(res.to_descriptor(), true))
}

/// Truncates or extends an open file to `len` bytes.
///
/// Equivalent to the `ftruncate(2)` syscall.
///
/// Operating systems address file lengths with signed 64-bit offsets, so a
/// `len` above `i64::MAX` completes with
/// [`InvalidInput`](std::io::ErrorKind::InvalidInput) without resizing.
#[inline]
pub fn ftruncate(res: &impl AsDescriptor, len: u64) -> Io<ops::Ftruncate> {
  Io::from_op(ops::Ftruncate::new(res.to_descriptor(), len))
}

/// Updates access and modification timestamps on an open file descriptor.
///
/// Equivalent to the `futimens(2)` syscall.
///
/// A [`FileTimeUpdate::At`] with `nanos >= 1_000_000_000` completes with
/// [`InvalidInput`](std::io::ErrorKind::InvalidInput) without updating the file.
#[inline]
pub fn futimens(
  res: &impl AsResource,
  accessed: FileTimeUpdate,
  modified: FileTimeUpdate,
) -> Io<ops::SetTimes> {
  Io::from_op(ops::SetTimes::new(
    SetTimesTarget::Fd { fd: res.as_resource().clone() },
    accessed,
    modified,
  ))
}

/// Updates access and modification timestamps on a path relative to a directory
/// file descriptor.
///
/// Equivalent to the `utimensat(2)` syscall.
///
/// A [`FileTimeUpdate::At`] with `nanos >= 1_000_000_000` completes with
/// [`InvalidInput`](std::io::ErrorKind::InvalidInput) without updating the path.
#[inline]
pub fn utimensat(
  dir_res: &impl AsResource,
  path: std::ffi::CString,
  accessed: FileTimeUpdate,
  modified: FileTimeUpdate,
  follow_symlinks: bool,
) -> Io<ops::SetTimes> {
  Io::from_op(ops::SetTimes::new(
    SetTimesTarget::Path {
      dir_fd: dir_res.as_resource().clone(),
      path,
      follow_symlinks,
    },
    accessed,
    modified,
  ))
}

/// Receives into one or more owned buffers from a socket resource.
#[inline]
pub fn recv<B>(
  res: &impl AsDescriptor,
  buf: B,
  flags: Option<RecvFlags>,
) -> Io<ops::Recv<B>>
where
  B: IoBufMutVec + 'static,
{
  Io::from_op(ops::Recv::new(
    res.to_descriptor(),
    buf,
    flags.unwrap_or(RecvFlags::empty()),
  ))
}

/// Continuously receives chunks from a socket into [`RecvBuf`] handles,
/// ending on peer EOF or error.
#[inline]
pub fn recv_multi(
  res: &impl AsDescriptor,
  flags: Option<RecvFlags>,
) -> IoStream<ops::RecvMulti> {
  IoStream::from_op(ops::RecvMulti::new(
    res.to_descriptor(),
    flags.unwrap_or(RecvFlags::empty()),
  ))
}

/// Sends one or more owned buffers through a socket resource.
#[inline]
pub fn send<B>(
  res: &impl AsDescriptor,
  buf: B,
  flags: Option<SendFlags>,
) -> Io<ops::Send<B>>
where
  B: IoBufVec + 'static,
{
  Io::from_op(ops::Send::new(
    res.to_descriptor(),
    buf,
    None,
    flags.unwrap_or(SendFlags::empty()),
  ))
}

/// Receives data and the sender's address from a socket.
///
/// Equivalent to the [`recvfrom(2)`](https://man7.org/linux/man-pages/man2/recvfrom.2.html) syscall.
#[inline]
pub fn recvfrom<B>(
  res: &impl AsDescriptor,
  buf: B,
  flags: Option<RecvFlags>,
) -> Io<ops::RecvFrom<B>>
where
  B: IoBufMutVec + 'static,
{
  Io::from_op(ops::RecvFrom::new(
    res.to_descriptor(),
    buf,
    flags.unwrap_or(RecvFlags::empty()),
  ))
}

/// Accepts a single incoming connection from a listening socket.
#[inline]
pub fn accept(res: &impl AsDescriptor) -> Io<ops::Accept> {
  Io::from_op(ops::Accept::new(res.to_descriptor()))
}

/// Continuously accepts incoming connections into OS [`resource::Resource`] handles,
/// using `io_uring` multishot accept where supported and falling back to
/// repeated [`accept`] calls elsewhere.
#[inline]
pub fn accept_multi(res: &impl AsDescriptor) -> IoStream<ops::AcceptMulti> {
  IoStream::from_op(ops::AcceptMulti::new(res.to_descriptor()))
}

/// Accepts a single incoming connection into a ring-local [`DirectResource`]
/// (falling back to an OS socket on backends without a fixed-file table).
#[inline]
pub fn accept_direct(res: &impl AsDescriptor) -> Io<ops::AcceptDirect> {
  Io::from_op(ops::AcceptDirect::new(res.to_descriptor()))
}

/// Continuously accepts incoming connections into ring-local
/// [`DirectResource`] handles.
///
/// Uses `io_uring` multishot accept with kernel-allocated fixed file slots on
/// Linux 5.19+, and falls back to repeated [`accept_direct`] on other backends.
#[inline]
pub fn accept_multi_direct(
  res: &impl AsDescriptor,
) -> IoStream<ops::AcceptMultiDirect> {
  IoStream::from_op(ops::AcceptMultiDirect::new(res.to_descriptor()))
}

/// Accepts a single incoming connection from a UNIX-domain listening socket, with the peer's address.
#[inline]
pub fn accept_unix(res: &impl AsDescriptor) -> Io<ops::AcceptUnix> {
  Io::from_op(ops::AcceptUnix::new(res.to_descriptor()))
}

/// Connects a socket resource to a remote address.
#[inline]
pub fn connect(res: &impl AsDescriptor, addr: SocketAddr) -> Io<ops::Connect> {
  Io::from_op(ops::Connect::new(
    res.to_descriptor(),
    socket_addr_into_buf(addr),
  ))
}

/// Binds a socket resource to a local address.
#[inline]
pub fn bind(res: &impl AsDescriptor, addr: SocketAddr) -> Io<ops::Bind> {
  Io::from_op(ops::Bind::new(res.to_descriptor(), socket_addr_into_buf(addr)))
}

/// Marks a socket resource as listening.
#[inline]
pub fn listen(res: &impl AsDescriptor, backlog: i32) -> Io<ops::Listen> {
  Io::from_op(ops::Listen::new(res.to_descriptor(), backlog))
}

/// Shuts down part or all of a socket connection.
#[inline]
pub fn shutdown(
  res: &impl AsDescriptor,
  how: ShutdownHow,
) -> Io<ops::Shutdown> {
  Io::from_op(ops::Shutdown::new(res.to_descriptor(), how))
}

/// Opens a file relative to a directory file descriptor.
#[inline]
pub fn openat(
  dir_res: &impl AsResource,
  path: std::ffi::CString,
  flags: OpenFlags,
  mode: FileMode,
) -> Io<ops::OpenAt> {
  Io::from_op(ops::OpenAt::new(
    dir_res.as_resource().clone(),
    path,
    flags,
    mode,
  ))
}

/// Opens a file relative to a directory into a ring-local [`DirectResource`]
/// (falling back to an OS descriptor on backends without a fixed-file table).
#[inline]
pub fn openat_direct(
  dir_res: &impl AsResource,
  path: std::ffi::CString,
  flags: OpenFlags,
  mode: FileMode,
) -> Io<ops::OpenAtDirect> {
  Io::from_op(ops::OpenAtDirect::new(
    dir_res.as_resource().clone(),
    path,
    flags,
    mode,
  ))
}

/// Reads metadata for a path relative to a directory file descriptor.
#[inline]
pub fn statat(
  dir_res: &impl AsResource,
  path: std::ffi::CString,
  follow_symlinks: bool,
) -> Io<ops::Stat> {
  Io::from_op(ops::Stat::new(ops::StatOf::Path {
    dir: dir_res.as_resource().clone(),
    path,
    follow_symlinks,
  }))
}

/// Reads metadata for an open file descriptor.
#[inline]
pub fn fstat(fd: &impl AsResource) -> Io<ops::Stat> {
  Io::from_op(ops::Stat::new(ops::StatOf::File(fd.as_resource().clone())))
}

/// Reads one batch of directory entries into caller-managed buffers.
// Repeated calls on the same open directory continue from that directory
// stream's native OS position until `eof` is reported.
#[inline]
pub fn readdir(fd: &impl AsResource, buf: ReadDirBuf) -> Io<ops::ReadDir> {
  Io::from_op(ops::ReadDir::new(fd.as_resource().clone(), buf))
}

/// Removes a file or directory relative to a directory file descriptor.
#[inline]
pub fn unlinkat(
  dir_res: &impl AsResource,
  path: std::ffi::CString,
  kind: UnlinkKind,
) -> Io<ops::UnlinkAt> {
  Io::from_op(ops::UnlinkAt::new(dir_res.as_resource().clone(), path, kind))
}

/// Renames a file or directory relative to directory file descriptors.
#[inline]
pub fn renameat(
  old_dir_res: &impl AsResource,
  old_path: std::ffi::CString,
  new_dir_res: &impl AsResource,
  new_path: std::ffi::CString,
) -> Io<ops::RenameAt> {
  Io::from_op(ops::RenameAt::new(
    old_dir_res.as_resource().clone(),
    old_path,
    new_dir_res.as_resource().clone(),
    new_path,
  ))
}

/// Creates a directory relative to a directory file descriptor.
#[inline]
pub fn mkdirat(
  dir_res: &impl AsResource,
  path: std::ffi::CString,
  mode: FileMode,
) -> Io<ops::MkdirAt> {
  Io::from_op(ops::MkdirAt::new(dir_res.as_resource().clone(), path, mode))
}

/// Creates a hard or symbolic link relative to directory file descriptors.
#[inline]
pub fn linkat(
  source_dir_res: &impl AsResource,
  source_path: std::ffi::CString,
  new_dir_res: &impl AsResource,
  new_path: std::ffi::CString,
  kind: ops::LinkKind,
) -> Io<ops::LinkAt> {
  Io::from_op(ops::LinkAt::new(
    source_dir_res.as_resource().clone(),
    source_path,
    new_dir_res.as_resource().clone(),
    new_path,
    kind,
  ))
}

/// Reads the target of a symbolic link relative to a directory file descriptor.
#[inline]
pub fn readlinkat(
  dir_res: &impl AsResource,
  path: std::ffi::CString,
  buf: Vec<u8>,
) -> Io<ops::ReadlinkAt<Vec<u8>>> {
  Io::from_op(ops::ReadlinkAt::new(dir_res.as_resource().clone(), path, buf))
}

/// Reads the current working directory into a caller-provided buffer.
#[inline]
pub fn getcwd(buf: Vec<u8>) -> Io<ops::GetCwd<Vec<u8>>> {
  Io::from_op(ops::GetCwd::new(buf))
}

/// Spawns a new process; `argv[0]` is the conventional program name.
#[inline]
pub fn spawn(
  path: std::ffi::CString,
  argv: Vec<std::ffi::CString>,
  envp: Option<Vec<std::ffi::CString>>,
) -> Io<ops::Spawn> {
  Io::from_op(ops::Spawn::new(path, argv, envp))
}

/// Sends data to a specific address over an unconnected socket.
///
/// Equivalent to the [`sendto(2)`](https://man7.org/linux/man-pages/man2/sendto.2.html) syscall.
///
/// Unlike [`send`], this function allows sending data to a specific destination
/// address without first connecting the socket. This is commonly used with UDP sockets.
///
/// # Examples
///
/// ```rust,no_run
/// use std::net::SocketAddr;
///
/// async fn sendto_example() -> std::io::Result<()> {
///     # use lio::api::resource::Resource;
///     # let fd = Resource::stdin();
///     let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
///     let data = b"Hello, server!".to_vec();
///     let (bytes_sent, _buf) = lio::api::sendto(&fd, data, addr, None).await;
///     println!("Sent {} bytes", bytes_sent?);
///     Ok(())
/// }
/// ```
#[inline]
pub fn sendto<B>(
  res: &impl AsDescriptor,
  buf: B,
  addr: SocketAddr,
  flags: Option<SendFlags>,
) -> Io<ops::Send<B>>
where
  B: IoBufVec + 'static,
{
  Io::from_op(ops::Send::new(
    res.to_descriptor(),
    buf,
    Some(addr),
    flags.unwrap_or(SendFlags::empty()),
  ))
}
