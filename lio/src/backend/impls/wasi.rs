//! WASI 0.3 backend, for WebAssembly components.
//!
//! Built on [`lio_wasi::WaitableSet`]: a step of an operation is started
//! with caller memory, and ends at once or in an event that names the stream
//! or call it ran on. [`Steps`] maps those back to operations.
//!
//! # Resources
//!
//! A WASI resource is a typed handle, not a descriptor number, and one lio
//! resource needs more than a handle: a file also has a cursor, and a TCP
//! socket has a stream in each direction. So a [`Resource`] made by this
//! backend holds an id into a per-thread table of what it stands for. The
//! table is thread-local because closing a resource is a plain function with
//! no backend to reach through; a component has one thread, so nothing is
//! shared.
//!
//! Ids `0`, `1` and `2` are the component's standard streams, and
//! [`Resource::cwd`](crate::api::resource::Resource) resolves against the
//! preopened directories.
//!
//! # One operation per stream
//!
//! A WASI stream carries one read or write at a time. Operations on the
//! same standard stream, or the same direction of a TCP socket, wait their
//! turn in a [`Lane`]. So do a file's reads and writes without an offset,
//! which share its cursor.
//!
//! # What is supported
//!
//! Files, directories and their listings, standard streams, TCP and UDP
//! sockets, timeouts and cancellation. Process spawning and Unix-domain
//! sockets complete with an error.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, OsString};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::os::fd::AsRawFd;
use std::ptr::NonNull;
use std::time::Duration;

use crate::alloc::{AllocDeque, AllocHandle, Arena, try_vec_with_capacity_in};
use lio_wasi::clock::WaitFor;
use lio_wasi::fs::{
  self, Descriptor, DescriptorFlags, DescriptorStat, DescriptorType,
  DirEntryBuf, DirStream, DirectoryEntry, ErrorCode, PathFlags,
};
use lio_wasi::sockets::{
  self, Accepted, IpAddressFamily, IpSocketAddress, Ipv4SocketAddress,
  Ipv6SocketAddress, Listener, TcpSocket, UdpSocket,
};
use lio_wasi::wasip3;
use lio_wasi::{
  Cancel, Event, ReadFuture, ReadStream, ReadableFuture, Started, StreamResult,
  Subtask, WaitableSet, WriteStream,
};

use crate::api::resource::{RawResource, ResourceClose};
use crate::backend::native;
use crate::backend::op::{
  ByteSpan, DirEntryRef, FileStat, FileTime, FileTimeUpdate, FileType,
  LinkKind, Op, OpFd, OpenFlags, ReadDirResult, SetTimesTarget, ShutdownHow,
  SockDomain, SockProto, SockType, SocketAddrBuf, StatTarget, UnlinkKind,
  WriteFlags, is_supported_socket, is_valid_file_offset, is_valid_file_time,
  socket_addr_from_buf, socket_addr_into_buf,
};
use crate::backend::{Done, IoBackend, OpKey, Queued};

#[cfg(test)]
mod tests;

/// The id of the timer step that bounds a [`wait`](IoBackend::wait). No
/// registration id is this value.
const TIMER: u64 = u64::MAX;

/// The first id this backend gives a resource. Ids below it are the
/// standard streams and whatever descriptors wasi-libc hands out, which this
/// backend does not own.
const FIRST_ID: RawResource = 1 << 16;

fn os_raw_fd(fd: &OpFd) -> RawResource {
  let Some(res) = fd.as_os() else {
    unreachable!("direct descriptors are rejected in start");
  };
  res.as_raw_fd()
}

fn fail(errno: i32) -> isize {
  -(errno as isize)
}

const CANCELLED: isize = -(libc::ECANCELED as isize);

/// The errno closest to a WASI filesystem error.
fn errno(error: &ErrorCode) -> i32 {
  match error {
    ErrorCode::Access => libc::EACCES,
    ErrorCode::Already => libc::EALREADY,
    ErrorCode::BadDescriptor => libc::EBADF,
    ErrorCode::Busy => libc::EBUSY,
    ErrorCode::Deadlock => libc::EDEADLK,
    ErrorCode::Quota => libc::EDQUOT,
    ErrorCode::Exist => libc::EEXIST,
    ErrorCode::FileTooLarge => libc::EFBIG,
    ErrorCode::IllegalByteSequence => libc::EILSEQ,
    ErrorCode::InProgress => libc::EINPROGRESS,
    ErrorCode::Interrupted => libc::EINTR,
    ErrorCode::Invalid => libc::EINVAL,
    ErrorCode::Io => libc::EIO,
    ErrorCode::IsDirectory => libc::EISDIR,
    ErrorCode::Loop => libc::ELOOP,
    ErrorCode::TooManyLinks => libc::EMLINK,
    ErrorCode::MessageSize => libc::EMSGSIZE,
    ErrorCode::NameTooLong => libc::ENAMETOOLONG,
    ErrorCode::NoDevice => libc::ENODEV,
    ErrorCode::NoEntry => libc::ENOENT,
    ErrorCode::NoLock => libc::ENOLCK,
    ErrorCode::InsufficientMemory => libc::ENOMEM,
    ErrorCode::InsufficientSpace => libc::ENOSPC,
    ErrorCode::NotDirectory => libc::ENOTDIR,
    ErrorCode::NotEmpty => libc::ENOTEMPTY,
    ErrorCode::NotRecoverable => libc::ENOTRECOVERABLE,
    ErrorCode::Unsupported => libc::ENOTSUP,
    ErrorCode::NoTty => libc::ENOTTY,
    ErrorCode::NoSuchDevice => libc::ENXIO,
    ErrorCode::Overflow => libc::EOVERFLOW,
    ErrorCode::NotPermitted => libc::EPERM,
    ErrorCode::Pipe => libc::EPIPE,
    ErrorCode::ReadOnly => libc::EROFS,
    ErrorCode::InvalidSeek => libc::ESPIPE,
    ErrorCode::TextFileBusy => libc::ETXTBSY,
    ErrorCode::CrossDevice => libc::EXDEV,
    ErrorCode::Other(_) => libc::EIO,
  }
}

/// The errno closest to a WASI socket error.
fn socket_errno(error: &sockets::ErrorCode) -> i32 {
  use sockets::ErrorCode as E;
  match error {
    E::AccessDenied => libc::EACCES,
    E::NotSupported => libc::ENOTSUP,
    E::InvalidArgument => libc::EINVAL,
    E::OutOfMemory => libc::ENOMEM,
    E::Timeout => libc::ETIMEDOUT,
    // The socket is in the wrong state for the call, such as connecting a
    // connected socket. WASI does not say which state.
    E::InvalidState => libc::EINVAL,
    E::AddressNotBindable => libc::EADDRNOTAVAIL,
    E::AddressInUse => libc::EADDRINUSE,
    E::RemoteUnreachable => libc::EHOSTUNREACH,
    E::ConnectionRefused => libc::ECONNREFUSED,
    E::ConnectionBroken => libc::EPIPE,
    E::ConnectionReset => libc::ECONNRESET,
    E::ConnectionAborted => libc::ECONNABORTED,
    E::DatagramTooLarge => libc::EMSGSIZE,
    E::Other(_) => libc::EIO,
  }
}

fn to_wasi(addr: SocketAddr) -> IpSocketAddress {
  match addr {
    SocketAddr::V4(v4) => {
      let [a, b, c, d] = v4.ip().octets();
      IpSocketAddress::Ipv4(Ipv4SocketAddress {
        port: v4.port(),
        address: (a, b, c, d),
      })
    }
    SocketAddr::V6(v6) => {
      let [a, b, c, d, e, f, g, h] = v6.ip().segments();
      IpSocketAddress::Ipv6(Ipv6SocketAddress {
        port: v6.port(),
        flow_info: v6.flowinfo(),
        address: (a, b, c, d, e, f, g, h),
        scope_id: v6.scope_id(),
      })
    }
  }
}

fn from_wasi(addr: IpSocketAddress) -> SocketAddr {
  match addr {
    IpSocketAddress::Ipv4(v4) => {
      let (a, b, c, d) = v4.address;
      SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), v4.port))
    }
    IpSocketAddress::Ipv6(v6) => {
      let (a, b, c, d, e, f, g, h) = v6.address;
      SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(a, b, c, d, e, f, g, h),
        v6.port,
        v6.flow_info,
        v6.scope_id,
      ))
    }
  }
}

/// The address an operation carries, as WASI takes it.
fn address(buf: &SocketAddrBuf) -> Result<IpSocketAddress, isize> {
  match socket_addr_from_buf(buf) {
    Ok(addr) => Ok(to_wasi(addr)),
    // A Unix-domain or unspecified address: WASI has only IP sockets.
    Err(_) => Err(fail(libc::EAFNOSUPPORT)),
  }
}

// ───────────────────────────── resource table ───────────────────────────────

/// An open file or directory.
struct File {
  descriptor: Descriptor,
  /// Where the next read or write without an offset happens. WASI files
  /// have no position of their own.
  cursor: u64,
  /// Opened for appending: writes without an offset go to the end.
  append: bool,
  /// The directory's listing, once one was asked for. Boxed so the entry
  /// buffer stays put while the host fills it.
  listing: Option<Box<Listing>>,
}

/// How many entries are asked of the host per read.
const LISTING_BATCH: usize = 64;

/// How far a directory's listing has got.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListingState {
  /// The stream still has entries.
  Reading,
  /// The stream ended; its status has not been read.
  Ending,
  /// The stream ended without an error. Nothing more will come.
  Ended,
}

/// A directory being listed. It lives with the directory, so that each
/// `ReadDir` continues where the last one stopped.
struct Listing {
  /// The backend whose set holds the stream.
  owner: u64,
  /// Open until the listing has ended.
  stream: Option<DirStream>,
  status: fs::StreamStatus,
  state: ListingState,
  /// Where the host writes a batch.
  buf: DirEntryBuf,
  /// Entries read from the host that an operation had no room for.
  carry: VecDeque<DirectoryEntry>,
}

/// Something closed whose streams still sit in a live backend's set.
enum Orphan {
  Tcp(Tcp),
  Listing(Listing),
}

impl Orphan {
  fn owner(&self) -> u64 {
    match self {
      Orphan::Tcp(tcp) => tcp.owner,
      Orphan::Listing(listing) => listing.owner,
    }
  }
}

/// A TCP socket and the streams WASI gave for it. Each can be asked for
/// once, so they are kept for the socket's life.
struct Tcp {
  socket: TcpSocket,
  /// The backend whose set holds the streams below.
  owner: u64,
  connected: bool,
  /// Incoming connections, once listening.
  listener: Option<Listener>,
  input: Option<ReadStream>,
  /// How the input ended. Taken by the receive that sees the end.
  input_status: Option<sockets::StreamStatus>,
  /// The read side was shut down: receives report the end.
  input_shut: bool,
  output: Option<WriteStream>,
  /// How the output ended. Taken by the send that sees the end.
  output_status: Option<sockets::StreamStatus>,
  /// The write side was shut down: sends fail with `EPIPE`.
  output_shut: bool,
}

impl Tcp {
  fn new(socket: TcpSocket, owner: u64, connected: bool) -> Box<Self> {
    Box::new(Self {
      socket,
      owner,
      connected,
      listener: None,
      input: None,
      input_status: None,
      input_shut: false,
      output: None,
      output_status: None,
      output_shut: false,
    })
  }

  fn has_streams(&self) -> bool {
    self.listener.is_some() || self.input.is_some() || self.output.is_some()
  }
}

enum Entry {
  File(File),
  Tcp(Box<Tcp>),
  Udp(UdpSocket),
}

/// What kind of thing a resource id is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
  /// One of the component's standard streams.
  Standard,
  File,
  Tcp,
  Udp,
}

/// What this thread's resource ids stand for.
#[derive(Default)]
struct Table {
  entries: Vec<Option<Entry>>,
  free: Vec<usize>,
  /// The preopened directories and their names, fetched on first use.
  preopens: Option<Vec<(Descriptor, String)>>,
}

thread_local! {
  static TABLE: RefCell<Table> = RefCell::new(Table::default());
  /// Resources closed while the table was in use. A backend closes them the
  /// next time it runs.
  static DEFERRED: RefCell<Vec<RawResource>> = const { RefCell::new(Vec::new()) };
  /// Closed resources whose streams still sit in a live backend's set.
  /// That backend closes the streams the next time it runs.
  static ORPHANS: RefCell<Vec<Orphan>> = const { RefCell::new(Vec::new()) };
  /// The backends alive on this thread.
  static LIVE: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
  static NEXT_BACKEND: Cell<u64> = const { Cell::new(0) };
}

fn with_table<R>(run: impl FnOnce(&mut Table) -> R) -> R {
  TABLE.with(|table| run(&mut table.borrow_mut()))
}

