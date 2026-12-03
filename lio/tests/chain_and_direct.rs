#![cfg(feature = "backend_impls")]

mod common;

use std::cell::RefCell;
use std::ffi::CString;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use lio::api::resource::{DirectResource, Resource};
use lio::api::{
  self, FileMode, OpenFlags, ShutdownHow, SockDomain, SockProto, SockType,
  UnlinkKind,
};
use lio::model::{Cx, OpModel, Step, Ticket};
use lio::{BufResult, Lio, ready};

fn run_model<M>(lio: &Lio, model: M) -> M::Item
where
  M: OpModel + 'static,
{
  let out = Rc::new(RefCell::new(None));
  let slot = Rc::clone(&out);
  let _task = api::run(model).with_lio(lio).when_done(move |item| {
    *slot.borrow_mut() = Some(item);
  });
  while out.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  out.borrow_mut().take().unwrap()
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
  static SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
  let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
  let dir = std::env::temp_dir().join(format!(
    "lio_chain_test_{}_{}_{}",
    tag,
    std::process::id(),
    n
  ));
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).unwrap();
  dir
}

fn cstr(s: &str) -> CString {
  CString::new(s).unwrap()
}

fn open_dir_resource(path: &std::path::Path) -> Resource {
  common::open_dir(path)
}

struct OnceModel<F, T> {
  start: Option<F>,
  ticket: Option<Ticket<T>>,
}

