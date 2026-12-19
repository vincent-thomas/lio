//! TLS support for lio using rustls.
//!
//! Every TLS operation here is a lio [model](lio_core::model): the handshake,
//! [`send`](TlsStream::send) and [`recv`](TlsStream::recv) each return an
//! [`Io`], so they run every way an lio operation does. They can be
//! awaited, given a callback with [`when_done`](Io::when_done), sent to a
//! channel, bound to a driver with [`with_lio`](Io::with_lio), or polled
//! from a model of your own.
//!
//! An operation takes the [`TlsStream`] by value and hands it back with its
//! result, the way lio hands back a buffer. One session therefore has one
//! operation at a time, which TLS requires: two writes in flight together
//! would interleave their records. An operation dropped before it is done
//! drops the stream with it, since a record cut off half way has left the
//! session unusable.
//!
//! # Example (Client)
//!
//! ```no_run
//! use lio::{ErrorStdExt, Lio};
//! use lio::net::TcpStream;
//! use lio_tls::TlsConnector;
//! use std::{net::SocketAddr, sync::Arc};
//!
//! async fn example(lio: &Lio) -> std::io::Result<()> {
//!     let connector = TlsConnector::new(Arc::new(client_config()));
//!     let addr: SocketAddr = "93.184.216.34:443".parse().unwrap();
//!     let tcp = TcpStream::connect(addr)
//!         .with_lio(lio)
//!         .await
//!         .map_err(ErrorStdExt::into_io_error)?;
//!     let tls = connector.connect("example.com", tcp).with_lio(lio).await?;
//!
//!     let request = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n".to_vec();
//!     let (result, _request, tls) = tls.send(request).with_lio(lio).await;
//!     result?;
//!     let (result, buf, _tls) = tls.recv(vec![0u8; 4096]).with_lio(lio).await;
//!     let n = result?;
//!     println!("{}", String::from_utf8_lossy(&buf[..n]));
//!     Ok(())
//! }
//!
//! fn client_config() -> rustls::ClientConfig {
//!     // ... configure rustls
//!     todo!()
//! }
//! ```
//!
//! # Example (without async)
//!
//! ```no_run
//! use lio::Lio;
//! use lio_tls::ClientTlsStream;
//!
//! fn ping(lio: &Lio, tls: ClientTlsStream) {
//!     let lio2 = lio.clone();
//!     tls.send(b"ping".to_vec()).with_lio(lio).when_done(move |(result, _, tls)| {
//!         if result.is_ok() {
//!             tls.recv(vec![0; 64]).with_lio(&lio2).when_done(|(result, buf, _tls)| {
//!                 if let Ok(n) = result {
//!                     println!("{}", String::from_utf8_lossy(&buf[..n]));
//!                 }
//!             });
//!         }
//!     });
//! }
//! ```

#![deny(clippy::unwrap_used, clippy::expect_used)]

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::ops::DerefMut;
use std::sync::Arc;

use lio_core::model::{Cx, OpModel, Step};
use lio_core::{AsHandle, ErrorKind, Handle, Io, ready};
use rustls::{
  ClientConfig, ClientConnection, ConnectionCommon, ServerConfig,
  ServerConnection, SideData,
};

mod handshake_state;
pub mod ops;

use ops::{ConnectHandshake, Handshake, Recv, Send, Shutdown};

const RECV_SIZE: usize = 16 * 1024;

/// A TLS connector for establishing client TLS connections.
pub struct TlsConnector {
  config: Arc<ClientConfig>,
}

impl TlsConnector {
  /// Creates a new TLS connector with the given configuration.
  pub const fn new(config: Arc<ClientConfig>) -> Self {
    Self { config }
  }

  fn build_client_connection(
    &self,
    domain: &str,
  ) -> io::Result<ClientConnection> {
    let server_name =
      rustls::pki_types::ServerName::try_from(domain.to_owned()).map_err(
        |_| io::Error::new(io::ErrorKind::InvalidInput, "invalid DNS name"),
      )?;
    ClientConnection::new(self.config.clone(), server_name)
      .map_err(io::Error::other)
  }

