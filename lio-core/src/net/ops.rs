//! Concrete [`OpModel`] and [`OpStream`] state types returned by [`crate::net`].

use core::marker::PhantomData;
use core::net::SocketAddr;

use crate::api::{self, NetAddr, SockDomain, SockProto, SockType, ops};
use crate::chain::{Chain, chain};
use crate::error::Result;
use crate::handle::{FromHandle, Handle};
use crate::model::{Cx, Io, Next, OpModel, OpStream, Step, Transition};
use crate::net::{
  Socket, TcpListener, TcpStream, UdpSocket, UnixListener, UnixStream,
};

#[inline]
fn ip_domain(addr: &SocketAddr) -> SockDomain {
  if addr.is_ipv4() { SockDomain::IPV4 } else { SockDomain::IPV6 }
}

pub struct Accept<T> {
  inner: ops::Accept,
  _stream: PhantomData<fn() -> T>,
}

pub type SocketAccept = Accept<Socket>;
pub type TcpAccept = Accept<TcpStream>;

impl<T> Accept<T> {
  pub(crate) fn new(listener: Handle) -> Self {
    Self { inner: ops::Accept::new(listener).os_handle(), _stream: PhantomData }
  }
}

impl<T: FromHandle + 'static> OpModel for Accept<T> {
  type Item = Result<(T, SocketAddr)>;

  #[inline]
  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    let res = crate::ready!(cx, self.inner);
    Step::Done(res.map(|(h, addr)| (T::from_handle(h), addr)), cx)
  }
}

pub struct TcpAcceptMulti {
  inner: ops::AcceptMulti,
}

impl TcpAcceptMulti {
  #[inline]
  pub(crate) fn new(listener: Handle) -> Self {
    Self { inner: ops::AcceptMulti::new(listener) }
  }
}

impl OpStream for TcpAcceptMulti {
  type Item = Result<TcpStream>;

  #[inline]
  fn poll_next<'a>(&mut self, cx: Cx<'a>) -> Next<'a, Self::Item> {
    match self.inner.poll_next(cx) {
      Next::Pending(p) => Next::Pending(p),
      Next::Item(res, cx) => Next::Item(res.map(TcpStream::from_handle), cx),
      Next::End(cx) => Next::End(cx),
    }
  }
}

pub struct SocketNew {
  inner: ops::Socket,
}

impl SocketNew {
  pub(crate) fn new(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> Self {
    Self { inner: ops::Socket::new(domain, ty, proto).os_handle() }
  }
}

impl OpModel for SocketNew {
  type Item = Result<Socket>;

  #[inline]
  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    let res = crate::ready!(cx, self.inner);
    Step::Done(res.map(Socket::from_handle), cx)
  }
}

crate::op_states! {
  struct BindListenerCore(BindListenerState) -> Result<Handle> {
    fields {
      addr: NetAddr,
      listens: bool,
      handle: Option<Handle>,
    }
    states(this, cx) {
      Socket(op: ops::Socket) => {
        let h = crate::try_ready!(cx, *op);
        let bind = ops::Bind::new(h.clone(), Ok(this.addr));
        this.handle = Some(h);
        Transition::Next(BindListenerState::Bind(bind))
      }
      Bind(op: ops::Bind) => {
        crate::try_ready!(cx, *op);
        let h = this.handle.as_ref().unwrap_or_else(|| unreachable!()).clone();
        if !this.listens {
          Transition::Done(Ok(h))
        } else {
          Transition::Next(BindListenerState::Listen(ops::Listen::new(h, 128)))
        }
      }
      Listen(op: ops::Listen) => {
        crate::try_ready!(cx, *op);
        let h = this.handle.take().unwrap_or_else(|| unreachable!());
        Transition::Done(Ok(h))
      }
    }
  }
}

pub struct BindListener<T> {
  inner: BindListenerCore,
  _marker: PhantomData<fn() -> T>,
}

pub type TcpBindListener = BindListener<TcpListener>;
pub type UdpBindSocket = BindListener<UdpSocket>;
pub type UnixBindListener = BindListener<UnixListener>;

