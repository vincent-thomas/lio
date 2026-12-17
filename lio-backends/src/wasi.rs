#[cfg(test)]
mod tests;

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::os::fd::RawFd;
use std::ptr;
use std::time::Duration;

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

use crate::alloc::AllocHandle;
use crate::backend::IoBackend;
use crate::backend::sys::{
  Caps, Completions, Cqe, DirEntryRef, FileStat, FileTime, FileTimeUpdate,
  FileType, Link, LinkKind, NetAddr, OpId, OpenFlags, PathOrFd, ReadDirBuf,
  ReadDirResult, RecvFlags, SendFlags, ShutdownHow, SockDomain, SockProto,
  SockType, Submission, SysOp, UnlinkKind, WriteFlags, is_supported_socket,
  is_valid_file_offset, is_valid_file_time,
};
use crate::errno::{decode_raw_result, from_os_code, monotonic_now};
use crate::error::{Error, Result};
#[cfg(test)]
use crate::handle::Handle;
use crate::handle::{OpTarget, RawCloseFn, RawHandle};
use crate::native::{from_raw_fd_val, os_raw_close, to_raw_fd};
use crate::time::Instant;

const TIMER: u64 = u64::MAX;
pub(crate) const FIRST_ID: RawFd = 1 << 16;
const LISTING_BATCH: usize = 64;
const CANCELLED: isize = -(libc::ECANCELED as isize);

#[inline]
fn fail(errno: i32) -> isize {
  -(errno as isize)
}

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