/// Closes a resource this backend made. This is its [`ResourceClose`].
fn close_resource(raw: RawResource) {
  let removed = TABLE.with(|table| match table.try_borrow_mut() {
    Ok(mut table) => Some(table.remove(raw)),
    Err(_) => None,
  });
  match removed {
    // Disposed of here, after the table borrow ended.
    Some(entry) => dispose(entry),
    None => DEFERRED.with(|deferred| deferred.borrow_mut().push(raw)),
  }
}

/// Drops a removed entry. One whose streams are in a live backend's set
/// is handed to that backend instead, which has to close them first.
fn dispose(entry: Option<Entry>) {
  let orphan = match entry {
    Some(Entry::Tcp(tcp)) if tcp.has_streams() => Orphan::Tcp(*tcp),
    Some(Entry::File(File { listing: Some(listing), .. }))
      if listing.stream.is_some() =>
    {
      Orphan::Listing(*listing)
    }
    _ => return,
  };
  if LIVE.with(|live| live.borrow().contains(&orphan.owner())) {
    ORPHANS.with(|orphans| orphans.borrow_mut().push(orphan));
  }
}

impl Table {
  fn index(raw: RawResource) -> Option<usize> {
    usize::try_from(raw.checked_sub(FIRST_ID)?).ok()
  }

  fn insert(&mut self, entry: Entry) -> isize {
    let index = match self.free.pop() {
      Some(index) => {
        self.entries[index] = Some(entry);
        index
      }
      None => {
        self.entries.push(Some(entry));
        self.entries.len() - 1
      }
    };
    // The table holds far fewer than `isize::MAX` entries.
    FIRST_ID as isize + index as isize
  }

  fn entry(&mut self, raw: RawResource) -> Result<&mut Entry, i32> {
    Self::index(raw)
      .and_then(|index| self.entries.get_mut(index))
      .and_then(Option::as_mut)
      .ok_or(libc::EBADF)
  }

  fn kind(&mut self, raw: RawResource) -> Option<Kind> {
    if (0..3).contains(&raw) {
      return Some(Kind::Standard);
    }
    Some(match self.entry(raw).ok()? {
      Entry::File(_) => Kind::File,
      Entry::Tcp(_) => Kind::Tcp,
      Entry::Udp(_) => Kind::Udp,
    })
  }

  fn file(&mut self, raw: RawResource) -> Result<&mut File, i32> {
    match self.entry(raw)? {
      Entry::File(file) => Ok(file),
      Entry::Tcp(_) | Entry::Udp(_) => Err(libc::EBADF),
    }
  }

  fn tcp(&mut self, raw: RawResource) -> Result<&mut Tcp, i32> {
    match self.entry(raw)? {
      Entry::Tcp(tcp) => Ok(tcp),
      Entry::Udp(_) => Err(libc::EOPNOTSUPP),
      Entry::File(_) => Err(libc::ENOTSOCK),
    }
  }

  fn udp(&mut self, raw: RawResource) -> Result<&mut UdpSocket, i32> {
    match self.entry(raw)? {
      Entry::Udp(udp) => Ok(udp),
      Entry::Tcp(_) => Err(libc::EOPNOTSUPP),
      Entry::File(_) => Err(libc::ENOTSOCK),
    }
  }

  fn remove(&mut self, raw: RawResource) -> Option<Entry> {
    let index = Self::index(raw)?;
    let entry = self.entries.get_mut(index)?.take()?;
    self.free.push(index);
    Some(entry)
  }

  fn preopens(&mut self) -> &[(Descriptor, String)] {
    self
      .preopens
      .get_or_insert_with(wasip3::filesystem::preopens::get_directories)
  }

  /// Resolves a path the way `openat` would: relative to `dir`, or, for an
  /// absolute path or the working directory, against the preopened
  /// directories. Returns the directory to call and the path below it.
  fn locate<'p>(
    &mut self,
    dir: RawResource,
    path: &'p str,
  ) -> Result<(&Descriptor, &'p str), i32> {
    if !path.starts_with('/') && dir != native::CWD {
      return Ok((&self.file(dir)?.descriptor, path));
    }
    let preopens = self.preopens();
    if let Some(below_root) = path.strip_prefix('/') {
      // The preopen with the longest name that is a whole-component prefix.
      let best = preopens
        .iter()
        .filter_map(|(descriptor, name)| {
          let name = name.trim_end_matches('/');
          let rest = path.strip_prefix(name)?;
          (rest.is_empty() || rest.starts_with('/')).then_some((
            descriptor,
            name.len(),
            rest,
          ))
        })
        .max_by_key(|(_, len, _)| *len);
      let Some((descriptor, _, rest)) = best else {
        return Err(libc::ENOENT);
      };
      let _ = below_root;
      let rest = rest.trim_start_matches('/');
      return Ok((descriptor, if rest.is_empty() { "." } else { rest }));
    }
    let cwd = wasip3::cli::environment::get_initial_cwd();
    let here = preopens
      .iter()
      .find(|(_, name)| name == "." || Some(name) == cwd.as_ref())
      .or_else(|| preopens.first());
    match here {
      Some((descriptor, _)) => Ok((descriptor, path)),
      None => Err(libc::ENOENT),
    }
  }
}

/// Looks up the local (`peer == false`) or remote address of a socket.
#[cfg(feature = "high")]
pub(crate) fn socket_name(
  raw: RawResource,
  peer: bool,
) -> io::Result<SocketAddr> {
  let address = with_table(|table| match table.entry(raw)? {
    Entry::Tcp(tcp) if peer => {
      tcp.socket.get_remote_address().map_err(|e| socket_errno(&e))
    }
    Entry::Tcp(tcp) => {
      tcp.socket.get_local_address().map_err(|e| socket_errno(&e))
    }
    Entry::Udp(udp) if peer => {
      udp.get_remote_address().map_err(|e| socket_errno(&e))
    }
    Entry::Udp(udp) => udp.get_local_address().map_err(|e| socket_errno(&e)),
    Entry::File(_) => Err(libc::ENOTSOCK),
  });
  match address {
    Ok(address) => Ok(from_wasi(address)),
    // WASI reports an unconnected socket's missing peer as a wrong state.
    Err(libc::EINVAL) if peer => {
      Err(io::Error::from_raw_os_error(libc::ENOTCONN))
    }
    Err(errno) => Err(io::Error::from_raw_os_error(errno)),
  }
}

// ───────────────────────────── in-flight state ──────────────────────────────

/// Treats a borrow as lasting as long as the pending operation it is stored
/// in.
///
/// # Safety
///
/// The referent stays allocated and unmoved until the value built from the
/// result is dropped. For a path this is the `Op` in the same boxed
/// [`Pending`]; for a descriptor it is the table entry, kept open by the
/// `Resource` that `Op` holds.
unsafe fn held<T: ?Sized>(value: &T) -> &'static T {
  // SAFETY: guaranteed by the caller.
  unsafe { &*std::ptr::from_ref(value) }
}

