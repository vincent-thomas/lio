use lio::LioOsExt;
use lio_wasi_host::bindings::wasi::cli::{environment, exit};
use lio_wasi_host::bindings::wasi::clocks::{
  monotonic_clock, system_clock, timezone,
};
use lio_wasi_host::bindings::wasi::random::{insecure, insecure_seed, random};
use lio_wasi_host::bindings::wasi::sockets::ip_name_lookup;
use lio_wasi_host::bindings::wasi::sockets::types::{
  ErrorCode as SocketError, HostTcpSocket, HostUdpSocket, IpAddressFamily,
  IpSocketAddress, Ipv4SocketAddress, Ipv6SocketAddress,
};
use lio_wasi_host::{Engine, Exit, LioWasi, Store, WasiCtx, block_on};

fn ipv4(a: u8, b: u8, c: u8, d: u8, port: u16) -> IpSocketAddress {
  IpSocketAddress::Ipv4(Ipv4SocketAddress { port, address: (a, b, c, d) })
}

fn ipv6_loopback(port: u16) -> IpSocketAddress {
  IpSocketAddress::Ipv6(Ipv6SocketAddress {
    port,
    flow_info: 0,
    address: (0, 0, 0, 0, 0, 0, 0, 1),
    scope_id: 0,
  })
}

#[test]
fn cli_environment_and_exit() {
  use environment::Host as EnvHost;
  use exit::Host as ExitHost;

  let mut ctx = WasiCtx::builder()
    .args(["prog".to_owned(), "--flag".to_owned(), "val".to_owned()])
    .env("K1", "V1")
    .env("K2", "V2")
    .build();

  assert_eq!(ctx.get_arguments().unwrap(), vec!["prog", "--flag", "val"]);
  assert_eq!(
    ctx.get_environment().unwrap(),
    vec![
      (String::from("K1"), String::from("V1")),
      (String::from("K2"), String::from("V2")),
    ]
  );
  assert_eq!(ctx.get_initial_cwd().unwrap(), None);

  let ok_exit = ctx.exit(Ok(())).unwrap_err();
  assert_eq!(ok_exit.downcast_ref::<Exit>(), Some(&Exit(0)));

  let err_exit = ctx.exit(Err(())).unwrap_err();
  assert_eq!(err_exit.downcast_ref::<Exit>(), Some(&Exit(1)));

  let code_exit = ctx.exit_with_code(42).unwrap_err();
  assert_eq!(code_exit.downcast_ref::<Exit>(), Some(&Exit(42)));
  assert!(Exit(42).to_string().contains("42"));
}

#[test]
fn clocks_monotonic_system_and_timezone() {
  use monotonic_clock::Host as MonoHost;
  use system_clock::Host as SysHost;
  use timezone::Host as TzHost;

  let mut ctx = WasiCtx::builder().build();

  assert_eq!(MonoHost::get_resolution(&mut ctx).unwrap(), 1);
  let t1 = MonoHost::now(&mut ctx).unwrap();
  let t2 = MonoHost::now(&mut ctx).unwrap();
  assert!(t2 >= t1);

  assert_eq!(SysHost::get_resolution(&mut ctx).unwrap(), 1);
  let wall = SysHost::now(&mut ctx).unwrap();
  assert!(wall.seconds > 1_700_000_000);
  assert!(wall.nanoseconds < 1_000_000_000);

  assert_eq!(ctx.iana_id().unwrap(), None);
  assert_eq!(ctx.utc_offset(wall).unwrap(), None);
  assert_eq!(ctx.to_debug_string().unwrap(), "UTC");
}

#[test]
fn random_bytes_cap_words_and_seed() {
  use insecure::Host as InsecureHost;
  use insecure_seed::Host as SeedHost;
  use random::Host as RandomHost;

  let mut ctx = WasiCtx::builder().build();

  assert!(ctx.get_random_bytes(0).unwrap().is_empty());
  let bytes = ctx.get_random_bytes(64).unwrap();
  assert_eq!(bytes.len(), 64);
  assert!(bytes.iter().any(|&b| b != 0));

  // Requests above MAX_BYTES (1 MiB) are capped at 1 MiB.
  let capped = ctx.get_random_bytes(2 << 20).unwrap();
  assert_eq!(capped.len(), 1 << 20);

  let _ = ctx.get_random_u64().unwrap();

  let insecure_bytes = ctx.get_insecure_random_bytes(32).unwrap();
  assert_eq!(insecure_bytes.len(), 32);
  let _ = ctx.get_insecure_random_u64().unwrap();
  let _ = ctx.get_insecure_seed().unwrap();
}

