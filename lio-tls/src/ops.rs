//! The TLS operations, as lio [models](lio::model).
//!
//! You get these from [`TlsConnector::connect`](crate::TlsConnector::connect),
//! [`TlsAcceptor::accept`](crate::TlsAcceptor::accept),
//! [`TlsStream::send`] and [`TlsStream::recv`], wrapped in an
//! [`Io`].
//!
//! Each holds the stream while it runs and hands it back when it is done.
//! Polled after that, each panics.

use std::io;
use std::net::SocketAddr;
use std::ops::DerefMut;

use lio::alloc::AllocHandle;
use lio::api::{self, SockDomain, SockProto, SockType, ops};
use lio::chain::{Chain, chain};
use lio::model::{Cx, OpModel, Step};
use lio::net::TcpStream;
use lio::{AsHandle, BufResult, ErrorStdExt, Handle, Io};
use rustls::{ClientConnection, ConnectionCommon, SideData};

use crate::{ClientTlsStream, RECV_SIZE, Session, TlsStream};

/// The TLS handshake. Yields the stream, ready for application data.
#[must_use = "an operation does nothing until it is run or polled"]
pub struct Handshake<C, T = TcpStream> {
  state: Option<Result<Session<C, T>, io::Error>>,
}

impl<C, D, T> Handshake<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  pub(crate) fn new(stream: io::Result<TlsStream<C, T>>) -> Self {
    Self { state: Some(stream.map(Session::new)) }
  }
}

impl<C, D, T> OpModel for Handshake<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  type Item = io::Result<TlsStream<C, T>>;

  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    let Some(state) = self.state.take() else {
      panic!("TLS handshake polled after it was done");
    };
    let mut session = match state {
      Ok(session) => session,
      Err(err) => return Step::Done(Err(err), cx),
    };
    match session.poll_handshake(cx) {
      Step::Pending(p) => {
        self.state = Some(Ok(session));
        Step::Pending(p)
      }
      Step::Done(result, next_cx) => {
        Step::Done(result.map(|()| session.into_stream()), next_cx)
      }
    }
  }
}

type ConnectExchangeOp =
  Io<Chain<(Io<ops::Socket>, Io<ops::Connect>, Io<ops::Send<Vec<u8>>>)>>;

type ConnectExchangeOut =
  (lio::Result<Handle>, lio::Result<()>, BufResult<usize, Vec<u8>>);

type ConnectOnlyOp = Io<Chain<(Io<ops::Socket>, Io<ops::Connect>)>>;

type ConnectOnlyOut = (lio::Result<Handle>, lio::Result<()>);

#[allow(clippy::large_enum_variant)]
enum ConnectHandshakeState {
  Init {
    addr: SocketAddr,
    conn: io::Result<ClientConnection>,
  },
  Chain {
    sock: Handle,
    conn: ClientConnection,
    chain: Box<ConnectExchangeOp>,
  },
  ConnectOnly {
    sock: Handle,
    conn: ClientConnection,
    chain: Box<ConnectOnlyOp>,
  },
  Handshaking(Session<ClientConnection, TcpStream>),
}

#[must_use = "an operation does nothing until it is run or polled"]
pub struct ConnectHandshake {
  state: Option<Box<ConnectHandshakeState>>,
}

impl ConnectHandshake {
  pub(crate) fn new(
    addr: SocketAddr,
    conn: io::Result<ClientConnection>,
  ) -> Self {
    Self { state: Some(Box::new(ConnectHandshakeState::Init { addr, conn })) }
  }
}

const fn ip_domain(addr: SocketAddr) -> SockDomain {
  match addr {
    SocketAddr::V4(_) => SockDomain::IPV4,
    SocketAddr::V6(_) => SockDomain::IPV6,
  }
}