/// One WASI call that completes the operation when it returns.
enum Call {
  Open {
    call: fs::OpenAt<'static>,
    append: bool,
  },
  Stat(fs::Stat<'static>),
  StatAt(fs::StatAt<'static>),
  Mkdir(fs::CreateDirectoryAt<'static>),
  Unlink(fs::UnlinkFileAt<'static>),
  Rmdir(fs::RemoveDirectoryAt<'static>),
  Rename(fs::RenameAt<'static>),
  Link(fs::LinkAt<'static>),
  Symlink(fs::SymlinkAt<'static>),
  Readlink(fs::ReadlinkAt<'static>),
  Sync(fs::Sync<'static>),
  SyncData(fs::SyncData<'static>),
  SetSize(fs::SetSize<'static>),
  SetTimes(fs::SetTimes<'static>),
  SetTimesAt(fs::SetTimesAt<'static>),
  Connect {
    call: sockets::Connect<'static>,
    raw: RawResource,
  },
  SendTo {
    call: sockets::SendTo<'static>,
    len: usize,
    /// The datagram, when the operation's buffers had to be joined. `call`
    /// points into it.
    _joined: Vec<u8, AllocHandle>,
  },
  ReceiveFrom(sockets::ReceiveFrom<'static>),
}

impl Call {
  /// # Safety
  ///
  /// `self` stays allocated and unmoved until the step's end is handled.
  unsafe fn start(&mut self, steps: &mut Steps, id: u64) {
    // SAFETY: guaranteed by the caller.
    unsafe {
      match self {
        Call::Open { call, .. } => steps.call(call, id),
        Call::Stat(call) => steps.call(call, id),
        Call::StatAt(call) => steps.call(call, id),
        Call::Mkdir(call) => steps.call(call, id),
        Call::Unlink(call) => steps.call(call, id),
        Call::Rmdir(call) => steps.call(call, id),
        Call::Rename(call) => steps.call(call, id),
        Call::Link(call) => steps.call(call, id),
        Call::Symlink(call) => steps.call(call, id),
        Call::Readlink(call) => steps.call(call, id),
        Call::Sync(call) => steps.call(call, id),
        Call::SyncData(call) => steps.call(call, id),
        Call::SetSize(call) => steps.call(call, id),
        Call::SetTimes(call) => steps.call(call, id),
        Call::SetTimesAt(call) => steps.call(call, id),
        Call::Connect { call, .. } => steps.call(call, id),
        Call::SendTo { call, .. } => steps.call(call, id),
        Call::ReceiveFrom(call) => steps.call(call, id),
      }
    }
  }

  /// Turns the returned call's result into the operation's result, writing
  /// any output the operation asked for.
  fn finish(&mut self, op: &Op) -> isize {
    fn unit(result: Option<Result<(), ErrorCode>>) -> isize {
      match result {
        Some(Ok(())) => 0,
        Some(Err(error)) => fail(errno(&error)),
        None => unreachable!("a returned call has a result"),
      }
    }
    match self {
      Call::Open { call, append } => match call.result() {
        Some(Ok(descriptor)) => with_table(|table| {
          table.insert(Entry::File(File {
            descriptor,
            cursor: 0,
            append: *append,
            listing: None,
          }))
        }),
        Some(Err(error)) => fail(errno(&error)),
        None => unreachable!("a returned call has a result"),
      },
      Call::Stat(call) => write_stat(op, call.result()),
      Call::StatAt(call) => write_stat(op, call.result()),
      Call::Readlink(call) => match call.result() {
        Some(Ok(target)) => {
          let Op::ReadlinkAt { buf, buf_len, .. } = op else {
            unreachable!("a readlink call belongs to a readlink operation")
          };
          let len = target.len().min(*buf_len);
          // SAFETY: the driver keeps `buf` valid for `buf_len` bytes until
          // this operation is reported, and `len` is within both.
          unsafe {
            std::ptr::copy_nonoverlapping(target.as_ptr(), buf.as_ptr(), len);
          }
          len as isize
        }
        Some(Err(error)) => fail(errno(&error)),
        None => unreachable!("a returned call has a result"),
      },
      Call::Mkdir(call) => unit(call.result()),
      Call::Unlink(call) => unit(call.result()),
      Call::Rmdir(call) => unit(call.result()),
      Call::Rename(call) => unit(call.result()),
      Call::Link(call) => unit(call.result()),
      Call::Symlink(call) => unit(call.result()),
      Call::Sync(call) => unit(call.result()),
      Call::SyncData(call) => unit(call.result()),
      Call::SetSize(call) => unit(call.result()),
      Call::SetTimes(call) => unit(call.result()),
      Call::SetTimesAt(call) => unit(call.result()),
      Call::Connect { call, raw } => match call.result() {
        Some(Ok(())) => {
          with_table(|table| {
            if let Ok(tcp) = table.tcp(*raw) {
              tcp.connected = true;
            }
          });
          0
        }
        Some(Err(error)) => fail(socket_errno(&error)),
        None => unreachable!("a returned call has a result"),
      },
      Call::SendTo { call, len, .. } => match call.result() {
        Some(Ok(())) => *len as isize,
        Some(Err(error)) => fail(socket_errno(&error)),
        None => unreachable!("a returned call has a result"),
      },
      Call::ReceiveFrom(call) => match call.result() {
        Some(Ok((datagram, from))) => write_datagram(op, &datagram, from),
        Some(Err(error)) => fail(socket_errno(&error)),
        None => unreachable!("a returned call has a result"),
      },
    }
  }
}

fn write_stat(
  op: &Op,
  result: Option<Result<DescriptorStat, ErrorCode>>,
) -> isize {
  let Op::Stat { out, .. } = op else {
    unreachable!("a stat call belongs to a stat operation")
  };
  let stat = match result {
    Some(Ok(stat)) => stat,
    Some(Err(error)) => return fail(errno(&error)),
    None => unreachable!("a returned call has a result"),
  };
  let file_type = file_type(&stat.type_);
  let file_time = |instant: Option<fs::Instant>| {
    instant.and_then(|t| FileTime::new(t.seconds, t.nanoseconds))
  };
  // WASI reports no permissions, ownership, or device/inode numbers.
  let stat = FileStat {
    file_type,
    size: stat.size,
    nlink: stat.link_count,
    dev: None,
    ino: None,
    accessed: file_time(stat.data_access_timestamp),
    modified: file_time(stat.data_modification_timestamp),
    changed: file_time(stat.status_change_timestamp),
    ..FileStat::zeroed()
  };
  // SAFETY: the driver keeps `out` valid and unaliased until this operation
  // is reported.
  unsafe { out.as_ptr().write(stat) };
  0
}

fn file_type(kind: &DescriptorType) -> FileType {
  match kind {
    DescriptorType::RegularFile => FileType::File,
    DescriptorType::Directory => FileType::Directory,
    DescriptorType::SymbolicLink => FileType::Symlink,
    DescriptorType::BlockDevice => FileType::BlockDevice,
    DescriptorType::CharacterDevice => FileType::CharDevice,
    DescriptorType::Fifo => FileType::Fifo,
    DescriptorType::Socket => FileType::Socket,
    DescriptorType::Other(_) => FileType::Unknown,
  }
}

/// Moves entries from `carry` into a `ReadDir`'s buffers, in order, until
/// one does not fit. Returns how many entries and name bytes were written.
fn write_entries(
  op: &Op,
  carry: &mut VecDeque<DirectoryEntry>,
) -> (usize, usize) {
  let Op::ReadDir { raw_buf, raw_cap, entries, entries_cap, .. } = op else {
    unreachable!("a listing belongs to a directory read")
  };
  let (mut written, mut raw_written) = (0, 0);
  // Bounded by `carry`: each pass that does not stop takes one entry.
  while let Some(entry) = carry.front() {
    let name = entry.name.as_bytes();
    let (Ok(offset), Ok(len)) =
      (u32::try_from(raw_written), u16::try_from(name.len()))
    else {
      break;
    };
    if written == *entries_cap || raw_written + name.len() > *raw_cap {
      break;
    }
    // SAFETY: the driver keeps `raw_cap` bytes at `raw_buf` and
    // `entries_cap` slots at `entries` valid and unaliased until this
    // operation is reported. The checks above keep both writes in range.
    unsafe {
      std::ptr::copy_nonoverlapping(
        name.as_ptr(),
        raw_buf.as_ptr().add(raw_written),
        name.len(),
      );
      entries.as_ptr().add(written).write(DirEntryRef {
        name_offset: offset,
        name_len: len,
        file_type: match file_type(&entry.type_) {
          FileType::Unknown => None,
          known => Some(known),
        },
        // WASI does not report inode numbers in a listing.
        ino: None,
      });
    }
    raw_written += name.len();
    written += 1;
    carry.pop_front();
  }
  (written, raw_written)
}

/// Copies a received datagram into the operation's buffers and reports its
/// sender. What does not fit is dropped, as `recvfrom` does.
fn write_datagram(op: &Op, datagram: &[u8], from: IpSocketAddress) -> isize {
  let Op::Recv { msg, .. } = op else {
    unreachable!("a receive call belongs to a receive operation")
  };
  let mut copied = 0;
  let mut index = 0;
  // Bounded by the operation's buffer count: `buffer` has none past it.
  while copied < datagram.len()
    && let Some((ptr, len)) = buffer(op, index)
  {
    let part = len.min(datagram.len() - copied);
    // SAFETY: the driver keeps the buffer valid for `len` bytes until this
    // operation is reported, and `part` is within both ranges.
    unsafe {
      std::ptr::copy_nonoverlapping(datagram.as_ptr().add(copied), ptr, part);
    }
    copied += part;
    index += 1;
  }
  if let Some(out) = msg.from {
    // SAFETY: the driver keeps `from` valid and unaliased until this
    // operation is reported.
    unsafe { out.as_ptr().write(socket_addr_into_buf(from_wasi(from))) };
  }
  copied as isize
}

/// Which stream a transfer moves bytes on.
#[derive(Clone, Copy)]
enum Stream {
  Read(ReadStream),
  Write(WriteStream),
}

/// The future that says how a stream ended.
enum Status {
  File(fs::StreamStatus),
  Socket(sockets::StreamStatus),
}

impl Status {
  /// # Safety
  ///
  /// `self` stays allocated and unmoved until the step's end is handled.
  unsafe fn read(&mut self, steps: &mut Steps, id: u64) {
    // SAFETY: guaranteed by the caller.
    unsafe {
      match self {
        Status::File(status) => steps.status(status, id),
        Status::Socket(status) => steps.status(status, id),
      }
    }
  }

  /// The status as an errno, once it has arrived.
  fn result(&mut self) -> Option<Result<(), i32>> {
    match self {
      Status::File(status) => {
        status.result().map(|result| result.map_err(|e| errno(&e)))
      }
      Status::Socket(status) => {
        status.result().map(|result| result.map_err(|e| socket_errno(&e)))
      }
    }
  }
}

/// What a transfer is waiting for.
enum Phase {
  /// A read or write of the current buffer.
  Data,
  /// The stream ended; its status says whether that was an error.
  Status,
  /// The data is written; the requested sync is running.
  Sync,
  /// An append is done; the file's new size is being read for its cursor.
  Position,
}

/// A read or write: bytes moved over a stream, buffer by buffer.
struct Transfer {
  /// The resource, to move its cursor or find its status.
  raw: RawResource,
  stream: Stream,
  writing: bool,
  /// The stream belongs to this operation and is closed when it ends. A
  /// standard stream or a socket's stream is shared and stays open.
  owned: bool,
  /// The stream is a TCP socket's: its status is in the table.
  socket: bool,
  /// How the stream ended. A file has it from the start; a socket's is
  /// taken when the stream ends; a standard stream has none.
  status: Option<Status>,
  /// The other end stopped taking data while this was writing.
  broken: bool,
  /// A sync to run after the data is written.
  sync: Option<fs::Sync<'static>>,
  sync_data: Option<fs::SyncData<'static>>,
  /// Reads the file's size after an append at the cursor, which leaves the
  /// cursor at the new end of the file.
  position: Option<fs::Stat<'static>>,
  /// The error to report once the cursor is placed. The append landed
  /// before the sync that failed, so the cursor still has to move.
  failed: Option<isize>,
  phase: Phase,
  /// The buffer being filled or drained, and how far into it.
  index: usize,
  within: usize,
  total: usize,
  /// The operation used the file's cursor, which moves by `total`.
  moves_cursor: bool,
}

impl Transfer {
  fn new(raw: RawResource, stream: Stream) -> Self {
    Self {
      raw,
      stream,
      writing: matches!(stream, Stream::Write(_)),
      owned: false,
      socket: false,
      status: None,
      broken: false,
      sync: None,
      sync_data: None,
      position: None,
      failed: None,
      phase: Phase::Data,
      index: 0,
      within: 0,
      total: 0,
      moves_cursor: false,
    }
  }
}

/// The `index`th buffer of a read, write, receive or send.
fn buffer(op: &Op, index: usize) -> Option<(*mut u8, usize)> {
  /// # Safety
  ///
  /// `count` buffers at `first` are valid, and `index < count`.
  unsafe fn at<B: ByteSpan>(first: *const B, index: usize) -> (*mut u8, usize) {
    // SAFETY: guaranteed by the caller.
    let buf = unsafe { &*first.add(index) };
    (buf.bytes_ptr(), buf.bytes_len())
  }
  // SAFETY (every arm): the driver keeps the counted buffers at the pointer
  // valid until this operation is reported, and the guard checks `index`.
  match op {
    Op::Read { iovecs, iov_count, .. } if index < *iov_count => {
      // SAFETY: see above.
      Some(unsafe { at(iovecs.as_ptr(), index) })
    }
    Op::Write { iovecs, iov_count, .. } if index < *iov_count => {
      // SAFETY: see above.
      Some(unsafe { at(iovecs.as_ptr(), index) })
    }
    Op::Recv { msg, .. } if index < msg.buf_count.get() => {
      // SAFETY: see above.
      Some(unsafe { at(msg.bufs.as_ptr(), index) })
    }
    Op::Send { msg, .. } if index < msg.buf_count.get() => {
      // SAFETY: see above.
      Some(unsafe { at(msg.bufs.as_ptr(), index) })
    }
    _ => None,
  }
}

/// Which direction of a resource an operation uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Way {
  In,
  Out,
  /// A file's cursor, which reads and writes without an offset share.
  Cursor,
}

/// One direction of a standard stream or TCP socket.
type LaneKey = (RawResource, Way);

/// A stream that carries one operation at a time. The rest wait their turn.
struct Lane {
  busy: bool,
  waiting: AllocDeque<u64>,
}

impl Lane {
  fn new_in(alloc: AllocHandle) -> Self {
    Self { busy: false, waiting: AllocDeque::new_in(alloc) }
  }
}

/// An operation the host has not finished.
struct Pending {
  /// Owns the paths the calls point into and keeps the resources open.
  op: Op,
  /// What the operation is reported by. Its buffers stay allocated until
  /// then.
  key: OpKey,
  /// The lane this operation holds until it is reported.
  lane: Option<LaneKey>,
  stage: Stage,
}

enum Stage {
  /// Not started: waiting for its lane, or about to begin.
  Queued,
  Call(Call),
  Transfer(Transfer),
  Accept(Accepted),
  /// Listing a directory. The listing itself is with the directory.
  ReadDir(ListStep),
}

/// What a directory listing operation is waiting for.
#[derive(Clone, Copy)]
enum ListStep {
  /// A batch of entries from the host.
  Entries,
  /// The status of a stream that ended.
  Status,
}

/// How one step of an operation ended.
#[derive(Clone, Copy, Debug)]
enum Outcome {
  /// A stream step moved this many items and the stream is still open.
  Transferred(usize),
  /// The other end of the stream is gone. This many items moved first.
  Closed(usize),
  /// The step was stopped. This many items moved first.
  Cancelled(usize),
  /// A call returned, or a status arrived. The result is in its value.
  Returned,
}

impl Outcome {
  /// Items a stream step moved before it ended.
  fn count(&self) -> usize {
    match *self {
      Outcome::Transferred(n) | Outcome::Closed(n) | Outcome::Cancelled(n) => n,
      Outcome::Returned => 0,
    }
  }
}

impl From<StreamResult> for Outcome {
  fn from(result: StreamResult) -> Self {
    match result {
      StreamResult::Completed(n) => Outcome::Transferred(n),
      StreamResult::Dropped(n) => Outcome::Closed(n),
      StreamResult::Cancelled(n) => Outcome::Cancelled(n),
    }
  }
}

impl From<Cancel> for Outcome {
  fn from(found: Cancel) -> Self {
    match found {
      Cancel::Completed => Outcome::Returned,
      Cancel::Cancelled => Outcome::Cancelled(0),
    }
  }
}

/// What a step in flight runs on. The host's event names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Waiting {
  Call(Subtask),
  Status(ReadFuture),
  Read(ReadStream),
  Write(WriteStream),
  Accept(Listener),
  List(DirStream),
}

/// The waitable set, and which operation each step in flight belongs to.
///
/// An operation runs one step at a time: a call, a stream read or write,
/// or the read of a stream's status. The set reports a step's end by what
/// it ran on. This keeps the operation's id next to that, and holds the
/// steps that ended without an event until they are handled like the rest.
struct Steps {
  set: WaitableSet,
  /// The operation whose step runs on each thing in flight.
  owner: HashMap<Waiting, u64>,
  /// What each operation's step in flight runs on.
  waiting: HashMap<u64, Waiting>,
  /// Steps that ended as they started, or by a cancel or a close.
  ended: AllocDeque<(u64, Outcome)>,
}

impl Steps {
  fn new_in(alloc: AllocHandle) -> Self {
    Self {
      set: WaitableSet::new(),
      owner: HashMap::new(),
      waiting: HashMap::new(),
      ended: AllocDeque::new_in(alloc),
    }
  }

  /// Records a step the host has not finished.
  fn track(&mut self, id: u64, waiting: Waiting) {
    self.owner.insert(waiting, id);
    self.waiting.insert(id, waiting);
  }

  /// Records how a stream step started.
  fn started(&mut self, id: u64, waiting: Waiting, started: Started) {
    match started {
      Started::Done(result) => self.ended.push_back((id, result.into())),
      Started::Blocked => self.track(id, waiting),
    }
  }

  /// Starts a call as a step of operation `id`.
  ///
  /// # Safety
  ///
  /// As for [`WaitableSet::start`], until the step's end is taken from
  /// [`poll`](Self::poll) or [`wait`](Self::wait).
  unsafe fn call<C: lio_wasi::Call>(&mut self, call: &mut C, id: u64) {
    // SAFETY: guaranteed by the caller.
    match unsafe { self.set.start(call) } {
      Some(subtask) => self.track(id, Waiting::Call(subtask)),
      None => self.ended.push_back((id, Outcome::Returned)),
    }
  }

  /// Starts reading a stream's status as a step of operation `id`.
  ///
  /// # Safety
  ///
  /// As for [`WaitableSet::read_future`], until the step's end is taken.
  unsafe fn status<F: ReadableFuture>(&mut self, status: &mut F, id: u64) {
    // SAFETY: guaranteed by the caller.
    match unsafe { self.set.read_future(status) } {
      Some(future) => self.track(id, Waiting::Status(future)),
      None => self.ended.push_back((id, Outcome::Returned)),
    }
  }

  /// # Safety
  ///
  /// As for [`WaitableSet::read`], until the step's end is taken.
  unsafe fn read(
    &mut self,
    stream: ReadStream,
    buf: *mut u8,
    len: usize,
    id: u64,
  ) -> Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by the caller.
    let started = unsafe { self.set.read(stream, buf, len) }?;
    self.started(id, Waiting::Read(stream), started);
    Ok(())
  }

  /// # Safety
  ///
  /// As for [`WaitableSet::write`], until the step's end is taken.
  unsafe fn write(
    &mut self,
    stream: WriteStream,
    buf: *const u8,
    len: usize,
    id: u64,
  ) -> Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by the caller.
    let started = unsafe { self.set.write(stream, buf, len) }?;
    self.started(id, Waiting::Write(stream), started);
    Ok(())
  }

  /// # Safety
  ///
  /// As for [`WaitableSet::accept`], until the step's end is taken.
  unsafe fn accept(
    &mut self,
    listener: Listener,
    slot: &mut Accepted,
    id: u64,
  ) -> Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by the caller.
    let started = unsafe { self.set.accept(listener, slot) }?;
    self.started(id, Waiting::Accept(listener), started);
    Ok(())
  }

  /// # Safety
  ///
  /// As for [`WaitableSet::read_dir`], until the step's end is taken.
  unsafe fn read_dir(
    &mut self,
    stream: DirStream,
    buf: &mut DirEntryBuf,
    id: u64,
  ) -> Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by the caller.
    let started = unsafe { self.set.read_dir(stream, buf) }?;
    self.started(id, Waiting::List(stream), started);
    Ok(())
  }

  /// Stops the step operation `id` has in flight, if it has one. Its end
  /// is then among those [`poll`](Self::poll) returns.
  ///
  /// Returns `true` when that step has already ended and is waiting to be
  /// handled. A cancel cannot reach it: handling it is what starts the
  /// operation's next step. The ended step stays queued.
  fn cancel(&mut self, id: u64) -> bool {
    let Some(waiting) = self.waiting.remove(&id) else {
      return self.ended.iter().any(|(ended, _)| *ended == id);
    };
    self.owner.remove(&waiting);
    let outcome = match waiting {
      Waiting::Call(subtask) => self.set.cancel(subtask).map(Outcome::from),
      Waiting::Status(future) => {
        self.set.cancel_future(future).map(Outcome::from)
      }
      Waiting::Read(stream) => self.set.cancel_read(stream).map(Outcome::from),
      Waiting::Write(stream) => {
        self.set.cancel_write(stream).map(Outcome::from)
      }
      Waiting::Accept(listener) => {
        self.set.cancel_accept(listener).map(Outcome::from)
      }
      Waiting::List(stream) => {
        self.set.cancel_read_dir(stream).map(Outcome::from)
      }
    };
    let Some(outcome) = outcome else {
      unreachable!("a tracked step is in flight in the set")
    };
    self.ended.push_back((id, outcome));
    false
  }

  /// The end of operation `id`, if it is waiting to be handled.
  fn outcome(&self, id: u64) -> Option<Outcome> {
    self
      .ended
      .iter()
      .find(|(ended, _)| *ended == id)
      .map(|(_, outcome)| *outcome)
  }

  /// Takes the end of operation `id`, if it is waiting to be handled.
  fn take_ended(&mut self, id: u64) -> Option<(u64, Outcome)> {
    let at = self.ended.iter().position(|(ended, _)| *ended == id)?;
    self.ended.remove(at)
  }

  /// Records the end of a step that closing its stream cancelled.
  fn closed(&mut self, waiting: Waiting, cancelled: Option<StreamResult>) {
    let Some(result) = cancelled else {
      return;
    };
    let Some(id) = self.owner.remove(&waiting) else {
      unreachable!("a step in flight in the set is tracked")
    };
    self.waiting.remove(&id);
    self.ended.push_back((id, result.into()));
  }

  fn close_reader(
    &mut self,
    stream: ReadStream,
  ) -> Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_reader(stream)?;
    self.closed(Waiting::Read(stream), cancelled);
    Ok(())
  }

  fn close_writer(
    &mut self,
    stream: WriteStream,
  ) -> Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_writer(stream)?;
    self.closed(Waiting::Write(stream), cancelled);
    Ok(())
  }

  fn close_listener(
    &mut self,
    listener: Listener,
  ) -> Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_listener(listener)?;
    self.closed(Waiting::Accept(listener), cancelled);
    Ok(())
  }

  fn close_dir_reader(
    &mut self,
    stream: DirStream,
  ) -> Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_dir_reader(stream)?;
    self.closed(Waiting::List(stream), cancelled);
    Ok(())
  }

  /// Turns the set's event into the operation whose step it ends.
  fn resolve(&mut self, event: Event) -> (u64, Outcome) {
    let (waiting, outcome) = match event {
      Event::Returned(subtask) => (Waiting::Call(subtask), Outcome::Returned),
      Event::FutureRead(future) => (Waiting::Status(future), Outcome::Returned),
      Event::Read(stream, result) => (Waiting::Read(stream), result.into()),
      Event::Write(stream, result) => (Waiting::Write(stream), result.into()),
      Event::Accept(listener, result) => {
        (Waiting::Accept(listener), result.into())
      }
      Event::ReadDir(stream, result) => (Waiting::List(stream), result.into()),
    };
    let Some(id) = self.owner.remove(&waiting) else {
      unreachable!("an event for a step that is not tracked: {event:?}")
    };
    self.waiting.remove(&id);
    (id, outcome)
  }

  /// Steps whose end has not been taken yet.
  fn outstanding(&self) -> usize {
    self.set.in_flight() + self.ended.len()
  }

  /// The next step that ended, blocking until one does. `None` when no
  /// step is outstanding.
  fn wait(&mut self) -> Option<(u64, Outcome)> {
    if let Some(ended) = self.ended.pop_front() {
      return Some(ended);
    }
    let event = self.set.wait()?;
    Some(self.resolve(event))
  }

  /// The next step that ended, if one has, without blocking.
  fn poll(&mut self) -> Option<(u64, Outcome)> {
    if let Some(ended) = self.ended.pop_front() {
      return Some(ended);
    }
    let event = self.set.poll()?;
    Some(self.resolve(event))
  }
}

/// The WASI 0.3 backend.
pub struct Wasi {
  /// Tells this backend's sockets from another's on the same thread.
  id: u64,
  steps: Steps,
  /// Boxed so that an operation's storage does not move while the host
  /// writes into it.
  ops: HashMap<u64, Box<Pending, AllocHandle>>,
  /// Results on their way to the table: `report` hands them over before
  /// the call that produced them returns. Each was pushed by `finish`, or
  /// for an operation that never started, so nothing uses its operation's
  /// addresses any more.
  ready: Vec<(OpKey, isize), AllocHandle>,
  lanes: HashMap<LaneKey, Lane>,
  /// Standard input, output and error, by resource id, opened on first
  /// use.
  standard: [Option<Stream>; 3],
  /// The futures that report how the standard streams ended. They are
  /// never read, but have to stay open as long as the streams do.
  _standard_status: Vec<Box<dyn Any, AllocHandle>, AllocHandle>,
  timer: WaitFor,
  timer_pending: bool,
  alloc: AllocHandle,
}

impl Wasi {
  pub fn new() -> Self {
    let id = NEXT_BACKEND.with(|next| next.replace(next.get() + 1));
    LIVE.with(|live| live.borrow_mut().push(id));
    let alloc = AllocHandle::global();
    Self {
      id,
      steps: Steps::new_in(alloc.clone()),
      ops: HashMap::new(),
      ready: Vec::new_in(alloc.clone()),
      lanes: HashMap::new(),
      standard: [None; 3],
      _standard_status: Vec::new_in(alloc.clone()),
      timer: WaitFor::new(Duration::ZERO),
      timer_pending: false,
      alloc,
    }
  }

  /// Finishes closing resources that could not be closed where they were
  /// dropped.
  fn close_deferred(&mut self) {
    for raw in DEFERRED.with(|deferred| deferred.take()) {
      let entry = with_table(|table| table.remove(raw));
      dispose(entry);
    }
    let mine = ORPHANS.with(|orphans| {
      let mut orphans = orphans.borrow_mut();
      let (mine, others) =
        orphans.drain(..).partition(|orphan| orphan.owner() == self.id);
      *orphans = others;
      mine
    });
    let mine: Vec<Orphan> = mine;
    for orphan in mine {
      // Nothing is in flight on these: an operation keeps its resource
      // open. A stream this set does not know was already closed.
      match orphan {
        Orphan::Tcp(tcp) => {
          if let Some(listener) = tcp.listener {
            let _ = self.steps.close_listener(listener);
          }
          if let Some(input) = tcp.input {
            let _ = self.steps.close_reader(input);
          }
          if let Some(output) = tcp.output {
            let _ = self.steps.close_writer(output);
          }
        }
        Orphan::Listing(listing) => {
          if let Some(stream) = listing.stream {
            let _ = self.steps.close_dir_reader(stream);
          }
        }
      }
    }
  }

  /// The lane an operation needs, if its stream is shared.
  fn lane_of(op: &Op) -> Option<LaneKey> {
    let (raw, way) = match op {
      // A directory has one listing, read by one operation at a time.
      Op::ReadDir { fd, .. } => return Some((fd.as_raw_fd(), Way::In)),
      Op::Read { fd, .. } | Op::Recv { fd, .. } | Op::Accept { fd, .. } => {
        (os_raw_fd(fd), Way::In)
      }
      Op::Write { fd, .. } | Op::Send { fd, .. } => (os_raw_fd(fd), Way::Out),
      _ => return None,
    };
    let at_cursor = matches!(
      op,
      Op::Read { offset: None, .. } | Op::Write { offset: None, .. }
    );
    match with_table(|table| table.kind(raw)) {
      Some(Kind::Standard | Kind::Tcp) => Some((raw, way)),
      // Each operation starts where the one before it stopped, so they
      // run one at a time. An operation with its own offset does not wait.
      Some(Kind::File) if at_cursor => Some((raw, Way::Cursor)),
      _ => None,
    }
  }

  /// Starts an operation. It finishes at once, joins `ops`, or waits there
  /// for its lane.
  fn admit(&mut self, id: u64, mut pending: Box<Pending, AllocHandle>) {
    if let Some(key) = Self::lane_of(&pending.op) {
      let alloc = &self.alloc;
      let lane =
        self.lanes.entry(key).or_insert_with(|| Lane::new_in(alloc.clone()));
      if lane.busy {
        lane.waiting.push_back(id);
        self.ops.insert(id, pending);
        return;
      }
      lane.busy = true;
      pending.lane = Some(key);
    }
    match self.begin(id, &mut pending) {
      Ok(()) => {
        self.ops.insert(id, pending);
      }
      Err(result) => self.finish(pending, result),
    }
  }

  /// Hands the table every result that is ready.
  fn report(&mut self, done: &mut Done<'_>) {
    for &(key, result) in &self.ready {
      // SAFETY: what is in `ready` is finished with (see the field): the
      // host no longer uses the operation's memory, and the result is the
      // host's. Only an operation that was stopped has `CANCELLED`, which
      // is negative.
      unsafe {
        if result == CANCELLED {
          done.cancelled(key, result)
        } else {
          done.complete(key, result)
        }
      }
    }
    self.ready.clear();
  }

  /// Finishes an operation, frees what it held, and lets the next one onto
  /// its lane.
  fn finish(&mut self, pending: Box<Pending, AllocHandle>, result: isize) {
    let Pending { op, key, lane, stage } = *pending;
    // The host has finished every step of the operation, or confirmed that
    // it stopped the one in flight, so it no longer uses the operation's
    // memory. The result is the host's. Only a step the host stopped
    // reports `CANCELLED`.
    self.ready.push((key, result));
    drop((op, stage));
    self.close_deferred();
    let Some(key) = lane else {
      return;
    };
    let Some(lane) = self.lanes.get_mut(&key) else {
      unreachable!("a held lane exists")
    };
    lane.busy = false;
    let Some(next) = lane.waiting.pop_front() else {
      self.lanes.remove(&key);
      return;
    };
    let Some(waiting) = self.ops.remove(&next) else {
      unreachable!("a waiting operation is in `ops`")
    };
    self.admit(next, waiting);
  }

  /// Starts `pending`. `Err` carries the result of an operation that is
  /// already finished, successfully or not.
  fn begin(&mut self, id: u64, pending: &mut Pending) -> Result<(), isize> {
    // SAFETY: `pending` is boxed and outlives every call built from `op`.
    let op: &'static Op = unsafe { held(&pending.op) };
    let call = match op {
      Op::Nop => return Err(0),
      Op::Read { .. } | Op::Write { .. } => {
        return self.begin_transfer(id, pending);
      }
      Op::Recv { fd, flags, .. } => {
        if !flags.is_empty() {
          return Err(fail(libc::ENOTSUP));
        }
        let raw = os_raw_fd(fd);
        if with_table(|table| table.kind(raw)) != Some(Kind::Udp) {
          return self.begin_transfer(id, pending);
        }
        receive_from_call(raw)?
      }
      Op::Send { fd, flags, .. } => {
        if !flags.is_empty() {
          return Err(fail(libc::ENOTSUP));
        }
        let raw = os_raw_fd(fd);
        if with_table(|table| table.kind(raw)) != Some(Kind::Udp) {
          return self.begin_transfer(id, pending);
        }
        send_to_call(op, raw, self.alloc.clone())?
      }
      Op::Socket { domain, ty, proto } => {
        return Err(self.socket(*domain, *ty, *proto));
      }
      Op::Bind { fd, addr } => {
        return Err(bind(os_raw_fd(fd), address(addr)?));
      }
      Op::Listen { fd, backlog } => {
        return Err(self.listen(os_raw_fd(fd), *backlog));
      }
      Op::Accept { fd, .. } => {
        return self.begin_accept(id, pending, os_raw_fd(fd));
      }
      Op::Connect { fd, addr } => {
        let remote = address(addr)?;
        let raw = os_raw_fd(fd);
        if with_table(|table| table.kind(raw)) == Some(Kind::Udp) {
          return Err(connect_udp(raw, remote));
        }
        connect_call(raw, remote)?
      }
      Op::Shutdown { fd, how } => {
        return Err(self.shutdown(os_raw_fd(fd), *how));
      }
      Op::GetCwd { out } => {
        write_cwd(*out);
        return Err(0);
      }
      Op::ReadDir { fd, .. } => {
        return self.begin_read_dir(id, pending, fd.as_raw_fd());
      }
      _ => file_call(op)?,
    };
    pending.stage = Stage::Call(call);
    let Stage::Call(call) = &mut pending.stage else {
      unreachable!("the stage was just set")
    };
    // SAFETY: `pending` is boxed and stays in `ops` until the step's end is
    // handled.
    unsafe { call.start(&mut self.steps, id) };
    Ok(())
  }

  /// Starts accepting a connection on the listening socket `raw`. Split
  /// from [`begin`](Self::begin) because an accept has a stage of its own.
  fn begin_accept(
    &mut self,
    id: u64,
    pending: &mut Pending,
    raw: RawResource,
  ) -> Result<(), isize> {
    assert!(matches!(pending.stage, Stage::Queued), "an accept begins once");
    let listener = with_table(|table| {
      let tcp = table.tcp(raw).map_err(fail)?;
      if tcp.owner != self.id {
        return Err(fail(libc::EBADF));
      }
      // Not listening: `accept` on such a socket is `EINVAL`.
      tcp.listener.ok_or(fail(libc::EINVAL))
    })?;
    pending.stage = Stage::Accept(Accepted::new());
    let Stage::Accept(slot) = &mut pending.stage else {
      unreachable!("the stage was just set")
    };
    // SAFETY: `pending` is boxed and stays in `ops` until the step's
    // end is handled.
    let pushed = unsafe { self.steps.accept(listener, slot, id) };
    if pushed.is_err() {
      unreachable!("a listener is open and its lane carries one accept")
    }
    Ok(())
  }

  /// Starts a `ReadDir` on the directory `raw`, opening its listing on
  /// first use. Split from [`begin`](Self::begin) because a listing lives
  /// with its directory, not with the operation.
  fn begin_read_dir(
    &mut self,
    id: u64,
    pending: &mut Pending,
    raw: RawResource,
  ) -> Result<(), isize> {
    assert!(
      matches!(pending.stage, Stage::Queued),
      "a directory read begins once"
    );
    with_table(|table| {
      let file = table.file(raw).map_err(fail)?;
      let listing = file.listing.get_or_insert_with(|| {
        let (entries, status) = file.descriptor.read_directory();
        Box::new(Listing {
          owner: self.id,
          stream: Some(self.steps.set.add_dir_reader(entries)),
          status: fs::StreamStatus::new(status),
          state: ListingState::Reading,
          buf: DirEntryBuf::with_capacity(LISTING_BATCH),
          carry: VecDeque::new(),
        })
      });
      if listing.owner != self.id {
        return Err(fail(libc::EBADF));
      }
      Ok(())
    })?;
    match self.list(id, pending) {
      Some(result) => Err(result),
      None => Ok(()),
    }
  }

  /// Creates a socket, if lio allows the combination at all.
  fn socket(
    &mut self,
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> isize {
    if !is_supported_socket(domain, ty, proto) {
      return fail(libc::EINVAL);
    }
    let family = match domain {
      SockDomain::IPV4 => IpAddressFamily::Ipv4,
      SockDomain::IPV6 => IpAddressFamily::Ipv6,
      // WASI has no Unix-domain sockets.
      _ => return fail(libc::EAFNOSUPPORT),
    };
    let entry = match ty {
      SockType::STREAM => TcpSocket::create(family)
        .map(|socket| Entry::Tcp(Tcp::new(socket, self.id, false))),
      SockType::DGRAM => UdpSocket::create(family).map(Entry::Udp),
      _ => return fail(libc::EINVAL),
    };
    match entry {
      Ok(entry) => with_table(|table| table.insert(entry)),
      Err(error) => fail(socket_errno(&error)),
    }
  }

  fn listen(&mut self, raw: RawResource, backlog: i32) -> isize {
    with_table(|table| {
      let tcp = match table.tcp(raw) {
        Ok(tcp) => tcp,
        Err(errno) => return fail(errno),
      };
      if tcp.owner != self.id {
        return fail(libc::EBADF);
      }
      // WASI rejects 0. A negative backlog is not a size.
      let size = u64::try_from(backlog).unwrap_or(1).max(1);
      if tcp.listener.is_some() {
        // Listening twice only changes the backlog, as on POSIX. The
        // host applies that while the socket is already listening.
        return match tcp.socket.set_listen_backlog_size(size) {
          Ok(()) => 0,
          Err(error) => fail(socket_errno(&error)),
        };
      }
      // A hint: a host that does not take it still listens.
      let _ = tcp.socket.set_listen_backlog_size(size);
      match tcp.socket.listen() {
        Ok(connections) => {
          tcp.listener = Some(self.steps.set.add_listener(connections));
          0
        }
        Err(error) => fail(socket_errno(&error)),
      }
    })
  }

  /// Shuts down one or both directions of a TCP socket. WASI does this by
  /// closing the direction's stream.
  fn shutdown(&mut self, raw: RawResource, how: ShutdownHow) -> isize {
    let (read, write) = match how {
      ShutdownHow::Read => (true, false),
      ShutdownHow::Write => (false, true),
      ShutdownHow::Both => (true, true),
    };
    with_table(|table| {
      let tcp = match table.tcp(raw) {
        Ok(tcp) => tcp,
        Err(errno) => return fail(errno),
      };
      if tcp.owner != self.id {
        return fail(libc::EBADF);
      }
      if !tcp.connected {
        return fail(libc::ENOTCONN);
      }
      if write && !tcp.output_shut {
        tcp.output_shut = true;
        match tcp.output.take() {
          Some(output) => {
            if self.steps.close_writer(output).is_err() {
              unreachable!("a socket's output stream is open in this set")
            }
          }
          None => {
            // Never written to: give the socket a stream and close it.
            let (writer, reader) = wasip3::wit_stream::new::<u8>();
            tcp.output_status =
              Some(sockets::StreamStatus::new(tcp.socket.send(reader)));
            drop(writer);
          }
        }
      }
      if read && !tcp.input_shut {
        tcp.input_shut = true;
        match tcp.input.take() {
          Some(input) => {
            if self.steps.close_reader(input).is_err() {
              unreachable!("a socket's input stream is open in this set")
            }
          }
          None => {
            // Never read from: take the stream and drop it.
            let (reader, status) = tcp.socket.receive();
            tcp.input_status = Some(sockets::StreamStatus::new(status));
            drop(reader);
          }
        }
      }
      0
    })
  }

  /// Finds the stream for a read or write and starts its first buffer.
  fn begin_transfer(
    &mut self,
    id: u64,
    pending: &mut Pending,
  ) -> Result<(), isize> {
    let (raw, offset, writing, flags, socket_op) = match &pending.op {
      Op::Read { fd, offset, .. } => {
        (os_raw_fd(fd), *offset, false, WriteFlags::empty(), false)
      }
      Op::Write { fd, offset, flags, .. } => {
        (os_raw_fd(fd), *offset, true, *flags, false)
      }
      Op::Recv { fd, .. } => {
        (os_raw_fd(fd), None, false, WriteFlags::empty(), true)
      }
      Op::Send { fd, .. } => {
        (os_raw_fd(fd), None, true, WriteFlags::empty(), true)
      }
      _ => unreachable!("only reads, writes, receives and sends transfer"),
    };
    if !is_valid_file_offset(offset) {
      return Err(fail(libc::EINVAL));
    }

    let mut transfer = match with_table(|table| table.kind(raw)) {
      None => return Err(fail(libc::EBADF)),
      Some(Kind::Udp) => return Err(fail(libc::EOPNOTSUPP)),
      Some(Kind::Standard | Kind::File) if socket_op => {
        return Err(fail(libc::ENOTSOCK));
      }
      Some(Kind::Standard) => {
        if !flags.is_empty() {
          return Err(fail(libc::ENOTSUP));
        }
        Transfer::new(raw, self.standard_stream(raw, writing)?)
      }
      Some(Kind::Tcp) => {
        if !flags.is_empty() {
          return Err(fail(libc::ENOTSUP));
        }
        let mut transfer = Transfer::new(raw, self.tcp_stream(raw, writing)?);
        transfer.socket = true;
        transfer
      }
      Some(Kind::File) => self.file_transfer(raw, offset, writing, flags)?,
    };

    let more = self.push_data(id, &pending.op, &mut transfer);
    pending.stage = Stage::Transfer(transfer);
    if more {
      return Ok(());
    }
    // There was nothing to move. A file write still has to close its stream
    // and learn its status.
    match self.end_of_data(id, pending) {
      Some(result) => Err(result),
      None => Ok(()),
    }
  }

  /// A read or write of the file `raw`, on a stream of its own, with the
  /// sync and the size read it asks for. Split from
  /// [`begin_transfer`](Self::begin_transfer) because a file's stream is
  /// opened per operation, at the operation's offset or the cursor.
  fn file_transfer(
    &mut self,
    raw: RawResource,
    offset: Option<u64>,
    writing: bool,
    flags: WriteFlags,
  ) -> Result<Transfer, isize> {
    let append = flags.contains(WriteFlags::APPEND);
    let (stream, status, sync, sync_data, position) = with_table(|table| {
      let file = table.file(raw).map_err(fail)?;
      let at = offset.unwrap_or(file.cursor);
      // SAFETY: the `Resource` in the pending operation keeps the file open
      // until these calls are dropped.
      let descriptor = unsafe { held(&file.descriptor) };
      let appends = writing && (append || (offset.is_none() && file.append));
      let (stream, status) = if writing {
        let (writer, reader) = wasip3::wit_stream::new::<u8>();
        let status = if appends {
          descriptor.append_via_stream(reader)
        } else {
          descriptor.write_via_stream(reader, at)
        };
        (Stream::Write(self.steps.set.add_writer(writer)), status)
      } else {
        let (reader, status) = descriptor.read_via_stream(at);
        (Stream::Read(self.steps.set.add_reader(reader)), status)
      };
      let sync =
        flags.contains(WriteFlags::SYNC).then(|| fs::Sync::new(descriptor));
      let sync_data = (flags.contains(WriteFlags::DSYNC) && sync.is_none())
        .then(|| fs::SyncData::new(descriptor));
      // An append lands at the end of the file, wherever the cursor was.
      // Like `O_APPEND`, it leaves the cursor at the new end.
      let position =
        (appends && offset.is_none()).then(|| fs::Stat::new(descriptor));
      Ok::<_, isize>((stream, status, sync, sync_data, position))
    })?;
    let mut transfer = Transfer::new(raw, stream);
    transfer.owned = true;
    transfer.status = Some(Status::File(fs::StreamStatus::new(status)));
    transfer.sync = sync;
    transfer.sync_data = sync_data;
    transfer.moves_cursor = offset.is_none() && position.is_none();
    transfer.position = position;
    Ok(transfer)
  }

  /// The shared stream of a standard resource, opened on first use.
  fn standard_stream(
    &mut self,
    raw: RawResource,
    writing: bool,
  ) -> Result<Stream, isize> {
    // Standard input is read-only; output and error are write-only.
    if writing == (raw == 0) {
      return Err(fail(libc::EBADF));
    }
    let Some(slot) =
      usize::try_from(raw).ok().and_then(|at| self.standard.get_mut(at))
    else {
      unreachable!("a standard resource is 0, 1 or 2")
    };
    if let Some(stream) = slot {
      return Ok(*stream);
    }
    let (stream, status): (Stream, Box<dyn Any, AllocHandle>) = if raw == 0 {
      let (reader, status) = wasip3::cli::stdin::read_via_stream();
      (
        Stream::Read(self.steps.set.add_reader(reader)),
        Box::new_in(status, self.alloc.clone()),
      )
    } else {
      let (writer, reader) = wasip3::wit_stream::new::<u8>();
      let status: Box<dyn Any, AllocHandle> = if raw == 1 {
        Box::new_in(
          wasip3::cli::stdout::write_via_stream(reader),
          self.alloc.clone(),
        )
      } else {
        Box::new_in(
          wasip3::cli::stderr::write_via_stream(reader),
          self.alloc.clone(),
        )
      };
      (Stream::Write(self.steps.set.add_writer(writer)), status)
    };
    *slot = Some(stream);
    self._standard_status.push(status);
    Ok(stream)
  }

  /// One direction of a connected TCP socket, opened on first use.
  ///
  /// `Err(0)` is a receive after the read side was shut down: it reports
  /// the end of the data.
  fn tcp_stream(
    &mut self,
    raw: RawResource,
    writing: bool,
  ) -> Result<Stream, isize> {
    with_table(|table| {
      let tcp = table.tcp(raw).map_err(fail)?;
      if tcp.owner != self.id {
        return Err(fail(libc::EBADF));
      }
      if !tcp.connected {
        return Err(fail(libc::ENOTCONN));
      }
      if writing {
        if tcp.output_shut {
          return Err(fail(libc::EPIPE));
        }
        let output = *tcp.output.get_or_insert_with(|| {
          let (writer, reader) = wasip3::wit_stream::new::<u8>();
          tcp.output_status =
            Some(sockets::StreamStatus::new(tcp.socket.send(reader)));
          self.steps.set.add_writer(writer)
        });
        Ok(Stream::Write(output))
      } else {
        if tcp.input_shut {
          return Err(0);
        }
        let input = *tcp.input.get_or_insert_with(|| {
          let (reader, status) = tcp.socket.receive();
          tcp.input_status = Some(sockets::StreamStatus::new(status));
          self.steps.set.add_reader(reader)
        });
        Ok(Stream::Read(input))
      }
    })
  }

  /// Starts moving the next buffer that has room or data left. Returns
  /// `false` when every buffer is done.
  fn push_data(&mut self, id: u64, op: &Op, transfer: &mut Transfer) -> bool {
    // Bounded by the operation's buffer count: `buffer` has none past it,
    // and each pass that does not return moves to the next buffer.
    while let Some((ptr, len)) = buffer(op, transfer.index) {
      assert!(transfer.within <= len, "a step moved more than its buffer");
      if transfer.within == len {
        transfer.index += 1;
        transfer.within = 0;
        continue;
      }
      // SAFETY: `within < len`, so the range is inside the buffer, which
      // the driver keeps valid until this operation is reported.
      let (ptr, len) =
        unsafe { (ptr.add(transfer.within), len - transfer.within) };
      // SAFETY: as above; nothing else touches the buffer meanwhile.
      let pushed = unsafe {
        match transfer.stream {
          Stream::Read(stream) => self.steps.read(stream, ptr, len, id),
          Stream::Write(stream) => self.steps.write(stream, ptr, len, id),
        }
      };
      if pushed.is_err() {
        unreachable!("a transfer's stream is open and carries one operation")
      }
      return true;
    }
    false
  }

  /// Handles the end of one step of operation `id`.
  fn on_step(&mut self, (id, outcome): (u64, Outcome)) {
    if id == TIMER {
      self.timer_pending = false;
      return;
    }
    let Some(mut pending) = self.ops.remove(&id) else {
      unreachable!("a step ended for an operation that is not in flight")
    };
    match self.advance(id, &mut pending, outcome) {
      Some(result) => self.finish(pending, result),
      None => {
        self.ops.insert(id, pending);
      }
    }
  }

  /// Moves an operation forward after one of its steps ended. Returns
  /// its result once it is finished.
  fn advance(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Pending { op, stage, .. } = pending;
    match stage {
      Stage::Queued => unreachable!("a queued operation has nothing in flight"),
      Stage::Call(call) => Some(match outcome {
        Outcome::Returned => call.finish(op),
        Outcome::Cancelled(_) => CANCELLED,
        other => unreachable!("a call ended as {other:?}"),
      }),
      Stage::Accept(slot) => Some(match outcome {
        Outcome::Transferred(_) => self.accepted(op, slot),
        // The listener is gone.
        Outcome::Closed(_) => fail(libc::EINVAL),
        Outcome::Cancelled(_) => CANCELLED,
        Outcome::Returned => unreachable!("an accept returned"),
      }),
      Stage::ReadDir(step) => {
        let step = *step;
        self.listed(id, pending, step, outcome)
      }
      Stage::Transfer(transfer) => match transfer.phase {
        Phase::Data => self.advance_data(id, pending, outcome),
        Phase::Status => self.advance_status(id, pending, outcome),
        Phase::Sync => self.advance_sync(id, pending, outcome),
        Phase::Position => self.advance_position(pending, outcome),
      },
    }
  }

  /// Handles the end of a read or write of a transfer's buffer: moves on
  /// to the next buffer, or ends the data. Split from
  /// [`advance`](Self::advance), one helper per phase.
  fn advance_data(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Pending { op, stage: Stage::Transfer(transfer), .. } = pending else {
      unreachable!("only a transfer moves data")
    };
    assert!(matches!(transfer.phase, Phase::Data), "not moving data");
    transfer.total += outcome.count();
    transfer.within += outcome.count();
    match outcome {
      // A write sends everything, and a file is read until the buffers are
      // full or it ends. A socket or standard input returns what arrived.
      Outcome::Transferred(_)
        if (transfer.owned || transfer.writing)
          && self.push_data(id, op, transfer) =>
      {
        None
      }
      Outcome::Transferred(_) => self.end_of_data(id, pending),
      Outcome::Closed(_) => {
        transfer.broken = transfer.writing;
        self.stream_ended(id, pending)
      }
      Outcome::Cancelled(_) => {
        let total = transfer.total;
        self.release(pending);
        Some(if total > 0 { total as isize } else { CANCELLED })
      }
      Outcome::Returned => unreachable!("a stream operation returned"),
    }
  }

  /// Handles the status of a transfer's stream that ended: an error, or
  /// on to the sync. Split from [`advance`](Self::advance).
  fn advance_status(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      unreachable!("only a transfer has a status")
    };
    assert!(matches!(transfer.phase, Phase::Status), "not reading a status");
    let status = match (&outcome, transfer.status.as_mut()) {
      (Outcome::Returned, Some(status)) => status.result(),
      _ => None,
    };
    let (total, writing, broken) =
      (transfer.total, transfer.writing, transfer.broken);
    match (outcome, status) {
      // The peer stopped reading without an error of its own.
      (Outcome::Returned, Some(Ok(()))) if broken => {
        self.release(pending);
        Some(if total > 0 { total as isize } else { fail(libc::EPIPE) })
      }
      (Outcome::Returned, Some(Ok(()))) => self.after_status(id, pending),
      (Outcome::Returned, Some(Err(errno))) => {
        self.release(pending);
        // Data that arrived before a read failed is still delivered.
        Some(if !writing && total > 0 { total as isize } else { fail(errno) })
      }
      (Outcome::Cancelled(_), _) => {
        self.release(pending);
        Some(if !writing && total > 0 { total as isize } else { CANCELLED })
      }
      (other, _) => unreachable!("a stream status ended as {other:?}"),
    }
  }

  /// Handles the end of the sync a write asked for. Split from
  /// [`advance`](Self::advance).
  fn advance_sync(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      unreachable!("only a transfer syncs")
    };
    assert!(matches!(transfer.phase, Phase::Sync), "not syncing");
    let result = match outcome {
      Outcome::Returned => {
        let synced = match (&mut transfer.sync, &mut transfer.sync_data) {
          (Some(sync), _) => sync.result(),
          (None, Some(sync)) => sync.result(),
          (None, None) => unreachable!("a sync phase has a sync call"),
        };
        match synced {
          Some(Ok(())) => return self.after_sync(id, pending),
          Some(Err(error)) if transfer.position.is_some() => {
            transfer.failed = Some(fail(errno(&error)));
            return self.after_sync(id, pending);
          }
          Some(Err(error)) => fail(errno(&error)),
          None => unreachable!("a returned call has a result"),
        }
      }
      Outcome::Cancelled(_) => CANCELLED,
      other => unreachable!("a sync ended as {other:?}"),
    };
    self.release(pending);
    Some(result)
  }

  /// Handles the read of the file's size after an append, which places the
  /// cursor. Split from [`advance`](Self::advance).
  fn advance_position(
    &mut self,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      unreachable!("only a transfer reads a position")
    };
    assert!(matches!(transfer.phase, Phase::Position), "not placing a cursor");
    // The data is written either way. If the size could not be read,
    // nothing says where the end is, and the cursor stays where it was.
    let size = match (outcome, transfer.position.as_mut()) {
      (Outcome::Returned, Some(stat)) => match stat.result() {
        Some(Ok(stat)) => Some(stat.size),
        _ => None,
      },
      _ => None,
    };
    let raw = transfer.raw;
    let result = transfer.failed.unwrap_or(transfer.total as isize);
    if let Some(size) = size {
      with_table(|table| {
        if let Ok(file) = table.file(raw) {
          file.cursor = size;
        }
      });
    }
    self.release(pending);
    Some(result)
  }

  /// Gives a `ReadDir` what the listing has for it, or asks the host for
  /// more. Returns the operation's result once it has entries or the
  /// listing is over.
  fn list(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Pending { op, stage, .. } = pending;
    let Op::ReadDir { fd, out, .. } = &*op else {
      unreachable!("only a directory read lists")
    };
    with_table(|table| {
      let Ok(File { listing: Some(listing), .. }) = table.file(fd.as_raw_fd())
      else {
        unreachable!("a listing operation keeps its directory open")
      };
      let (entries, raw_written) = write_entries(op, &mut listing.carry);
      let ended = listing.state == ListingState::Ended;
      if entries > 0 || (ended && listing.carry.is_empty()) {
        let result = ReadDirResult {
          entries,
          raw_written,
          eof: ended && listing.carry.is_empty(),
        };
        // SAFETY: the driver keeps `out` valid and unaliased until this
        // operation is reported.
        unsafe { out.as_ptr().write(result) };
        return Some(0);
      }
      if !listing.carry.is_empty() {
        // The next entry fits no buffer this operation brought.
        return Some(fail(native::BUFFER_TOO_SMALL));
      }
      // SAFETY (both arms): the listing is boxed in the table and its
      // directory stays open until the step's end is handled.
      match (listing.state, listing.stream) {
        (ListingState::Reading, Some(stream)) => {
          *stage = Stage::ReadDir(ListStep::Entries);
          // SAFETY: see above.
          let pushed =
            unsafe { self.steps.read_dir(stream, &mut listing.buf, id) };
          if pushed.is_err() {
            unreachable!("a listing's stream is open and read one at a time")
          }
        }
        _ => {
          *stage = Stage::ReadDir(ListStep::Status);
          // SAFETY: see above.
          unsafe { self.steps.status(&mut listing.status, id) };
        }
      }
      None
    })
  }

  /// Handles a listing step that ended.
  fn listed(
    &mut self,
    id: u64,
    pending: &mut Pending,
    step: ListStep,
    outcome: Outcome,
  ) -> Option<isize> {
    let Op::ReadDir { fd, .. } = &pending.op else {
      unreachable!("only a directory read lists")
    };
    let raw = fd.as_raw_fd();
    let failed = with_table(|table| {
      let Ok(file) = table.file(raw) else {
        unreachable!("a listing operation keeps its directory open")
      };
      let Some(listing) = file.listing.as_mut() else {
        unreachable!("a listing operation has a listing")
      };
      match (step, outcome) {
        (ListStep::Entries, _) => {
          // Entries that arrived are kept, also when the read was
          // cancelled: the next operation delivers them.
          let Listing { buf, carry, .. } = &mut **listing;
          carry.extend(buf.drain().filter(|e| e.name != "." && e.name != ".."));
          if let Outcome::Closed(_) = outcome {
            listing.state = ListingState::Ending;
          }
          matches!(outcome, Outcome::Cancelled(_)).then_some(CANCELLED)
        }
        (ListStep::Status, Outcome::Returned) => {
          let stream = listing.stream.take();
          let result = listing.status.result();
          if let Some(stream) = stream
            && self.steps.close_dir_reader(stream).is_err()
          {
            unreachable!("a listing's stream is open until it is closed here")
          }
          match result {
            Some(Ok(())) => {
              listing.state = ListingState::Ended;
              None
            }
            Some(Err(error)) => {
              // The listing failed. The next one starts over.
              file.listing = None;
              Some(fail(errno(&error)))
            }
            None => unreachable!("a returned status has a result"),
          }
        }
        (ListStep::Status, Outcome::Cancelled(_)) => Some(CANCELLED),
        (ListStep::Status, other) => {
          unreachable!("a listing status ended as {other:?}")
        }
      }
    });
    match failed {
      Some(result) => Some(result),
      None => self.list(id, pending),
    }
  }

  /// Gives an accepted connection a resource id and reports its peer.
  fn accepted(&mut self, op: &Op, slot: &mut Accepted) -> isize {
    let Op::Accept { addr, .. } = op else {
      unreachable!("an accept slot belongs to an accept operation")
    };
    let Some(socket) = slot.socket() else {
      unreachable!("an accept that transferred has a socket")
    };
    let peer = match socket.get_remote_address() {
      Ok(peer) => peer,
      // The peer left before it was accepted.
      Err(_) => return fail(libc::ECONNABORTED),
    };
    // SAFETY: the driver keeps `addr` valid and unaliased until this
    // operation is reported.
    unsafe { addr.as_ptr().write(socket_addr_into_buf(from_wasi(peer))) };
    let entry = Entry::Tcp(Tcp::new(socket, self.id, true));
    with_table(|table| table.insert(entry))
  }

  /// Every buffer is done. A read is finished; a file write closes its
  /// stream and waits for the status.
  fn end_of_data(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      unreachable!("only a transfer has data")
    };
    if transfer.owned && transfer.writing {
      return self.stream_ended(id, pending);
    }
    let total = transfer.total;
    self.release(pending);
    Some(total as isize)
  }

  /// The stream is finished, by its end or by this side closing it. A file
  /// or socket then reports whether that was an error.
  fn stream_ended(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      unreachable!("only a transfer has a stream")
    };
    self.close_stream(transfer);
    if transfer.socket && transfer.status.is_none() {
      let (raw, writing) = (transfer.raw, transfer.writing);
      // The first operation to see the end takes the status. Later ones
      // find none and report a plain end.
      transfer.status = with_table(|table| {
        let tcp = table.tcp(raw).ok()?;
        if writing { tcp.output_status.take() } else { tcp.input_status.take() }
      })
      .map(Status::Socket);
    }
    match &mut transfer.status {
      Some(status) => {
        transfer.phase = Phase::Status;
        // SAFETY: `pending` is boxed and stays in `ops` until the step's
        // end is handled.
        unsafe { status.read(&mut self.steps, id) };
        None
      }
      None => {
        // An end with nothing more to learn: the end of input, or an
        // output nobody reads.
        let (total, writing) = (transfer.total, transfer.writing);
        self.release(pending);
        Some(if writing && total == 0 {
          fail(libc::EPIPE)
        } else {
          total as isize
        })
      }
    }
  }

  /// The stream ended without an error. Runs the sync a write asked for,
  /// or finishes.
  fn after_status(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      unreachable!("only a transfer has a status")
    };
    // SAFETY: `pending` is boxed and stays in `ops` until the step's end is
    // handled.
    unsafe {
      match (&mut transfer.sync, &mut transfer.sync_data) {
        (Some(sync), _) => self.steps.call(sync, id),
        (None, Some(sync)) => self.steps.call(sync, id),
        (None, None) => return self.after_sync(id, pending),
      }
    }
    transfer.phase = Phase::Sync;
    None
  }

