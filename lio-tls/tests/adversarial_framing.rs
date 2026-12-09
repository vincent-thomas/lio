mod common;

use std::{
  io::{self, Read, Write},
  net::{TcpListener, TcpStream},
  thread,
};

use lio::{
  ErrorStdExt, IoGlobalExt, Lio, LioOsExt, install_global,
  net::{TcpListener as LioTcpListener, TcpStream as LioTcpStream},
};
use lio_tls::{TlsAcceptor, TlsConnector};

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
fn client_handles_mid_handshake_eof() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (_server_cfg, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (mut tcp, _) = listener.accept()?;
    let mut buf = [0u8; 4096];
    let _ = tcp.read(&mut buf)?;
    // Send a truncated TLS handshake record header and close cleanly.
    tcp.write_all(&[0x16, 0x03, 0x03, 0x00, 0x20])?;
    let _ = tcp.shutdown(std::net::Shutdown::Write);
    Ok(())
  });

  let result = common::block_on(&lio, async {
    let tcp = LioTcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    TlsConnector::new(client_cfg).connect("localhost", tcp).on_global().await
  });

  let Err(err) = result else {
    panic!("truncated ServerHello must fail handshake");
  };
  assert!(
    matches!(
      err.kind(),
      io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
    ),
    "unexpected handshake error kind: {:?}",
    err.kind()
  );
  common::join_io(server)
}

#[test]
fn server_handles_mid_handshake_eof() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, _client_cfg) = common::configs();

  let listener = common::block_on(&lio, async {
    LioTcpListener::bind("127.0.0.1:0".parse().unwrap())
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)
  })?;
  let addr = common::block_on(&lio, async {
    listener.local_addr().on_global().await.map_err(ErrorStdExt::into_io_error)
  })?;
  let client = thread::spawn(move || {
    let mut tcp = TcpStream::connect(addr)?;
    // Send 3 bytes of a truncated ClientHello and close.
    tcp.write_all(&[0x16, 0x03, 0x01])?;
    Ok(())
  });

  let result = common::block_on(&lio, async {
    let (lio_tcp, _) = listener
      .accept()
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    TlsAcceptor::new(server_cfg).accept(lio_tcp).on_global().await
  });

  let Err(err) = result else {
    panic!("truncated ClientHello must fail handshake");
  };
  assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
  common::join_io(client)
}

#[test]
fn client_handles_corrupt_tls_record_during_handshake() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (_server_cfg, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (mut tcp, _) = listener.accept()?;
    let mut buf = [0u8; 64];
    let _ = tcp.read(&mut buf)?;
    tcp.write_all(b"NOT A VALID TLS RECORD AT ALL\r\n")?;
    Ok(())
  });

  let result = common::block_on(&lio, async {
    let tcp = LioTcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    TlsConnector::new(client_cfg).connect("localhost", tcp).on_global().await
  });

  assert!(result.is_err(), "corrupt TLS record must fail handshake");
  common::join_io(server)
}

#[test]
fn client_1_byte_framing_and_clean_shutdown() -> io::Result<()> {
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
    // Drain client's close_notify.
    let _ = tls.read(&mut buf);
    Ok(())
  });

  common::block_on(&lio, async {
    let tcp = LioTcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    let tls = TlsConnector::new(client_cfg)
      .connect("localhost", tcp)
      .on_global()
      .await?;
    let (result, _, tls) =
      tls.send(common::CLIENT_PING.to_vec()).on_global().await;
    result?;
    let (result, buf, tls) = tls.recv(vec![0; 64]).on_global().await;
    assert_eq!(&buf[..result?], common::SERVER_PONG);
    let _tcp = tls.shutdown().on_global().await?;
    io::Result::Ok(())
  })?;

  common::join_io(server)
}