fn start_connect_chain(
  addr: SocketAddr,
  mut conn: ClientConnection,
  alloc: AllocHandle,
) -> io::Result<ConnectHandshakeState> {
  let mut client_hello = Vec::new();
  while conn.wants_write() {
    conn.write_tls(&mut client_hello)?;
  }
  let domain = ip_domain(addr);
  if client_hello.is_empty() {
    let (sock, chain) = chain().with_handle_in(
      alloc,
      api::socket(domain, SockType::STREAM, SockProto::TCP),
      |sock, c| {
        let chain = c.push(api::connect(&sock, addr)).build();
        (sock, chain)
      },
    );
    return Ok(ConnectHandshakeState::ConnectOnly {
      sock,
      conn,
      chain: Box::new(chain),
    });
  }
  let (sock, chain) = chain().with_handle_in(
    alloc,
    api::socket(domain, SockType::STREAM, SockProto::TCP),
    |sock, c| {
      let chain = c
        .push(api::connect(&sock, addr))
        .push(api::send(&sock, client_hello, None))
        .build();
      (sock, chain)
    },
  );
  Ok(ConnectHandshakeState::Chain { sock, conn, chain: Box::new(chain) })
}

fn finish_connect_exchange(
  sock: Handle,
  conn: ClientConnection,
  out: ConnectExchangeOut,
) -> io::Result<Session<ClientConnection, TcpStream>> {
  let (sock_res, conn_res, (send_res, mut client_hello)) = out;
  sock_res.map_err(ErrorStdExt::into_io_error)?;
  conn_res.map_err(ErrorStdExt::into_io_error)?;
  let tcp = TcpStream::from(sock);
  match send_res.map_err(ErrorStdExt::into_io_error)? {
    0 => {
      Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write TLS bytes"))
    }
    n if n < client_hello.len() => {
      client_hello.drain(..n);
      let stream = TlsStream::from_parts(
        tcp,
        conn,
        Vec::new(),
        Vec::with_capacity(RECV_SIZE),
      );
      Ok(Session::with_pending_send(stream, client_hello))
    }
    _ => {
      client_hello.clear();
      let stream = TlsStream::from_parts(
        tcp,
        conn,
        client_hello,
        Vec::with_capacity(RECV_SIZE),
      );
      Ok(Session::new(stream))
    }
  }
}

fn finish_connect_only(
  sock: Handle,
  conn: ClientConnection,
  out: ConnectOnlyOut,
) -> io::Result<Session<ClientConnection, TcpStream>> {
  let (sock_res, conn_res) = out;
  sock_res.map_err(ErrorStdExt::into_io_error)?;
  conn_res.map_err(ErrorStdExt::into_io_error)?;
  Ok(Session::new(TlsStream::new(TcpStream::from(sock), conn)))
}

impl OpModel for ConnectHandshake {
  type Item = io::Result<ClientTlsStream>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    let Some(mut state) = self.state.take() else {
      panic!("TLS connect handshake polled after it was done");
    };
    loop {
      *state = match *state {
        ConnectHandshakeState::Init { addr, conn } => {
          let alloc = cx.alloc();
          match conn.and_then(|conn| start_connect_chain(addr, conn, alloc)) {
            Ok(next) => next,
            Err(err) => return Step::Done(Err(err), cx),
          }
        }
        ConnectHandshakeState::Chain { sock, conn, mut chain } => {
          match chain.poll(cx) {
            Step::Pending(p) => {
              *state = ConnectHandshakeState::Chain { sock, conn, chain };
              self.state = Some(state);
              return Step::Pending(p);
            }
            Step::Done(out, next_cx) => {
              cx = next_cx;
              match finish_connect_exchange(sock, conn, out) {
                Ok(session) => ConnectHandshakeState::Handshaking(session),
                Err(err) => return Step::Done(Err(err), cx),
              }
            }
          }
        }
        ConnectHandshakeState::ConnectOnly { sock, conn, mut chain } => {
          match chain.poll(cx) {
            Step::Pending(p) => {
              *state = ConnectHandshakeState::ConnectOnly { sock, conn, chain };
              self.state = Some(state);
              return Step::Pending(p);
            }
            Step::Done(out, next_cx) => {
              cx = next_cx;
              match finish_connect_only(sock, conn, out) {
                Ok(session) => ConnectHandshakeState::Handshaking(session),
                Err(err) => return Step::Done(Err(err), cx),
              }
            }
          }
        }
        ConnectHandshakeState::Handshaking(mut session) => {
          match session.poll_handshake(cx) {
            Step::Pending(p) => {
              *state = ConnectHandshakeState::Handshaking(session);
              self.state = Some(state);
              return Step::Pending(p);
            }
            Step::Done(result, next_cx) => {
              return Step::Done(
                result.map(|()| session.into_stream()),
                next_cx,
              );
            }
          }
        }
      };
    }
  }
}