  /// The data is written and synced if that was asked. An append at the
  /// cursor reads the file's new size; anything else is finished.
  fn after_sync(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      unreachable!("only a transfer syncs")
    };
    match &mut transfer.position {
      Some(stat) => {
        transfer.phase = Phase::Position;
        // SAFETY: `pending` is boxed and stays in `ops` until the step's
        // end is handled.
        unsafe { self.steps.call(stat, id) };
        None
      }
      None => {
        let total = transfer.total;
        self.release(pending);
        Some(total as isize)
      }
    }
  }

  /// Closes a stream that belongs to one operation.
  fn close_stream(&mut self, transfer: &mut Transfer) {
    if !std::mem::take(&mut transfer.owned) {
      return;
    }
    let closed = match transfer.stream {
      Stream::Read(stream) => self.steps.close_reader(stream),
      Stream::Write(stream) => self.steps.close_writer(stream),
    };
    if closed.is_err() {
      unreachable!("an owned stream is open until it is closed here")
    }
  }

  /// Ends a transfer: closes its stream and moves the file's cursor.
  fn release(&mut self, pending: &mut Pending) {
    let Stage::Transfer(transfer) = &mut pending.stage else {
      return;
    };
    self.close_stream(transfer);
    if transfer.moves_cursor {
      let (raw, total) = (transfer.raw, transfer.total as u64);
      with_table(|table| {
        if let Ok(file) = table.file(raw) {
          file.cursor += total;
        }
      });
    }
  }

  /// Handles every step that has ended, without blocking.
  fn pump(&mut self) {
    // Bounded by the host: each pass handles one step that ended, and an
    // operation has finitely many steps.
    while let Some(done) = self.steps.poll() {
      self.on_step(done);
    }
  }
}