impl<F, T> OnceModel<F, T>
where
  F: FnOnce(&mut Cx<'_>) -> Ticket<T>,
{
  fn new(start: F) -> Self {
    Self { start: Some(start), ticket: None }
  }
}

impl<F, T> OpModel for OnceModel<F, T>
where
  F: FnOnce(&mut Cx<'_>) -> Ticket<T>,
{
  type Item = T;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    if let Some(start) = self.start.take() {
      self.ticket = Some(start(cx));
    }
    let ticket = self.ticket.as_mut().unwrap();
    Step::Done(ready!(ticket.poll(cx)))
  }
}

fn bind_loopback_listener(lio: &Lio) -> (Resource, SocketAddr) {
  let sock = run_model(
    lio,
    api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
  )
  .unwrap();
  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
  run_model(lio, api::bind(&sock, addr)).unwrap();
  run_model(lio, api::listen(&sock, 64)).unwrap();
  let bound = common::get_bound_addr(&sock);
  (sock, bound)
}

#[test]
fn direct_openat_write_read_fstat_and_close() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("direct_rw");
  let dir = open_dir_resource(&tmp);

  let direct = run_model(
    &lio,
    api::openat_direct(
      &dir,
      cstr("hello.txt"),
      OpenFlags::READ
        | OpenFlags::WRITE
        | OpenFlags::CREATE
        | OpenFlags::TRUNCATE,
      FileMode::from_octal(0o644).unwrap(),
    ),
  )
  .unwrap();

  #[cfg(target_os = "linux")]
  assert!(
    direct.is_direct(),
    "io_uring should back DirectResource with a fixed slot"
  );

  let (wres, _) =
    run_model(&lio, api::write_at(&direct, b"direct-io-works".to_vec(), 0));
  assert_eq!(wres.unwrap(), 15);

  run_model(&lio, api::fsync(&direct)).unwrap();

  let st = run_model(&lio, api::statat(&dir, cstr("hello.txt"), true)).unwrap();
  assert_eq!(st.size, 15);
  assert!(st.is_file());

  let (rres, buf) =
    run_model(&lio, api::read_at(&direct, Vec::<u8>::with_capacity(32), 0));
  assert_eq!(rres.unwrap(), 15);
  assert_eq!(&buf, b"direct-io-works");

  run_model(&lio, api::ftruncate(&direct, 6)).unwrap();
  let (rres2, buf2) =
    run_model(&lio, api::read_at(&direct, Vec::<u8>::with_capacity(32), 0));
  assert_eq!(rres2.unwrap(), 6);
  assert_eq!(&buf2, b"direct");

  run_model(&lio, api::close(direct)).unwrap();

  // `chain.fstat(&file)` on a chain-created file works across all backends.
  let dir_c = dir.clone();
  let (ores, fst) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .openat(
          &dir_c,
          cstr("hello.txt"),
          OpenFlags::READ,
          FileMode::empty(),
          |f, c| c.fstat(&f).close(f),
        )
        .submit()
    }),
  );
  ores.unwrap();
  assert_eq!(fst.unwrap().size, 6);

  // Repeated open + drop (without explicit close) must never exhaust fixed slots.
  for _ in 0..600 {
    let d = run_model(
      &lio,
      api::openat_direct(
        &dir,
        cstr("hello.txt"),
        OpenFlags::READ,
        FileMode::empty(),
      ),
    )
    .unwrap();
    drop(d);
    lio.try_run().unwrap();
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_openat_read_close_and_slot_reuse() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("open_read_close");
  std::fs::write(tmp.join("a.txt"), b"hello linked world").unwrap();
  let dir = open_dir_resource(&tmp);

  for _ in 0..600 {
    let dir_c = dir.clone();
    let (open_res, (read_res, buf)): (
      io::Result<()>,
      BufResult<usize, Vec<u8>>,
    ) = run_model(
      &lio,
      OnceModel::new(move |cx| {
        cx.chain()
          .openat(
            &dir_c,
            cstr("a.txt"),
            OpenFlags::READ,
            FileMode::empty(),
            |file, c| {
              c.read_at(&file, Vec::<u8>::with_capacity(64), 0).close(file)
            },
          )
          .submit()
      }),
    );
    open_res.unwrap();
    assert_eq!(read_res.unwrap(), 18);
    assert_eq!(&buf, b"hello linked world");
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_openat_error_cancels_read_without_leaking_slots() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("open_err");
  let dir = open_dir_resource(&tmp);

  for _ in 0..600 {
    let dir_c = dir.clone();
    let (open_res, (read_res, buf)) = run_model(
      &lio,
      OnceModel::new(move |cx| {
        cx.chain()
          .openat(
            &dir_c,
            cstr("does_not_exist.txt"),
            OpenFlags::READ,
            FileMode::empty(),
            |file, c| {
              c.read_at(&file, Vec::<u8>::with_capacity(32), 0).close(file)
            },
          )
          .submit()
      }),
    );
    assert_eq!(open_res.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(read_res.is_err());
    assert!(buf.is_empty());
    assert_eq!(buf.capacity(), 32);
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_read_eisdir_still_closes_fixed_slot_via_hardlink() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("read_eisdir");
  std::fs::create_dir(tmp.join("subdir")).unwrap();
  let dir = open_dir_resource(&tmp);

  for _ in 0..600 {
    let dir_c = dir.clone();
    let (open_res, (read_res, buf)) = run_model(
      &lio,
      OnceModel::new(move |cx| {
        cx.chain()
          .openat(
            &dir_c,
            cstr("subdir"),
            OpenFlags::READ,
            FileMode::empty(),
            |file, c| {
              c.read_at(&file, Vec::<u8>::with_capacity(16), 0).close(file)
            },
          )
          .submit()
      }),
    );
    open_res.unwrap();
    assert!(read_res.is_err());
    assert!(buf.is_empty());
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_auto_closes_forgotten_chain_fd() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("auto_close");
  std::fs::write(tmp.join("x.txt"), b"auto").unwrap();
  let dir = open_dir_resource(&tmp);

  for _ in 0..600 {
    let dir_c = dir.clone();
    let (open_res, (read_res, buf)) = run_model(
      &lio,
      OnceModel::new(move |cx| {
        cx.chain()
          .openat(
            &dir_c,
            cstr("x.txt"),
            OpenFlags::READ,
            FileMode::empty(),
            |file, c| {
              let out = c.read_at(&file, Vec::<u8>::with_capacity(16), 0);
              drop(file);
              out
            },
          )
          .submit()
      }),
    );
    open_res.unwrap();
    assert_eq!(read_res.unwrap(), 4);
    assert_eq!(&buf, b"auto");
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_openat_write_fsync_close_and_external_wal() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("write_fsync");
  let dir = open_dir_resource(&tmp);

  let dir_c = dir.clone();
  let (open_res, (write_res, _wbuf), sync_res) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .openat(
          &dir_c,
          cstr("wal.log"),
          OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
          FileMode::from_octal(0o644).unwrap(),
          |file, c| {
            c.write_at(&file, b"record-1\n".to_vec(), 0)
              .fsync(&file)
              .close(file)
          },
        )
        .submit()
    }),
  );
  open_res.unwrap();
  assert_eq!(write_res.unwrap(), 9);
  sync_res.unwrap();

  // External fd chain (no closure): write_at -> fdatasync.
  let wal = run_model(
    &lio,
    api::openat(
      &dir,
      cstr("wal.log"),
      OpenFlags::READ | OpenFlags::WRITE,
      FileMode::empty(),
    ),
  )
  .unwrap();
  let wal_c = wal.clone();
  let ((w2, _), s2) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .write_at(&wal_c, b"record-2\n".to_vec(), 9)
        .fdatasync(&wal_c)
        .submit()
    }),
  );
  assert_eq!(w2.unwrap(), 9);
  s2.unwrap();

  let contents = std::fs::read(tmp.join("wal.log")).unwrap();
  assert_eq!(&contents, b"record-1\nrecord-2\n");

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_openat_keep_and_nested_created_fds() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("keep_nested");
  std::fs::write(tmp.join("src.txt"), b"0123456789").unwrap();
  let dir = open_dir_resource(&tmp);

  let dir_c = dir.clone();
  let (open_res, (r1, buf1), kept_res) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .openat(
          &dir_c,
          cstr("src.txt"),
          OpenFlags::READ,
          FileMode::empty(),
          |file, c| c.read_at(&file, Vec::<u8>::with_capacity(5), 0).keep(file),
        )
        .submit()
    }),
  );
  open_res.unwrap();
  assert_eq!(r1.unwrap(), 5);
  assert_eq!(&buf1, b"01234");
  let kept: DirectResource = kept_res.unwrap();

  // Continue reading from the kept DirectResource, then close it inside a chain!
  let (r2, buf2) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .read_at(&kept, Vec::<u8>::with_capacity(5), 5)
        .close(kept)
        .submit()
    }),
  );
  assert_eq!(r2.unwrap(), 5);
  assert_eq!(&buf2, b"56789");

  // Nested created fds: open two files in one chain, read one & write the other.
  let dir_c = dir.clone();
  let (oa, ob, (ra, bufa), (wb, _)) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .openat(
          &dir_c,
          cstr("src.txt"),
          OpenFlags::READ,
          FileMode::empty(),
          |fa, c| {
            c.openat(
              &dir_c,
              cstr("dst.txt"),
              OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
              FileMode::from_octal(0o644).unwrap(),
              |fb, c| {
                c.read_at(&fa, Vec::<u8>::with_capacity(10), 0)
                  .write_at(&fb, b"nested-ok".to_vec(), 0)
                  .close(fb)
              },
            )
            .close(fa)
          },
        )
        .submit()
    }),
  );
  oa.unwrap();
  ob.unwrap();
  assert_eq!(ra.unwrap(), 10);
  assert_eq!(&bufa, b"0123456789");
  assert_eq!(wb.unwrap(), 9);
  assert_eq!(std::fs::read(tmp.join("dst.txt")).unwrap(), b"nested-ok");

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_always_continues_after_error_unlike_soft_link() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("hardlink");
  let dir = open_dir_resource(&tmp);

  // Soft link: unlink(missing) fails -> mkdir MUST be cancelled.
  let dir_c = dir.clone();
  let (u1, m1) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .unlinkat(&dir_c, cstr("missing"), UnlinkKind::File)
        .mkdirat(
          &dir_c,
          cstr("should_not_exist"),
          FileMode::from_octal(0o755).unwrap(),
        )
        .submit()
    }),
  );
  assert_eq!(u1.unwrap_err().kind(), io::ErrorKind::NotFound);
  assert!(m1.is_err());
  assert!(!tmp.join("should_not_exist").exists());

  // Hard link (`.always()`): unlink(missing) fails -> mkdir STILL runs!
  let dir_c = dir.clone();
  let (u2, m2) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .unlinkat(&dir_c, cstr("missing"), UnlinkKind::File)
        .always()
        .mkdirat(
          &dir_c,
          cstr("must_exist"),
          FileMode::from_octal(0o755).unwrap(),
        )
        .submit()
    }),
  );
  assert_eq!(u2.unwrap_err().kind(), io::ErrorKind::NotFound);
  m2.unwrap();
  assert!(tmp.join("must_exist").is_dir());

  // Also test native io_uring `IOSQE_IO_LINK` vs `IOSQE_IO_HARDLINK` directly
  // via `openat(missing) -> mkdirat`:
  let dir_c = dir.clone();
  let (o1, m3) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      let dir_inner = dir_c.clone();
      cx.chain()
        .openat(
          &dir_c,
          cstr("missing"),
          OpenFlags::READ,
          FileMode::empty(),
          move |f, c| {
            c.mkdirat(
              &dir_inner,
              cstr("open_soft_no"),
              FileMode::from_octal(0o755).unwrap(),
            )
            .close(f)
          },
        )
        .submit()
    }),
  );
  assert_eq!(o1.unwrap_err().kind(), io::ErrorKind::NotFound);
  assert!(m3.is_err());
  assert!(!tmp.join("open_soft_no").exists());

  let dir_c = dir.clone();
  let (o2, m4) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      let dir_inner = dir_c.clone();
      cx.chain()
        .openat(
          &dir_c,
          cstr("missing"),
          OpenFlags::READ,
          FileMode::empty(),
          move |f, c| {
            c.always()
              .mkdirat(
                &dir_inner,
                cstr("open_hard_yes"),
                FileMode::from_octal(0o755).unwrap(),
              )
              .close(f)
          },
        )
        .submit()
    }),
  );
  assert_eq!(o2.unwrap_err().kind(), io::ErrorKind::NotFound);
  m4.unwrap();
  assert!(tmp.join("open_hard_yes").is_dir());

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_tcp_accept_recv_keep_and_socket_connect_send_keep() {
  let lio = Lio::new(64).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let server_out: Rc<RefCell<Option<_>>> = Rc::new(RefCell::new(None));
  let s_slot = Rc::clone(&server_out);
  let listener_c = listener.clone();
  let _server = api::run(OnceModel::new(move |cx| {
    cx.chain()
      .accept(&listener_c, |conn, c| {
        c.recv(&conn, Vec::<u8>::with_capacity(32), None).keep(conn)
      })
      .submit()
  }))
  .with_lio(&lio)
  .when_done(move |res| *s_slot.borrow_mut() = Some(res));

  let client_out: Rc<RefCell<Option<_>>> = Rc::new(RefCell::new(None));
  let c_slot = Rc::clone(&client_out);
  let _client = api::run(OnceModel::new(move |cx| {
    cx.chain()
      .socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP, |sock, c| {
        c.connect(&sock, addr)
          .send(&sock, b"ping-chain".to_vec(), None)
          .keep(sock)
      })
      .submit()
  }))
  .with_lio(&lio)
  .when_done(move |res| *c_slot.borrow_mut() = Some(res));

  while server_out.borrow().is_none() || client_out.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }

  let (peer_res, (recv_res, rbuf), server_conn_res) =
    server_out.borrow_mut().take().unwrap();
  let _peer = peer_res.unwrap();
  assert_eq!(recv_res.unwrap(), 10);
  assert_eq!(&rbuf, b"ping-chain");
  let server_conn = server_conn_res.unwrap();

  let (sock_res, conn_res, (send_res, _), client_sock_res) =
    client_out.borrow_mut().take().unwrap();
  sock_res.unwrap();
  conn_res.unwrap();
  assert_eq!(send_res.unwrap(), 10);
  let client_sock = client_sock_res.unwrap();

  // Send reply using a chain ending with shutdown.always().close(server_conn)!
  let ((sres, _), shut_res) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .send(&server_conn, b"pong".to_vec(), None)
        .shutdown(&server_conn, ShutdownHow::Write)
        .always()
        .close(server_conn)
        .submit()
    }),
  );
  assert_eq!(sres.unwrap(), 4);
  shut_res.unwrap();

  let (cr, cbuf) = run_model(
    &lio,
    api::recv(&client_sock, Vec::<u8>::with_capacity(16), None),
  );
  assert_eq!(cr.unwrap(), 4);
  assert_eq!(&cbuf, b"pong");
  run_model(&lio, api::close(client_sock)).unwrap();
}