/// Sends a buffer of plaintext. Yields the number of bytes sent, the
/// buffer and the stream.
#[must_use = "an operation does nothing until it is run or polled"]
pub struct Send<C, B, T = TcpStream> {
  running: Option<(Session<C, T>, B)>,
  written: usize,
}

impl<C, D, B, T> Send<C, B, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  pub(crate) const fn new(stream: TlsStream<C, T>, buf: B) -> Self {
    Self { running: Some((Session::new(stream), buf)), written: 0 }
  }
}

impl<C, D, B, T> OpModel for Send<C, B, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  B: AsRef<[u8]>,
  T: AsHandle + 'static,
{
  type Item = (io::Result<usize>, B, TlsStream<C, T>);

  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    let Some((mut session, buf)) = self.running.take() else {
      panic!("TLS send polled after it was done");
    };
    match session.poll_send(cx, buf.as_ref(), &mut self.written) {
      Step::Pending(p) => {
        self.running = Some((session, buf));
        Step::Pending(p)
      }
      Step::Done(result, next_cx) => {
        Step::Done((result, buf, session.into_stream()), next_cx)
      }
    }
  }
}

/// Receives plaintext into a buffer. Yields the number of bytes received,
/// the buffer and the stream.
#[must_use = "an operation does nothing until it is run or polled"]
pub struct Recv<C, B, T = TcpStream> {
  running: Option<(Session<C, T>, B)>,
}

impl<C, D, B, T> Recv<C, B, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  pub(crate) const fn new(stream: TlsStream<C, T>, buf: B) -> Self {
    Self { running: Some((Session::new(stream), buf)) }
  }
}

impl<C, D, B, T> OpModel for Recv<C, B, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  B: AsMut<[u8]>,
  T: AsHandle + 'static,
{
  type Item = (io::Result<usize>, B, TlsStream<C, T>);

  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    let Some((mut session, mut buf)) = self.running.take() else {
      panic!("TLS recv polled after it was done");
    };
    match session.poll_recv(cx, buf.as_mut()) {
      Step::Pending(p) => {
        self.running = Some((session, buf));
        Step::Pending(p)
      }
      Step::Done(result, next_cx) => {
        Step::Done((result, buf, session.into_stream()), next_cx)
      }
    }
  }
}

#[must_use = "an operation does nothing until it is run or polled"]
pub struct Shutdown<C, T = TcpStream> {
  session: Option<Session<C, T>>,
}

impl<C, D, T> Shutdown<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  pub(crate) fn new(mut stream: TlsStream<C, T>) -> Self {
    stream.conn.send_close_notify();
    Self { session: Some(Session::new(stream)) }
  }
}

impl<C, D, T> OpModel for Shutdown<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  type Item = io::Result<TlsStream<C, T>>;

  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    let Some(mut session) = self.session.take() else {
      panic!("TLS shutdown polled after it was done");
    };
    match session.poll_flush(cx) {
      Step::Pending(p) => {
        self.session = Some(session);
        Step::Pending(p)
      }
      Step::Done(result, next_cx) => {
        Step::Done(result.map(|()| session.into_stream()), next_cx)
      }
    }
  }
}