impl Wasi {
  /// Stops everything the host holds, for a backend that is going away.
  /// Nothing is reported: nobody is left to report to.
  fn stop(&mut self) {
    // Operations waiting for a lane never started. Dropping them first
    // keeps a finishing operation from starting one.
    for lane in self.lanes.values_mut() {
      while let Some(id) = lane.waiting.pop_front() {
        self.ops.remove(&id);
      }
    }
    // A cancel only finds a step that is still in flight. If the step had
    // already ended, the pump moves its operation on to the next step,
    // which the host then holds. So cancel and pump until no operation is
    // left: each pass ends a step, and an operation has finitely many.
    while !self.ops.is_empty() {
      let mut ids = Vec::new_in(self.alloc.clone());
      ids.extend(self.ops.keys().copied());
      for id in ids {
        self.steps.cancel(id);
      }
      self.pump();
      if self.steps.outstanding() == 0 {
        // Nothing can complete any more, so nothing is held by the host.
        break;
      }
    }
    self.ops.clear();
    self.ready.clear();
    self.close_deferred();
  }
}

impl Default for Wasi {
  fn default() -> Self {
    Self::new()
  }
}

impl Drop for Wasi {
  fn drop(&mut self) {
    // Stop the host before any operation's memory is freed. The driver
    // has cancelled and waited for everything before it drops a backend,
    // and `steps` is declared before `ops` so its set would be dropped, and
    // cancel everything, first anyway; this does not rely on either.
    self.stop();
    LIVE.with(|live| live.borrow_mut().retain(|id| *id != self.id));
    // This backend's set closes its streams as it drops, so what was
    // waiting on it can go.
    ORPHANS.with(|orphans| {
      orphans.borrow_mut().retain(|orphan| orphan.owner() != self.id);
    });
  }
}

