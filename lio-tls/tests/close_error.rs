mod common;

use std::{
  io::{self, Read, Write},
  net::TcpListener,
  thread,
};

use lio::{
  ErrorStdExt, IoGlobalExt, Lio, LioOsExt, install_global, net::TcpStream,
};
use lio_tls::TlsConnector;

#[test]
fn handshake_fails_if_peer_closes_tcp_before_tls_handshake() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (_, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (mut tcp, _) = listener.accept()?;
    // Take the whole ClientHello before closing. Closing with unread data
    // sends a reset, which the client may see instead of the end of the
    // stream, depending on timing.
    let mut header = [0u8; 5];
    tcp.read_exact(&mut header)?;
    let mut body = vec![0u8; u16::from_be_bytes([header[3], header[4]]).into()];
    tcp.read_exact(&mut body)?;
    Ok(())
  });

  let Err(err) = common::block_on(&lio, async {
    let tcp = TcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    TlsConnector::new(client_cfg).connect("localhost", tcp).on_global().await
  }) else {
    panic!("TLS connection unexpectedly succeeded");
  };

  assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
  common::join_io(server)
}

#[test]
fn recv_reports_eof_when_peer_closes_without_application_data() -> io::Result<()>
{
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (mut tcp, _) = listener.accept()?;
    let mut conn =
      rustls::ServerConnection::new(server_cfg).map_err(io::Error::other)?;
    while conn.is_handshaking() {
      conn.complete_io(&mut tcp)?;
    }
    conn.send_close_notify();
    conn.write_tls(&mut tcp)?;
    tcp.flush()?;
    Ok(())
  });

  let (n, buf) = common::block_on(&lio, async {
    let tcp = TcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    let tls = TlsConnector::new(client_cfg)
      .connect("localhost", tcp)
      .on_global()
      .await?;
    let (result, buf, _tls) = tls.recv(vec![0; 64]).on_global().await;
    io::Result::Ok((result?, buf))
  })?;

  assert_eq!(n, 0);
  assert_eq!(buf.len(), 64);
  common::join_io(server)
}

#[test]
fn shutdown_sends_close_notify_to_peer() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (tcp, _) = listener.accept()?;
    let conn =
      rustls::ServerConnection::new(server_cfg).map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let mut buf = [0u8; 16];
    let n = tls.read(&mut buf)?;
    assert_eq!(n, 0);
    Ok(())
  });

  common::block_on(&lio, async {
    let tcp = TcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    let mut tls = TlsConnector::new(client_cfg)
      .connect("localhost", tcp)
      .on_global()
      .await?;
    assert!(!tls.connection_mut().is_handshaking());
    let _tls = tls.shutdown().on_global().await?;
    io::Result::Ok(())
  })?;

  common::join_io(server)
}

#[test]
fn handshake_error_flushes_tls_alert_to_peer() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();

  let listener = TcpListener::bind("127.0.0.1:0")?;
  let addr = listener.local_addr()?;
  let server = thread::spawn(move || {
    let (tcp, _) = listener.accept()?;
    let conn =
      rustls::ServerConnection::new(server_cfg).map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let mut buf = [0u8; 16];
    let err = tls.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    Ok(())
  });

  let Err(_err) = common::block_on(&lio, async {
    let tcp = TcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    TlsConnector::new(client_cfg)
      .connect("wrong.example", tcp)
      .on_global()
      .await
  }) else {
    panic!("TLS connection unexpectedly succeeded");
  };

  common::join_io(server)
}
