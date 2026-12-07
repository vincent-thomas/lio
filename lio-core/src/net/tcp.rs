use core::net::SocketAddr;

use crate::api::{
  ShutdownHow,
  ops::{self, Recv, Shutdown, SockName},
};
use crate::buf::{IoBuf, IoBufMut};
use crate::handle::AsHandle;
use crate::model::{Io, IoStream};
use crate::net::ops::{
  TcpAccept, TcpAcceptMulti, TcpBindListener, TcpStreamConnect,
};

use super::socket::Socket;

pub struct TcpListener(Socket);

handle_newtype!(TcpListener(Socket));

impl TcpListener {
  #[inline]
  pub fn bind(addr: SocketAddr) -> Io<TcpBindListener> {
    Io::new(TcpBindListener::new(addr))
  }

  #[inline]
  pub fn accept(&self) -> Io<TcpAccept> {
    Io::new(TcpAccept::new(self.as_handle().clone()))
  }

  #[inline]
  pub fn accept_multi(&self) -> IoStream<TcpAcceptMulti> {
    IoStream::new(TcpAcceptMulti::new(self.as_handle().clone()))
  }

  #[inline]
  pub fn local_addr(&self) -> Io<SockName> {
    self.0.local_addr()
  }
}

pub struct TcpStream(Socket);

handle_newtype!(TcpStream(Socket));

impl TcpStream {
  #[inline]
  pub fn connect(addr: SocketAddr) -> Io<TcpStreamConnect> {
    Io::new(TcpStreamConnect::new(addr))
  }

  #[inline]
  pub fn recv<B: IoBufMut + 'static>(&self, buf: B) -> Io<Recv<B>> {
    self.0.recv(buf)
  }

  #[inline]
  pub fn send<B: IoBuf + 'static>(&self, buf: B) -> Io<ops::Send<B>> {
    self.0.send(buf)
  }

  #[inline]
  pub fn shutdown(&self, how: ShutdownHow) -> Io<Shutdown> {
    self.0.shutdown(how)
  }

  #[inline]
  pub fn local_addr(&self) -> Io<SockName> {
    self.0.local_addr()
  }

  #[inline]
  pub fn peer_addr(&self) -> Io<SockName> {
    self.0.peer_addr()
  }
}