/// The path as the UTF-8 string WASI requires.
fn text(path: &'static CString) -> Result<&'static str, isize> {
  path.to_str().map_err(|_| fail(libc::EILSEQ))
}

/// Builds a call on the open file `raw`.
fn descriptor<C>(
  raw: RawResource,
  build: impl FnOnce(&'static Descriptor) -> C,
) -> Result<C, isize> {
  with_table(|table| {
    let file = table.file(raw).map_err(fail)?;
    // SAFETY: the `Resource` in the pending operation keeps the file open
    // until the call is dropped.
    Ok(build(unsafe { held(&file.descriptor) }))
  })
}

/// Builds a call on `path` resolved against `dir`.
fn locate<C>(
  dir: RawResource,
  path: &'static CString,
  build: impl FnOnce(&'static Descriptor, &'static str) -> C,
) -> Result<C, isize> {
  let path = text(path)?;
  with_table(|table| {
    let (descriptor, path) = table.locate(dir, path).map_err(fail)?;
    // SAFETY: an open file is kept open by the `Resource` in the pending
    // operation; a preopened directory is never closed.
    Ok(build(unsafe { held(descriptor) }, path))
  })
}

/// Builds a call on two paths, each resolved against its own directory.
fn locate2<C>(
  (old_dir, old_path): (RawResource, &'static CString),
  (new_dir, new_path): (RawResource, &'static CString),
  build: impl FnOnce(
    &'static Descriptor,
    &'static str,
    &'static Descriptor,
    &'static str,
  ) -> C,
) -> Result<C, isize> {
  let (old_path, new_path) = (text(old_path)?, text(new_path)?);
  with_table(|table| {
    let (old, old_path) = table.locate(old_dir, old_path).map_err(fail)?;
    // SAFETY: as in `locate`.
    let old = unsafe { held(old) };
    let (new, new_path) = table.locate(new_dir, new_path).map_err(fail)?;
    // SAFETY: as in `locate`.
    Ok(build(old, old_path, unsafe { held(new) }, new_path))
  })
}

/// Translates portable timestamp updates to WASI's `new-timestamp`.
fn new_timestamp(update: FileTimeUpdate) -> Result<fs::NewTimestamp, isize> {
  if !is_valid_file_time(update) {
    return Err(fail(libc::EINVAL));
  }
  Ok(match update {
    FileTimeUpdate::Omit => fs::NewTimestamp::NoChange,
    FileTimeUpdate::Now => fs::NewTimestamp::Now,
    FileTimeUpdate::At(time) => fs::NewTimestamp::Timestamp(fs::Instant {
      seconds: time.secs,
      nanoseconds: time.nanos,
    }),
  })
}

/// Builds the call for `Op::SetTimes`. Split from [`file_call`] to keep it
/// short.
fn set_times_call(
  target: &'static SetTimesTarget,
  accessed: FileTimeUpdate,
  modified: FileTimeUpdate,
) -> Result<Call, isize> {
  let accessed = new_timestamp(accessed)?;
  let modified = new_timestamp(modified)?;
  match target {
    SetTimesTarget::Fd { fd } => {
      descriptor(fd.as_raw_fd(), |d| fs::SetTimes::new(d, accessed, modified))
        .map(Call::SetTimes)
    }
    SetTimesTarget::Path { dir_fd, path, follow_symlinks } => {
      let flags = if *follow_symlinks {
        PathFlags::SYMLINK_FOLLOW
      } else {
        PathFlags::empty()
      };
      locate(dir_fd.as_raw_fd(), path, |dir, path| {
        fs::SetTimesAt::new(dir, flags, path, accessed, modified)
      })
      .map(Call::SetTimesAt)
    }
  }
}

/// Builds the call for a filesystem operation, which finishes when the call
/// returns. Split from [`Wasi::begin`] because these all take the same
/// path: resolve, build, call.
fn file_call(op: &'static Op) -> Result<Call, isize> {
  match op {
    Op::OpenAt { dir_fd, path, flags, mode: _ } => {
      open_call(dir_fd.as_raw_fd(), path, *flags)
    }
    Op::Stat { target: StatTarget::Fd { fd }, .. } => {
      descriptor(fd.as_raw_fd(), fs::Stat::new).map(Call::Stat)
    }
    Op::Stat {
      target: StatTarget::Path { dir_fd, path, follow_symlinks },
      ..
    } => {
      let flags = if *follow_symlinks {
        PathFlags::SYMLINK_FOLLOW
      } else {
        PathFlags::empty()
      };
      locate(dir_fd.as_raw_fd(), path, |dir, path| {
        fs::StatAt::new(dir, flags, path)
      })
      .map(Call::StatAt)
    }
    Op::MkdirAt { dir_fd, path, mode: _ } => {
      locate(dir_fd.as_raw_fd(), path, fs::CreateDirectoryAt::new)
        .map(Call::Mkdir)
    }
    Op::UnlinkAt { dir_fd, path, kind: UnlinkKind::File } => {
      locate(dir_fd.as_raw_fd(), path, fs::UnlinkFileAt::new).map(Call::Unlink)
    }
    Op::UnlinkAt { dir_fd, path, kind: UnlinkKind::Directory } => {
      locate(dir_fd.as_raw_fd(), path, fs::RemoveDirectoryAt::new)
        .map(Call::Rmdir)
    }
    Op::ReadlinkAt { dir_fd, path, .. } => {
      locate(dir_fd.as_raw_fd(), path, fs::ReadlinkAt::new).map(Call::Readlink)
    }
    Op::RenameAt { old_dir_fd, old_path, new_dir_fd, new_path } => locate2(
      (old_dir_fd.as_raw_fd(), old_path),
      (new_dir_fd.as_raw_fd(), new_path),
      fs::RenameAt::new,
    )
    .map(Call::Rename),
    Op::LinkAt { kind, source_dir_fd, source_path, new_dir_fd, new_path } => {
      link_call(
        *kind,
        (source_dir_fd.as_raw_fd(), source_path),
        (new_dir_fd.as_raw_fd(), new_path),
      )
    }
    Op::Fsync { fd, data_only: false } => {
      descriptor(os_raw_fd(fd), fs::Sync::new).map(Call::Sync)
    }
    Op::Fsync { fd, data_only: true } => {
      descriptor(os_raw_fd(fd), fs::SyncData::new).map(Call::SyncData)
    }
    Op::Ftruncate { fd, len } => {
      if !is_valid_file_offset(Some(*len)) {
        return Err(fail(libc::EINVAL));
      }
      descriptor(os_raw_fd(fd), |d| fs::SetSize::new(d, *len))
        .map(Call::SetSize)
    }
    Op::SetTimes { target, accessed, modified } => {
      set_times_call(target, *accessed, *modified)
    }
    // WASI has no processes to spawn.
    _ => Err(fail(libc::ENOTSUP)),
  }
}

/// Builds the call that opens `path` below `dir`. Split from
/// [`file_call`] because it alone translates flags.
fn open_call(
  dir: RawResource,
  path: &'static CString,
  flags: OpenFlags,
) -> Result<Call, isize> {
  let (open_flags, descriptor_flags) = open_flags(flags)?;
  let follow = if flags.contains(OpenFlags::NOFOLLOW) {
    PathFlags::empty()
  } else {
    PathFlags::SYMLINK_FOLLOW
  };
  let call = locate(dir, path, |dir, path| {
    fs::OpenAt::new(dir, follow, path, open_flags, descriptor_flags)
  })?;
  Ok(Call::Open { call, append: flags.contains(OpenFlags::APPEND) })
}

/// Builds the call that links `new` to `source`: a hard link resolves both
/// paths, a symbolic link stores the source path as its text. Split from
/// [`file_call`] because the two kinds build different calls.
fn link_call(
  kind: LinkKind,
  (source_dir, source_path): (RawResource, &'static CString),
  (new_dir, new_path): (RawResource, &'static CString),
) -> Result<Call, isize> {
  match kind {
    LinkKind::Hard => locate2(
      (source_dir, source_path),
      (new_dir, new_path),
      |old_dir, old_path, new_dir, new_path| {
        fs::LinkAt::new(
          old_dir,
          PathFlags::empty(),
          old_path,
          new_dir,
          new_path,
        )
      },
    )
    .map(Call::Link),
    LinkKind::Soft => {
      let target = text(source_path)?;
      locate(new_dir, new_path, |dir, path| {
        fs::SymlinkAt::new(dir, target, path)
      })
      .map(Call::Symlink)
    }
  }
}

/// Builds the call that receives one datagram on the UDP socket `raw`.
fn receive_from_call(raw: RawResource) -> Result<Call, isize> {
  with_table(|table| {
    let socket = table.udp(raw).map_err(fail)?;
    // SAFETY: the `Resource` in the pending operation keeps the socket open
    // until the call is dropped.
    Ok(Call::ReceiveFrom(sockets::ReceiveFrom::new(unsafe { held(socket) })))
  })
}

/// Builds the call that sends a `Send`'s buffers as one datagram on the
/// UDP socket `raw`.
fn send_to_call(
  op: &'static Op,
  raw: RawResource,
  alloc: AllocHandle,
) -> Result<Call, isize> {
  let Op::Send { msg, .. } = op else {
    unreachable!("a send call belongs to a send operation")
  };
  let (data, joined) = send_to_datagram(op, msg.buf_count.get(), alloc);
  let remote = msg.to.map(to_wasi);
  let call = with_table(|table| {
    let socket = table.udp(raw).map_err(fail)?;
    // SAFETY: as for `ReceiveFrom`.
    let socket = unsafe { held(socket) };
    Ok::<_, isize>(sockets::SendTo::new(socket, data, remote))
  })?;
  Ok(Call::SendTo { call, len: data.len(), _joined: joined })
}

/// The datagram a send with `count` buffers carries. A datagram is one
/// buffer, so several are joined into the returned `Vec`, which the slice
/// then points into and which has to be kept with the call.
fn send_to_datagram(
  op: &'static Op,
  count: usize,
  alloc: AllocHandle,
) -> (&'static [u8], Vec<u8, AllocHandle>) {
  if count == 1 {
    let Some((ptr, len)) = buffer(op, 0) else {
      unreachable!("a send has at least one buffer")
    };
    // SAFETY: the driver keeps the buffer valid and unchanged until this
    // operation is reported, which is after the call is dropped.
    return (
      unsafe { std::slice::from_raw_parts(ptr, len) },
      Vec::new_in(alloc),
    );
  }
  let mut joined = Vec::new_in(alloc);
  for index in 0..count {
    let Some((ptr, len)) = buffer(op, index) else {
      unreachable!("a send has a buffer below its count")
    };
    // SAFETY: as above, for the duration of this copy.
    joined.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, len) });
  }
  // SAFETY: `joined` is stored next to the call and not changed. Moving a
  // `Vec` does not move its bytes.
  (unsafe { held(joined.as_slice()) }, joined)
}

/// Writes the working directory a `GetCwd` asks for. WASI has only the
/// initial one, and `/` stands in when the host has none.
fn write_cwd(out: NonNull<OsString>) {
  let cwd = wasip3::cli::environment::get_initial_cwd()
    .unwrap_or_else(|| String::from("/"));
  // SAFETY: the driver keeps `out` valid and unaliased until this operation
  // is reported.
  unsafe { *out.as_ptr() = OsString::from(cwd) };
}

/// Binds the TCP or UDP socket `raw` to `local`.
fn bind(raw: RawResource, local: IpSocketAddress) -> isize {
  with_table(|table| {
    let bound = match table.entry(raw) {
      Ok(Entry::Tcp(tcp)) => tcp.socket.bind(local),
      Ok(Entry::Udp(udp)) => udp.bind(local),
      Ok(Entry::File(_)) => return fail(libc::ENOTSOCK),
      Err(errno) => return fail(errno),
    };
    match bound {
      Ok(()) => 0,
      Err(error) => fail(socket_errno(&error)),
    }
  })
}

/// Connects the UDP socket `raw` to `remote`, which only sets its default
/// peer, so it finishes at once.
fn connect_udp(raw: RawResource, remote: IpSocketAddress) -> isize {
  with_table(|table| match table.udp(raw).map(|udp| udp.connect(remote)) {
    Ok(Ok(())) => 0,
    Ok(Err(error)) => fail(socket_errno(&error)),
    Err(errno) => fail(errno),
  })
}

/// Builds the call that connects the TCP socket `raw` to `remote`.
fn connect_call(
  raw: RawResource,
  remote: IpSocketAddress,
) -> Result<Call, isize> {
  let call = with_table(|table| {
    let tcp = table.tcp(raw).map_err(fail)?;
    // SAFETY: the `Resource` in the pending operation keeps the socket open
    // until the call is dropped.
    let socket = unsafe { held(&tcp.socket) };
    Ok::<_, isize>(sockets::Connect::new(socket, remote))
  })?;
  Ok(Call::Connect { call, raw })
}

/// Translates portable open flags to WASI's two flag sets.
fn open_flags(
  flags: OpenFlags,
) -> Result<(fs::OpenFlags, DescriptorFlags), isize> {
  let mut open = fs::OpenFlags::empty();
  let mut descriptor = DescriptorFlags::empty();
  if flags.reads() {
    descriptor |= DescriptorFlags::READ;
  }
  if flags.writes() {
    descriptor |= DescriptorFlags::WRITE;
  }
  if flags.contains(OpenFlags::DIRECTORY) {
    // A directory is opened to be the anchor of later path operations,
    // which need permission to change its entries.
    open |= fs::OpenFlags::DIRECTORY;
    descriptor = DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY;
  }
  if descriptor.is_empty() {
    return Err(fail(libc::EINVAL));
  }
  if flags.contains(OpenFlags::CREATE) {
    open |= fs::OpenFlags::CREATE;
  }
  if flags.contains(OpenFlags::TRUNCATE) {
    open |= fs::OpenFlags::TRUNCATE;
  }
  if flags.contains(OpenFlags::EXCLUSIVE) {
    open |= fs::OpenFlags::EXCLUSIVE;
  }
  Ok((open, descriptor))
}

impl IoBackend for Wasi {
  fn init(&mut self, cap: usize) -> io::Result<()> {
    self.init_in(cap, AllocHandle::global())
  }

  fn init_in(&mut self, cap: usize, alloc: AllocHandle) -> io::Result<()> {
    let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
    let ready = try_vec_with_capacity_in(cap, alloc.clone()).map_err(oom)?;
    self.ops.reserve(cap);
    self.steps.ended = AllocDeque::new_in(alloc.clone());
    self.ready = ready;
    self._standard_status = Vec::new_in(alloc.clone());
    self.alloc = alloc;
    Ok(())
  }

  fn resource_close(&self) -> ResourceClose {
    ResourceClose::with(close_resource)
  }

  fn start(
    &mut self,
    queued: Queued<'_>,
    _step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> crate::backend::Started {
    self.close_deferred();
    if queued.as_op().has_direct_fd() {
      return queued.refuse(fail(libc::ENOTSUP));
    }
    let (started, key, op) = queued.begin();
    // Kept until the host has finished every step.
    let op = std::mem::replace(op, Op::Nop);
    let pending = Box::new_in(
      Pending { op, key, lane: None, stage: Stage::Queued },
      self.alloc.clone(),
    );
    self.admit(key.as_u64(), pending);
    self.report(done);
    started
  }

  fn cancel(&mut self, key: OpKey, done: &mut Done<'_>) {
    let id = key.as_u64();
    let waiting = match self.ops.get(&id).map(|pending| &pending.stage) {
      Some(Stage::Queued) => true,
      Some(_) => false,
      None => return,
    };
    if waiting {
      for lane in self.lanes.values_mut() {
        lane.waiting.retain(|queued| *queued != id);
      }
      let Some(pending) = self.ops.remove(&id) else {
        unreachable!("the operation was just found in `ops`")
      };
      // The operation was waiting for its lane and never started, so the
      // host never saw its addresses.
      self.ready.push((pending.key, CANCELLED));
      self.close_deferred();
      self.report(done);
      return;
    }
    // The cancelled step's end is handled by the next `wait`. If no step
    // was in flight, the end of the operation's last one is already waiting
    // there. A cancel only finds a step that is still in flight, as in
    // `stop`, and a step that finished first comes back as its own result.
    // Handling that result starts the next step of a multi-step read or
    // write, which the host then holds. Handle it and cancel the step it
    // starts, until a cancel stops a step or the operation is finished.
    // An operation has finitely many steps.
    loop {
      let already_ended = self.steps.cancel(id);
      match (already_ended, self.steps.outcome(id)) {
        // Nothing is waiting, or this pass stopped a step that was in
        // flight. Stopping one does not start another.
        (_, None) | (false, Some(Outcome::Cancelled(_))) => break,
        // The step had already ended, or it finished as the cancel
        // reached it. Either result is what starts the next step.
        (_, Some(_)) => {
          let Some(ended) = self.steps.take_ended(id) else {
            unreachable!("a step that already ended is waiting to be handled")
          };
          self.on_step(ended);
          if !self.ops.contains_key(&id) {
            break;
          }
        }
      }
    }
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Done<'_>,
  ) -> io::Result<()> {
    self.close_deferred();
    self.pump();
    // A report the driver has not collected is as good as a result here.
    if done.waiting() > 0 {
      self.report(done);
      return Ok(());
    }
    if self.ready.is_empty() {
      match timeout {
        Some(Duration::ZERO) => {}
        None => {
          // Bounded by the host, as asked: it blocks until a step ends, and
          // stops when no step is outstanding.
          while self.ready.is_empty() {
            let Some(done) = self.steps.wait() else {
              break;
            };
            self.on_step(done);
          }
        }
        Some(limit) => {
          self.timer = WaitFor::new(limit);
          self.timer_pending = true;
          // SAFETY: `self.timer` is not touched until `timer_pending` is
          // cleared by the timer's end, which happens before this returns.
          unsafe { self.steps.call(&mut self.timer, TIMER) };
          // Bounded by the timer: its step ends by `limit` at the latest.
          while self.ready.is_empty() && self.timer_pending {
            let Some(done) = self.steps.wait() else {
              break;
            };
            self.on_step(done);
          }
          if self.timer_pending {
            self.steps.cancel(TIMER);
            self.pump();
          }
        }
      }
    }
    self.report(done);
    Ok(())
  }
}
