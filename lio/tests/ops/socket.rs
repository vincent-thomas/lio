use super::common::{
  as_tcp_stream, local_channel, poll_local, poll_until_local_recv, raw_id,
  temp_path,
};
use lio::{Handle, Lio, LioOsExt, api};
use std::io::Read as _;
use std::net::{SocketAddr, TcpListener};

type SocketResult = lio::Result<Handle>;

fn assert_stream_socket(
  lio: &mut Lio,
  sock: &Handle,
  addr: impl Into<api::NetAddr>,
) {
  let bind_rx = api::bind(sock, addr).with_lio(lio).send_local();
  poll_local(lio, &bind_rx).expect("stream socket bind failed");
  let listen_rx = api::listen(sock, 1).with_lio(lio).send_local();
  poll_local(lio, &listen_rx).expect("stream socket listen failed");
}

fn assert_dgram_socket(lio: &mut Lio, sock: &Handle) {
  let listen_rx = api::listen(sock, 1).with_lio(lio).send_local();
  assert!(
    poll_local(lio, &listen_rx).is_err(),
    "datagram socket must reject listen"
  );
}

#[test]
fn test_socket_simple() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender.clone());

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create TCP IPv4 socket");

  let v4_any: SocketAddr = "127.0.0.1:0".parse().unwrap();
  assert_stream_socket(&mut lio, &sock, v4_any);

  assert!(sock.will_close());

  drop(sock);
}

#[test]
fn test_socket_tcp_ipv4() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender);

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create TCP IPv4 socket");
  let _ = raw_id(&sock);

  let v4_any: SocketAddr = "127.0.0.1:0".parse().unwrap();
  assert_stream_socket(&mut lio, &sock, v4_any);
}

#[test]
fn test_socket_tcp_ipv6() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV6,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender);

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create TCP IPv6 socket");
  let _ = raw_id(&sock);

  let v6_any: SocketAddr = "[::1]:0".parse().unwrap();
  assert_stream_socket(&mut lio, &sock, v6_any);
}

#[test]
fn test_socket_udp_ipv4() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::DGRAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender);

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create UDP IPv4 socket");
  let _ = raw_id(&sock);

  assert_dgram_socket(&mut lio, &sock);
}

#[test]
fn test_socket_udp_ipv6() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV6,
    api::SockType::DGRAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender);

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create UDP IPv6 socket");
  let _ = raw_id(&sock);

  assert_dgram_socket(&mut lio, &sock);
}

#[test]
fn test_socket_without_protocol() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender);

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create socket without explicit protocol");
  let _ = raw_id(&sock);
  // sock is automatically closed when dropped
}

#[test]
fn test_socket_unix_stream() {
  let mut lio = Lio::new(64).unwrap();
  let sock_recv = api::socket(
    api::SockDomain::UNIX,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_local();

  lio.try_run().unwrap();

  let socket = sock_recv.try_recv().unwrap().unwrap();
  let _ = raw_id(&socket);

  let path = temp_path("us");
  std::fs::remove_file(&path).ok();
  let addr = api::NetAddr::unix(path.as_os_str().as_encoded_bytes()).unwrap();
  assert_stream_socket(&mut lio, &socket, addr);
  std::fs::remove_file(&path).ok();
}

// Windows has no AF_UNIX datagram sockets.
#[cfg(unix)]
#[test]
fn test_socket_unix_dgram() {
  let mut lio = Lio::new(64).unwrap();
  let sock_recv = api::socket(
    api::SockDomain::UNIX,
    api::SockType::DGRAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_local();

  lio.try_run().unwrap();

  let sock = sock_recv.try_recv().unwrap().unwrap();
  let _ = raw_id(&sock);

  assert_dgram_socket(&mut lio, &sock);
}

#[test]
fn test_socket_multiple() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  // Create multiple sockets
  api::socket(
    api::SockDomain::IPV4,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender.clone());

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender.clone());

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::DGRAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender.clone());

  let sock1 = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create first socket");
  let sock2 = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create second socket");
  let sock3 = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create third socket");

  let _ = raw_id(&sock1);
  let _ = raw_id(&sock2);
  let _ = raw_id(&sock3);
  assert_ne!(raw_id(&sock1), raw_id(&sock2));
  assert_ne!(raw_id(&sock1), raw_id(&sock3));
  assert_ne!(raw_id(&sock2), raw_id(&sock3));
  // sockets are automatically closed when dropped
}

#[test]
fn test_socket_concurrent() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  // Test creating multiple sockets
  for i in 0..20 {
    // Alternate between TCP IPv4, TCP IPv6, UDP IPv4, UDP IPv6
    match i % 4 {
      0 => api::socket(
        api::SockDomain::IPV4,
        api::SockType::STREAM,
        api::SockProto::DEFAULT,
      )
      .os_handle()
      .with_lio(&mut lio)
      .send_with(sender.clone()),
      1 => api::socket(
        api::SockDomain::IPV6,
        api::SockType::STREAM,
        api::SockProto::DEFAULT,
      )
      .os_handle()
      .with_lio(&mut lio)
      .send_with(sender.clone()),
      2 => api::socket(
        api::SockDomain::IPV4,
        api::SockType::DGRAM,
        api::SockProto::DEFAULT,
      )
      .os_handle()
      .with_lio(&mut lio)
      .send_with(sender.clone()),
      _ => api::socket(
        api::SockDomain::IPV6,
        api::SockType::DGRAM,
        api::SockProto::DEFAULT,
      )
      .os_handle()
      .with_lio(&mut lio)
      .send_with(sender.clone()),
    };
  }

  for _ in 0..20 {
    let sock = poll_until_local_recv(&mut lio, &receiver)
      .expect("Failed to create socket");
    let _ = raw_id(&sock);
    // sock is automatically closed when dropped at end of loop iteration
  }
}

#[test]
fn test_socket_options_after_creation() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender);

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create socket");

  // Options can be set on a freshly created socket.
  let stream = as_tcp_stream(&sock);
  stream.set_nodelay(true).expect("Failed to set TCP_NODELAY");
  assert!(stream.nodelay().unwrap());
}

#[test]
fn test_socket_nonblocking() {
  let mut lio = Lio::new(64).unwrap();

  let (sender, receiver) = local_channel::<SocketResult>();

  api::socket(
    api::SockDomain::IPV4,
    api::SockType::STREAM,
    api::SockProto::DEFAULT,
  )
  .os_handle()
  .with_lio(&mut lio)
  .send_with(sender);

  let sock = poll_until_local_recv(&mut lio, &receiver)
    .expect("Failed to create socket");

  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let connect_rx = api::connect(&sock, listener.local_addr().unwrap())
    .with_lio(&lio)
    .send_local();
  poll_local(&mut lio, &connect_rx).expect("connect failed");
  let (_peer, _) = listener.accept().unwrap();

  let mut stream = as_tcp_stream(&sock);
  stream.set_nonblocking(true).expect("Failed to set non-blocking mode");
  assert_eq!(
    stream.read(&mut [0u8; 1]).unwrap_err().kind(),
    std::io::ErrorKind::WouldBlock
  );
}