#[test]
fn sockets_denied_when_network_disabled() {
  let mut ctx = WasiCtx::builder().allow_network(false).build();

  assert!(matches!(
    HostTcpSocket::create(&mut ctx, IpAddressFamily::Ipv4).unwrap(),
    Err(SocketError::AccessDenied)
  ));
  assert!(matches!(
    HostTcpSocket::create(&mut ctx, IpAddressFamily::Ipv6).unwrap(),
    Err(SocketError::AccessDenied)
  ));
  assert!(matches!(
    HostUdpSocket::create(&mut ctx, IpAddressFamily::Ipv4).unwrap(),
    Err(SocketError::AccessDenied)
  ));
  assert!(matches!(
    HostUdpSocket::create(&mut ctx, IpAddressFamily::Ipv6).unwrap(),
    Err(SocketError::AccessDenied)
  ));
}

#[test]
fn name_lookup_denied_when_disabled() {
  use ip_name_lookup::{ErrorCode as LookupError, HostWithStore};

  let lio = lio::Lio::new(32).unwrap();
  let _installed = lio::install_global(lio.clone());
  let engine = Engine::new(wasmtime::Config::new()).unwrap();
  let ctx = WasiCtx::builder().allow_name_lookup(false).build();
  let mut store = Store::new(&engine, ctx, &lio, |c| c);

  let result = block_on(&lio, async {
    store
      .run_concurrent(async |accessor| {
        let accessor = accessor.with_getter::<LioWasi>(|c| c);
        LioWasi::resolve_addresses(&accessor, String::from("localhost")).await
      })
      .await
  })
  .unwrap()
  .unwrap()
  .unwrap();

  assert!(matches!(result, Err(LookupError::AccessDenied)));
}