  /// Performs the client handshake over `stream`, for the server named
  /// `domain`.
  ///
  /// A `domain` that is not a valid DNS name or IP address fails the
  /// operation with [`io::ErrorKind::InvalidInput`], without any I/O.
  pub fn connect<T: AsHandle + 'static>(
    &self,
    domain: &str,
    stream: T,
  ) -> Io<Handshake<ClientConnection, T>> {
    let conn = self.build_client_connection(domain);
    Io::new(Handshake::new(conn.map(|conn| TlsStream::new(stream, conn))))
  }

  /// Fails with [`io::ErrorKind::InvalidInput`] without I/O when `domain` is
  /// not a valid DNS name or IP address.
  pub fn connect_addr(
    &self,
    domain: &str,
    addr: SocketAddr,
  ) -> Io<ConnectHandshake> {
    Io::new(ConnectHandshake::new(addr, self.build_client_connection(domain)))
  }
}

/// A TLS acceptor for establishing server TLS connections.
pub struct TlsAcceptor {
  config: Arc<ServerConfig>,
}

impl TlsAcceptor {
  /// Creates a new TLS acceptor with the given configuration.
  pub const fn new(config: Arc<ServerConfig>) -> Self {
    Self { config }
  }

  /// Performs the server handshake over `stream`.
  pub fn accept<T: AsHandle + 'static>(
    &self,
    stream: T,
  ) -> Io<Handshake<ServerConnection, T>> {
    let conn =
      ServerConnection::new(self.config.clone()).map_err(io::Error::other);
    Io::new(Handshake::new(conn.map(|conn| TlsStream::new(stream, conn))))
  }
}

/// A TLS session over a stream transport.
///
/// `C` is the rustls connection: [`ClientConnection`] for a
/// [`ClientTlsStream`], [`ServerConnection`] for a [`ServerTlsStream`].
pub struct TlsStream<C, T = Handle> {
  transport: T,
  conn: C,
  /// Kept between sends and receives so that they do not allocate. Empty
  /// while an operation on the socket holds it.
  send_buf: Vec<u8>,
  recv_buf: Vec<u8>,
}

/// A TLS client stream.
pub type ClientTlsStream<T = Handle> = TlsStream<ClientConnection, T>;

/// A TLS server stream.
pub type ServerTlsStream<T = Handle> = TlsStream<ServerConnection, T>;

impl<C, T> TlsStream<C, T> {
  fn new(transport: T, conn: C) -> Self {
    Self::from_parts(transport, conn, Vec::new(), Vec::with_capacity(RECV_SIZE))
  }

  pub(crate) const fn from_parts(
    transport: T,
    conn: C,
    send_buf: Vec<u8>,
    recv_buf: Vec<u8>,
  ) -> Self {
    Self { transport, conn, send_buf, recv_buf }
  }

  pub const fn transport(&self) -> &T {
    &self.transport
  }

  /// Returns a reference to the rustls connection, to read what the
  /// handshake agreed on (the protocol version, ALPN, the peer's
  /// certificates).
  pub const fn connection(&self) -> &C {
    &self.conn
  }

  pub const fn connection_mut(&mut self) -> &mut C {
    &mut self.conn
  }
}

impl<C, T> TlsStream<C, T> {
  pub const fn get_ref(&self) -> &T {
    &self.transport
  }
}

impl<C, D, T> TlsStream<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  /// Sends all of `buf` as plaintext over the TLS session.
  ///
  /// The operation yields the number of bytes sent, `buf` and the stream.
  /// It is done once the encrypted bytes have been handed to the socket.
  pub fn send<B: AsRef<[u8]>>(self, buf: B) -> Io<Send<C, B, T>> {
    Io::new(Send::new(self, buf))
  }

  /// Receives plaintext into `buf`, filling it from the start.
  ///
  /// The operation yields the number of bytes received, `buf` and the
  /// stream. Zero bytes means the peer closed the session with a
  /// `close_notify` (or that `buf` is empty).
  pub fn recv<B: AsMut<[u8]>>(self, buf: B) -> Io<Recv<C, B, T>> {
    Io::new(Recv::new(self, buf))
  }

  pub fn shutdown(self) -> Io<Shutdown<C, T>> {
    Io::new(Shutdown::new(self))
  }
}