#[test]
fn chain_timeout_fires_and_does_not_fire() {
  let lio = Lio::new(64).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let client = run_model(
    &lio,
    api::socket_direct(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
  )
  .unwrap();
  let acc_out = Rc::new(RefCell::new(None));
  let a_slot = Rc::clone(&acc_out);
  let _a = api::accept_direct(&listener)
    .with_lio(&lio)
    .when_done(move |r| *a_slot.borrow_mut() = Some(r));

  let conn_out = Rc::new(RefCell::new(None));
  let c_slot = Rc::clone(&conn_out);
  let _c = api::connect(&client, addr)
    .with_lio(&lio)
    .when_done(move |r| *c_slot.borrow_mut() = Some(r));

  while acc_out.borrow().is_none() || conn_out.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  conn_out.borrow_mut().take().unwrap().unwrap();
  let (server, _) = acc_out.borrow_mut().take().unwrap().unwrap();

  // 1) Timeout fires when peer sends nothing.
  let server_c = server.clone();
  let (r_res, buf) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .recv(&server_c, Vec::<u8>::with_capacity(16), None)
        .timeout(Duration::from_millis(30))
        .submit()
    }),
  );
  assert_eq!(r_res.unwrap_err().kind(), io::ErrorKind::TimedOut);
  assert_eq!(buf.capacity(), 16);

  // 2) Timeout does NOT fire when peer sends data promptly.
  let (s_res, _) = run_model(&lio, api::send(&client, b"fast".to_vec(), None));
  assert_eq!(s_res.unwrap(), 4);

  let (r2, buf2) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .recv(&server, Vec::<u8>::with_capacity(16), None)
        .timeout(Duration::from_secs(5))
        .submit()
    }),
  );
  assert_eq!(r2.unwrap(), 4);
  assert_eq!(&buf2, b"fast");
}

