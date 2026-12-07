use super::common::{self, poll_local, poll_until_recv};
use lio::{Handle, Lio, LioOsExt, api, mpsc_sender};
use std::{
  net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
  sync::mpsc,
};

fn assert_listening(lio: &mut Lio, sock: &Handle) {
  let mut addr = common::get_bound_addr(sock);
  if addr.ip().is_unspecified() {
    let loopback = if addr.is_ipv4() {
      Ipv4Addr::LOCALHOST.into()
    } else {
      Ipv6Addr::LOCALHOST.into()
    };
    addr.set_ip(loopback);
  }
  let _client =
    TcpStream::connect(addr).expect("listening socket must accept connections");
  let accept_rx = api::accept(sock).with_lio(lio).send_local();
  poll_local(lio, &accept_rx).expect("accept failed");
}

#[test]
fn test_listen_basic() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::tcp_socket();

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit).expect("Failed to bind socket");

  api::listen(&sock, 128)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to listen on socket");

  assert_listening(&mut lio, &sock);
}

#[test]
fn test_listen_with_backlog() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::tcp_socket();

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit).expect("Failed to bind socket");

  api::listen(&sock, 10)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to listen with backlog 10");

  assert_listening(&mut lio, &sock);
}

#[test]
fn test_listen_large_backlog() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::tcp_socket();

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit).expect("Failed to bind socket");

  api::listen(&sock, 1024)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to listen with large backlog");

  assert_listening(&mut lio, &sock);
}

#[test]
fn test_listen_without_bind() {
  let mut lio = Lio::new(64).unwrap();

  let sock = common::tcp_socket();

  let (sender_l, receiver_l) = mpsc::channel::<lio::Result<()>>();

  api::listen(&sock, 128)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_l.clone()));

  let _ = poll_until_recv(&mut lio, &receiver_l);
}

#[test]
fn test_listen_ipv6() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::tcp6_socket();

  let addr: SocketAddr = "[::1]:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to bind IPv6 socket");

  api::listen(&sock, 128)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to listen on IPv6 socket");

  assert_listening(&mut lio, &sock);
}

#[test]
fn test_listen_on_udp() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::udp_socket();

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit).expect("Failed to bind UDP socket");

  let (sender_l, receiver_l) = mpsc::channel::<lio::Result<()>>();

  api::listen(&sock, 128)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_l.clone()));

  let result = poll_until_recv(&mut lio, &receiver_l);

  assert!(result.is_err(), "Listen should fail on UDP socket");
}

#[test]
fn test_listen_twice() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::tcp_socket();

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit).expect("Failed to bind socket");

  api::listen(&sock, 128)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("First listen should succeed");

  let (sender_l2, receiver_l2) = mpsc::channel::<lio::Result<()>>();

  api::listen(&sock, 256)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_l2.clone()));

  let _ = poll_until_recv(&mut lio, &receiver_l2);
}

#[test]
fn test_listen_zero_backlog() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::tcp_socket();

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit).expect("Failed to bind socket");

  api::listen(&sock, 0)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to listen with backlog 0");

  assert_listening(&mut lio, &sock);
}

#[test]
fn test_listen_after_close() {
  let mut lio = Lio::new(64).unwrap();

  let sock = common::tcp_socket();

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

  let (sender_bind, receiver_bind) = mpsc::channel();
  api::bind(&sock, addr).with_lio(&mut lio).send_with(mpsc_sender(sender_bind));

  poll_until_recv(&mut lio, &receiver_bind).expect("Failed to bind socket");

  drop(sock);

  let (sender_l, receiver_l) = mpsc::channel();
  api::listen(&common::invalid_resource(), 128)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_l));

  let result = poll_until_recv(&mut lio, &receiver_l);

  assert!(result.is_err(), "Listen should fail on closed socket");
}

#[test]
fn test_listen_concurrent() {
  let mut lio = Lio::new(64).unwrap();

  let sockets: Vec<_> = (0..10).map(|_| common::tcp_socket()).collect();

  let (sender_bind, receiver_bind) = mpsc::channel::<lio::Result<()>>();

  for sock in &sockets {
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    api::bind(&sock, addr)
      .with_lio(&mut lio)
      .send_with(mpsc_sender(sender_bind.clone()));
  }

  for _ in 0..10 {
    poll_until_recv(&mut lio, &receiver_bind).expect("Failed to bind socket");
  }

  let (sender_listen, receiver_listen) = mpsc::channel::<lio::Result<()>>();

  for sock in &sockets {
    api::listen(sock, 128)
      .with_lio(&mut lio)
      .send_with(mpsc_sender(sender_listen.clone()));
  }

  for _ in 0..10 {
    poll_until_recv(&mut lio, &receiver_listen).expect("Failed to listen");
  }

  for sock in &sockets {
    assert_listening(&mut lio, sock);
  }
}

#[test]
fn test_listen_on_all_interfaces() {
  let mut lio = Lio::new(64).unwrap();

  let (sender_unit, receiver_unit) = mpsc::channel::<lio::Result<()>>();
  let sock = common::tcp_socket();

  let addr: SocketAddr = "0.0.0.0:0".parse().unwrap();

  api::bind(&sock, addr)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to bind to all interfaces");

  api::listen(&sock, 128)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender_unit.clone()));

  poll_until_recv(&mut lio, &receiver_unit)
    .expect("Failed to listen on all interfaces");

  assert_listening(&mut lio, &sock);
}
