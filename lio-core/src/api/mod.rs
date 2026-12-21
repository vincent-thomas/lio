//! Syscall-shaped leaf I/O constructors.
//!
//! Each function builds a cold [`Io`] (or [`IoStream`]
//! for multishot operations such as [`accept_multi`] and [`recv_multi`]) backed
//! by a single-syscall [`Atomic`](crate::model::Atomic) model in [`ops`]. Buffers
//! move into the operation and return on completion inside
//! [`BufResult`](crate::BufResult).

#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod ops;
mod pid;
mod recv_multi_state;

#[cfg(feature = "alloc")]
use alloc_crate::vec::Vec;
#[cfg(feature = "alloc")]
use core::alloc::Allocator;
use core::time::Duration;

pub use crate::backend::sys::{
  CPath, DirEntryRef, DirEntryView, FileMode, FileStat, FileTime,
  FileTimeUpdate, FileType, IntoPath, LinkKind, NetAddr, OpenFlags, ReadDirBuf,
  ReadDirIter, ReadFlags, RecvFlags, SendFlags, ShutdownHow, SockDomain,
  SockProto, SockType, UnlinkKind, WriteFlags,
};
use crate::buf::{IoBuf, IoBufMut, IoBytesMut};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::{AsDirHandle, AsHandle, IntoHandle};
use crate::model::{Io, IoStream};
pub use pid::Pid;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::backend::sys_valid::clamp_unix_path_len;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct UnixAddr {
  bytes: [u8; 108],
  len: u8,
}

#[cfg(verus_keep_ghost)]
verus! {
impl UnixAddr {
  pub closed spec fn len_spec(&self) -> usize {
    self.len as usize
  }

  pub closed spec fn bytes_spec(&self) -> Seq<u8> {
    self.bytes@
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl UnixAddr {
  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.len_spec() == 0,
    )
  )]
  pub const fn unnamed() -> Self {
    Self { bytes: [0; 108], len: 0 }
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res == (self.len_spec() == 0),
    )
  )]
  pub const fn is_unnamed(&self) -> bool {
    self.len == 0
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        (self.len_spec() > 0 && self.len_spec() <= 108) ==> (
          res matches Some(s)
          && s@.len() == self.len_spec()
          && forall|i: int| 0 <= i < self.len_spec() ==> s@[i] == self.bytes_spec()[i]
        ),
        !(self.len_spec() > 0 && self.len_spec() <= 108) ==> res.is_none(),
    )
  )]
  pub fn as_bytes(&self) -> Option<&[u8]> {
    let len = self.len as usize;
    if len > 0 && len <= self.bytes.len() {
      Some(&self.bytes[..len])
    } else {
      None
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.len_spec() <= (if (len as usize) <= 108 { len as usize } else { 108 }),
        forall|i: int| 0 <= i < res.len_spec() ==> (
          res.bytes_spec()[i] == path@[i] && res.bytes_spec()[i] != 0u8
        ),
        res.len_spec() < (if (len as usize) <= 108 { len as usize } else { 108 })
          ==> path@[res.len_spec() as int] == 0u8,
    )
  )]
  pub(crate) fn from_unix_raw(path: [u8; 108], len: u8) -> Self {
    let limit = clamp_unix_path_len(len);
    let mut end: usize = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
      invariant
        limit <= 108,
        end <= limit,
        forall|i: int| 0 <= i < end ==> path@[i] != 0u8,
      decreases limit - end,
    ))]
    while end < limit && path[end] != 0 {
      end += 1;
    }
    if end == 0 {
      return Self::unnamed();
    }
    let mut bytes = [0u8; 108];
    let mut i: usize = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
      invariant
        end <= 108,
        i <= end,
        forall|j: int| 0 <= j < i ==> bytes@[j] == path@[j],
      decreases end - i,
    ))]
    while i < end {
      bytes[i] = path[i];
      i += 1;
    }
    Self { bytes, len: end as u8 }
  }

  #[cfg_attr(verus_keep_ghost, verifier::external)]
  pub fn from_net_addr(addr: Option<NetAddr>) -> Result<Self> {
    match addr {
      None => Ok(Self::unnamed()),
      Some(NetAddr::Unix { path, len }) => Ok(Self::from_unix_raw(path, len)),
      Some(NetAddr::V4(_) | NetAddr::V6(_)) => {
        Err(Error::with_reason(ErrorKind::Unsupported, Reason::InvalidAddress))
      }
    }
  }
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_unix_addr_decoding(path: [u8; 108], len: u8) {
  let u = UnixAddr::unnamed();
  let u_unnamed = u.is_unnamed();
  let u_bytes = u.as_bytes();
  assert(u_unnamed);
  assert(u_bytes.is_none());

  let decoded = UnixAddr::from_unix_raw(path, len);
  let d_unnamed = decoded.is_unnamed();
  let d_bytes = decoded.as_bytes();
  if len == 0 || path[0] == 0u8 {
    assert(d_unnamed);
    assert(d_bytes.is_none());
  } else {
    assert(!d_unnamed);
    assert(d_bytes.is_some());
  }
}
}

