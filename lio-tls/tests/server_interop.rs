mod common;

use std::{
  io::{self, Read, Write},
  net::TcpStream as StdTcpStream,
  thread,
};

use lio::{
  ErrorStdExt, IoGlobalExt, Lio, LioOsExt, install_global, net::TcpListener,
};
use lio_tls::TlsAcceptor;
use rustls::pki_types::ServerName;

#[test]
fn rustls_client_interoperates_with_lio_tls_server() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();

  let listener = common::block_on(&lio, async {
    TcpListener::bind("127.0.0.1:0".parse().unwrap())
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)
  })?;
  let addr = common::block_on(&lio, async {
    listener.local_addr().on_global().await.map_err(ErrorStdExt::into_io_error)
  })?;

  let client = thread::spawn(move || {
    let tcp = StdTcpStream::connect(addr)?;
    let conn = rustls::ClientConnection::new(
      client_cfg,
      ServerName::try_from("localhost").unwrap(),
    )
    .map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    tls.write_all(common::CLIENT_PING)?;
    tls.flush()?;

    let mut buf = [0; 64];
    let n = tls.read(&mut buf)?;
    assert_eq!(&buf[..n], common::SERVER_PONG);
    Ok(())
  });

  common::block_on(&lio, async {
    let (tcp, _) = listener
      .accept()
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    let tls = TlsAcceptor::new(server_cfg).accept(tcp).on_global().await?;
    let (result, buf, tls) = tls.recv(vec![0; 64]).on_global().await;
    assert_eq!(&buf[..result?], common::CLIENT_PING);
    let (result, _, _tls) =
      tls.send(common::SERVER_PONG.to_vec()).on_global().await;
    assert_eq!(result?, common::SERVER_PONG.len());
    io::Result::Ok(())
  })?;

  common::join_io(client)
}
