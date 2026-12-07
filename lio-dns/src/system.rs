//! Reading the resolver configuration from files.

use std::{io, path::Path};

use lio::{
  ErrorKind, ErrorStdExt, Io, OsPath,
  fs::{self, ops::ReadToString},
  model::{Cx, OpModel, Step},
  path,
  sync::{Join, join},
};

use crate::{Hosts, Resolver, ResolverConfig};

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
        fs::read_to_string(path(resolv_conf)),
        fs::read_to_string(path(hosts)),
      )),
    }
  }
}

impl OpModel for LoadSystem {
  type Item = io::Result<Resolver>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    let (resolv_conf, hosts) = lio::ready!(cx, self.files);
    let resolv_conf = match resolv_conf {
      Ok(text) => text,
      Err(err) => return Step::Done(Err(err.into_io_error()), cx),
    };
    let hosts = match hosts {
      Ok(text) => Hosts::parse(&text),
      Err(err) if err.kind() == ErrorKind::NotFound => Hosts::new(),
      Err(err) => return Step::Done(Err(err.into_io_error()), cx),
    };
    let mut config = ResolverConfig::from_resolv_conf(&resolv_conf);
    config.hosts = hosts;
    Step::Done(Ok(Resolver::new(config)), cx)
  }
}
