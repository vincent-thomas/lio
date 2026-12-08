#![allow(
  clippy::similar_names,
  clippy::items_after_statements,
  clippy::option_if_let_else
)]
#![cfg(all(feature = "backend_impls", unix))]

mod common;

use std::path::PathBuf;

use common::{poll_local, poll_recv};
use lio::{
  ErrorKind, IoStdExt, Lio, LioOsExt, Reason,
  net::{UnixListener, UnixStream},
};

struct SocketPath(PathBuf);

impl SocketPath {
  fn new(name: &str) -> Self {
    let path = std::env::temp_dir()
      .join(format!("lio-{name}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    Self(path)
  }
}

impl Drop for SocketPath {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(&self.0);
  }
}

#[test]
fn stream_round_trip() {
  let mut lio = Lio::new(64).unwrap();
  let path = SocketPath::new("round-trip");

  let listener =
    UnixListener::bind(lio::path(&path.0)).unwrap().with_lio(&lio).send_local();
  let listener = poll_local(&mut lio, &listener).unwrap();

  let accept = listener.accept().with_lio(&lio).send_local();
  let connect = UnixStream::connect(lio::path(&path.0))
    .unwrap()
    .with_lio(&lio)
    .send_local();
  let client = poll_local(&mut lio, &connect).unwrap();
  let server = poll_local(&mut lio, &accept).unwrap();

  let mut send = client.send(b"ping".to_vec()).with_lio(&lio).send();
  let (sent, _) = poll_recv(&mut lio, &mut send);
  assert_eq!(sent.unwrap(), 4);

  let mut recv = server.recv(vec![0u8; 16]).with_lio(&lio).send();
  let (read, buf) = poll_recv(&mut lio, &mut recv);
  assert_eq!(&buf[..read.unwrap()], b"ping");
}

#[test]
fn bind_fails_when_path_exists() {
  let mut lio = Lio::new(64).unwrap();
  let path = SocketPath::new("addr-in-use");

  let first =
    UnixListener::bind(lio::path(&path.0)).unwrap().with_lio(&lio).send_local();
  let _first = poll_local(&mut lio, &first).unwrap();

  let second =
    UnixListener::bind(lio::path(&path.0)).unwrap().with_lio(&lio).send_local();
  let err = poll_local(&mut lio, &second).err().unwrap();
  assert_eq!(err.kind(), ErrorKind::AddrInUse);
}

#[test]
fn connect_to_missing_path_fails() {
  let mut lio = Lio::new(64).unwrap();
  let path = SocketPath::new("missing");

  let connect = UnixStream::connect(lio::path(&path.0))
    .unwrap()
    .with_lio(&lio)
    .send_local();
  let err = poll_local(&mut lio, &connect).err().unwrap();
  assert_eq!(err.kind(), ErrorKind::NotFound);
}

#[test]
fn accept_unix_returns_the_connection_and_peer_address() {
  use std::io::{Read, Write};

  let mut lio = Lio::new(64).unwrap();
  let path = SocketPath::new("accept-unix");
  let listener =
    UnixListener::bind(lio::path(&path.0)).unwrap().with_lio(&lio).send_local();
  let listener = poll_local(&mut lio, &listener).unwrap();

  let accept = lio::api::accept_unix(&listener).with_lio(&lio).send_local();
  let mut client = std::os::unix::net::UnixStream::connect(&path.0).unwrap();
  let (server, peer) = poll_local(&mut lio, &accept).unwrap();
  assert!(peer.is_unnamed());

  let mut send =
    lio::api::write(&server, b"pong".to_vec()).with_lio(&lio).send();
  let (sent, _) = poll_recv(&mut lio, &mut send);
  assert_eq!(sent.unwrap(), 4);
  let mut buf = [0u8; 4];
  client.read_exact(&mut buf).unwrap();
  assert_eq!(&buf, b"pong");
  client.write_all(b"x").unwrap();
}

#[test]
fn accept_on_a_unix_listener_points_to_accept_unix() {
  let mut lio = Lio::new(64).unwrap();
  let path = SocketPath::new("accept-ip-only");
  let listener =
    UnixListener::bind(lio::path(&path.0)).unwrap().with_lio(&lio).send_local();
  let listener = poll_local(&mut lio, &listener).unwrap();

  let accept = lio::api::accept(&listener).with_lio(&lio).send_local();
  let _client = std::os::unix::net::UnixStream::connect(&path.0).unwrap();
  let err = poll_local(&mut lio, &accept).unwrap_err();
  assert_eq!(err.kind(), ErrorKind::Unsupported);
  assert_eq!(err.reason(), Some(Reason::InvalidAddress));
}
