use core::net::SocketAddr;

use crate::api::{
  ShutdownHow,
  ops::{Recv, RecvFrom, Send, SendTo, Shutdown},
};
use crate::buf::{IoBuf, IoBufMut};
use crate::error::Result;
use crate::model::Io;
use crate::net::ops::{UdpBindSocket, UdpConnectSocket};

use super::socket::Socket;

pub struct UdpSocket(Socket);

handle_newtype!(UdpSocket(Socket));

impl UdpSocket {
  #[inline]
  pub fn bind(addr: SocketAddr) -> Io<UdpBindSocket> {
    Io::new(UdpBindSocket::new(addr))
  }

  #[inline]
  pub fn connect(addr: SocketAddr) -> Io<UdpConnectSocket> {
    Io::new(UdpConnectSocket::new(addr))
  }

  #[inline]
  pub fn recv<B: IoBufMut + 'static>(&self, buf: B) -> Io<Recv<B>> {
    self.0.recv(buf)
  }

  #[inline]
  pub fn recvfrom<B: IoBufMut + 'static>(&self, buf: B) -> Io<RecvFrom<B>> {
    self.0.recvfrom(buf)
  }

  #[inline]
  pub fn send<B: IoBuf + 'static>(&self, buf: B) -> Io<Send<B>> {
    self.0.send(buf)
  }

  #[inline]
  pub fn sendto<B: IoBuf + 'static>(
    &self,
    buf: B,
    addr: SocketAddr,
  ) -> Io<SendTo<B>> {
    self.0.sendto(buf, addr)
  }

  #[inline]
  pub fn shutdown(&self, how: ShutdownHow) -> Io<Shutdown> {
    self.0.shutdown(how)
  }

  #[inline]
  pub fn local_addr(&self) -> Result<SocketAddr> {
    self.0.local_addr()
  }

  #[inline]
  pub fn peer_addr(&self) -> Result<SocketAddr> {
    self.0.peer_addr()
  }
}
