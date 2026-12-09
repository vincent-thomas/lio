//! Reading the resolver configuration from files.

use std::{io, path::Path};

use lio_core::{
  DirHandle, ErrorKind, Handle, Io,
  alloc::AllocHandle,
  api::{CPath, FileMode, IntoPath, NetAddr, OpenFlags, ops},
  model::{Cx, OpModel, Step},
  sync::{Join, join},
};

use crate::{Hosts, Resolver, ResolverConfig, error::into_io_error};

const READ_CHUNK_BYTES: usize = 4096;

struct OsPath(Vec<u8>);

impl OsPath {
  fn new(path: &Path) -> Self {
    Self(path.as_os_str().as_encoded_bytes().to_vec())
  }
}

impl IntoPath for OsPath {
  fn into_cpath_in(self, alloc: AllocHandle) -> lio_core::Result<CPath> {
    CPath::new_in(&self.0, alloc)
  }

  fn into_unix_net_addr(self) -> lio_core::Result<NetAddr> {
    NetAddr::unix_checked(&self.0)
  }
}

enum ReadFileState {
  Opening(ops::OpenAt<OsPath>),
  Reading { fd: Handle, acc: Vec<u8>, op: ops::Read<Vec<u8>> },
}

struct ReadFile {
  state: ReadFileState,
}

impl ReadFile {
  fn new(path: &Path) -> Io<Self> {
    Io::new(Self {
      state: ReadFileState::Opening(ops::OpenAt::new_lazy(
        Ok(DirHandle::cwd()),
        OsPath::new(path),
        Ok(OpenFlags::READ),
        FileMode::empty(),
      )),
    })
  }
}

impl OpModel for ReadFile {
  type Item = lio_core::Result<String>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      match &mut self.state {
        ReadFileState::Opening(open) => {
          let fd = lio_core::try_ready!(cx, *open);
          let op = ops::Read::new(
            fd.clone(),
            Vec::with_capacity(READ_CHUNK_BYTES),
            None,
          );
          self.state = ReadFileState::Reading { fd, acc: Vec::new(), op };
        }
        ReadFileState::Reading { fd, acc, op } => {
          let (res, mut chunk) = lio_core::ready!(cx, *op);
          match res {
            Ok(0) => {
              let bytes = std::mem::take(acc);
              return Step::Done(
                String::from_utf8(bytes)
                  .map_err(|_| lio_core::Error::new(ErrorKind::InvalidData)),
                cx,
              );
            }
            Ok(_) => {
              acc.extend_from_slice(&chunk);
              chunk.clear();
              *op = ops::Read::new(fd.clone(), chunk, None);
            }
            Err(err) => return Step::Done(Err(err), cx),
          }
        }
      }
    }
  }
}

type FilesJoin = Io<Join<(Io<ReadFile>, Io<ReadFile>)>>;

/// Reads a `resolv.conf(5)` and a `hosts(5)` file into a [`Resolver`],
/// from [`Resolver::system`] or [`Resolver::load`].
pub struct LoadSystem {
  files: FilesJoin,
}

impl LoadSystem {
  pub(crate) fn new(resolv_conf: &Path, hosts: &Path) -> Self {
    Self { files: join((ReadFile::new(resolv_conf), ReadFile::new(hosts))) }
  }
}

impl OpModel for LoadSystem {
  type Item = io::Result<Resolver>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    let (resolv_conf, hosts) = lio_core::ready!(cx, self.files);
    let resolv_conf = match resolv_conf {
      Ok(text) => text,
      Err(err) => return Step::Done(Err(into_io_error(err)), cx),
    };
    let hosts = match hosts {
      Ok(text) => Hosts::parse(&text),
      Err(err) if err.kind() == ErrorKind::NotFound => Hosts::new(),
      Err(err) => return Step::Done(Err(into_io_error(err)), cx),
    };
    let mut config = ResolverConfig::from_resolv_conf(&resolv_conf);
    config.hosts = hosts;
    Step::Done(Ok(Resolver::new(config)), cx)
  }
}
