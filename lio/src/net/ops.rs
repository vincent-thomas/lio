//! Internal operation types for network I/O.
//!
//! This module contains specialized operation types that adapt low-level I/O operations
//! to work with the high-level [`Socket`] type. These types are
//! [models](crate::model) and are used internally by the networking API.
//!
//! Most users will not need to use these types directly, as they are returned by methods
//! on [`Socket`], [`TcpListener`], and [`TcpStream`].
//!
//! # Available Operations
//!
//! - [`Accept`]: Accept operation that returns a [`Socket`] or a [`TcpStream`]
//! - [`SocketNew`]: Socket creation operation that returns a [`Socket`]
//! - [`TcpBindListener`]: Socket-create/bind/listen operation that returns a [`TcpListener`]
//! - [`TcpStreamConnect`]: Socket-create/connect operation that returns a [`TcpStream`]
//! - [`UdpBindSocket`]: Socket-create/bind operation that returns a [`UdpSocket`]
//! - [`UdpConnectSocket`]: Socket-create/connect operation that returns a [`UdpSocket`]
//! - [`BindListener`] / [`StreamConnect`]: generic create/bind/listen and
//!   create/connect operations, also used for Unix domain sockets
//! - [`UnixAccept`]: Accept operation that returns a [`UnixStream`]

use std::{io, marker::PhantomData, net::SocketAddr};

use crate::{
  api::{
    ops,
    resource::{Descriptor, FromResource, Resource},
  },
  backend::op::{
    SockDomain, SockProto, SockType, SocketAddrBuf, socket_addr_into_buf,
  },
  model::{Cx, Next, OpModel, OpStream, Step},
  net::{Socket, TcpListener, TcpStream, UdpSocket, UnixListener, UnixStream},
  ready,
};

fn ip_domain(addr: &SocketAddr) -> SockDomain {
  if addr.is_ipv4() { SockDomain::IPV4 } else { SockDomain::IPV6 }
}

/// Accept operation that returns the accepted connection as a `T`.
///
/// This type wraps the low-level [`Accept`](crate::api::ops::Accept) operation and adapts
/// its result to return a `T` instead of a raw [`Resource`](crate::api::resource::Resource).
///
/// You typically won't create this directly; it's returned by [`Socket::accept()`](crate::net::Socket::accept)
/// and [`TcpListener::accept()`](crate::net::TcpListener::accept).
pub struct Accept<T> {
  inner: ops::Accept,
  _stream: PhantomData<fn() -> T>,
}

/// Accept operation that returns a [`Socket`].
pub type SocketAccept = Accept<Socket>;

/// Accept operation that returns a [`TcpStream`].
pub type TcpAccept = Accept<TcpStream>;

impl<T> Accept<T> {
  pub(crate) fn new(res: Resource) -> Self {
    Self {
      inner: ops::Accept::new(crate::api::resource::Descriptor::Os(res)),
      _stream: PhantomData,
    }
  }
}

impl<T: FromResource + 'static> OpModel for Accept<T> {
  type Item = io::Result<(T, SocketAddr)>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    Step::Done(
      ready!(self.inner.poll(cx))
        .map(|(resource, addr)| (T::from_resource(resource), addr)),
    )
  }
}

pub struct TcpIncoming {
  inner: ops::AcceptMulti,
}

impl TcpIncoming {
  pub(crate) fn new(res: Resource) -> Self {
    Self { inner: ops::AcceptMulti::new(Descriptor::Os(res)) }
  }
}

impl OpStream for TcpIncoming {
  type Item = io::Result<TcpStream>;

  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<Self::Item> {
    match self.inner.poll_next(cx) {
      Next::Pending => Next::Pending,
      Next::Item(res) => Next::Item(res.map(TcpStream::from_resource)),
      Next::End => Next::End,
    }
  }
}

/// Socket creation operation specialized for [`Socket`].
///
/// This type wraps the low-level socket creation operation and adapts its result to
/// return a [`Socket`] instead of a raw [`Resource`](crate::api::resource::Resource).
///
/// You typically won't create this directly; it's returned by [`Socket::new()`](crate::net::Socket::new).
pub struct SocketNew {
  inner: ops::Socket,
}

impl SocketNew {
  pub(crate) fn new(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> Self {
    Self { inner: ops::Socket::new(domain, ty, proto) }
  }
}

impl OpModel for SocketNew {
  type Item = io::Result<Socket>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    Step::Done(ready!(self.inner.poll(cx)).map(Socket::from_resource))
  }
}

/// Socket-create/bind/listen operation that returns a listener of type `T`.
pub struct BindListener<T> {
  state: BindListenerState,
  addr: SocketAddrBuf,
  /// Whether the bound socket goes on to listen.
  listens: bool,
  _listener: PhantomData<fn() -> T>,
}

/// Socket-create/bind/listen operation that returns a [`TcpListener`].
pub type TcpBindListener = BindListener<TcpListener>;

/// Socket-create/bind operation that returns a [`UdpSocket`].
pub type UdpBindSocket = BindListener<UdpSocket>;

enum BindListenerState {
  Socket(ops::Socket),
  Bind { resource: Resource, bind: ops::Bind },
  Listen { resource: Resource, listen: ops::Listen },
}

impl<T> BindListener<T> {
  fn with_addr(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
    addr: SocketAddrBuf,
    listens: bool,
  ) -> Self {
    Self {
      state: BindListenerState::Socket(ops::Socket::new(domain, ty, proto)),
      addr,
      listens,
      _listener: PhantomData,
    }
  }
}