macro_rules! tri {
  ($cx:ident, $result:expr) => {
    match $result {
      Ok(value) => value,
      Err(err) => return Step::Done(Err(err), $cx),
    }
  };
}

// std::io::Error::from_raw_os_error takes usize on UEFI, i32 elsewhere.
#[allow(clippy::useless_conversion)]
pub(crate) fn into_io_error(err: lio_core::Error) -> io::Error {
  err.raw_os_error().and_then(|code| code.try_into().ok()).map_or_else(
    || io::Error::from(to_io_error_kind(err.kind())),
    io::Error::from_raw_os_error,
  )
}

fn to_io_error_kind(kind: ErrorKind) -> io::ErrorKind {
  match kind {
    ErrorKind::NotFound => io::ErrorKind::NotFound,
    ErrorKind::PermissionDenied => io::ErrorKind::PermissionDenied,
    ErrorKind::ConnectionRefused => io::ErrorKind::ConnectionRefused,
    ErrorKind::ConnectionReset => io::ErrorKind::ConnectionReset,
    ErrorKind::HostUnreachable => io::ErrorKind::HostUnreachable,
    ErrorKind::NetworkUnreachable => io::ErrorKind::NetworkUnreachable,
    ErrorKind::ConnectionAborted => io::ErrorKind::ConnectionAborted,
    ErrorKind::NotConnected => io::ErrorKind::NotConnected,
    ErrorKind::AddrInUse => io::ErrorKind::AddrInUse,
    ErrorKind::AddrNotAvailable => io::ErrorKind::AddrNotAvailable,
    ErrorKind::NetworkDown => io::ErrorKind::NetworkDown,
    ErrorKind::BrokenPipe => io::ErrorKind::BrokenPipe,
    ErrorKind::AlreadyExists => io::ErrorKind::AlreadyExists,
    ErrorKind::WouldBlock => io::ErrorKind::WouldBlock,
    ErrorKind::NotADirectory => io::ErrorKind::NotADirectory,
    ErrorKind::IsADirectory => io::ErrorKind::IsADirectory,
    ErrorKind::DirectoryNotEmpty => io::ErrorKind::DirectoryNotEmpty,
    ErrorKind::ReadOnlyFilesystem => io::ErrorKind::ReadOnlyFilesystem,
    ErrorKind::StaleNetworkFileHandle => io::ErrorKind::StaleNetworkFileHandle,
    ErrorKind::InvalidInput => io::ErrorKind::InvalidInput,
    ErrorKind::InvalidData => io::ErrorKind::InvalidData,
    ErrorKind::TimedOut => io::ErrorKind::TimedOut,
    ErrorKind::WriteZero => io::ErrorKind::WriteZero,
    ErrorKind::StorageFull => io::ErrorKind::StorageFull,
    ErrorKind::NotSeekable => io::ErrorKind::NotSeekable,
    ErrorKind::QuotaExceeded => io::ErrorKind::QuotaExceeded,
    ErrorKind::FileTooLarge => io::ErrorKind::FileTooLarge,
    ErrorKind::ResourceBusy => io::ErrorKind::ResourceBusy,
    ErrorKind::ExecutableFileBusy => io::ErrorKind::ExecutableFileBusy,
    ErrorKind::Deadlock => io::ErrorKind::Deadlock,
    ErrorKind::CrossesDevices => io::ErrorKind::CrossesDevices,
    ErrorKind::TooManyLinks => io::ErrorKind::TooManyLinks,
    ErrorKind::InvalidFilename => io::ErrorKind::InvalidFilename,
    ErrorKind::ArgumentListTooLong => io::ErrorKind::ArgumentListTooLong,
    ErrorKind::Interrupted | ErrorKind::Cancelled => io::ErrorKind::Interrupted,
    ErrorKind::Unsupported => io::ErrorKind::Unsupported,
    ErrorKind::UnexpectedEof => io::ErrorKind::UnexpectedEof,
    ErrorKind::OutOfMemory => io::ErrorKind::OutOfMemory,
    ErrorKind::Other => io::ErrorKind::Other,
  }
}

