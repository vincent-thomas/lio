//! The TLS operations run every way an lio operation does, not only as
//! futures.

mod common;

use std::{cell::RefCell, io, rc::Rc};

use lio::{
  ErrorStdExt, Io, IoGlobalExt, Lio, LioOsExt, install_global,
  model::{Cx, OpModel, Step},
  net::TcpStream,
  ready,
};
use lio_tls::{
  TlsConnector,
  ops::{Handshake, Recv, Send},
};
use rustls::ClientConnection;

#[test]
fn a_client_runs_on_callbacks_alone() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();
  let (addr, server) = common::spawn_ping_pong_server(server_cfg)?;

  let got = Rc::new(RefCell::new(None));
  let sink = Rc::clone(&got);
  let connector = TlsConnector::new(client_cfg);
  TcpStream::connect(addr).on_global().when_done(move |tcp| {
    let sink = Rc::clone(&sink);
    connector.connect("localhost", tcp.unwrap()).on_global().when_done(
      move |tls| {
        let sink = Rc::clone(&sink);
        tls.unwrap().send(common::CLIENT_PING.to_vec()).on_global().when_done(
          move |(result, _, tls)| {
            result.unwrap();
            let sink = Rc::clone(&sink);
            tls.recv(vec![0; 64]).on_global().when_done(
              move |(result, mut buf, _)| {
                buf.truncate(result.unwrap());
                *sink.borrow_mut() = Some(buf);
              },
            );
          },
        );
      },
    );
  });

  common::run_until(&lio, || got.borrow().is_some());
  assert_eq!(got.borrow().as_deref(), Some(common::SERVER_PONG));
  common::join_io(server)
}

/// Connects, says ping and reads the answer: the TLS operations, polled
/// from a model of our own.
enum PingPong<T> {
  Connecting(T, TlsConnector),
  Handshaking(Io<Handshake<ClientConnection>>),
  Sending(Io<Send<ClientConnection, Vec<u8>>>),
  Receiving(Io<Recv<ClientConnection, Vec<u8>>>),
}

impl<T: OpModel<Item = lio::Result<TcpStream>>> OpModel for PingPong<T> {
  type Item = io::Result<Vec<u8>>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      *self = match self {
        PingPong::Connecting(connect, connector) => {
          match ready!(cx, *connect) {
            Ok(tcp) => {
              PingPong::Handshaking(connector.connect("localhost", tcp))
            }
            Err(err) => return Step::Done(Err(err.into_io_error()), cx),
          }
        }
        PingPong::Handshaking(handshake) => match ready!(cx, *handshake) {
          Ok(tls) => PingPong::Sending(tls.send(common::CLIENT_PING.to_vec())),
          Err(err) => return Step::Done(Err(err), cx),
        },
        PingPong::Sending(send) => match ready!(cx, *send) {
          (Ok(_), _, tls) => PingPong::Receiving(tls.recv(vec![0; 64])),
          (Err(err), _, _) => return Step::Done(Err(err), cx),
        },
        PingPong::Receiving(recv) => {
          let (result, mut buf, _) = ready!(cx, *recv);
          return Step::Done(
            result.map(|n| {
              buf.truncate(n);
              buf
            }),
            cx,
          );
        }
      };
    }
  }
}

#[test]
fn a_model_of_ours_polls_the_tls_operations() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let (server_cfg, client_cfg) = common::configs();
  let (addr, server) = common::spawn_ping_pong_server(server_cfg)?;

  let got = Rc::new(RefCell::new(None));
  let sink = Rc::clone(&got);
  let model = PingPong::Connecting(
    TcpStream::connect(addr),
    TlsConnector::new(client_cfg),
  );
  Io::new(model)
    .with_lio(&lio)
    .when_done(move |result| *sink.borrow_mut() = Some(result));

  common::run_until(&lio, || got.borrow().is_some());
  let Some(got) = got.take() else { unreachable!("waited for it above") };
  assert_eq!(got?, common::SERVER_PONG);
  common::join_io(server)
}

#[test]
fn recv_into_an_empty_buffer_yields_nothing_at_once() -> io::Result<()> {
  let lio = Lio::new(64).map_err(ErrorStdExt::into_io_error)?;
  let _guard = install_global(lio.clone());
  let (server_cfg, client_cfg) = common::configs();
  let (addr, server) = common::spawn_ping_pong_server(server_cfg)?;

  common::block_on(&lio, async {
    let tcp = TcpStream::connect(addr)
      .on_global()
      .await
      .map_err(ErrorStdExt::into_io_error)?;
    let tls = TlsConnector::new(client_cfg)
      .connect("localhost", tcp)
      .on_global()
      .await?;
    let (result, _, tls) = tls.recv(Vec::new()).on_global().await;
    assert_eq!(result?, 0);

    // The session is still whole.
    let (result, _, tls) =
      tls.send(common::CLIENT_PING.to_vec()).on_global().await;
    result?;
    let (result, buf, _tls) = tls.recv(vec![0; 64]).on_global().await;
    assert_eq!(&buf[..result?], common::SERVER_PONG);
    io::Result::Ok(())
  })?;
  common::join_io(server)
}