#[test]
fn chain_cancel_mid_flight_cleans_up_cleanly() {
  let lio = Lio::new(64).unwrap();
  let (listener, _addr) = bind_loopback_listener(&lio);

  let task = api::run(OnceModel::new(move |cx| {
    cx.chain()
      .accept(&listener, |conn, c| {
        c.recv(&conn, Vec::<u8>::with_capacity(32), None).keep(conn)
      })
      .submit()
  }))
  .with_lio(&lio)
  .when_done(|_| panic!("cancelled chain must not deliver"));

  lio.try_run().unwrap();
  task.cancel();
  lio.run_timeout(Duration::from_millis(20)).unwrap();
}

#[test]
fn accept_multi_direct_handles_multiple_connections() {
  let lio = Lio::new(128).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let accepted: Rc<RefCell<Vec<DirectResource>>> =
    Rc::new(RefCell::new(Vec::new()));
  let sink = Rc::clone(&accepted);
  let stream_task =
    api::accept_multi_direct(&listener).with_lio(&lio).for_each(move |res| {
      sink.borrow_mut().push(res.unwrap());
    });

  const N: usize = 16;
  let mut clients = Vec::with_capacity(N);
  for i in 0..N {
    let client = run_model(
      &lio,
      api::socket_direct(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
    )
    .unwrap();
    let msg = format!("msg-{i:02}").into_bytes();
    let client_c = client.clone();
    let (conn_res, (send_res, _)) = run_model(
      &lio,
      OnceModel::new(move |cx| {
        cx.chain().connect(&client_c, addr).send(&client_c, msg, None).submit()
      }),
    );
    conn_res.unwrap();
    assert_eq!(send_res.unwrap(), 6);
    clients.push(client);
  }

  while accepted.borrow().len() < N {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }

  let server_conns: Vec<DirectResource> =
    std::mem::take(&mut *accepted.borrow_mut());
  assert_eq!(server_conns.len(), N);

  let mut received = Vec::with_capacity(N);
  for conn in server_conns {
    #[cfg(target_os = "linux")]
    assert!(
      conn.is_direct(),
      "multishot accept should yield fixed DirectResource"
    );
    let (n, buf) =
      run_model(&lio, api::recv(&conn, Vec::<u8>::with_capacity(16), None));
    assert_eq!(n.unwrap(), 6);
    received.push(String::from_utf8(buf).unwrap());
    run_model(&lio, api::close(conn)).unwrap();
  }
  received.sort();
  let expected: Vec<String> = (0..N).map(|i| format!("msg-{i:02}")).collect();
  assert_eq!(received, expected);

  for client in clients {
    run_model(&lio, api::close(client)).unwrap();
  }

  stream_task.cancel();
  lio.run_timeout(Duration::from_millis(20)).unwrap();
}

#[test]
fn accept_multi_handles_multiple_connections() {
  let lio = Lio::new(128).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let accepted: Rc<RefCell<Vec<Resource>>> = Rc::new(RefCell::new(Vec::new()));
  let sink = Rc::clone(&accepted);
  let stream_task =
    api::accept_multi(&listener).with_lio(&lio).for_each(move |res| {
      sink.borrow_mut().push(res.unwrap());
    });

  const N: usize = 16;
  let mut clients = Vec::with_capacity(N);
  for i in 0..N {
    let client = run_model(
      &lio,
      api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
    )
    .unwrap();
    run_model(&lio, api::connect(&client, addr)).unwrap();
    let msg = format!("os-{i:03}").into_bytes();
    let (sent, _) = run_model(&lio, api::send(&client, msg, None));
    assert_eq!(sent.unwrap(), 6);
    clients.push(client);
  }

  while accepted.borrow().len() < N {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }

  let server_conns: Vec<Resource> = std::mem::take(&mut *accepted.borrow_mut());
  assert_eq!(server_conns.len(), N);

  let mut received = Vec::with_capacity(N);
  for conn in server_conns {
    let (n, buf) =
      run_model(&lio, api::recv(&conn, Vec::<u8>::with_capacity(16), None));
    assert_eq!(n.unwrap(), 6);
    received.push(String::from_utf8(buf).unwrap());
  }
  received.sort();
  let expected: Vec<String> = (0..N).map(|i| format!("os-{i:03}")).collect();
  assert_eq!(received, expected);

  drop(clients);
  stream_task.cancel();
  lio.run_timeout(Duration::from_millis(20)).unwrap();
}

#[cfg(feature = "high")]
#[test]
fn tcp_listener_incoming_handles_multiple_connections() {
  use lio::net::{TcpListener, TcpStream};

  let lio = Lio::new(128).unwrap();
  let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
  let listener = run_model(&lio, TcpListener::bind(bind_addr)).unwrap();
  let addr = listener.local_addr().unwrap();

  let accepted: Rc<RefCell<Vec<TcpStream>>> = Rc::new(RefCell::new(Vec::new()));
  let sink = Rc::clone(&accepted);
  let stream_task = listener.incoming().with_lio(&lio).for_each(move |res| {
    sink.borrow_mut().push(res.unwrap());
  });

  const N: usize = 8;
  let mut clients = Vec::with_capacity(N);
  for i in 0..N {
    let client = run_model(&lio, TcpStream::connect(addr)).unwrap();
    let (sent, _) =
      run_model(&lio, client.send(format!("hi-{i:02}").into_bytes()));
    assert_eq!(sent.unwrap(), 5);
    clients.push(client);
  }

  while accepted.borrow().len() < N {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }

  let server_conns: Vec<TcpStream> =
    std::mem::take(&mut *accepted.borrow_mut());
  assert_eq!(server_conns.len(), N);

  let mut received = Vec::with_capacity(N);
  for conn in server_conns {
    let (n, buf) = run_model(&lio, conn.recv(Vec::<u8>::with_capacity(16)));
    assert_eq!(n.unwrap(), 5);
    received.push(String::from_utf8(buf).unwrap());
  }
  received.sort();
  let expected: Vec<String> = (0..N).map(|i| format!("hi-{i:02}")).collect();
  assert_eq!(received, expected);

  drop(clients);
  stream_task.cancel();
  lio.run_timeout(Duration::from_millis(20)).unwrap();
}

#[test]
fn chain_low_capacity_falls_back_cleanly() {
  // Only 1 slot in the driver: a 4-step chain cannot occupy 4 slots at once,
  // so it must transparently fall back to sequential execution without deadlock.
  let lio = Lio::new(1).unwrap();
  let tmp = temp_dir("low_cap");
  let dir = open_dir_resource(&tmp);

  let dir_c = dir.clone();
  let (open_res, (w_res, _), sync_res) = run_model(
    &lio,
    OnceModel::new(move |cx| {
      cx.chain()
        .openat(
          &dir_c,
          cstr("tiny.txt"),
          OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
          FileMode::from_octal(0o644).unwrap(),
          |file, c| {
            c.write_at(&file, b"ok".to_vec(), 0).fsync(&file).close(file)
          },
        )
        .submit()
    }),
  );
  open_res.unwrap();
  assert_eq!(w_res.unwrap(), 2);
  sync_res.unwrap();
  assert_eq!(std::fs::read(tmp.join("tiny.txt")).unwrap(), b"ok");

  let _ = std::fs::remove_dir_all(&tmp);
}

fn chain_bind_listen_loopback(lio: &Lio) -> (DirectResource, SocketAddr) {
  for _ in 0..8 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let (sock_res, bind_res, listen_res, kept_res) = run_model(
      lio,
      OnceModel::new(move |cx| {
        cx.chain()
          .socket(
            SockDomain::IPV4,
            SockType::STREAM,
            SockProto::TCP,
            move |s, c| c.bind(&s, addr).listen(&s, 64).keep(s),
          )
          .submit()
      }),
    );
    sock_res.unwrap();
    if let Err(err) = bind_res {
      if err.kind() == io::ErrorKind::AddrInUse {
        continue;
      }
      panic!("unexpected bind error: {err}");
    }
    listen_res.unwrap();
    return (kept_res.unwrap(), addr);
  }
  panic!("failed to bind a free loopback port after 8 attempts");
}