pub(crate) fn process_tls_bytes<C, D>(
  conn: &mut C,
  result: lio_core::Result<usize>,
  buf: &[u8],
) -> io::Result<()>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
{
  let n = result.map_err(into_io_error)?;
  if n == 0 {
    return Err(io::Error::new(
      io::ErrorKind::UnexpectedEof,
      "connection closed",
    ));
  }
  let mut tls = &buf[..n];
  while !tls.is_empty() {
    if conn.read_tls(&mut tls)? == 0 {
      break;
    }
    conn.process_new_packets().map_err(io::Error::other)?;
  }
  Ok(())
}

struct Session<C, T = Handle> {
  stream: TlsStream<C, T>,
  sending: Option<Io<lio_core::api::ops::Send<Vec<u8>>>>,
  receiving: Option<Io<lio_core::api::ops::Recv<Vec<u8>>>>,
  pending_err: Option<io::Error>,
}

impl<C, D, T> Session<C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  const fn new(stream: TlsStream<C, T>) -> Self {
    Self { stream, sending: None, receiving: None, pending_err: None }
  }

  fn with_pending_send(stream: TlsStream<C, T>, chunk: Vec<u8>) -> Self {
    let sending = Some(lio_core::api::send(&stream.transport, chunk, None));
    Self { stream, sending, receiving: None, pending_err: None }
  }

  fn into_stream(self) -> TlsStream<C, T> {
    self.stream
  }

  fn poll_flush<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, io::Result<()>> {
    loop {
      if let Some(sending) = &mut self.sending {
        let (result, mut chunk) = ready!(cx, *sending);
        self.sending = None;
        match tri!(cx, result.map_err(into_io_error)) {
          0 => {
            return Step::Done(
              Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write TLS bytes",
              )),
              cx,
            );
          }
          n if n < chunk.len() => {
            chunk.drain(..n);
            self.sending =
              Some(lio_core::api::send(&self.stream.transport, chunk, None));
            continue;
          }
          _ => {
            chunk.clear();
            self.stream.send_buf = chunk;
          }
        }
      }
      if !self.stream.conn.wants_write() {
        return Step::Done(Ok(()), cx);
      }
      let mut chunk = std::mem::take(&mut self.stream.send_buf);
      while self.stream.conn.wants_write() {
        tri!(cx, self.stream.conn.write_tls(&mut chunk));
      }
      self.sending =
        Some(lio_core::api::send(&self.stream.transport, chunk, None));
    }
  }

  fn poll_pending_err<'a>(
    &mut self,
    mut cx: Cx<'a>,
  ) -> Step<'a, io::Result<()>> {
    let _ = ready!(cx, SessionFlush(self));
    let Some(err) = self.pending_err.take() else {
      unreachable!("poll_pending_err called without pending_err");
    };
    Step::Done(Err(err), cx)
  }

  fn poll_fill<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, io::Result<()>> {
    let receiving = self.receiving.get_or_insert_with(|| {
      let mut buf = std::mem::take(&mut self.stream.recv_buf);
      buf.clear();
      buf.reserve(RECV_SIZE);
      lio_core::api::recv(&self.stream.transport, buf, None)
    });
    let (result, buf) = ready!(cx, *receiving);
    self.receiving = None;
    let processed = process_tls_bytes(&mut self.stream.conn, result, &buf);
    self.stream.recv_buf = buf;
    if let Err(err) = processed {
      if self.stream.conn.wants_write() {
        self.pending_err = Some(err);
        return self.poll_pending_err(cx);
      }
      return Step::Done(Err(err), cx);
    }
    Step::Done(Ok(()), cx)
  }

  fn poll_handshake<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, io::Result<()>> {
    if self.pending_err.is_some() {
      return self.poll_pending_err(cx);
    }
    loop {
      tri!(cx, ready!(cx, SessionFlush(self)));
      match handshake_state::decide_handshake_step(
        self.stream.conn.is_handshaking(),
        self.stream.conn.wants_read(),
      ) {
        handshake_state::HandshakeStep::Complete => {
          return Step::Done(Ok(()), cx);
        }
        handshake_state::HandshakeStep::UnexpectedEof => {
          return Step::Done(
            Err(io::Error::new(
              io::ErrorKind::UnexpectedEof,
              "peer closed the TLS session during the handshake",
            )),
            cx,
          );
        }
        handshake_state::HandshakeStep::ReadMore => {}
      }
      tri!(cx, ready!(cx, SessionFill(self)));
    }
  }

  fn poll_send<'a>(
    &mut self,
    mut cx: Cx<'a>,
    data: &[u8],
    written: &mut usize,
  ) -> Step<'a, io::Result<usize>> {
    loop {
      tri!(cx, ready!(cx, SessionFlush(self)));
      let Some(rest) = data.get(*written..).filter(|rest| !rest.is_empty())
      else {
        return Step::Done(Ok(*written), cx);
      };
      match tri!(cx, self.stream.conn.writer().write(rest)) {
        0 => {
          return Step::Done(
            Err(io::Error::new(
              io::ErrorKind::WriteZero,
              "rustls took no plaintext",
            )),
            cx,
          );
        }
        n => *written += n,
      }
    }
  }

  fn poll_recv<'a>(
    &mut self,
    mut cx: Cx<'a>,
    buf: &mut [u8],
  ) -> Step<'a, io::Result<usize>> {
    if buf.is_empty() {
      return Step::Done(Ok(0), cx);
    }
    if self.pending_err.is_some() {
      return match self.poll_pending_err(cx) {
        Step::Pending(p) => Step::Pending(p),
        Step::Done(res, next_cx) => Step::Done(res.map(|()| 0), next_cx),
      };
    }
    loop {
      if self.receiving.is_none() {
        match self.stream.conn.reader().read(buf) {
          Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
          done => return Step::Done(done, cx),
        }
        tri!(cx, ready!(cx, SessionFlush(self)));
      }
      tri!(cx, ready!(cx, SessionFill(self)));
    }
  }
}

