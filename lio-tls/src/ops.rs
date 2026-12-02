//! The TLS operations, as lio [models](lio::model).
//!
//! You get these from [`TlsConnector::connect`](crate::TlsConnector::connect),
//! [`TlsAcceptor::accept`](crate::TlsAcceptor::accept),
//! [`TlsStream::send`] and [`TlsStream::recv`], wrapped in an
//! [`Io`](lio::api::Io).
//!
//! Each holds the stream while it runs and hands it back when it is done.
//! Polled after that, each panics.

use std::io;
use std::net::SocketAddr;
use std::ops::DerefMut;

use lio::BufResult;
use lio::api::resource::{AsDescriptor, DirectResource};
use lio::api::{SockDomain, SockProto, SockType};
use lio::model::{Cx, OpModel, Step, Ticket};
use lio::net::TcpStream;
use rustls::{ClientConnection, ConnectionCommon, SideData};

use crate::{RECV_SIZE, Session, TlsStream, process_tls_bytes};

/// The TLS handshake. Yields the stream, ready for application data.
#[must_use = "an operation does nothing until it is run or polled"]
pub struct Handshake<C, T = TcpStream> {
  state: Option<Result<Session<C, T>, io::Error>>,
}

impl<C, D, T> Handshake<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsDescriptor + 'static,
{
  /// A handshake over `stream`, or, given an error, one that fails with
  /// it when polled.
  pub(crate) fn new(stream: io::Result<TlsStream<C, T>>) -> Self {
    Self { state: Some(stream.map(Session::new)) }
  }
}

impl<C, D, T> OpModel for Handshake<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsDescriptor + 'static,
{
  type Item = io::Result<TlsStream<C, T>>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    let Some(state) = self.state.take() else {
      panic!("TLS handshake polled after it was done");
    };
    let mut session = match state {
      Ok(session) => session,
      Err(err) => return Step::Done(Err(err)),
    };
    match session.poll_handshake(cx) {
      Step::Pending => {
        self.state = Some(Ok(session));
        Step::Pending
      }
      Step::Done(result) => Step::Done(result.map(|()| session.into_stream())),
    }
  }
}

type ConnectExchangeOut = (
  io::Result<()>,
  io::Result<()>,
  BufResult<usize, Vec<u8>>,
  BufResult<usize, Vec<u8>>,
  io::Result<DirectResource>,
);

type ConnectOnlyOut =
  (io::Result<()>, io::Result<()>, io::Result<DirectResource>);

enum ConnectHandshakeState {
  Init { addr: SocketAddr, conn: io::Result<ClientConnection> },
  Chain { conn: ClientConnection, ticket: Ticket<ConnectExchangeOut> },
  ConnectOnly { conn: ClientConnection, ticket: Ticket<ConnectOnlyOut> },
  Handshaking(Session<ClientConnection, DirectResource>),
}

#[must_use = "an operation does nothing until it is run or polled"]
pub struct ConnectHandshake {
  state: Option<ConnectHandshakeState>,
}

impl ConnectHandshake {
  pub(crate) fn new(
    addr: SocketAddr,
    conn: io::Result<ClientConnection>,
  ) -> Self {
    Self { state: Some(ConnectHandshakeState::Init { addr, conn }) }
  }
}

fn ip_domain(addr: SocketAddr) -> SockDomain {
  match addr {
    SocketAddr::V4(_) => SockDomain::IPV4,
    SocketAddr::V6(_) => SockDomain::IPV6,
  }
}

fn start_connect_chain(
  cx: &mut Cx<'_>,
  addr: SocketAddr,
  mut conn: ClientConnection,
) -> io::Result<ConnectHandshakeState> {
  let mut client_hello = Vec::new();
  while conn.wants_write() {
    conn.write_tls(&mut client_hello)?;
  }
  let domain = ip_domain(addr);
  if client_hello.is_empty() {
    let ticket = cx
      .chain()
      .socket(domain, SockType::STREAM, SockProto::TCP, |sock, c| {
        c.connect(&sock, addr).keep(sock)
      })
      .submit();
    return Ok(ConnectHandshakeState::ConnectOnly { conn, ticket });
  }
  let recv_buf = Vec::with_capacity(RECV_SIZE);
  let ticket = cx
    .chain()
    .socket(domain, SockType::STREAM, SockProto::TCP, |sock, c| {
      c.connect(&sock, addr)
        .send(&sock, client_hello, None)
        .recv(&sock, recv_buf, None)
        .keep(sock)
    })
    .submit();
  Ok(ConnectHandshakeState::Chain { conn, ticket })
}

