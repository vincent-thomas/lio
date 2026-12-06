use core::net::SocketAddr;

use crate::api::{
  self, ShutdownHow, SockDomain, SockProto, SockType,
  ops::{Bind, Connect, Listen, Recv, RecvFrom, Send, SendTo, Shutdown},
};
use crate::buf::{IoBuf, IoBufMut};
use crate::error::Result;
use crate::handle::Handle;
use crate::model::Io;
use crate::net::ops::{SocketAccept, SocketNew};

pub struct Socket(Handle);

handle_newtype!(Socket(Handle));

impl Socket {
  #[allow(clippy::new_ret_no_self)]
  #[inline]
  pub fn new(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> Io<SocketNew> {
    Io::new(SocketNew::new(domain, ty, proto))
  }

  #[inline]
  pub fn bind(&self, addr: SocketAddr) -> Io<Bind> {
    api::bind(&self.0, addr)
  }

  #[inline]
  pub fn listen(&self) -> Io<Listen> {
    api::listen(&self.0, 128)
  }

  #[inline]
  pub fn accept(&self) -> Io<SocketAccept> {
    Io::new(SocketAccept::new_os(self.0.clone()))
  }

  #[inline]
  pub fn connect(&self, addr: SocketAddr) -> Io<Connect> {
    api::connect(&self.0, addr)
  }

  #[inline]
  pub fn recv<B: IoBufMut + 'static>(&self, buf: B) -> Io<Recv<B>> {
    api::recv(&self.0, buf, None)
  }

  #[inline]
  pub fn recvfrom<B: IoBufMut + 'static>(&self, buf: B) -> Io<RecvFrom<B>> {
    api::recvfrom(&self.0, buf, None)
  }

  #[inline]
  pub fn send<B: IoBuf + 'static>(&self, buf: B) -> Io<Send<B>> {
    api::send(&self.0, buf, None)
  }

  #[inline]
  pub fn sendto<B: IoBuf + 'static>(
    &self,
    buf: B,
    addr: SocketAddr,
  ) -> Io<SendTo<B>> {
    api::sendto(&self.0, buf, addr, None)
  }

  #[inline]
  pub fn shutdown(&self, how: ShutdownHow) -> Io<Shutdown> {
    api::shutdown(&self.0, how)
  }

  pub fn local_addr(&self) -> Result<SocketAddr> {
    #[cfg(feature = "backend_impls")]
    {
      crate::backend::impls::socket_name(&self.0, false)
    }
    #[cfg(not(feature = "backend_impls"))]
    {
      Err(crate::error::Error::unsupported())
    }
  }

  pub fn peer_addr(&self) -> Result<SocketAddr> {
    #[cfg(feature = "backend_impls")]
    {
      crate::backend::impls::socket_name(&self.0, true)
    }
    #[cfg(not(feature = "backend_impls"))]
    {
      Err(crate::error::Error::unsupported())
    }
  }
}