fn socket_errno(error: &sockets::ErrorCode) -> i32 {
  use sockets::ErrorCode as E;
  match error {
    E::AccessDenied => libc::EACCES,
    E::NotSupported => libc::ENOTSUP,
    E::InvalidArgument | E::InvalidState => libc::EINVAL,
    E::OutOfMemory => libc::ENOMEM,
    E::Timeout => libc::ETIMEDOUT,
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

fn net_to_wasi(addr: NetAddr) -> core::result::Result<IpSocketAddress, isize> {
  match addr.to_socket_addr() {
    Some(sock) => Ok(to_wasi(sock)),
    None => Err(fail(libc::EAFNOSUPPORT)),
  }
}

struct File {
  descriptor: Descriptor,
  cursor: u64,
  append: bool,
  listing: Option<Box<Listing>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListingState {
  Reading,
  Ending,
  Ended,
}

struct Listing {
  owner: u64,
  stream: Option<DirStream>,
  status: fs::StreamStatus,
  state: ListingState,
  buf: DirEntryBuf,
  carry: VecDeque<DirectoryEntry>,
}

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

struct Tcp {
  socket: TcpSocket,
  owner: u64,
  connected: bool,
  listener: Option<Listener>,
  input: Option<ReadStream>,
  input_status: Option<sockets::StreamStatus>,
  input_shut: bool,
  output: Option<WriteStream>,
  output_status: Option<sockets::StreamStatus>,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
  Standard,
  File,
  Tcp,
  Udp,
}

#[derive(Default)]
struct Table {
  entries: Vec<Option<Entry>>,
  free: Vec<usize>,
  preopens: Option<Vec<(Descriptor, String)>>,
}

thread_local! {
  static TABLE: RefCell<Table> = RefCell::new(Table::default());
  static DEFERRED: RefCell<Vec<RawFd>> = const { RefCell::new(Vec::new()) };
  static ORPHANS: RefCell<Vec<Orphan>> = const { RefCell::new(Vec::new()) };
  static LIVE: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
  static NEXT_BACKEND: Cell<u64> = const { Cell::new(0) };
}

fn with_table<R>(run: impl FnOnce(&mut Table) -> R) -> R {
  TABLE.with(|table| run(&mut table.borrow_mut()))
}

unsafe fn close_wasi_handle(raw: RawHandle) {
  let fd = to_raw_fd(raw);
  if fd < FIRST_ID {
    // SAFETY: caller owns `raw` and closes once.
    unsafe { os_raw_close().call(raw) };
    return;
  }
  let removed = TABLE.with(|table| match table.try_borrow_mut() {
    Ok(mut t) => Some(t.remove(fd)),
    Err(_) => None,
  });
  match removed {
    Some(entry) => dispose(entry),
    None => DEFERRED.with(|deferred| deferred.borrow_mut().push(fd)),
  }
}

pub(crate) const fn wasi_raw_close() -> RawCloseFn {
  // SAFETY: `close_wasi_handle` releases owned WASI table handles once.
  unsafe { RawCloseFn::new(close_wasi_handle) }
}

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
  fn index(raw: RawFd) -> Option<usize> {
    usize::try_from(raw.checked_sub(FIRST_ID)?).ok()
  }

  fn insert(&mut self, entry: Entry) -> isize {
    let index = match self.free.pop() {
      Some(idx) => {
        self.entries[idx] = Some(entry);
        idx
      }
      None => {
        self.entries.push(Some(entry));
        self.entries.len() - 1
      }
    };
    FIRST_ID as isize + index as isize
  }

  fn entry(&mut self, raw: RawFd) -> core::result::Result<&mut Entry, i32> {
    Self::index(raw)
      .and_then(|idx| self.entries.get_mut(idx))
      .and_then(Option::as_mut)
      .ok_or(libc::EBADF)
  }

  fn kind(&mut self, raw: RawFd) -> Option<Kind> {
    if (0..3).contains(&raw) {
      return Some(Kind::Standard);
    }
    Some(match self.entry(raw).ok()? {
      Entry::File(_) => Kind::File,
      Entry::Tcp(_) => Kind::Tcp,
      Entry::Udp(_) => Kind::Udp,
    })
  }

  fn file(&mut self, raw: RawFd) -> core::result::Result<&mut File, i32> {
    match self.entry(raw)? {
      Entry::File(file) => Ok(file),
      Entry::Tcp(_) | Entry::Udp(_) => Err(libc::EBADF),
    }
  }

  fn tcp(&mut self, raw: RawFd) -> core::result::Result<&mut Tcp, i32> {
    match self.entry(raw)? {
      Entry::Tcp(tcp) => Ok(tcp),
      Entry::Udp(_) => Err(libc::EOPNOTSUPP),
      Entry::File(_) => Err(libc::ENOTSOCK),
    }
  }

  fn udp(&mut self, raw: RawFd) -> core::result::Result<&mut UdpSocket, i32> {
    match self.entry(raw)? {
      Entry::Udp(udp) => Ok(udp),
      Entry::Tcp(_) => Err(libc::EOPNOTSUPP),
      Entry::File(_) => Err(libc::ENOTSOCK),
    }
  }

  fn remove(&mut self, raw: RawFd) -> Option<Entry> {
    let idx = Self::index(raw)?;
    let entry = self.entries.get_mut(idx)?.take()?;
    self.free.push(idx);
    Some(entry)
  }

  fn preopens(&mut self) -> &[(Descriptor, String)] {
    self
      .preopens
      .get_or_insert_with(wasip3::filesystem::preopens::get_directories)
  }

  fn locate<'p>(
    &mut self,
    dir: RawFd,
    path: &'p str,
  ) -> core::result::Result<(&Descriptor, &'p str), i32> {
    if !path.starts_with('/') && dir != libc::AT_FDCWD {
      return Ok((&self.file(dir)?.descriptor, path));
    }
    let preopens = self.preopens();
    if path.starts_with('/') {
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

fn exec_sock_name(raw: RawFd, peer: bool, out: *mut Option<NetAddr>) -> isize {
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
    Ok(address) => {
      // SAFETY: `out` points to the caller's pinned `Option<NetAddr>` until CQE.
      unsafe { out.write(Some(NetAddr::from(from_wasi(address)))) };
      0
    }
    Err(libc::EINVAL) if peer => fail(libc::ENOTCONN),
    Err(code) => fail(code),
  }
}

unsafe fn held<T: ?Sized>(value: &T) -> &'static T {
  // SAFETY: caller guarantees referent stays allocated and unmoved while borrowed.
  unsafe { &*ptr::from_ref(value) }
}

enum WasiTarget {
  Fd(RawFd),
  Path { dir: RawFd, path: CString, follow_symlinks: bool },
}

enum WasiOp {
  Nop,
  Read {
    fd: RawFd,
    bufs: Box<[(*mut u8, usize)]>,
    offset: Option<u64>,
  },
  Write {
    fd: RawFd,
    bufs: Box<[(*mut u8, usize)]>,
    offset: Option<u64>,
    flags: WriteFlags,
  },
  Recv {
    fd: RawFd,
    bufs: Box<[(*mut u8, usize)]>,
    from: Option<*mut Option<NetAddr>>,
    flags: RecvFlags,
  },
  Send {
    fd: RawFd,
    bufs: Box<[(*mut u8, usize)]>,
    to: Option<NetAddr>,
    flags: SendFlags,
  },
  Socket {
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  },
  Bind {
    fd: RawFd,
    addr: NetAddr,
  },
  Listen {
    fd: RawFd,
    backlog: i32,
  },
  Accept {
    fd: RawFd,
    peer: Option<*mut Option<NetAddr>>,
  },
  Connect {
    fd: RawFd,
    addr: NetAddr,
  },
  Shutdown {
    fd: RawFd,
    how: ShutdownHow,
  },
  OpenAt {
    dir: RawFd,
    path: CString,
    flags: OpenFlags,
  },
  Stat {
    target: WasiTarget,
    out: *mut FileStat,
  },
  ReadlinkAt {
    dir: RawFd,
    path: CString,
    ptr: *mut u8,
    len: usize,
  },
  ReadDir {
    fd: RawFd,
    buf: *mut ReadDirBuf,
  },
  GetCwd {
    ptr: *mut u8,
    len: usize,
  },
  MkdirAt {
    dir: RawFd,
    path: CString,
  },
  UnlinkAt {
    dir: RawFd,
    path: CString,
    kind: UnlinkKind,
  },
  RenameAt {
    old_dir: RawFd,
    old_path: CString,
    new_dir: RawFd,
    new_path: CString,
  },
  LinkAt {
    kind: LinkKind,
    source_dir: RawFd,
    source_path: CString,
    new_dir: RawFd,
    new_path: CString,
  },
  Fsync {
    fd: RawFd,
    data_only: bool,
  },
  Ftruncate {
    fd: RawFd,
    len: u64,
  },
  SetTimes {
    target: WasiTarget,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  },
  SockName {
    fd: RawFd,
    peer: bool,
    out: *mut Option<NetAddr>,
  },
  Unsupported,
}

impl WasiOp {
  fn creates_handle(&self) -> bool {
    matches!(
      self,
      Self::OpenAt { .. } | Self::Socket { .. } | Self::Accept { .. }
    )
  }
}

fn target_wasi_fd(target: OpTarget) -> core::result::Result<RawFd, ()> {
  match target {
    OpTarget::Os(raw) => Ok(to_raw_fd(raw)),
    OpTarget::Fixed(_) => Err(()),
  }
}

fn convert_target(
  target: PathOrFd<'_>,
) -> core::result::Result<WasiTarget, ()> {
  match target {
    PathOrFd::Fd(fd) => Ok(WasiTarget::Fd(target_wasi_fd(fd)?)),
    PathOrFd::Path { dir, path, follow_symlinks } => Ok(WasiTarget::Path {
      dir: to_raw_fd(dir),
      path: path.to_owned(),
      follow_symlinks,
    }),
  }
}

fn convert_op(op: &SysOp<'_>) -> WasiOp {
  match op {
    SysOp::Nop => WasiOp::Nop,
    SysOp::Read { fd, bufs, offset, flags } => {
      if !flags.is_empty() {
        return WasiOp::Unsupported;
      }
      let Ok(fd) = target_wasi_fd(*fd) else { return WasiOp::Unsupported };
      let pairs = bufs.iter().map(|b| (b.as_mut_ptr(), b.len())).collect();
      WasiOp::Read { fd, bufs: pairs, offset: *offset }
    }
    SysOp::Write { fd, bufs, offset, flags } => {
      let Ok(fd) = target_wasi_fd(*fd) else { return WasiOp::Unsupported };
      let pairs =
        bufs.iter().map(|b| (b.as_ptr().cast_mut(), b.len())).collect();
      WasiOp::Write { fd, bufs: pairs, offset: *offset, flags: *flags }
    }
    SysOp::Recv { fd, bufs, from, flags } => {
      let Ok(fd) = target_wasi_fd(*fd) else { return WasiOp::Unsupported };
      let pairs = bufs.iter().map(|b| (b.as_mut_ptr(), b.len())).collect();
      let from_ptr = from.as_ref().map(|r| r.as_mut_ptr());
      WasiOp::Recv { fd, bufs: pairs, from: from_ptr, flags: *flags }
    }
    SysOp::Send { fd, bufs, to, flags } => {
      let Ok(fd) = target_wasi_fd(*fd) else { return WasiOp::Unsupported };
      let pairs =
        bufs.iter().map(|b| (b.as_ptr().cast_mut(), b.len())).collect();
      WasiOp::Send { fd, bufs: pairs, to: to.copied(), flags: *flags }
    }
    other => convert_misc_op(other),
  }
}

fn convert_misc_op(op: &SysOp<'_>) -> WasiOp {
  match op {
    SysOp::Socket { domain, ty, proto } => {
      WasiOp::Socket { domain: *domain, ty: *ty, proto: *proto }
    }
    SysOp::Bind { fd, addr } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::Bind { fd, addr: **addr },
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::Listen { fd, backlog } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::Listen { fd, backlog: *backlog },
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::Accept { fd, peer } => match target_wasi_fd(*fd) {
      Ok(fd) => {
        WasiOp::Accept { fd, peer: peer.as_ref().map(|r| r.as_mut_ptr()) }
      }
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::Connect { fd, addr } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::Connect { fd, addr: **addr },
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::Shutdown { fd, how } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::Shutdown { fd, how: *how },
      Err(()) => WasiOp::Unsupported,
    },
    other => convert_fs_op(other),
  }
}

fn convert_fs_op(op: &SysOp<'_>) -> WasiOp {
  match op {
    SysOp::OpenAt { dir, path, flags, .. } => WasiOp::OpenAt {
      dir: to_raw_fd(*dir),
      path: (*path).to_owned(),
      flags: *flags,
    },
    SysOp::Stat { target, out } => match convert_target(*target) {
      Ok(t) => WasiOp::Stat { target: t, out: out.as_mut_ptr() },
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::ReadlinkAt { dir, path, buf } => WasiOp::ReadlinkAt {
      dir: to_raw_fd(*dir),
      path: (*path).to_owned(),
      ptr: buf.as_mut_ptr(),
      len: buf.len(),
    },
    SysOp::ReadDir { fd, buf } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::ReadDir { fd, buf: buf.as_mut_ptr() },
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::GetCwd { buf } => {
      WasiOp::GetCwd { ptr: buf.as_mut_ptr(), len: buf.len() }
    }
    SysOp::MkdirAt { dir, path, .. } => {
      WasiOp::MkdirAt { dir: to_raw_fd(*dir), path: (*path).to_owned() }
    }
    SysOp::UnlinkAt { dir, path, kind } => WasiOp::UnlinkAt {
      dir: to_raw_fd(*dir),
      path: (*path).to_owned(),
      kind: *kind,
    },
    other => convert_fs_op_more(other),
  }
}

fn convert_fs_op_more(op: &SysOp<'_>) -> WasiOp {
  match op {
    SysOp::RenameAt { old_dir, old_path, new_dir, new_path } => {
      WasiOp::RenameAt {
        old_dir: to_raw_fd(*old_dir),
        old_path: (*old_path).to_owned(),
        new_dir: to_raw_fd(*new_dir),
        new_path: (*new_path).to_owned(),
      }
    }
    SysOp::LinkAt { kind, source_dir, source_path, new_dir, new_path } => {
      WasiOp::LinkAt {
        kind: *kind,
        source_dir: to_raw_fd(*source_dir),
        source_path: (*source_path).to_owned(),
        new_dir: to_raw_fd(*new_dir),
        new_path: (*new_path).to_owned(),
      }
    }
    SysOp::Fsync { fd, data_only } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::Fsync { fd, data_only: *data_only },
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::Ftruncate { fd, len } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::Ftruncate { fd, len: *len },
      Err(()) => WasiOp::Unsupported,
    },
    SysOp::SetTimes { target, accessed, modified } => {
      match convert_target(*target) {
        Ok(t) => WasiOp::SetTimes {
          target: t,
          accessed: **accessed,
          modified: **modified,
        },
        Err(()) => WasiOp::Unsupported,
      }
    }
    SysOp::SockName { fd, peer, out } => match target_wasi_fd(*fd) {
      Ok(fd) => WasiOp::SockName { fd, peer: *peer, out: out.as_mut_ptr() },
      Err(()) => WasiOp::Unsupported,
    },
    _ => WasiOp::Unsupported,
  }
}

enum Call {
  Open { call: fs::OpenAt<'static>, append: bool },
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
  Connect { call: sockets::Connect<'static>, raw: RawFd },
  SendTo { call: sockets::SendTo<'static>, len: usize, _joined: Vec<u8> },
  ReceiveFrom(sockets::ReceiveFrom<'static>),
}

impl Call {
  unsafe fn start(&mut self, steps: &mut Steps, id: u64) {
    // SAFETY: caller keeps `self` boxed and unmoved until step completion.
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

  fn finish(&mut self, op: &WasiOp) -> isize {
    let unit = |res: Option<core::result::Result<(), ErrorCode>>| -> isize {
      match res {
        Some(Ok(())) => 0,
        Some(Err(err)) => fail(errno(&err)),
        None => unreachable!("returned call has result"),
      }
    };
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
        Some(Err(err)) => fail(errno(&err)),
        None => unreachable!(),
      },
      Call::Stat(call) => write_stat(op, call.result()),
      Call::StatAt(call) => write_stat(op, call.result()),
      Call::Readlink(call) => finish_readlink(op, call.result()),
      Call::Mkdir(c) => unit(c.result()),
      Call::Unlink(c) => unit(c.result()),
      Call::Rmdir(c) => unit(c.result()),
      Call::Rename(c) => unit(c.result()),
      Call::Link(c) => unit(c.result()),
      Call::Symlink(c) => unit(c.result()),
      Call::Sync(c) => unit(c.result()),
      Call::SyncData(c) => unit(c.result()),
      Call::SetSize(c) => unit(c.result()),
      Call::SetTimes(c) => unit(c.result()),
      Call::SetTimesAt(c) => unit(c.result()),
      other => other.finish_socket(op),
    }
  }

  fn finish_socket(&mut self, op: &WasiOp) -> isize {
    match self {
      Call::Connect { call, raw } => match call.result() {
        Some(Ok(())) => {
          with_table(|table| {
            if let Ok(tcp) = table.tcp(*raw) {
              tcp.connected = true;
            }
          });
          0
        }
        Some(Err(err)) => fail(socket_errno(&err)),
        None => unreachable!(),
      },
      Call::SendTo { call, len, .. } => match call.result() {
        Some(Ok(())) => *len as isize,
        Some(Err(err)) => fail(socket_errno(&err)),
        None => unreachable!(),
      },
      Call::ReceiveFrom(call) => match call.result() {
        Some(Ok((datagram, from))) => write_datagram(op, &datagram, from),
        Some(Err(err)) => fail(socket_errno(&err)),
        None => unreachable!(),
      },
      _ => unreachable!(),
    }
  }
}

fn finish_readlink(
  op: &WasiOp,
  res: Option<core::result::Result<String, ErrorCode>>,
) -> isize {
  match res {
    Some(Ok(target)) => {
      let WasiOp::ReadlinkAt { ptr, len, .. } = op else { unreachable!() };
      let n = target.len().min(*len);
      // SAFETY: `ptr` points to `len` writable operation-owned bytes.
      unsafe { ptr::copy_nonoverlapping(target.as_ptr(), *ptr, n) };
      n as isize
    }
    Some(Err(err)) => fail(errno(&err)),
    None => unreachable!(),
  }
}

fn write_stat(
  op: &WasiOp,
  result: Option<core::result::Result<DescriptorStat, ErrorCode>>,
) -> isize {
  let WasiOp::Stat { out, .. } = op else { unreachable!() };
  let stat = match result {
    Some(Ok(s)) => s,
    Some(Err(err)) => return fail(errno(&err)),
    None => unreachable!(),
  };
  let file_time = |inst: Option<fs::Instant>| {
    inst.and_then(|t| FileTime::new(t.seconds, t.nanoseconds))
  };
  let mut fs_stat = FileStat::zeroed();
  fs_stat.file_type = file_type(&stat.type_);
  fs_stat.size = stat.size;
  fs_stat.nlink = u32::try_from(stat.link_count).unwrap_or(u32::MAX);
  let fs_stat = fs_stat
    .with_accessed(file_time(stat.data_access_timestamp))
    .with_modified(file_time(stat.data_modification_timestamp))
    .with_changed(file_time(stat.status_change_timestamp));
  // SAFETY: `out` points to live operation-owned `FileStat` storage.
  unsafe { **out = fs_stat };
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

fn write_entries(
  raw_buf: &mut [u8],
  entries_out: &mut [DirEntryRef],
  carry: &mut VecDeque<DirectoryEntry>,
) -> (usize, usize) {
  let (mut written, mut raw_written) = (0, 0);
  while let Some(entry) = carry.front() {
    let name = entry.name.as_bytes();
    let (Ok(offset), Ok(len)) =
      (u32::try_from(raw_written), u16::try_from(name.len()))
    else {
      break;
    };
    if written == entries_out.len() || raw_written + name.len() > raw_buf.len()
    {
      break;
    }
    raw_buf[raw_written..raw_written + name.len()].copy_from_slice(name);
    entries_out[written] = DirEntryRef {
      name_offset: offset,
      name_len: len,
      file_type: match file_type(&entry.type_) {
        FileType::Unknown => None,
        known => Some(known),
      },
      ino: None,
    };
    raw_written += name.len();
    written += 1;
    carry.pop_front();
  }
  (written, raw_written)
}

fn write_datagram(
  op: &WasiOp,
  datagram: &[u8],
  from: IpSocketAddress,
) -> isize {
  let WasiOp::Recv { from: from_out, .. } = op else { unreachable!() };
  let mut copied = 0;
  let mut idx = 0;
  while copied < datagram.len()
    && let Some((ptr, len)) = buffer(op, idx)
  {
    let part = len.min(datagram.len() - copied);
    // SAFETY: `ptr` points to `len >= part` writable operation-owned bytes.
    unsafe {
      ptr::copy_nonoverlapping(datagram.as_ptr().add(copied), ptr, part);
    }
    copied += part;
    idx += 1;
  }
  if let Some(out) = *from_out {
    // SAFETY: `out` points to live operation-owned sender address storage.
    unsafe { *out = Some(NetAddr::from(from_wasi(from))) };
  }
  copied as isize
}

#[derive(Clone, Copy)]
enum Stream {
  Read(ReadStream),
  Write(WriteStream),
}

enum Status {
  File(fs::StreamStatus),
  Socket(sockets::StreamStatus),
}

impl Status {
  unsafe fn read(&mut self, steps: &mut Steps, id: u64) {
    // SAFETY: guaranteed by caller.
    unsafe {
      match self {
        Status::File(s) => steps.status(s, id),
        Status::Socket(s) => steps.status(s, id),
      }
    }
  }

  fn result(&mut self) -> Option<core::result::Result<(), i32>> {
    match self {
      Status::File(s) => s.result().map(|r| r.map_err(|e| errno(&e))),
      Status::Socket(s) => s.result().map(|r| r.map_err(|e| socket_errno(&e))),
    }
  }
}

enum Phase {
  Data,
  Status,
  Sync,
  Position,
}

struct Transfer {
  raw: RawFd,
  stream: Stream,
  writing: bool,
  owned: bool,
  socket: bool,
  status: Option<Status>,
  broken: bool,
  sync: Option<fs::Sync<'static>>,
  sync_data: Option<fs::SyncData<'static>>,
  position: Option<fs::Stat<'static>>,
  failed: Option<isize>,
  phase: Phase,
  index: usize,
  within: usize,
  total: usize,
  moves_cursor: bool,
}

impl Transfer {
  fn new(raw: RawFd, stream: Stream) -> Self {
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

fn buffer(op: &WasiOp, index: usize) -> Option<(*mut u8, usize)> {
  match op {
    WasiOp::Read { bufs, .. }
    | WasiOp::Write { bufs, .. }
    | WasiOp::Recv { bufs, .. }
    | WasiOp::Send { bufs, .. } => bufs.get(index).copied(),
    _ => None,
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Way {
  In,
  Out,
  Cursor,
}

type LaneKey = (RawFd, Way);

#[derive(Default)]
struct Lane {
  busy: bool,
  waiting: VecDeque<u64>,
}

struct Pending {
  op: WasiOp,
  id: OpId,
  lane: Option<LaneKey>,
  stage: Stage,
}

enum Stage {
  Queued,
  Call(Call),
  Transfer(Transfer),
  Accept(Accepted),
  ReadDir(ListStep),
}

#[derive(Clone, Copy)]
enum ListStep {
  Entries,
  Status,
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
  Transferred(usize),
  Closed(usize),
  Cancelled(usize),
  Returned,
}

impl Outcome {
  fn count(&self) -> usize {
    match *self {
      Outcome::Transferred(n) | Outcome::Closed(n) | Outcome::Cancelled(n) => n,
      Outcome::Returned => 0,
    }
  }
}

impl From<StreamResult> for Outcome {
  fn from(res: StreamResult) -> Self {
    match res {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Waiting {
  Call(Subtask),
  Status(ReadFuture),
  Read(ReadStream),
  Write(WriteStream),
  Accept(Listener),
  List(DirStream),
}

struct Steps {
  set: WaitableSet,
  owner: HashMap<Waiting, u64>,
  waiting: HashMap<u64, Waiting>,
  ended: VecDeque<(u64, Outcome)>,
}

impl Steps {
  fn new() -> Self {
    Self {
      set: WaitableSet::new(),
      owner: HashMap::new(),
      waiting: HashMap::new(),
      ended: VecDeque::new(),
    }
  }

  fn track(&mut self, id: u64, waiting: Waiting) {
    self.owner.insert(waiting, id);
    self.waiting.insert(id, waiting);
  }

  fn started(&mut self, id: u64, waiting: Waiting, started: Started) {
    match started {
      Started::Done(res) => self.ended.push_back((id, res.into())),
      Started::Blocked => self.track(id, waiting),
    }
  }

  unsafe fn call<C: lio_wasi::Call>(&mut self, call: &mut C, id: u64) {
    // SAFETY: guaranteed by caller.
    match unsafe { self.set.start(call) } {
      Some(subtask) => self.track(id, Waiting::Call(subtask)),
      None => self.ended.push_back((id, Outcome::Returned)),
    }
  }

  unsafe fn status<F: ReadableFuture>(&mut self, status: &mut F, id: u64) {
    // SAFETY: guaranteed by caller.
    match unsafe { self.set.read_future(status) } {
      Some(fut) => self.track(id, Waiting::Status(fut)),
      None => self.ended.push_back((id, Outcome::Returned)),
    }
  }

  unsafe fn read(
    &mut self,
    stream: ReadStream,
    buf: *mut u8,
    len: usize,
    id: u64,
  ) -> core::result::Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by caller.
    let started = unsafe { self.set.read(stream, buf, len) }?;
    self.started(id, Waiting::Read(stream), started);
    Ok(())
  }

  unsafe fn write(
    &mut self,
    stream: WriteStream,
    buf: *const u8,
    len: usize,
    id: u64,
  ) -> core::result::Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by caller.
    let started = unsafe { self.set.write(stream, buf, len) }?;
    self.started(id, Waiting::Write(stream), started);
    Ok(())
  }

  unsafe fn accept(
    &mut self,
    listener: Listener,
    slot: &mut Accepted,
    id: u64,
  ) -> core::result::Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by caller.
    let started = unsafe { self.set.accept(listener, slot) }?;
    self.started(id, Waiting::Accept(listener), started);
    Ok(())
  }

  unsafe fn read_dir(
    &mut self,
    stream: DirStream,
    buf: &mut DirEntryBuf,
    id: u64,
  ) -> core::result::Result<(), lio_wasi::Error> {
    // SAFETY: guaranteed by caller.
    let started = unsafe { self.set.read_dir(stream, buf) }?;
    self.started(id, Waiting::List(stream), started);
    Ok(())
  }

  fn cancel(&mut self, id: u64) -> bool {
    let Some(waiting) = self.waiting.remove(&id) else {
      return self.ended.iter().any(|(ended, _)| *ended == id);
    };
    self.owner.remove(&waiting);
    let outcome = match waiting {
      Waiting::Call(s) => self.set.cancel(s).map(Outcome::from),
      Waiting::Status(f) => self.set.cancel_future(f).map(Outcome::from),
      Waiting::Read(s) => self.set.cancel_read(s).map(Outcome::from),
      Waiting::Write(s) => self.set.cancel_write(s).map(Outcome::from),
      Waiting::Accept(l) => self.set.cancel_accept(l).map(Outcome::from),
      Waiting::List(s) => self.set.cancel_read_dir(s).map(Outcome::from),
    };
    if let Some(out) = outcome {
      self.ended.push_back((id, out));
    }
    false
  }

  fn outcome(&self, id: u64) -> Option<Outcome> {
    self.ended.iter().find(|(ended, _)| *ended == id).map(|(_, out)| *out)
  }

  fn take_ended(&mut self, id: u64) -> Option<(u64, Outcome)> {
    let at = self.ended.iter().position(|(ended, _)| *ended == id)?;
    self.ended.remove(at)
  }

  fn closed(&mut self, waiting: Waiting, cancelled: Option<StreamResult>) {
    let Some(res) = cancelled else { return };
    if let Some(id) = self.owner.remove(&waiting) {
      self.waiting.remove(&id);
      self.ended.push_back((id, res.into()));
    }
  }

  fn close_reader(
    &mut self,
    stream: ReadStream,
  ) -> core::result::Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_reader(stream)?;
    self.closed(Waiting::Read(stream), cancelled);
    Ok(())
  }

  fn close_writer(
    &mut self,
    stream: WriteStream,
  ) -> core::result::Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_writer(stream)?;
    self.closed(Waiting::Write(stream), cancelled);
    Ok(())
  }

  fn close_listener(
    &mut self,
    listener: Listener,
  ) -> core::result::Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_listener(listener)?;
    self.closed(Waiting::Accept(listener), cancelled);
    Ok(())
  }

  fn close_dir_reader(
    &mut self,
    stream: DirStream,
  ) -> core::result::Result<(), lio_wasi::Error> {
    let cancelled = self.set.close_dir_reader(stream)?;
    self.closed(Waiting::List(stream), cancelled);
    Ok(())
  }

  fn resolve(&mut self, event: Event) -> (u64, Outcome) {
    let (waiting, outcome) = match event {
      Event::Returned(s) => (Waiting::Call(s), Outcome::Returned),
      Event::FutureRead(f) => (Waiting::Status(f), Outcome::Returned),
      Event::Read(s, r) => (Waiting::Read(s), r.into()),
      Event::Write(s, r) => (Waiting::Write(s), r.into()),
      Event::Accept(l, r) => (Waiting::Accept(l), r.into()),
      Event::ReadDir(s, r) => (Waiting::List(s), r.into()),
    };
    let Some(id) = self.owner.remove(&waiting) else {
      unreachable!("untracked WASI event: {event:?}")
    };
    self.waiting.remove(&id);
    (id, outcome)
  }

  fn outstanding(&self) -> usize {
    self.set.in_flight() + self.ended.len()
  }

  fn wait(&mut self) -> Option<(u64, Outcome)> {
    if let Some(ended) = self.ended.pop_front() {
      return Some(ended);
    }
    self.set.wait().map(|ev| self.resolve(ev))
  }

  fn poll(&mut self) -> Option<(u64, Outcome)> {
    if let Some(ended) = self.ended.pop_front() {
      return Some(ended);
    }
    self.set.poll().map(|ev| self.resolve(ev))
  }
}

pub struct Wasi {
  id: u64,
  steps: Steps,
  ops: HashMap<u64, Box<Pending>>,
  ready: Vec<(OpId, isize, bool)>,
  lanes: HashMap<LaneKey, Lane>,
  standard: [Option<Stream>; 3],
  _standard_status: Vec<Box<dyn Any>>,
  timer: WaitFor,
  timer_pending: bool,
}

impl Wasi {
  pub fn new() -> Self {
    let id = NEXT_BACKEND.with(|next| next.replace(next.get() + 1));
    LIVE.with(|live| live.borrow_mut().push(id));
    Self {
      id,
      steps: Steps::new(),
      ops: HashMap::new(),
      ready: Vec::new(),
      lanes: HashMap::new(),
      standard: [None; 3],
      _standard_status: Vec::new(),
      timer: WaitFor::new(Duration::ZERO),
      timer_pending: false,
    }
  }

  fn close_deferred(&mut self) {
    for raw in DEFERRED.with(|deferred| deferred.take()) {
      dispose(with_table(|table| table.remove(raw)));
    }
    let mine: Vec<Orphan> = ORPHANS.with(|orphans| {
      let mut list = orphans.borrow_mut();
      let (mine, others) =
        list.drain(..).partition(|orphan| orphan.owner() == self.id);
      *list = others;
      mine
    });
    for orphan in mine {
      match orphan {
        Orphan::Tcp(tcp) => {
          if let Some(l) = tcp.listener {
            let _ = self.steps.close_listener(l);
          }
          if let Some(i) = tcp.input {
            let _ = self.steps.close_reader(i);
          }
          if let Some(o) = tcp.output {
            let _ = self.steps.close_writer(o);
          }
        }
        Orphan::Listing(listing) => {
          if let Some(s) = listing.stream {
            let _ = self.steps.close_dir_reader(s);
          }
        }
      }
    }
  }

  fn lane_of(op: &WasiOp) -> Option<LaneKey> {
    let (raw, way) = match op {
      WasiOp::ReadDir { fd, .. } => return Some((*fd, Way::In)),
      WasiOp::Read { fd, .. }
      | WasiOp::Recv { fd, .. }
      | WasiOp::Accept { fd, .. } => (*fd, Way::In),
      WasiOp::Write { fd, .. } | WasiOp::Send { fd, .. } => (*fd, Way::Out),
      _ => return None,
    };
    let at_cursor = matches!(
      op,
      WasiOp::Read { offset: None, .. } | WasiOp::Write { offset: None, .. }
    );
    match with_table(|table| table.kind(raw)) {
      Some(Kind::Standard | Kind::Tcp) => Some((raw, way)),
      Some(Kind::File) if at_cursor => Some((raw, Way::Cursor)),
      _ => None,
    }
  }

  fn admit(&mut self, id: u64, mut pending: Box<Pending>) {
    if let Some(key) = Self::lane_of(&pending.op) {
      let lane = self.lanes.entry(key).or_default();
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
      Err(res) => self.finish(pending, res),
    }
  }

  fn report(&mut self, done: &mut Completions<'_>) {
    for (id, raw_res, creates_handle) in self.ready.drain(..) {
      let result = if raw_res == CANCELLED {
        Err(from_os_code(libc::ECANCELED))
      } else if creates_handle && raw_res >= 0 {
        Ok(from_raw_fd_val(raw_res as RawFd).0 as usize)
      } else {
        decode_raw_result(raw_res)
      };
      done.push(Cqe::new(id, result));
    }
  }

  fn finish(&mut self, pending: Box<Pending>, result: isize) {
    let creates_handle = pending.op.creates_handle();
    let Pending { op, id, lane, stage } = *pending;
    self.ready.push((id, result, creates_handle));
    drop((op, stage));
    self.close_deferred();
    let Some(key) = lane else { return };
    let Some(lane_entry) = self.lanes.get_mut(&key) else { return };
    lane_entry.busy = false;
    let Some(next) = lane_entry.waiting.pop_front() else {
      self.lanes.remove(&key);
      return;
    };
    if let Some(waiting) = self.ops.remove(&next) {
      self.admit(next, waiting);
    }
  }

  fn begin(
    &mut self,
    id: u64,
    pending: &mut Pending,
  ) -> core::result::Result<(), isize> {
    // SAFETY: `pending` stays boxed in `ops` until every step built from `op` ends.
    let op: &'static WasiOp = unsafe { held(&pending.op) };
    let Some(call) = (match op {
      WasiOp::Nop => return Err(0),
      WasiOp::Unsupported => return Err(fail(libc::ENOTSUP)),
      WasiOp::Read { .. } | WasiOp::Write { .. } => {
        return self.begin_transfer(id, pending);
      }
      WasiOp::Recv { fd, flags, .. } => {
        if !flags.is_empty() {
          return Err(fail(libc::ENOTSUP));
        }
        if with_table(|t| t.kind(*fd)) != Some(Kind::Udp) {
          return self.begin_transfer(id, pending);
        }
        Some(receive_from_call(*fd)?)
      }
      WasiOp::Send { fd, flags, .. } => {
        if !flags.is_empty() {
          return Err(fail(libc::ENOTSUP));
        }
        if with_table(|t| t.kind(*fd)) != Some(Kind::Udp) {
          return self.begin_transfer(id, pending);
        }
        Some(send_to_call(op, *fd)?)
      }
      other => self.begin_misc(id, pending, other)?,
    }) else {
      return Ok(());
    };
    pending.stage = Stage::Call(call);
    let Stage::Call(call) = &mut pending.stage else { unreachable!() };
    // SAFETY: `pending` stays boxed in `ops` until step completion.
    unsafe { call.start(&mut self.steps, id) };
    Ok(())
  }

  fn begin_misc(
    &mut self,
    id: u64,
    pending: &mut Pending,
    op: &'static WasiOp,
  ) -> core::result::Result<Option<Call>, isize> {
    match op {
      WasiOp::Socket { domain, ty, proto } => {
        Err(self.socket(*domain, *ty, *proto))
      }
      WasiOp::Bind { fd, addr } => Err(bind(*fd, net_to_wasi(*addr)?)),
      WasiOp::Listen { fd, backlog } => Err(self.listen(*fd, *backlog)),
      WasiOp::Accept { fd, .. } => {
        self.begin_accept(id, pending, *fd)?;
        Ok(None)
      }
      WasiOp::Connect { fd, addr } => {
        let remote = net_to_wasi(*addr)?;
        if with_table(|t| t.kind(*fd)) == Some(Kind::Udp) {
          return Err(connect_udp(*fd, remote));
        }
        connect_call(*fd, remote).map(Some)
      }
      WasiOp::Shutdown { fd, how } => Err(self.shutdown(*fd, *how)),
      WasiOp::SockName { fd, peer, out } => {
        Err(exec_sock_name(*fd, *peer, *out))
      }
      WasiOp::GetCwd { ptr, len } => Err(write_cwd(*ptr, *len)),
      WasiOp::ReadDir { fd, .. } => {
        self.begin_read_dir(id, pending, *fd)?;
        Ok(None)
      }
      other => file_call(other).map(Some),
    }
  }

  fn begin_accept(
    &mut self,
    id: u64,
    pending: &mut Pending,
    raw: RawFd,
  ) -> core::result::Result<(), isize> {
    let listener = with_table(|table| {
      let tcp = table.tcp(raw).map_err(fail)?;
      if tcp.owner != self.id {
        return Err(fail(libc::EBADF));
      }
      tcp.listener.ok_or(fail(libc::EINVAL))
    })?;
    pending.stage = Stage::Accept(Accepted::new());
    let Stage::Accept(slot) = &mut pending.stage else { unreachable!() };
    // SAFETY: `pending` stays boxed in `ops` until step completion.
    let pushed = unsafe { self.steps.accept(listener, slot, id) };
    assert!(pushed.is_ok());
    Ok(())
  }

  fn begin_read_dir(
    &mut self,
    id: u64,
    pending: &mut Pending,
    raw: RawFd,
  ) -> core::result::Result<(), isize> {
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
      Some(res) => Err(res),
      None => Ok(()),
    }
  }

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
      _ => return fail(libc::EAFNOSUPPORT),
    };
    let entry = match ty {
      SockType::STREAM => TcpSocket::create(family)
        .map(|s| Entry::Tcp(Tcp::new(s, self.id, false))),
      SockType::DGRAM => UdpSocket::create(family).map(Entry::Udp),
      _ => return fail(libc::EINVAL),
    };
    match entry {
      Ok(e) => with_table(|t| t.insert(e)),
      Err(err) => fail(socket_errno(&err)),
    }
  }

  fn listen(&mut self, raw: RawFd, backlog: i32) -> isize {
    with_table(|table| {
      let tcp = match table.tcp(raw) {
        Ok(tcp) => tcp,
        Err(code) => return fail(code),
      };
      if tcp.owner != self.id {
        return fail(libc::EBADF);
      }
      let size = u64::try_from(backlog).unwrap_or(1).max(1);
      if tcp.listener.is_some() {
        return match tcp.socket.set_listen_backlog_size(size) {
          Ok(()) => 0,
          Err(err) => fail(socket_errno(&err)),
        };
      }
      let _ = tcp.socket.set_listen_backlog_size(size);
      match tcp.socket.listen() {
        Ok(conns) => {
          tcp.listener = Some(self.steps.set.add_listener(conns));
          0
        }
        Err(err) => fail(socket_errno(&err)),
      }
    })
  }

  fn shutdown(&mut self, raw: RawFd, how: ShutdownHow) -> isize {
    let (read, write) = match how {
      ShutdownHow::Read => (true, false),
      ShutdownHow::Write => (false, true),
      ShutdownHow::Both => (true, true),
    };
    with_table(|table| {
      let tcp = match table.tcp(raw) {
        Ok(tcp) => tcp,
        Err(code) => return fail(code),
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
          Some(out) => {
            let _ = self.steps.close_writer(out);
          }
          None => {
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
          Some(inp) => {
            let _ = self.steps.close_reader(inp);
          }
          None => {
            let (reader, status) = tcp.socket.receive();
            tcp.input_status = Some(sockets::StreamStatus::new(status));
            drop(reader);
          }
        }
      }
      0
    })
  }

  fn begin_transfer(
    &mut self,
    id: u64,
    pending: &mut Pending,
  ) -> core::result::Result<(), isize> {
    let (raw, offset, writing, flags, socket_op) = match &pending.op {
      WasiOp::Read { fd, offset, .. } => {
        (*fd, *offset, false, WriteFlags::empty(), false)
      }
      WasiOp::Write { fd, offset, flags, .. } => {
        (*fd, *offset, true, *flags, false)
      }
      WasiOp::Recv { fd, .. } => (*fd, None, false, WriteFlags::empty(), true),
      WasiOp::Send { fd, .. } => (*fd, None, true, WriteFlags::empty(), true),
      _ => unreachable!(),
    };
    if !is_valid_file_offset(offset) {
      return Err(fail(libc::EINVAL));
    }
    let mut transfer = match with_table(|t| t.kind(raw)) {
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
        let mut tr = Transfer::new(raw, self.tcp_stream(raw, writing)?);
        tr.socket = true;
        tr
      }
      Some(Kind::File) => self.file_transfer(raw, offset, writing, flags)?,
    };
    let more = self.push_data(id, &pending.op, &mut transfer);
    pending.stage = Stage::Transfer(transfer);
    if more {
      return Ok(());
    }
    match self.end_of_data(id, pending) {
      Some(res) => Err(res),
      None => Ok(()),
    }
  }

  fn file_transfer(
    &mut self,
    raw: RawFd,
    offset: Option<u64>,
    writing: bool,
    flags: WriteFlags,
  ) -> core::result::Result<Transfer, isize> {
    let append = flags.contains(WriteFlags::APPEND);
    let (stream, status, sync, sync_data, position) = with_table(|table| {
      let file = table.file(raw).map_err(fail)?;
      let at = offset.unwrap_or(file.cursor);
      // SAFETY: open file remains in `TABLE` until operation completes.
      let descriptor = unsafe { held(&file.descriptor) };
      let appends = writing && (append || (offset.is_none() && file.append));
      let (stream, status) = if writing {
        let (writer, reader) = wasip3::wit_stream::new::<u8>();
        let st = if appends {
          descriptor.append_via_stream(reader)
        } else {
          descriptor.write_via_stream(reader, at)
        };
        (Stream::Write(self.steps.set.add_writer(writer)), st)
      } else {
        let (reader, st) = descriptor.read_via_stream(at);
        (Stream::Read(self.steps.set.add_reader(reader)), st)
      };
      let sync =
        flags.contains(WriteFlags::SYNC).then(|| fs::Sync::new(descriptor));
      let sync_data = (flags.contains(WriteFlags::DSYNC) && sync.is_none())
        .then(|| fs::SyncData::new(descriptor));
      let position =
        (appends && offset.is_none()).then(|| fs::Stat::new(descriptor));
      Ok::<_, isize>((stream, status, sync, sync_data, position))
    })?;
    let mut tr = Transfer::new(raw, stream);
    tr.owned = true;
    tr.status = Some(Status::File(fs::StreamStatus::new(status)));
    tr.sync = sync;
    tr.sync_data = sync_data;
    tr.moves_cursor = offset.is_none() && position.is_none();
    tr.position = position;
    Ok(tr)
  }

  fn standard_stream(
    &mut self,
    raw: RawFd,
    writing: bool,
  ) -> core::result::Result<Stream, isize> {
    if writing == (raw == 0) {
      return Err(fail(libc::EBADF));
    }
    let Some(slot) =
      usize::try_from(raw).ok().and_then(|at| self.standard.get_mut(at))
    else {
      unreachable!()
    };
    if let Some(stream) = slot {
      return Ok(*stream);
    }
    let (stream, status): (Stream, Box<dyn Any>) = if raw == 0 {
      let (reader, st) = wasip3::cli::stdin::read_via_stream();
      (Stream::Read(self.steps.set.add_reader(reader)), Box::new(st))
    } else {
      let (writer, reader) = wasip3::wit_stream::new::<u8>();
      let st: Box<dyn Any> = if raw == 1 {
        Box::new(wasip3::cli::stdout::write_via_stream(reader))
      } else {
        Box::new(wasip3::cli::stderr::write_via_stream(reader))
      };
      (Stream::Write(self.steps.set.add_writer(writer)), st)
    };
    *slot = Some(stream);
    self._standard_status.push(status);
    Ok(stream)
  }

  fn tcp_stream(
    &mut self,
    raw: RawFd,
    writing: bool,
  ) -> core::result::Result<Stream, isize> {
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
          let (reader, st) = tcp.socket.receive();
          tcp.input_status = Some(sockets::StreamStatus::new(st));
          self.steps.set.add_reader(reader)
        });
        Ok(Stream::Read(input))
      }
    })
  }

  fn push_data(
    &mut self,
    id: u64,
    op: &WasiOp,
    transfer: &mut Transfer,
  ) -> bool {
    while let Some((ptr, len)) = buffer(op, transfer.index) {
      assert!(transfer.within <= len);
      if transfer.within == len {
        transfer.index += 1;
        transfer.within = 0;
        continue;
      }
      // SAFETY: `within < len` stays inside operation-owned buffer.
      let (sub_ptr, sub_len) =
        unsafe { (ptr.add(transfer.within), len - transfer.within) };
      // SAFETY: buffer stays valid until operation is reported.
      let pushed = unsafe {
        match transfer.stream {
          Stream::Read(s) => self.steps.read(s, sub_ptr, sub_len, id),
          Stream::Write(s) => self.steps.write(s, sub_ptr, sub_len, id),
        }
      };
      assert!(pushed.is_ok());
      return true;
    }
    false
  }

  fn on_step(&mut self, (id, outcome): (u64, Outcome)) {
    if id == TIMER {
      self.timer_pending = false;
      return;
    }
    let Some(mut pending) = self.ops.remove(&id) else {
      return;
    };
    match self.advance(id, &mut pending, outcome) {
      Some(res) => self.finish(pending, res),
      None => {
        self.ops.insert(id, pending);
      }
    }
  }

  fn advance(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Pending { op, stage, .. } = pending;
    match stage {
      Stage::Queued => unreachable!(),
      Stage::Call(call) => Some(match outcome {
        Outcome::Returned => call.finish(op),
        Outcome::Cancelled(_) => CANCELLED,
        _ => unreachable!(),
      }),
      Stage::Accept(slot) => Some(match outcome {
        Outcome::Transferred(_) => self.accepted(op, slot),
        Outcome::Closed(_) => fail(libc::EINVAL),
        Outcome::Cancelled(_) => CANCELLED,
        Outcome::Returned => unreachable!(),
      }),
      Stage::ReadDir(step) => {
        let s = *step;
        self.listed(id, pending, s, outcome)
      }
      Stage::Transfer(tr) => match tr.phase {
        Phase::Data => self.advance_data(id, pending, outcome),
        Phase::Status => self.advance_status(id, pending, outcome),
        Phase::Sync => self.advance_sync(id, pending, outcome),
        Phase::Position => self.advance_position(pending, outcome),
      },
    }
  }

  fn advance_data(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Pending { op, stage: Stage::Transfer(tr), .. } = pending else {
      unreachable!()
    };
    tr.total += outcome.count();
    tr.within += outcome.count();
    match outcome {
      Outcome::Transferred(_)
        if (tr.owned || tr.writing) && self.push_data(id, op, tr) =>
      {
        None
      }
      Outcome::Transferred(_) => self.end_of_data(id, pending),
      Outcome::Closed(_) => {
        tr.broken = tr.writing;
        self.stream_ended(id, pending)
      }
      Outcome::Cancelled(_) => {
        let total = tr.total;
        self.release(pending);
        Some(if total > 0 { total as isize } else { CANCELLED })
      }
      Outcome::Returned => unreachable!(),
    }
  }

  fn advance_status(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Stage::Transfer(tr) = &mut pending.stage else { unreachable!() };
    let status = match (&outcome, tr.status.as_mut()) {
      (Outcome::Returned, Some(s)) => s.result(),
      _ => None,
    };
    let (total, writing, broken) = (tr.total, tr.writing, tr.broken);
    match (outcome, status) {
      (Outcome::Returned, Some(Ok(()))) if broken => {
        self.release(pending);
        Some(if total > 0 { total as isize } else { fail(libc::EPIPE) })
      }
      (Outcome::Returned, Some(Ok(()))) => self.after_status(id, pending),
      (Outcome::Returned, Some(Err(code))) => {
        self.release(pending);
        Some(if !writing && total > 0 { total as isize } else { fail(code) })
      }
      (Outcome::Cancelled(_), _) => {
        self.release(pending);
        Some(if !writing && total > 0 { total as isize } else { CANCELLED })
      }
      _ => unreachable!(),
    }
  }

  fn advance_sync(
    &mut self,
    id: u64,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Stage::Transfer(tr) = &mut pending.stage else { unreachable!() };
    let res = match outcome {
      Outcome::Returned => {
        let synced = match (&mut tr.sync, &mut tr.sync_data) {
          (Some(s), _) => s.result(),
          (None, Some(s)) => s.result(),
          (None, None) => unreachable!(),
        };
        match synced {
          Some(Ok(())) => return self.after_sync(id, pending),
          Some(Err(err)) if tr.position.is_some() => {
            tr.failed = Some(fail(errno(&err)));
            return self.after_sync(id, pending);
          }
          Some(Err(err)) => fail(errno(&err)),
          None => unreachable!(),
        }
      }
      Outcome::Cancelled(_) => CANCELLED,
      _ => unreachable!(),
    };
    self.release(pending);
    Some(res)
  }

  fn advance_position(
    &mut self,
    pending: &mut Pending,
    outcome: Outcome,
  ) -> Option<isize> {
    let Stage::Transfer(tr) = &mut pending.stage else { unreachable!() };
    let size = match (outcome, tr.position.as_mut()) {
      (Outcome::Returned, Some(stat)) => match stat.result() {
        Some(Ok(st)) => Some(st.size),
        _ => None,
      },
      _ => None,
    };
    let raw = tr.raw;
    let res = tr.failed.unwrap_or(tr.total as isize);
    if let Some(sz) = size {
      with_table(|t| {
        if let Ok(file) = t.file(raw) {
          file.cursor = sz;
        }
      });
    }
    self.release(pending);
    Some(res)
  }

  fn list(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Pending { op, stage, .. } = pending;
    let WasiOp::ReadDir { fd, buf } = &*op else { unreachable!() };
    // SAFETY: `buf` points to live operation-owned `ReadDirBuf` storage.
    let buf_mut = unsafe { &mut **buf };
    with_table(|table| {
      let Ok(File { listing: Some(listing), .. }) = table.file(*fd) else {
        return Some(fail(libc::EBADF));
      };
      let (entries, raw_written) = write_entries(
        &mut buf_mut.raw,
        &mut buf_mut.entries,
        &mut listing.carry,
      );
      let ended = listing.state == ListingState::Ended;
      if entries > 0 || (ended && listing.carry.is_empty()) {
        buf_mut.result = ReadDirResult {
          entries,
          raw_written,
          eof: ended && listing.carry.is_empty(),
        };
        return Some(entries as isize);
      }
      if !listing.carry.is_empty() {
        return Some(fail(libc::ERANGE));
      }
      match (listing.state, listing.stream) {
        (ListingState::Reading, Some(stream)) => {
          *stage = Stage::ReadDir(ListStep::Entries);
          // SAFETY: `listing` is boxed in `TABLE` while directory stays open.
          let pushed =
            unsafe { self.steps.read_dir(stream, &mut listing.buf, id) };
          assert!(pushed.is_ok());
        }
        _ => {
          *stage = Stage::ReadDir(ListStep::Status);
          // SAFETY: `listing` is boxed in `TABLE` while directory stays open.
          unsafe { self.steps.status(&mut listing.status, id) };
        }
      }
      None
    })
  }

  fn listed(
    &mut self,
    id: u64,
    pending: &mut Pending,
    step: ListStep,
    outcome: Outcome,
  ) -> Option<isize> {
    let WasiOp::ReadDir { fd, .. } = &pending.op else { unreachable!() };
    let raw = *fd;
    let failed = with_table(|table| {
      let Ok(file) = table.file(raw) else { return Some(fail(libc::EBADF)) };
      let Some(listing) = file.listing.as_mut() else {
        return Some(fail(libc::EBADF));
      };
      match (step, outcome) {
        (ListStep::Entries, _) => {
          let Listing { buf, carry, .. } = &mut **listing;
          carry.extend(buf.drain().filter(|e| e.name != "." && e.name != ".."));
          if let Outcome::Closed(_) = outcome {
            listing.state = ListingState::Ending;
          }
          matches!(outcome, Outcome::Cancelled(_)).then_some(CANCELLED)
        }
        (ListStep::Status, Outcome::Returned) => {
          let stream = listing.stream.take();
          let res = listing.status.result();
          if let Some(s) = stream {
            let _ = self.steps.close_dir_reader(s);
          }
          match res {
            Some(Ok(())) => {
              listing.state = ListingState::Ended;
              None
            }
            Some(Err(err)) => {
              file.listing = None;
              Some(fail(errno(&err)))
            }
            None => unreachable!(),
          }
        }
        (ListStep::Status, Outcome::Cancelled(_)) => Some(CANCELLED),
        (ListStep::Status, _) => unreachable!(),
      }
    });
    match failed {
      Some(res) => Some(res),
      None => self.list(id, pending),
    }
  }

  fn accepted(&mut self, op: &WasiOp, slot: &mut Accepted) -> isize {
    let WasiOp::Accept { peer: peer_out, .. } = op else { unreachable!() };
    let Some(socket) = slot.socket() else { unreachable!() };
    let peer = match socket.get_remote_address() {
      Ok(p) => p,
      Err(_) => return fail(libc::ECONNABORTED),
    };
    if let Some(out) = *peer_out {
      // SAFETY: `out` points to live operation-owned peer storage.
      unsafe { *out = Some(NetAddr::from(from_wasi(peer))) };
    }
    let entry = Entry::Tcp(Tcp::new(socket, self.id, true));
    with_table(|t| t.insert(entry))
  }

  fn end_of_data(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(tr) = &mut pending.stage else { unreachable!() };
    if tr.owned && tr.writing {
      return self.stream_ended(id, pending);
    }
    let total = tr.total;
    self.release(pending);
    Some(total as isize)
  }

  fn stream_ended(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(tr) = &mut pending.stage else { unreachable!() };
    self.close_stream(tr);
    if tr.socket && tr.status.is_none() {
      let (raw, writing) = (tr.raw, tr.writing);
      tr.status = with_table(|t| {
        let tcp = t.tcp(raw).ok()?;
        if writing { tcp.output_status.take() } else { tcp.input_status.take() }
      })
      .map(Status::Socket);
    }
    match &mut tr.status {
      Some(status) => {
        tr.phase = Phase::Status;
        // SAFETY: `pending` stays boxed in `ops` until step completion.
        unsafe { status.read(&mut self.steps, id) };
        None
      }
      None => {
        let (total, writing) = (tr.total, tr.writing);
        self.release(pending);
        Some(if writing && total == 0 {
          fail(libc::EPIPE)
        } else {
          total as isize
        })
      }
    }
  }

  fn after_status(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(tr) = &mut pending.stage else { unreachable!() };
    // SAFETY: `pending` stays boxed in `ops` until step completion.
    unsafe {
      match (&mut tr.sync, &mut tr.sync_data) {
        (Some(s), _) => self.steps.call(s, id),
        (None, Some(s)) => self.steps.call(s, id),
        (None, None) => return self.after_sync(id, pending),
      }
    }
    tr.phase = Phase::Sync;
    None
  }

  fn after_sync(&mut self, id: u64, pending: &mut Pending) -> Option<isize> {
    let Stage::Transfer(tr) = &mut pending.stage else { unreachable!() };
    match &mut tr.position {
      Some(stat) => {
        tr.phase = Phase::Position;
        // SAFETY: `pending` stays boxed in `ops` until step completion.
        unsafe { self.steps.call(stat, id) };
        None
      }
      None => {
        let total = tr.total;
        self.release(pending);
        Some(total as isize)
      }
    }
  }

  fn close_stream(&mut self, transfer: &mut Transfer) {
    if !std::mem::take(&mut transfer.owned) {
      return;
    }
    let closed = match transfer.stream {
      Stream::Read(s) => self.steps.close_reader(s),
      Stream::Write(s) => self.steps.close_writer(s),
    };
    assert!(closed.is_ok());
  }

  fn release(&mut self, pending: &mut Pending) {
    let Stage::Transfer(tr) = &mut pending.stage else { return };
    self.close_stream(tr);
    if tr.moves_cursor {
      let (raw, total) = (tr.raw, tr.total as u64);
      with_table(|t| {
        if let Ok(file) = t.file(raw) {
          file.cursor += total;
        }
      });
    }
  }

  fn pump(&mut self) {
    while let Some(done) = self.steps.poll() {
      self.on_step(done);
    }
  }

  fn stop(&mut self) {
    for lane in self.lanes.values_mut() {
      for id in lane.waiting.drain(..) {
        self.ops.remove(&id);
      }
    }
    while !self.ops.is_empty() {
      let ids: Vec<u64> = self.ops.keys().copied().collect();
      for id in ids {
        self.steps.cancel(id);
      }
      self.pump();
      if self.steps.outstanding() == 0 {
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
    self.stop();
    LIVE.with(|live| live.borrow_mut().retain(|id| *id != self.id));
    ORPHANS.with(|orphans| {
      orphans.borrow_mut().retain(|orphan| orphan.owner() != self.id);
    });
  }
}

fn text(path: &'static CStr) -> core::result::Result<&'static str, isize> {
  path.to_str().map_err(|_| fail(libc::EILSEQ))
}

fn descriptor<C>(
  raw: RawFd,
  build: impl FnOnce(&'static Descriptor) -> C,
) -> core::result::Result<C, isize> {
  with_table(|table| {
    let file = table.file(raw).map_err(fail)?;
    // SAFETY: open file remains in `TABLE` until operation completes.
    Ok(build(unsafe { held(&file.descriptor) }))
  })
}

fn locate<C>(
  dir: RawFd,
  path: &'static CStr,
  build: impl FnOnce(&'static Descriptor, &'static str) -> C,
) -> core::result::Result<C, isize> {
  let path = text(path)?;
  with_table(|table| {
    let (desc, rel) = table.locate(dir, path).map_err(fail)?;
    // SAFETY: preopened or open directory stays valid until operation completes.
    Ok(build(unsafe { held(desc) }, rel))
  })
}

fn locate2<C>(
  (old_dir, old_path): (RawFd, &'static CStr),
  (new_dir, new_path): (RawFd, &'static CStr),
  build: impl FnOnce(
    &'static Descriptor,
    &'static str,
    &'static Descriptor,
    &'static str,
  ) -> C,
) -> core::result::Result<C, isize> {
  let (old_s, new_s) = (text(old_path)?, text(new_path)?);
  with_table(|table| {
    let (old_d, old_rel) = table.locate(old_dir, old_s).map_err(fail)?;
    // SAFETY: directory stays valid until operation completes.
    let old_d = unsafe { held(old_d) };
    let (new_d, new_rel) = table.locate(new_dir, new_s).map_err(fail)?;
    // SAFETY: directory stays valid until operation completes.
    Ok(build(old_d, old_rel, unsafe { held(new_d) }, new_rel))
  })
}

fn new_timestamp(
  update: FileTimeUpdate,
) -> core::result::Result<fs::NewTimestamp, isize> {
  if !is_valid_file_time(update) {
    return Err(fail(libc::EINVAL));
  }
  Ok(match update {
    FileTimeUpdate::Omit => fs::NewTimestamp::NoChange,
    FileTimeUpdate::Now => fs::NewTimestamp::Now,
    FileTimeUpdate::At(t) => fs::NewTimestamp::Timestamp(fs::Instant {
      seconds: t.secs,
      nanoseconds: t.nanos,
    }),
  })
}

fn set_times_call(
  target: &'static WasiTarget,
  accessed: FileTimeUpdate,
  modified: FileTimeUpdate,
) -> core::result::Result<Call, isize> {
  let acc = new_timestamp(accessed)?;
  let modif = new_timestamp(modified)?;
  match target {
    WasiTarget::Fd(fd) => {
      descriptor(*fd, |d| fs::SetTimes::new(d, acc, modif)).map(Call::SetTimes)
    }
    WasiTarget::Path { dir, path, follow_symlinks } => {
      let fl = if *follow_symlinks {
        PathFlags::SYMLINK_FOLLOW
      } else {
        PathFlags::empty()
      };
      locate(*dir, path, |d, p| fs::SetTimesAt::new(d, fl, p, acc, modif))
        .map(Call::SetTimesAt)
    }
  }
}

fn file_call(op: &'static WasiOp) -> core::result::Result<Call, isize> {
  match op {
    WasiOp::OpenAt { dir, path, flags } => open_call(*dir, path, *flags),
    WasiOp::Stat { target: WasiTarget::Fd(fd), .. } => {
      descriptor(*fd, fs::Stat::new).map(Call::Stat)
    }
    WasiOp::Stat {
      target: WasiTarget::Path { dir, path, follow_symlinks },
      ..
    } => {
      let fl = if *follow_symlinks {
        PathFlags::SYMLINK_FOLLOW
      } else {
        PathFlags::empty()
      };
      locate(*dir, path, |d, p| fs::StatAt::new(d, fl, p)).map(Call::StatAt)
    }
    WasiOp::MkdirAt { dir, path } => {
      locate(*dir, path, fs::CreateDirectoryAt::new).map(Call::Mkdir)
    }
    WasiOp::UnlinkAt { dir, path, kind: UnlinkKind::File } => {
      locate(*dir, path, fs::UnlinkFileAt::new).map(Call::Unlink)
    }
    WasiOp::UnlinkAt { dir, path, kind: UnlinkKind::Directory } => {
      locate(*dir, path, fs::RemoveDirectoryAt::new).map(Call::Rmdir)
    }
    WasiOp::ReadlinkAt { dir, path, .. } => {
      locate(*dir, path, fs::ReadlinkAt::new).map(Call::Readlink)
    }
    other => file_call_more(other),
  }
}

fn file_call_more(op: &'static WasiOp) -> core::result::Result<Call, isize> {
  match op {
    WasiOp::RenameAt { old_dir, old_path, new_dir, new_path } => {
      locate2((*old_dir, old_path), (*new_dir, new_path), fs::RenameAt::new)
        .map(Call::Rename)
    }
    WasiOp::LinkAt { kind, source_dir, source_path, new_dir, new_path } => {
      link_call(*kind, (*source_dir, source_path), (*new_dir, new_path))
    }
    WasiOp::Fsync { fd, data_only: false } => {
      descriptor(*fd, fs::Sync::new).map(Call::Sync)
    }
    WasiOp::Fsync { fd, data_only: true } => {
      descriptor(*fd, fs::SyncData::new).map(Call::SyncData)
    }
    WasiOp::Ftruncate { fd, len } => {
      if !is_valid_file_offset(Some(*len)) {
        return Err(fail(libc::EINVAL));
      }
      descriptor(*fd, |d| fs::SetSize::new(d, *len)).map(Call::SetSize)
    }
    WasiOp::SetTimes { target, accessed, modified } => {
      set_times_call(target, *accessed, *modified)
    }
    _ => Err(fail(libc::ENOTSUP)),
  }
}

fn open_call(
  dir: RawFd,
  path: &'static CStr,
  flags: OpenFlags,
) -> core::result::Result<Call, isize> {
  let (open_fl, desc_fl) = wasi_open_flags(flags)?;
  let follow = if flags.contains(OpenFlags::NOFOLLOW) {
    PathFlags::empty()
  } else {
    PathFlags::SYMLINK_FOLLOW
  };
  let call =
    locate(dir, path, |d, p| fs::OpenAt::new(d, follow, p, open_fl, desc_fl))?;
  Ok(Call::Open { call, append: flags.contains(OpenFlags::APPEND) })
}

fn link_call(
  kind: LinkKind,
  (source_dir, source_path): (RawFd, &'static CStr),
  (new_dir, new_path): (RawFd, &'static CStr),
) -> core::result::Result<Call, isize> {
  match kind {
    LinkKind::Hard => locate2(
      (source_dir, source_path),
      (new_dir, new_path),
      |od, op, nd, np| fs::LinkAt::new(od, PathFlags::empty(), op, nd, np),
    )
    .map(Call::Link),
    LinkKind::Soft => {
      let target = text(source_path)?;
      locate(new_dir, new_path, |d, p| fs::SymlinkAt::new(d, target, p))
        .map(Call::Symlink)
    }
  }
}

fn receive_from_call(raw: RawFd) -> core::result::Result<Call, isize> {
  with_table(|table| {
    let socket = table.udp(raw).map_err(fail)?;
    // SAFETY: open UDP socket stays in `TABLE` until operation completes.
    Ok(Call::ReceiveFrom(sockets::ReceiveFrom::new(unsafe { held(socket) })))
  })
}

fn send_to_call(
  op: &'static WasiOp,
  raw: RawFd,
) -> core::result::Result<Call, isize> {
  let WasiOp::Send { bufs, to, .. } = op else { unreachable!() };
  let remote = to.map(net_to_wasi).transpose()?;
  let (data, joined) = send_to_datagram(bufs);
  let call = with_table(|table| {
    let socket = table.udp(raw).map_err(fail)?;
    // SAFETY: open UDP socket stays in `TABLE` until operation completes.
    Ok::<_, isize>(sockets::SendTo::new(unsafe { held(socket) }, data, remote))
  })?;
  Ok(Call::SendTo { call, len: data.len(), _joined: joined })
}

fn send_to_datagram(
  bufs: &'static [(*mut u8, usize)],
) -> (&'static [u8], Vec<u8>) {
  if bufs.len() == 1 {
    let (ptr, len) = bufs[0];
    // SAFETY: caller keeps buffer valid until operation completes.
    return (unsafe { std::slice::from_raw_parts(ptr, len) }, Vec::new());
  }
  let mut joined = Vec::new();
  for &(ptr, len) in bufs {
    // SAFETY: caller keeps buffers valid until operation completes.
    joined.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, len) });
  }
  // SAFETY: `joined` is stored next to `call` without reallocation.
  (unsafe { held(joined.as_slice()) }, joined)
}

fn write_cwd(ptr: *mut u8, len: usize) -> isize {
  let cwd = wasip3::cli::environment::get_initial_cwd()
    .unwrap_or_else(|| String::from("/"));
  let bytes = cwd.as_bytes();
  if bytes.len() > len {
    return fail(libc::ERANGE);
  }
  // SAFETY: `ptr` points to `len >= bytes.len()` writable bytes.
  unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
  bytes.len() as isize
}

fn bind(raw: RawFd, local: IpSocketAddress) -> isize {
  with_table(|table| {
    let bound = match table.entry(raw) {
      Ok(Entry::Tcp(tcp)) => tcp.socket.bind(local),
      Ok(Entry::Udp(udp)) => udp.bind(local),
      Ok(Entry::File(_)) => return fail(libc::ENOTSOCK),
      Err(code) => return fail(code),
    };
    match bound {
      Ok(()) => 0,
      Err(err) => fail(socket_errno(&err)),
    }
  })
}

fn connect_udp(raw: RawFd, remote: IpSocketAddress) -> isize {
  with_table(|table| match table.udp(raw).map(|udp| udp.connect(remote)) {
    Ok(Ok(())) => 0,
    Ok(Err(err)) => fail(socket_errno(&err)),
    Err(code) => fail(code),
  })
}

fn connect_call(
  raw: RawFd,
  remote: IpSocketAddress,
) -> core::result::Result<Call, isize> {
  let call = with_table(|table| {
    let tcp = table.tcp(raw).map_err(fail)?;
    // SAFETY: open TCP socket stays in `TABLE` until operation completes.
    Ok::<_, isize>(sockets::Connect::new(unsafe { held(&tcp.socket) }, remote))
  })?;
  Ok(Call::Connect { call, raw })
}

fn wasi_open_flags(
  flags: OpenFlags,
) -> core::result::Result<(fs::OpenFlags, DescriptorFlags), isize> {
  if flags.contains(OpenFlags::DIRECT) || flags.contains(OpenFlags::NOATIME) {
    return Err(fail(libc::ENOTSUP));
  }
  let mut open = fs::OpenFlags::empty();
  let mut desc = DescriptorFlags::empty();
  if flags.reads() {
    desc |= DescriptorFlags::READ;
  }
  if flags.writes() {
    desc |= DescriptorFlags::WRITE;
  }
  if flags.contains(OpenFlags::DIRECTORY) {
    open |= fs::OpenFlags::DIRECTORY;
    desc = DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY;
  }
  if desc.is_empty() {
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
  Ok((open, desc))
}

impl IoBackend for Wasi {
  fn init(&mut self, cap: usize, _alloc: AllocHandle) -> Result<()> {
    self.ops.reserve(cap);
    self.ready.reserve(cap);
    Ok(())
  }

  #[inline]
  fn now(&self) -> Instant {
    monotonic_now()
  }

  #[inline]
  fn raw_close(&self) -> RawCloseFn {
    wasi_raw_close()
  }

  #[inline]
  fn capabilities(&self) -> Caps {
    Caps::NONE
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    self.close_deferred();
    let mut abort_soft_chain = false;
    for sub in batch {
      if abort_soft_chain {
        done.push(Cqe::err(sub.id, from_os_code(libc::ECANCELED)));
        if sub.link == Link::None {
          abort_soft_chain = false;
        }
        continue;
      }
      if sub.target_slot.is_some() {
        done.push(Cqe::err(sub.id, Error::unsupported()));
        if sub.link == Link::Soft {
          abort_soft_chain = true;
        }
        continue;
      }
      let op = convert_op(&sub.op);
      let pending =
        Box::new(Pending { op, id: sub.id, lane: None, stage: Stage::Queued });
      let before = self.ready.len();
      self.admit(u64::from(sub.id.0), pending);
      if sub.link == Link::Soft
        && self.ready.len() > before
        && self.ready.last().is_some_and(|(_, r, _)| *r < 0)
      {
        abort_soft_chain = true;
      }
    }
    self.report(done);
    Ok(())
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    self.close_deferred();
    self.pump();
    if !self.ready.is_empty() {
      self.report(done);
      return Ok(());
    }
    match timeout {
      Some(dur) if dur.is_zero() => {}
      None => {
        while self.ready.is_empty() {
          let Some(ended) = self.steps.wait() else { break };
          self.on_step(ended);
        }
      }
      Some(limit) => {
        self.timer = WaitFor::new(limit);
        self.timer_pending = true;
        // SAFETY: `self.timer` is not moved or mutated while `timer_pending` holds.
        unsafe { self.steps.call(&mut self.timer, TIMER) };
        while self.ready.is_empty() && self.timer_pending {
          let Some(ended) = self.steps.wait() else { break };
          self.on_step(ended);
        }
        if self.timer_pending {
          self.steps.cancel(TIMER);
          self.pump();
        }
      }
    }
    self.report(done);
    Ok(())
  }

  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
    let raw_id = u64::from(id.0);
    let waiting = match self.ops.get(&raw_id).map(|p| &p.stage) {
      Some(Stage::Queued) => true,
      Some(_) => false,
      None => return,
    };
    if waiting {
      for lane in self.lanes.values_mut() {
        lane.waiting.retain(|queued| *queued != raw_id);
      }
      if let Some(pending) = self.ops.remove(&raw_id) {
        self.ready.push((pending.id, CANCELLED, false));
        self.close_deferred();
        self.report(done);
      }
      return;
    }
    loop {
      let already_ended = self.steps.cancel(raw_id);
      match (already_ended, self.steps.outcome(raw_id)) {
        (_, None) | (false, Some(Outcome::Cancelled(_))) => break,
        (_, Some(_)) => {
          let Some(ended) = self.steps.take_ended(raw_id) else { break };
          self.on_step(ended);
          if !self.ops.contains_key(&raw_id) {
            break;
          }
        }
      }
    }
    self.report(done);
  }
}