impl<T> BindListener<T> {
  fn with_addr(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
    addr: NetAddr,
    listens: bool,
  ) -> Self {
    Self {
      inner: BindListenerCore::from_parts(
        BindListenerState::Socket(
          ops::Socket::new(domain, ty, proto).os_handle(),
        ),
        addr,
        listens,
        None,
      ),
      _marker: PhantomData,
    }
  }
}

impl<T: FromHandle + 'static> OpModel for BindListener<T> {
  type Item = Result<T>;

  #[inline]
  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    let res = crate::ready!(cx, self.inner);
    Step::Done(res.map(T::from_handle), cx)
  }
}

impl TcpBindListener {
  pub(crate) fn new(addr: SocketAddr) -> Self {
    Self::with_addr(
      ip_domain(&addr),
      SockType::STREAM,
      SockProto::TCP,
      addr.into(),
      true,
    )
  }
}

impl BindListener<UnixListener> {
  pub(crate) fn unix(addr: NetAddr) -> Self {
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
      addr.into(),
      false,
    )
  }
}

type ConnectChain = Chain<(Io<ops::Socket>, Io<ops::Connect>)>;

#[allow(clippy::large_enum_variant)]
enum StreamConnectState {
  Init { socket_op: Option<Io<ops::Socket>>, addr: NetAddr },
  Running(Io<ConnectChain>),
}

pub struct StreamConnect<T> {
  state: StreamConnectState,
  _stream: PhantomData<fn() -> T>,
}

pub type TcpStreamConnect = StreamConnect<TcpStream>;
pub type UdpConnectSocket = StreamConnect<UdpSocket>;
pub type UnixStreamConnect = StreamConnect<UnixStream>;

impl<T> StreamConnect<T> {
  const fn new_lazy(socket_op: Io<ops::Socket>, addr: NetAddr) -> Self {
    Self {
      state: StreamConnectState::Init { socket_op: Some(socket_op), addr },
      _stream: PhantomData,
    }
  }
}

impl TcpStreamConnect {
  pub(crate) fn new(addr: SocketAddr) -> Self {
    Self::new_lazy(
      api::socket(ip_domain(&addr), SockType::STREAM, SockProto::TCP)
        .os_handle(),
      addr.into(),
    )
  }
}

impl StreamConnect<UnixStream> {
  pub(crate) fn unix(addr: NetAddr) -> Self {
    Self::new_lazy(
      api::socket(SockDomain::UNIX, SockType::STREAM, SockProto::DEFAULT)
        .os_handle(),
      addr,
    )
  }
}

impl UdpConnectSocket {
  pub(crate) fn new(addr: SocketAddr) -> Self {
    let sock =
      api::socket(ip_domain(&addr), SockType::DGRAM, SockProto::DEFAULT)
        .os_handle();
    Self::new_lazy(sock, addr.into())
  }
}

impl<T: FromHandle + 'static> OpModel for StreamConnect<T> {
  type Item = Result<T>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    if let StreamConnectState::Init { socket_op, addr } = &mut self.state {
      let sock_op = socket_op.take().unwrap_or_else(|| unreachable!());
      let addr = *addr;
      let c = chain().with_handle_in(cx.alloc(), sock_op, |sock, builder| {
        builder.push(api::connect(&sock, addr)).build()
      });
      self.state = StreamConnectState::Running(c);
    }
    let StreamConnectState::Running(chain_op) = &mut self.state else {
      unreachable!()
    };
    let (sock_res, conn_res) = crate::ready!(cx, *chain_op);
    let handle = crate::try_ok!(cx, sock_res);
    crate::try_ok!(cx, conn_res);
    Step::Done(Ok(T::from_handle(handle)), cx)
  }
}

pub struct UnixAccept {
  inner: ops::AcceptUnix,
}

impl UnixAccept {
  pub(crate) fn new(listener: Handle) -> Self {
    Self { inner: ops::AcceptUnix::new(listener).os_handle() }
  }
}

impl OpModel for UnixAccept {
  type Item = Result<UnixStream>;

  #[inline]
  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    let res = crate::ready!(cx, self.inner);
    Step::Done(res.map(|(h, _peer)| UnixStream::from_handle(h)), cx)
  }
}