#[test]
fn tcp_socket_bind_and_options() {
  let mut ctx = WasiCtx::builder().allow_network(true).build();

  let sock =
    HostTcpSocket::create(&mut ctx, IpAddressFamily::Ipv4).unwrap().unwrap();
  assert_eq!(
    HostTcpSocket::get_address_family(&mut ctx, sock.clone_handle()).unwrap(),
    IpAddressFamily::Ipv4
  );
  assert!(
    !HostTcpSocket::get_is_listening(&mut ctx, sock.clone_handle()).unwrap()
  );

  // Unbound socket rejects local/remote address queries and wrong-family bind.
  assert!(matches!(
    HostTcpSocket::get_local_address(&mut ctx, sock.clone_handle()).unwrap(),
    Err(SocketError::InvalidState)
  ));
  assert!(matches!(
    HostTcpSocket::get_remote_address(&mut ctx, sock.clone_handle()).unwrap(),
    Err(SocketError::InvalidState)
  ));
  assert!(matches!(
    HostTcpSocket::bind(&mut ctx, sock.clone_handle(), ipv6_loopback(0))
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));

  // Bind to loopback ephemeral port.
  HostTcpSocket::bind(&mut ctx, sock.clone_handle(), ipv4(127, 0, 0, 1, 0))
    .unwrap()
    .unwrap();
  let local = HostTcpSocket::get_local_address(&mut ctx, sock.clone_handle())
    .unwrap()
    .unwrap();
  match local {
    IpSocketAddress::Ipv4(v4) => {
      assert_eq!(v4.address, (127, 0, 0, 1));
      assert!(v4.port > 0);
    }
    IpSocketAddress::Ipv6(_) => panic!("expected IPv4 local address"),
  }

  // Double bind fails with InvalidState; remote address is still InvalidState.
  assert!(matches!(
    HostTcpSocket::bind(&mut ctx, sock.clone_handle(), ipv4(127, 0, 0, 1, 0))
      .unwrap(),
    Err(SocketError::InvalidState)
  ));
  assert!(matches!(
    HostTcpSocket::get_remote_address(&mut ctx, sock.clone_handle()).unwrap(),
    Err(SocketError::InvalidState)
  ));

  // Listen backlog validation.
  assert!(matches!(
    HostTcpSocket::set_listen_backlog_size(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostTcpSocket::set_listen_backlog_size(&mut ctx, sock.clone_handle(), 64)
    .unwrap()
    .unwrap();

  // Keepalive options.
  HostTcpSocket::set_keep_alive_enabled(&mut ctx, sock.clone_handle(), true)
    .unwrap()
    .unwrap();
  assert!(
    HostTcpSocket::get_keep_alive_enabled(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap()
  );
  HostTcpSocket::set_keep_alive_enabled(&mut ctx, sock.clone_handle(), false)
    .unwrap()
    .unwrap();
  assert!(
    !HostTcpSocket::get_keep_alive_enabled(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap()
  );

  assert!(matches!(
    HostTcpSocket::set_keep_alive_idle_time(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostTcpSocket::set_keep_alive_idle_time(
    &mut ctx,
    sock.clone_handle(),
    10_000_000_000,
  )
  .unwrap()
  .unwrap();
  assert_eq!(
    HostTcpSocket::get_keep_alive_idle_time(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap(),
    10_000_000_000
  );

  assert!(matches!(
    HostTcpSocket::set_keep_alive_interval(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostTcpSocket::set_keep_alive_interval(
    &mut ctx,
    sock.clone_handle(),
    5_000_000_000,
  )
  .unwrap()
  .unwrap();
  assert_eq!(
    HostTcpSocket::get_keep_alive_interval(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap(),
    5_000_000_000
  );

  assert!(matches!(
    HostTcpSocket::set_keep_alive_count(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostTcpSocket::set_keep_alive_count(&mut ctx, sock.clone_handle(), 4)
    .unwrap()
    .unwrap();
  assert_eq!(
    HostTcpSocket::get_keep_alive_count(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap(),
    4
  );

  // Hop limit.
  assert!(matches!(
    HostTcpSocket::set_hop_limit(&mut ctx, sock.clone_handle(), 0).unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostTcpSocket::set_hop_limit(&mut ctx, sock.clone_handle(), 64)
    .unwrap()
    .unwrap();
  assert_eq!(
    HostTcpSocket::get_hop_limit(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap(),
    64
  );

  // Receive / send buffer sizes.
  assert!(matches!(
    HostTcpSocket::set_receive_buffer_size(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostTcpSocket::set_receive_buffer_size(&mut ctx, sock.clone_handle(), 65536)
    .unwrap()
    .unwrap();
  assert!(
    HostTcpSocket::get_receive_buffer_size(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap()
      > 0
  );

  assert!(matches!(
    HostTcpSocket::set_send_buffer_size(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostTcpSocket::set_send_buffer_size(&mut ctx, sock.clone_handle(), 65536)
    .unwrap()
    .unwrap();
  assert!(
    HostTcpSocket::get_send_buffer_size(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap()
      > 0
  );

  HostTcpSocket::drop(&mut ctx, sock).unwrap();

  // IPv6 TCP socket creation and hop limit.
  let v6 =
    HostTcpSocket::create(&mut ctx, IpAddressFamily::Ipv6).unwrap().unwrap();
  assert_eq!(
    HostTcpSocket::get_address_family(&mut ctx, v6.clone_handle()).unwrap(),
    IpAddressFamily::Ipv6
  );
  HostTcpSocket::set_hop_limit(&mut ctx, v6.clone_handle(), 32)
    .unwrap()
    .unwrap();
  assert_eq!(
    HostTcpSocket::get_hop_limit(&mut ctx, v6.clone_handle()).unwrap().unwrap(),
    32
  );
  HostTcpSocket::drop(&mut ctx, v6).unwrap();
}

#[test]
fn udp_socket_bind_and_options() {
  let mut ctx = WasiCtx::builder().allow_network(true).build();

  let sock =
    HostUdpSocket::create(&mut ctx, IpAddressFamily::Ipv4).unwrap().unwrap();

  assert_eq!(
    HostUdpSocket::get_address_family(&mut ctx, sock.clone_handle()).unwrap(),
    IpAddressFamily::Ipv4
  );
  assert!(matches!(
    HostUdpSocket::get_local_address(&mut ctx, sock.clone_handle()).unwrap(),
    Err(SocketError::InvalidState)
  ));
  assert!(matches!(
    HostUdpSocket::get_remote_address(&mut ctx, sock.clone_handle()).unwrap(),
    Err(SocketError::InvalidState)
  ));
  assert!(matches!(
    HostUdpSocket::disconnect(&mut ctx, sock.clone_handle()).unwrap(),
    Err(SocketError::InvalidState)
  ));

  HostUdpSocket::bind(&mut ctx, sock.clone_handle(), ipv4(127, 0, 0, 1, 0))
    .unwrap()
    .unwrap();
  let local = HostUdpSocket::get_local_address(&mut ctx, sock.clone_handle())
    .unwrap()
    .unwrap();
  match local {
    IpSocketAddress::Ipv4(v4) => assert!(v4.port > 0),
    IpSocketAddress::Ipv6(_) => panic!("expected IPv4 local address"),
  }

  // Invalid connect arguments.
  assert!(matches!(
    HostUdpSocket::connect(
      &mut ctx,
      sock.clone_handle(),
      ipv4(0, 0, 0, 0, 9999)
    )
    .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  assert!(matches!(
    HostUdpSocket::connect(
      &mut ctx,
      sock.clone_handle(),
      ipv4(127, 0, 0, 1, 0)
    )
    .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  assert!(matches!(
    HostUdpSocket::connect(&mut ctx, sock.clone_handle(), ipv6_loopback(9999))
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));

  // Hop limit and buffer sizes.
  assert!(matches!(
    HostUdpSocket::set_unicast_hop_limit(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostUdpSocket::set_unicast_hop_limit(&mut ctx, sock.clone_handle(), 42)
    .unwrap()
    .unwrap();
  assert_eq!(
    HostUdpSocket::get_unicast_hop_limit(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap(),
    42
  );

  assert!(matches!(
    HostUdpSocket::set_receive_buffer_size(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostUdpSocket::set_receive_buffer_size(&mut ctx, sock.clone_handle(), 65536)
    .unwrap()
    .unwrap();
  assert!(
    HostUdpSocket::get_receive_buffer_size(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap()
      > 0
  );

  assert!(matches!(
    HostUdpSocket::set_send_buffer_size(&mut ctx, sock.clone_handle(), 0)
      .unwrap(),
    Err(SocketError::InvalidArgument)
  ));
  HostUdpSocket::set_send_buffer_size(&mut ctx, sock.clone_handle(), 65536)
    .unwrap()
    .unwrap();
  assert!(
    HostUdpSocket::get_send_buffer_size(&mut ctx, sock.clone_handle())
      .unwrap()
      .unwrap()
      > 0
  );

  HostUdpSocket::drop(&mut ctx, sock).unwrap();
}

#[test]
fn udp_socket_connect_and_disconnect() {
  let mut ctx = WasiCtx::builder().allow_network(true).build();

  let sock =
    HostUdpSocket::create(&mut ctx, IpAddressFamily::Ipv4).unwrap().unwrap();
  let peer =
    HostUdpSocket::create(&mut ctx, IpAddressFamily::Ipv4).unwrap().unwrap();

  HostUdpSocket::bind(&mut ctx, sock.clone_handle(), ipv4(127, 0, 0, 1, 0))
    .unwrap()
    .unwrap();
  HostUdpSocket::bind(&mut ctx, peer.clone_handle(), ipv4(127, 0, 0, 1, 0))
    .unwrap()
    .unwrap();
  let peer_addr =
    HostUdpSocket::get_local_address(&mut ctx, peer.clone_handle())
      .unwrap()
      .unwrap();

  HostUdpSocket::connect(&mut ctx, sock.clone_handle(), peer_addr)
    .unwrap()
    .unwrap();
  let remote = HostUdpSocket::get_remote_address(&mut ctx, sock.clone_handle())
    .unwrap()
    .unwrap();
  match (remote, peer_addr) {
    (IpSocketAddress::Ipv4(r), IpSocketAddress::Ipv4(p)) => {
      assert_eq!(r.address, p.address);
      assert_eq!(r.port, p.port);
    }
    _ => panic!("expected matching IPv4 remote address"),
  }

  HostUdpSocket::disconnect(&mut ctx, sock.clone_handle()).unwrap().unwrap();
  assert!(matches!(
    HostUdpSocket::get_remote_address(&mut ctx, sock.clone_handle()).unwrap(),
    Err(SocketError::InvalidState)
  ));

  HostUdpSocket::drop(&mut ctx, sock).unwrap();
  HostUdpSocket::drop(&mut ctx, peer).unwrap();
}

trait CloneHandle {
  fn clone_handle(&self) -> Self;
}

impl<T> CloneHandle for wasmtime::component::Resource<T> {
  fn clone_handle(&self) -> Self {
    wasmtime::component::Resource::new_own(self.rep())
  }
}