impl TcpBindListener {
  pub(crate) fn new(addr: SocketAddr) -> Self {
    Self::with_addr(
      ip_domain(&addr),
      SockType::STREAM,
      SockProto::TCP,
      socket_addr_into_buf(addr),
      true,
    )
  }
}

impl BindListener<UnixListener> {
  pub(crate) fn unix(addr: SocketAddrBuf) -> Self {
    Self::with_addr(
      SockDomain::UNIX,
      SockType::STREAM,
      SockProto::DEFAULT,
      addr,
      true,
    )
  }
}

impl UdpBindSocket {
  pub(crate) fn new(addr: SocketAddr) -> Self {
    Self::with_addr(
      ip_domain(&addr),
      SockType::DGRAM,
      SockProto::DEFAULT,
      socket_addr_into_buf(addr),
      false,
    )
  }
}

impl<T: FromResource + 'static> OpModel for BindListener<T> {
  type Item = io::Result<T>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    // Each pass finishes one step and moves to the next: socket, bind, then
    // listen. The last step returns, so no poll takes more than three.
    for _ in 0..3 {
      self.state = match &mut self.state {
        BindListenerState::Socket(socket) => match ready!(socket.poll(cx)) {
          Ok(resource) => BindListenerState::Bind {
            bind: ops::Bind::new(
              crate::api::resource::Descriptor::Os(resource.clone()),
              self.addr,
            ),
            resource,
          },
          Err(err) => return Step::Done(Err(err)),
        },
        BindListenerState::Bind { resource, bind } => {
          match ready!(bind.poll(cx)) {
            Ok(()) if !self.listens => {
              return Step::Done(Ok(T::from_resource(resource.clone())));
            }
            Ok(()) => BindListenerState::Listen {
              listen: ops::Listen::new(
                crate::api::resource::Descriptor::Os(resource.clone()),
                128,
              ),
              resource: resource.clone(),
            },
            Err(err) => return Step::Done(Err(err)),
          }
        }
        BindListenerState::Listen { resource, listen } => {
          let listening = ready!(listen.poll(cx));
          return Step::Done(
            listening.map(|()| T::from_resource(resource.clone())),
          );
        }
      };
    }
    unreachable!("BindListener went past its listen step");
  }
}

/// Socket-create/connect operation that returns a stream of type `T`.
pub struct StreamConnect<T> {
  state: ConnectingState,
  addr: SocketAddrBuf,
  _stream: PhantomData<fn() -> T>,
}

enum ConnectingState {
  Socket(ops::Socket),
  Connect { resource: Resource, connect: ops::Connect },
}

/// Socket-create/connect operation that returns a [`TcpStream`].
pub type TcpStreamConnect = StreamConnect<TcpStream>;

/// Socket-create/connect operation that returns a [`UdpSocket`].
pub type UdpConnectSocket = StreamConnect<UdpSocket>;

impl<T> StreamConnect<T> {
  fn with_addr(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
    addr: SocketAddrBuf,
  ) -> Self {
    Self {
      state: ConnectingState::Socket(ops::Socket::new(domain, ty, proto)),
      addr,
      _stream: PhantomData,
    }
  }
}

impl TcpStreamConnect {
  pub(crate) fn new(addr: SocketAddr) -> Self {
    Self::with_addr(
      ip_domain(&addr),
      SockType::STREAM,
      SockProto::TCP,
      socket_addr_into_buf(addr),
    )
  }
}

impl StreamConnect<UnixStream> {
  pub(crate) fn unix(addr: SocketAddrBuf) -> Self {
    Self::with_addr(
      SockDomain::UNIX,
      SockType::STREAM,
      SockProto::DEFAULT,
      addr,
    )
  }
}

impl UdpConnectSocket {
  pub(crate) fn new(addr: SocketAddr) -> Self {
    Self::with_addr(
      ip_domain(&addr),
      SockType::DGRAM,
      SockProto::DEFAULT,
      socket_addr_into_buf(addr),
    )
  }
}

impl<T: FromResource + 'static> OpModel for StreamConnect<T> {
  type Item = io::Result<T>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    // Each pass finishes one step and moves to the next: socket, then
    // connect. The last step returns, so no poll takes more than two.
    for _ in 0..2 {
      match &mut self.state {
        ConnectingState::Socket(socket) => match ready!(socket.poll(cx)) {
          Ok(resource) => {
            self.state = ConnectingState::Connect {
              connect: ops::Connect::new(
                crate::api::resource::Descriptor::Os(resource.clone()),
                self.addr,
              ),
              resource,
            };
          }
          Err(err) => return Step::Done(Err(err)),
        },
        ConnectingState::Connect { resource, connect } => {
          let connected = ready!(connect.poll(cx));
          return Step::Done(
            connected.map(|()| T::from_resource(resource.clone())),
          );
        }
      }
    }
    unreachable!("StreamConnect went past its connect step");
  }
}

/// Accept operation specialized for [`UnixStream`].
///
/// Unix peers are usually unnamed, so the peer address is not reported.
pub struct UnixAccept {
  inner: ops::AcceptUnix,
}

impl UnixAccept {
  pub(crate) fn new(res: Resource) -> Self {
    Self {
      inner: ops::AcceptUnix::new(crate::api::resource::Descriptor::Os(res)),
    }
  }
}

impl OpModel for UnixAccept {
  type Item = io::Result<UnixStream>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    Step::Done(
      ready!(self.inner.poll(cx))
        .map(|(resource, _peer)| UnixStream::from_resource(resource)),
    )
  }
}