fn finish_connect_exchange(
  mut conn: ClientConnection,
  out: ConnectExchangeOut,
) -> io::Result<Session<ClientConnection, DirectResource>> {
  let (
    sock_res,
    conn_res,
    (send_res, mut client_hello),
    (recv_res, recv_buf),
    kept,
  ) = out;
  sock_res?;
  conn_res?;
  let sock = kept?;
  match send_res? {
    0 => {
      Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write TLS bytes"))
    }
    n if n < client_hello.len() => {
      client_hello.drain(..n);
      let stream = TlsStream::from_parts(sock, conn, Vec::new(), recv_buf);
      Ok(Session::with_pending_send(stream, client_hello))
    }
    _ => {
      client_hello.clear();
      process_tls_bytes(&mut conn, recv_res, &recv_buf)?;
      let stream = TlsStream::from_parts(sock, conn, client_hello, recv_buf);
      Ok(Session::new(stream))
    }
  }
}

fn finish_connect_only(
  conn: ClientConnection,
  out: ConnectOnlyOut,
) -> io::Result<Session<ClientConnection, DirectResource>> {
  let (sock_res, conn_res, kept) = out;
  sock_res?;
  conn_res?;
  let sock = kept?;
  Ok(Session::new(TlsStream::new(sock, conn)))
}

impl OpModel for ConnectHandshake {
  type Item = io::Result<TlsStream<ClientConnection, DirectResource>>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    let Some(mut state) = self.state.take() else {
      panic!("TLS connect handshake polled after it was done");
    };
    loop {
      state = match state {
        ConnectHandshakeState::Init { addr, conn } => {
          match conn.and_then(|conn| start_connect_chain(cx, addr, conn)) {
            Ok(next) => next,
            Err(err) => return Step::Done(Err(err)),
          }
        }
        ConnectHandshakeState::Chain { conn, mut ticket } => {
          match ticket.poll(cx) {
            Step::Pending => {
              self.state = Some(ConnectHandshakeState::Chain { conn, ticket });
              return Step::Pending;
            }
            Step::Done(out) => match finish_connect_exchange(conn, out) {
              Ok(session) => ConnectHandshakeState::Handshaking(session),
              Err(err) => return Step::Done(Err(err)),
            },
          }
        }
        ConnectHandshakeState::ConnectOnly { conn, mut ticket } => {
          match ticket.poll(cx) {
            Step::Pending => {
              self.state =
                Some(ConnectHandshakeState::ConnectOnly { conn, ticket });
              return Step::Pending;
            }
            Step::Done(out) => match finish_connect_only(conn, out) {
              Ok(session) => ConnectHandshakeState::Handshaking(session),
              Err(err) => return Step::Done(Err(err)),
            },
          }
        }
        ConnectHandshakeState::Handshaking(mut session) => {
          match session.poll_handshake(cx) {
            Step::Pending => {
              self.state = Some(ConnectHandshakeState::Handshaking(session));
              return Step::Pending;
            }
            Step::Done(result) => {
              return Step::Done(result.map(|()| session.into_stream()));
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
  /// How much of the buffer rustls has taken.
  written: usize,
}

impl<C, D, B, T> Send<C, B, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsDescriptor + 'static,
{
  pub(crate) fn new(stream: TlsStream<C, T>, buf: B) -> Self {
    Self { running: Some((Session::new(stream), buf)), written: 0 }
  }
}

impl<C, D, B, T> OpModel for Send<C, B, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  B: AsRef<[u8]>,
  T: AsDescriptor + 'static,
{
  type Item = (io::Result<usize>, B, TlsStream<C, T>);

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    let Some((mut session, buf)) = self.running.take() else {
      panic!("TLS send polled after it was done");
    };
    match session.poll_send(cx, buf.as_ref(), &mut self.written) {
      Step::Pending => {
        self.running = Some((session, buf));
        Step::Pending
      }
      Step::Done(result) => Step::Done((result, buf, session.into_stream())),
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
  T: AsDescriptor + 'static,
{
  pub(crate) fn new(stream: TlsStream<C, T>, buf: B) -> Self {
    Self { running: Some((Session::new(stream), buf)) }
  }
}

impl<C, D, B, T> OpModel for Recv<C, B, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  B: AsMut<[u8]>,
  T: AsDescriptor + 'static,
{
  type Item = (io::Result<usize>, B, TlsStream<C, T>);

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    let Some((mut session, mut buf)) = self.running.take() else {
      panic!("TLS recv polled after it was done");
    };
    match session.poll_recv(cx, buf.as_mut()) {
      Step::Pending => {
        self.running = Some((session, buf));
        Step::Pending
      }
      Step::Done(result) => Step::Done((result, buf, session.into_stream())),
    }
  }
}
