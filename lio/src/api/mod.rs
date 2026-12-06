//! Syscall-shaped leaf I/O constructors.
//!
//! Each function builds a cold [`Io`] (or [`IoStream`]
//! for multishot operations such as [`accept_multi`] and [`recv_multi`]) backed
//! by a single-syscall [`Atomic`](crate::model::Atomic) model in [`ops`]. Buffers
//! move into the operation and return on completion inside
//! [`BufResult`](crate::BufResult).

pub mod ops;
mod pid;

use alloc_crate::vec::Vec;
use core::time::Duration;

use crate::alloc::AllocHandle;
use crate::backend::sys::SpawnSpec;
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

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct UnixAddr {
  bytes: [u8; 108],
  len: u8,
}

impl UnixAddr {
  #[inline]
  pub const fn unnamed() -> Self {
    Self { bytes: [0; 108], len: 0 }
  }

  #[inline]
  pub const fn is_unnamed(&self) -> bool {
    self.len == 0
  }

  #[inline]
  pub fn as_bytes(&self) -> Option<&[u8]> {
    (self.len > 0).then(|| &self.bytes[..usize::from(self.len)])
  }

  #[cfg(feature = "std")]
  #[inline]
  pub fn as_pathname(&self) -> Option<&std::path::Path> {
    let bytes = self.as_bytes()?;
    #[cfg(feature = "backend_impls")]
    {
      crate::backend::impls::bytes_to_path(bytes)
    }
    #[cfg(not(feature = "backend_impls"))]
    {
      core::str::from_utf8(bytes).ok().map(std::path::Path::new)
    }
  }

  pub(crate) fn from_net_addr(addr: Option<NetAddr>) -> Result<Self> {
    match addr {
      None => Ok(Self::unnamed()),
      Some(NetAddr::Unix { path, len }) => {
        let slice = &path[..usize::from(len)];
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        if end == 0 {
          return Ok(Self::unnamed());
        }
        let mut bytes = [0u8; 108];
        bytes[..end].copy_from_slice(&slice[..end]);
        Ok(Self { bytes, len: end as u8 })
      }
      Some(NetAddr::V4(_) | NetAddr::V6(_)) => {
        Err(Error::with_reason(ErrorKind::Unsupported, Reason::InvalidAddress))
      }
    }
  }
}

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
  Io::new(ops::SetTimes::new(
    ops::TargetSpec::Fd(res.as_handle().clone()),
    accessed,
    modified,
  ))
}

#[inline]
pub fn utimensat(
  dir: &impl AsDirHandle,
  path: impl IntoPath,
  accessed: FileTimeUpdate,
  modified: FileTimeUpdate,
  follow_symlinks: bool,
) -> Io<ops::SetTimes> {
  Io::new(ops::SetTimes::new(
    ops::TargetSpec::Path {
      dir: dir.to_dir_handle(),
      path: path.into_cpath(),
      follow_symlinks,
    },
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
pub fn openat(
  dir: &impl AsDirHandle,
  path: impl IntoPath,
  flags: OpenFlags,
  mode: FileMode,
) -> Io<ops::OpenAt> {
  Io::new(ops::OpenAt::new(
    dir.to_dir_handle(),
    path.into_cpath(),
    Ok(flags),
    mode,
  ))
}

#[inline]
pub fn statat(
  dir: &impl AsDirHandle,
  path: impl IntoPath,
  follow_symlinks: bool,
) -> Io<ops::Stat> {
  Io::new(ops::Stat::new(ops::TargetSpec::Path {
    dir: dir.to_dir_handle(),
    path: path.into_cpath(),
    follow_symlinks,
  }))
}

#[inline]
pub fn fstat(fd: &impl AsHandle) -> Io<ops::Stat> {
  Io::new(ops::Stat::new(ops::TargetSpec::Fd(fd.as_handle().clone())))
}

#[inline]
pub fn readdir(fd: &impl AsHandle, buf: ReadDirBuf) -> Io<ops::ReadDir> {
  Io::new(ops::ReadDir::new(fd.as_handle().clone(), buf))
}

#[inline]
pub fn unlinkat(
  dir: &impl AsDirHandle,
  path: impl IntoPath,
  kind: UnlinkKind,
) -> Io<ops::UnlinkAt> {
  Io::new(ops::UnlinkAt::new(dir.to_dir_handle(), path.into_cpath(), kind))
}

#[inline]
pub fn renameat(
  old_dir: &impl AsDirHandle,
  old_path: impl IntoPath,
  new_dir: &impl AsDirHandle,
  new_path: impl IntoPath,
) -> Io<ops::RenameAt> {
  Io::new(ops::RenameAt::new(
    old_dir.to_dir_handle(),
    old_path.into_cpath(),
    new_dir.to_dir_handle(),
    new_path.into_cpath(),
  ))
}

#[inline]
pub fn mkdirat(
  dir: &impl AsDirHandle,
  path: impl IntoPath,
  mode: FileMode,
) -> Io<ops::MkdirAt> {
  Io::new(ops::MkdirAt::new(dir.to_dir_handle(), path.into_cpath(), mode))
}

#[inline]
pub fn linkat(
  source_dir: &impl AsDirHandle,
  source_path: impl IntoPath,
  new_dir: &impl AsDirHandle,
  new_path: impl IntoPath,
  kind: LinkKind,
) -> Io<ops::LinkAt> {
  Io::new(ops::LinkAt::new(
    source_dir.to_dir_handle(),
    source_path.into_cpath(),
    new_dir.to_dir_handle(),
    new_path.into_cpath(),
    kind,
  ))
}

#[inline]
pub fn readlinkat<B: IoBytesMut + 'static>(
  dir: &impl AsDirHandle,
  path: impl IntoPath,
  buf: B,
) -> Io<ops::ReadlinkAt<B>> {
  Io::new(ops::ReadlinkAt::new(dir.to_dir_handle(), path.into_cpath(), buf))
}

#[inline]
pub fn getcwd<B: IoBytesMut + 'static>(buf: B) -> Io<ops::GetCwd<B>> {
  Io::new(ops::GetCwd::new(buf))
}

pub fn spawn<P: IntoPath>(
  path: P,
  argv: impl IntoIterator<Item = P>,
  envp: Option<Vec<P>>,
) -> Io<ops::Spawn> {
  Io::new(ops::Spawn::new(build_spawn_spec(path, argv, envp)))
}

fn build_spawn_spec<P: IntoPath>(
  path: P,
  argv: impl IntoIterator<Item = P>,
  envp: Option<Vec<P>>,
) -> Result<SpawnSpec> {
  let alloc = AllocHandle::global();
  let program = path.into_cpath_in(alloc.clone())?;
  let mut args = Vec::new_in(alloc.clone());
  for arg in argv {
    args.push(arg.into_cpath_in(alloc.clone())?);
  }
  let env = match envp {
    Some(list) => {
      let mut out = Vec::with_capacity_in(list.len(), alloc.clone());
      for item in list {
        out.push(item.into_cpath_in(alloc.clone())?);
      }
      Some(out)
    }
    None => None,
  };
  Ok(SpawnSpec { program, args, env })
}