#[allow(clippy::wildcard_imports)]
#[cfg_attr(verus_keep_ghost, verifier::external)]
mod constructors {
  use super::*;
  #[inline]
  pub fn nop() -> Io<ops::Nop> {
    Io::new(ops::Nop::new())
  }

  #[inline]
  pub const fn sleep(duration: Duration) -> Io<ops::Sleep> {
    Io::new(ops::Sleep::new(duration))
  }

  #[inline]
  pub const fn interval(duration: Duration) -> IoStream<ops::Interval> {
    IoStream::new(ops::Interval::new(duration))
  }

  #[inline]
  pub fn socket(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> Io<ops::Socket> {
    Io::new(ops::Socket::new(domain, ty, proto))
  }

  #[inline]
  pub fn close(handle: impl IntoHandle) -> Io<ops::Close> {
    Io::new(ops::Close::new(handle.into_handle()))
  }

  #[inline]
  pub fn read<B: IoBufMut + 'static>(
    res: &impl AsHandle,
    buf: B,
  ) -> Io<ops::Read<B>> {
    Io::new(ops::Read::new(res.as_handle().clone(), buf, None))
  }

  #[inline]
  pub fn read_at<B: IoBufMut + 'static>(
    res: &impl AsHandle,
    buf: B,
    offset: u64,
  ) -> Io<ops::Read<B>> {
    Io::new(ops::Read::new(res.as_handle().clone(), buf, Some(offset)))
  }

  #[inline]
  pub fn write<B: IoBuf + 'static>(
    res: &impl AsHandle,
    buf: B,
  ) -> Io<ops::Write<B>> {
    Io::new(ops::Write::new(res.as_handle().clone(), buf, None))
  }

  #[inline]
  pub fn write_at<B: IoBuf + 'static>(
    res: &impl AsHandle,
    buf: B,
    offset: u64,
  ) -> Io<ops::Write<B>> {
    Io::new(ops::Write::new(res.as_handle().clone(), buf, Some(offset)))
  }

  #[inline]
  pub fn fsync(res: &impl AsHandle) -> Io<ops::Fsync> {
    Io::new(ops::Fsync::new(res.as_handle().clone(), false))
  }

  #[inline]
  pub fn fdatasync(res: &impl AsHandle) -> Io<ops::Fsync> {
    Io::new(ops::Fsync::new(res.as_handle().clone(), true))
  }

  #[inline]
  pub fn ftruncate(res: &impl AsHandle, len: u64) -> Io<ops::Ftruncate> {
    Io::new(ops::Ftruncate::new(res.as_handle().clone(), len))
  }

  #[inline]
  pub fn futimens(
    res: &impl AsHandle,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Io<ops::SetTimes> {
    Io::new(ops::SetTimes::from_fd(res.as_handle().clone(), accessed, modified))
  }

  #[inline]
  pub fn utimensat<P: IntoPath>(
    dir: &impl AsDirHandle,
    path: P,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
    follow_symlinks: bool,
  ) -> Io<ops::SetTimes<P>> {
    Io::new(ops::SetTimes::from_path(
      dir.to_dir_handle(),
      path,
      follow_symlinks,
      accessed,
      modified,
    ))
  }

  #[inline]
  pub fn recv<B: IoBufMut + 'static>(
    res: &impl AsHandle,
    buf: B,
    flags: Option<RecvFlags>,
  ) -> Io<ops::Recv<B>> {
    Io::new(ops::Recv::new(
      res.as_handle().clone(),
      buf,
      flags.unwrap_or(RecvFlags::empty()),
    ))
  }

  #[inline]
  pub fn recvfrom<B: IoBufMut + 'static>(
    res: &impl AsHandle,
    buf: B,
    flags: Option<RecvFlags>,
  ) -> Io<ops::RecvFrom<B>> {
    Io::new(ops::RecvFrom::new(
      res.as_handle().clone(),
      buf,
      flags.unwrap_or(RecvFlags::empty()),
    ))
  }

  #[inline]
  pub fn send<B: IoBuf + 'static>(
    res: &impl AsHandle,
    buf: B,
    flags: Option<SendFlags>,
  ) -> Io<ops::Send<B>> {
    Io::new(ops::Send::new(
      res.as_handle().clone(),
      buf,
      flags.unwrap_or(SendFlags::empty()),
    ))
  }

  #[inline]
  pub fn sendto<B: IoBuf + 'static>(
    res: &impl AsHandle,
    buf: B,
    addr: impl Into<NetAddr>,
    flags: Option<SendFlags>,
  ) -> Io<ops::SendTo<B>> {
    Io::new(ops::SendTo::new(
      res.as_handle().clone(),
      buf,
      Ok(addr.into()),
      flags.unwrap_or(SendFlags::empty()),
    ))
  }

  #[inline]
  pub fn accept(res: &impl AsHandle) -> Io<ops::Accept> {
    Io::new(ops::Accept::new(res.as_handle().clone()))
  }

  #[inline]
  pub fn accept_unix(res: &impl AsHandle) -> Io<ops::AcceptUnix> {
    Io::new(ops::AcceptUnix::new(res.as_handle().clone()))
  }

  #[inline]
  pub fn accept_multi(res: &impl AsHandle) -> IoStream<ops::AcceptMulti> {
    IoStream::new(ops::AcceptMulti::new(res.as_handle().clone()))
  }

  #[inline]
  pub fn recv_multi(
    res: &impl AsHandle,
    buf_group: u16,
    flags: Option<RecvFlags>,
  ) -> IoStream<ops::RecvMulti> {
    IoStream::new(ops::RecvMulti::new(
      res.as_handle().clone(),
      buf_group,
      flags.unwrap_or(RecvFlags::empty()),
    ))
  }

  #[inline]
  pub fn connect(
    res: &impl AsHandle,
    addr: impl Into<NetAddr>,
  ) -> Io<ops::Connect> {
    Io::new(ops::Connect::new(res.as_handle().clone(), Ok(addr.into())))
  }

  #[inline]
  pub fn bind(res: &impl AsHandle, addr: impl Into<NetAddr>) -> Io<ops::Bind> {
    Io::new(ops::Bind::new(res.as_handle().clone(), Ok(addr.into())))
  }

  #[inline]
  pub fn listen(res: &impl AsHandle, backlog: i32) -> Io<ops::Listen> {
    Io::new(ops::Listen::new(res.as_handle().clone(), backlog))
  }

  #[inline]
  pub fn shutdown(res: &impl AsHandle, how: ShutdownHow) -> Io<ops::Shutdown> {
    Io::new(ops::Shutdown::new(res.as_handle().clone(), how))
  }

  #[inline]
  pub fn local_addr(res: &impl AsHandle) -> Io<ops::SockName> {
    Io::new(ops::SockName::new(res.as_handle().clone(), false))
  }

  #[inline]
  pub fn peer_addr(res: &impl AsHandle) -> Io<ops::SockName> {
    Io::new(ops::SockName::new(res.as_handle().clone(), true))
  }

  #[inline]
  pub fn openat<P: IntoPath>(
    dir: &impl AsDirHandle,
    path: P,
    flags: OpenFlags,
    mode: FileMode,
  ) -> Io<ops::OpenAt<P>> {
    Io::new(ops::OpenAt::new_lazy(dir.to_dir_handle(), path, Ok(flags), mode))
  }

  #[inline]
  pub fn statat<P: IntoPath>(
    dir: &impl AsDirHandle,
    path: P,
    follow_symlinks: bool,
  ) -> Io<ops::Stat<P>> {
    Io::new(ops::Stat::from_path(dir.to_dir_handle(), path, follow_symlinks))
  }

  #[inline]
  pub fn fstat(fd: &impl AsHandle) -> Io<ops::Stat> {
    Io::new(ops::Stat::from_fd(fd.as_handle().clone()))
  }

  #[inline]
  pub fn readdir(fd: &impl AsHandle, buf: ReadDirBuf) -> Io<ops::ReadDir> {
    Io::new(ops::ReadDir::new(fd.as_handle().clone(), buf))
  }

  #[inline]
  pub fn unlinkat<P: IntoPath>(
    dir: &impl AsDirHandle,
    path: P,
    kind: UnlinkKind,
  ) -> Io<ops::UnlinkAt<P>> {
    Io::new(ops::UnlinkAt::new_lazy(dir.to_dir_handle(), path, kind))
  }

  #[inline]
  pub fn renameat<P1: IntoPath, P2: IntoPath>(
    old_dir: &impl AsDirHandle,
    old_path: P1,
    new_dir: &impl AsDirHandle,
    new_path: P2,
  ) -> Io<ops::RenameAt<P1, P2>> {
    Io::new(ops::RenameAt::new_lazy(
      old_dir.to_dir_handle(),
      old_path,
      new_dir.to_dir_handle(),
      new_path,
    ))
  }

  #[inline]
  pub fn mkdirat<P: IntoPath>(
    dir: &impl AsDirHandle,
    path: P,
    mode: FileMode,
  ) -> Io<ops::MkdirAt<P>> {
    Io::new(ops::MkdirAt::new_lazy(dir.to_dir_handle(), path, mode))
  }

  #[inline]
  pub fn linkat<P1: IntoPath, P2: IntoPath>(
    source_dir: &impl AsDirHandle,
    source_path: P1,
    new_dir: &impl AsDirHandle,
    new_path: P2,
    kind: LinkKind,
  ) -> Io<ops::LinkAt<P1, P2>> {
    Io::new(ops::LinkAt::new_lazy(
      source_dir.to_dir_handle(),
      source_path,
      new_dir.to_dir_handle(),
      new_path,
      kind,
    ))
  }

  #[inline]
  pub fn readlinkat<B: IoBytesMut + 'static, P: IntoPath>(
    dir: &impl AsDirHandle,
    path: P,
    buf: B,
  ) -> Io<ops::ReadlinkAt<B, P>> {
    Io::new(ops::ReadlinkAt::new_lazy(dir.to_dir_handle(), path, buf))
  }

  #[inline]
  pub fn getcwd<B: IoBytesMut + 'static>(buf: B) -> Io<ops::GetCwd<B>> {
    Io::new(ops::GetCwd::new(buf))
  }

  #[inline]
  pub fn spawn<P, I>(path: P, argv: I, envp: Option<I>) -> Io<ops::Spawn<P, I>>
  where
    P: IntoPath,
    I: IntoIterator<Item = P>,
  {
    Io::new(ops::Spawn::new_lazy(path, argv, envp))
  }

  #[cfg(feature = "alloc")]
  #[inline]
  pub fn spawn_in<P, I, A>(
    path: P,
    argv: I,
    envp: Option<Vec<P, A>>,
  ) -> Io<ops::Spawn<P, I, Vec<P, A>>>
  where
    P: IntoPath,
    I: IntoIterator<Item = P>,
    A: Allocator,
  {
    Io::new(ops::Spawn::new_lazy_env(path, argv, envp))
  }
}
pub use constructors::*;

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn api_nop_and_sleep_constructors() {
    let _ = nop();
    let secs: u64 = kani::any();
    let nanos: u32 = kani::any();
    kani::assume(nanos < 1_000_000_000);
    let _ = sleep(Duration::new(secs, nanos));
  }
}
