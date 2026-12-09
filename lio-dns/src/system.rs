//! Reading the resolver configuration from files.

use std::{io, path::Path};

use lio_core::{
  ErrorKind, Io,
  alloc::AllocHandle,
  api::{CPath, IntoPath, NetAddr},
  fs::{self, ops::ReadToString},
  model::{Cx, OpModel, Step},
  sync::{Join, join},
};

use crate::{Hosts, Resolver, ResolverConfig, error::into_io_error};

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

type FilesJoin = Io<Join<(Io<ReadToString<OsPath>>, Io<ReadToString<OsPath>>)>>;

/// Reads a `resolv.conf(5)` and a `hosts(5)` file into a [`Resolver`],
/// from [`Resolver::system`] or [`Resolver::load`].
pub struct LoadSystem {
  files: FilesJoin,
}

impl LoadSystem {
  pub(crate) fn new(resolv_conf: &Path, hosts: &Path) -> Self {
    Self {
      files: join((
        fs::read_to_string(OsPath::new(resolv_conf)),
        fs::read_to_string(OsPath::new(hosts)),
      )),
    }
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
