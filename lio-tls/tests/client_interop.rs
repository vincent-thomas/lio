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
fn lio_tls_client_interoperates_with_rustls_server() -> io::Result<()> {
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

    let mut buf = [0; 64];
    let n = tls.read(&mut buf)?;
    assert_eq!(&buf[..n], common::CLIENT_PING);
    tls.write_all(common::SERVER_PONG)?;
    tls.flush()?;
    Ok(())
  });

  common::block_on(&lio, async {
    let tcp = TcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    let tls = TlsConnector::new(client_cfg)
      .connect("localhost", tcp)
      .on_global()
      .await?;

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
