mod common;

use std::{
  cell::RefCell,
  io::{self, Read, Write},
  net::{SocketAddr, TcpListener, TcpStream},
  rc::Rc,
  thread,
};

use lio::{
  ErrorStdExt, IoGlobalExt, Lio, LioOsExt,
  backend::{Checked, OpMask, testing::ScriptedBackend},
  install_global,
};
use lio_tls::TlsConnector;

struct OneByteIo(TcpStream);

impl Read for OneByteIo {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    let len = buf.len().min(1);
    self.0.read(&mut buf[..len])
  }
}

impl Write for OneByteIo {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    self.0.write(&buf[..buf.len().min(1)])
  }

  fn flush(&mut self) -> io::Result<()> {
    self.0.flush()
  }
}

#[test]
fn connect_addr_completes_handshake_and_ping_pong() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();
  let (addr, server) = common::spawn_ping_pong_server(server_cfg)?;

  common::block_on(&lio, async {
    let tls = TlsConnector::new(client_cfg)
      .connect_addr("localhost", addr)
      .on_global()
      .await?;
    let _transport = tls.transport();
    assert!(!tls.connection().is_handshaking());

    let (result, _, tls) =
      tls.send(common::CLIENT_PING.to_vec()).on_global().await;
    assert_eq!(result?, common::CLIENT_PING.len());

    let (result, buf, _tls) = tls.recv(vec![0; 64]).on_global().await;
    let n = result?;
    assert_eq!(&buf[..n], common::SERVER_PONG);
    io::Result::Ok(())
  })?;

  common::join_io(server)
}

#[test]
fn connect_addr_large_payload_round_trip() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();
  let payload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
  let expected = payload.clone();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (tcp, _) = listener.accept()?;
    let conn =
      rustls::ServerConnection::new(server_cfg).map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);

    let mut got = vec![0; expected.len()];
    tls.read_exact(&mut got)?;
    assert_eq!(got, expected);
    tls.write_all(&got)?;
    tls.flush()?;
    Ok(())
  });

  common::block_on(&lio, async {
    let tls = TlsConnector::new(client_cfg)
      .connect_addr("localhost", addr)
      .on_global()
      .await?;
    let (result, payload, mut tls) = tls.send(payload).on_global().await;
    assert_eq!(result?, payload.len());

    let mut got = Vec::with_capacity(payload.len());
    let mut buf = vec![0; 8192];
    while got.len() < payload.len() {
      let (result, back, back_tls) = tls.recv(buf).on_global().await;
      let n = result?;
      assert!(n > 0);
      got.extend_from_slice(&back[..n]);
      (buf, tls) = (back, back_tls);
    }
    assert_eq!(got, payload);
    io::Result::Ok(())
  })?;

  common::join_io(server)
}

#[test]
fn connect_addr_rejects_invalid_dns_name_without_io() -> io::Result<()> {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8)
    .map_err(ErrorStdExt::into_io_error)?;
  let (_, client_cfg) = common::configs();
  let addr: SocketAddr = "127.0.0.1:443".parse().unwrap();

  let done = Rc::new(RefCell::new(None));
  let sink = Rc::clone(&done);
  TlsConnector::new(client_cfg)
    .connect_addr("", addr)
    .with_lio(&lio)
    .when_done(move |res| *sink.borrow_mut() = Some(res));

  lio.try_run().map_err(ErrorStdExt::into_io_error)?;
  assert!(backend.pushed().is_empty());
  let err = match done.borrow_mut().take().unwrap() {
    Ok(_) => panic!("connect_addr unexpectedly succeeded"),
    Err(err) => err,
  };
  assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
  Ok(())
}

#[test]
fn connect_addr_reports_connection_refused() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (_, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  drop(listener);

  let err = match common::block_on(&lio, async {
    TlsConnector::new(client_cfg)
      .connect_addr("localhost", addr)
      .on_global()
      .await
  }) {
    Ok(_) => panic!("connect_addr unexpectedly succeeded"),
    Err(err) => err,
  };
  assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
  Ok(())
}

#[test]
fn connect_addr_handles_fragmented_server_handshake() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (tcp, _) = listener.accept()?;
    tcp.set_nodelay(true)?;
    let conn =
      rustls::ServerConnection::new(server_cfg).map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, OneByteIo(tcp));

    let mut buf = [0; 64];
    let n = tls.read(&mut buf)?;
    assert_eq!(&buf[..n], common::CLIENT_PING);
    tls.write_all(common::SERVER_PONG)?;
    tls.flush()?;
    Ok(())
  });

  common::block_on(&lio, async {
    let tls = TlsConnector::new(client_cfg)
      .connect_addr("localhost", addr)
      .on_global()
      .await?;
    let (result, _, tls) =
      tls.send(common::CLIENT_PING.to_vec()).on_global().await;
    result?;
    let (result, buf, _tls) = tls.recv(vec![0; 64]).on_global().await;
    assert_eq!(&buf[..result?], common::SERVER_PONG);
    io::Result::Ok(())
  })?;

  common::join_io(server)
}

#[test]
fn connect_addr_resumes_after_short_client_hello_send() -> io::Result<()> {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 16)
    .map_err(ErrorStdExt::into_io_error)?;
  let (_, client_cfg) = common::configs();
  let addr: SocketAddr = "127.0.0.1:443".parse().unwrap();

  let done = Rc::new(RefCell::new(None));
  let sink = Rc::clone(&done);
  TlsConnector::new(client_cfg)
    .connect_addr("localhost", addr)
    .with_lio(&lio)
    .when_done(move |res| *sink.borrow_mut() = Some(res));

  lio.try_run().map_err(ErrorStdExt::into_io_error)?;
  let sock_id = backend.in_flight()[0];
  assert_eq!(backend.op_meta(sock_id).map(|m| m.mask), Some(OpMask::SOCKET));
  backend.complete_ok(sock_id, 42);
  lio.try_run().map_err(ErrorStdExt::into_io_error)?;

  let conn_id = backend.in_flight()[0];
  assert_eq!(backend.op_meta(conn_id).map(|m| m.mask), Some(OpMask::CONNECT));
  backend.complete_ok(conn_id, 0);
  lio.try_run().map_err(ErrorStdExt::into_io_error)?;

  let first_send = backend.in_flight()[0];
  assert_eq!(backend.op_meta(first_send).map(|m| m.mask), Some(OpMask::SEND));
  backend.complete_ok(first_send, 1);
  lio.try_run().map_err(ErrorStdExt::into_io_error)?;

  let next_id = backend.in_flight()[0];
  assert_eq!(backend.op_meta(next_id).map(|m| m.mask), Some(OpMask::SEND));

  let mut saw_recv = false;
  for _ in 0..4096 {
    let id = backend.in_flight()[0];
    match backend.op_meta(id).map(|m| m.mask) {
      Some(OpMask::SEND) => {
        backend.complete_ok(id, 1);
        lio.try_run().map_err(ErrorStdExt::into_io_error)?;
      }
      Some(OpMask::RECV) => {
        saw_recv = true;
        backend.complete_ok(id, 0);
        lio.try_run().map_err(ErrorStdExt::into_io_error)?;
        break;
      }
      other => panic!("unexpected op: {other:?}"),
    }
  }
  assert!(saw_recv);

  let err = match done.borrow_mut().take().unwrap() {
    Ok(_) => panic!("connect_addr unexpectedly succeeded after EOF"),
    Err(err) => err,
  };
  assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
  Ok(())
}