struct SessionFlush<'s, C, T>(&'s mut Session<C, T>);

impl<C, D, T> OpModel for SessionFlush<'_, C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  type Item = io::Result<()>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.0.poll_flush(cx)
  }
}

struct SessionFill<'s, C, T>(&'s mut Session<C, T>);

impl<C, D, T> OpModel for SessionFill<'_, C, T>
where
  C: DerefMut<Target = ConnectionCommon<D>>,
  D: SideData,
  T: AsHandle + 'static,
{
  type Item = io::Result<()>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.0.poll_fill(cx)
  }
}

#[cfg(test)]
mod tests {
  use super::{TlsAcceptor, TlsConnector};
  use rustls::pki_types::{CertificateDer, PrivateKeyDer};
  use std::sync::Arc;

  fn init_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
  }

  fn generate_test_certs()
  -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    init_crypto();
    let cert =
      rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into());
    let cert = vec![CertificateDer::from(cert.cert.der().to_vec())];
    (cert, key)
  }

  #[test]
  fn connector_and_acceptor_can_be_constructed() {
    let (certs, key) = generate_test_certs();
    let root_cert = certs[0].clone();

    let server_cfg = rustls::ServerConfig::builder()
      .with_no_client_auth()
      .with_single_cert(certs, key)
      .unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(root_cert).unwrap();
    let client_cfg = rustls::ClientConfig::builder()
      .with_root_certificates(roots)
      .with_no_client_auth();

    let _acceptor = TlsAcceptor::new(Arc::new(server_cfg));
    let _connector = TlsConnector::new(Arc::new(client_cfg));
  }
}