#[test]
fn chain_socket_bind_listen_keep_and_accept() {
  let lio = Lio::new(64).unwrap();
  let (listener, addr) = chain_bind_listen_loopback(&lio);

  #[cfg(target_os = "linux")]
  assert!(listener.is_direct());

  let accepted_out = Rc::new(RefCell::new(None));
  let a_slot = Rc::clone(&accepted_out);
  let _accept = api::accept_direct(&listener)
    .with_lio(&lio)
    .when_done(move |res| *a_slot.borrow_mut() = Some(res));

  let client_out = Rc::new(RefCell::new(None));
  let c_slot = Rc::clone(&client_out);
  let _client = api::run(OnceModel::new(move |cx| {
    cx.chain()
      .socket(
        SockDomain::IPV4,
        SockType::STREAM,
        SockProto::TCP,
        move |s, c| {
          c.connect(&s, addr).send(&s, b"direct-srv".to_vec(), None).close(s)
        },
      )
      .submit()
  }))
  .with_lio(&lio)
  .when_done(move |res| *c_slot.borrow_mut() = Some(res));

  while accepted_out.borrow().is_none() || client_out.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }

  let (s_res, c_res, (sent_res, _)) = client_out.borrow_mut().take().unwrap();
  s_res.unwrap();
  c_res.unwrap();
  assert_eq!(sent_res.unwrap(), 10);

  let (conn, _peer) = accepted_out.borrow_mut().take().unwrap().unwrap();
  let (n, buf) =
    run_model(&lio, api::recv(&conn, Vec::<u8>::with_capacity(16), None));
  assert_eq!(n.unwrap(), 10);
  assert_eq!(&buf, b"direct-srv");

  run_model(&lio, api::close(conn)).unwrap();
  run_model(&lio, api::close(listener)).unwrap();
}

#[test]
fn chain_socket_bind_conflict_cancels_listen_without_leaking_slots() {
  let lio = Lio::new(64).unwrap();
  let (_occupied, addr) = bind_loopback_listener(&lio);

  for _ in 0..600 {
    let (sock_res, bind_res, listen_res) = run_model(
      &lio,
      OnceModel::new(move |cx| {
        cx.chain()
          .socket(
            SockDomain::IPV4,
            SockType::STREAM,
            SockProto::TCP,
            move |s, c| c.bind(&s, addr).listen(&s, 64).close(s),
          )
          .submit()
      }),
    );
    sock_res.unwrap();
    assert!(bind_res.is_err());
    assert!(listen_res.is_err());
  }
}
