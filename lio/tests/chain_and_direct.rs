#![allow(
  clippy::similar_names,
  clippy::items_after_statements,
  clippy::option_if_let_else
)]
#![cfg(feature = "backend_impls")]

mod common;

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use lio::api::{
  self, FileMode, OpenFlags, ShutdownHow, SockDomain, SockProto, SockType,
  UnlinkKind,
};
use lio::chain::{ChainGlobalExt, chain};
use lio::model::OpModel;
use lio::{BufResult, DirHandle, ErrorKind, Handle, Io, Lio, LioOsExt, Reason};

fn run_model<M>(lio: &Lio, model: M) -> M::Item
where
  M: OpModel + 'static,
{
  let out = Rc::new(RefCell::new(None));
  let slot = Rc::clone(&out);
  let _task = Io::new(model).with_lio(lio).when_done(move |item| {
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

const fn cstr(s: &'static str) -> &'static str {
  s
}

fn open_dir_resource(path: &std::path::Path) -> DirHandle {
  common::open_dir(path)
}

fn bind_loopback_listener(lio: &Lio) -> (Handle, SocketAddr) {
  let sock = run_model(
    lio,
    api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP).os_handle(),
  )
  .unwrap();
  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
  run_model(lio, api::bind(&sock, addr)).unwrap();
  run_model(lio, api::listen(&sock, 64)).unwrap();
  let bound = common::get_bound_addr(&sock);
  (sock, bound)
}

#[test]
fn direct_openat_write_read_fstat_and_drop_close() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("direct_rw");
  let dir = open_dir_resource(&tmp);

  let direct = run_model(
    &lio,
    api::openat(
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

  drop(direct);
  lio.try_run().unwrap();

  let (ores, fst) = run_model(
    &lio,
    chain().with_handle(
      api::openat(&dir, cstr("hello.txt"), OpenFlags::READ, FileMode::empty()),
      |f, c| c.then(api::fstat(&f)).build(),
    ),
  );
  drop(ores.unwrap());
  assert_eq!(fst.unwrap().size, 6);

  for _ in 0..600 {
    let d = run_model(
      &lio,
      api::openat(&dir, cstr("hello.txt"), OpenFlags::READ, FileMode::empty()),
    )
    .unwrap();
    if d.is_fixed() {
      let other = Lio::new(8).unwrap();
      let (res, _) =
        run_model(&other, api::read_at(&d, Vec::<u8>::with_capacity(8), 0));
      let err = res.unwrap_err();
      assert_eq!(err.kind(), ErrorKind::InvalidInput);
      assert_eq!(err.reason(), Some(Reason::ForeignDriver));
    }
    drop(d);
    lio.try_run().unwrap();
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_openat_read_and_slot_reuse() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("open_read_close");
  std::fs::write(tmp.join("a.txt"), b"hello linked world").unwrap();
  let dir = open_dir_resource(&tmp);

  for _ in 0..600 {
    let (open_res, (read_res, buf)): (
      lio::Result<Handle>,
      BufResult<usize, Vec<u8>>,
    ) = run_model(
      &lio,
      chain().with_handle(
        api::openat(&dir, cstr("a.txt"), OpenFlags::READ, FileMode::empty()),
        |file, c| {
          c.then(api::read_at(&file, Vec::<u8>::with_capacity(64), 0)).build()
        },
      ),
    );
    drop(open_res.unwrap());
    assert_eq!(read_res.unwrap(), 18);
    assert_eq!(&buf, b"hello linked world");
    lio.try_run().unwrap();
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_openat_error_cancels_read_without_leaking_slots() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("open_err");
  let dir = open_dir_resource(&tmp);

  for _ in 0..600 {
    let (open_res, (read_res, buf)) = run_model(
      &lio,
      chain().with_handle(
        api::openat(
          &dir,
          cstr("does_not_exist.txt"),
          OpenFlags::READ,
          FileMode::empty(),
        ),
        |file, c| {
          c.then(api::read_at(&file, Vec::<u8>::with_capacity(32), 0)).build()
        },
      ),
    );
    assert_eq!(open_res.unwrap_err().kind(), ErrorKind::NotFound);
    assert!(read_res.is_err());
    assert_eq!(buf, [] as [u8; 0]);
    assert_eq!(buf.capacity(), 32);
    lio.try_run().unwrap();
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_read_eisdir_still_releases_slot() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("read_eisdir");
  std::fs::create_dir(tmp.join("subdir")).unwrap();
  let dir = open_dir_resource(&tmp);

  for _ in 0..600 {
    let (open_res, (read_res, buf)) = run_model(
      &lio,
      chain().with_handle(
        api::openat(&dir, cstr("subdir"), OpenFlags::READ, FileMode::empty()),
        |file, c| {
          c.then(api::read_at(&file, Vec::<u8>::with_capacity(16), 0)).build()
        },
      ),
    );
    drop(open_res.unwrap());
    assert!(read_res.is_err());
    assert_eq!(buf, [] as [u8; 0]);
    lio.try_run().unwrap();
  }

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_openat_write_fsync_and_external_wal() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("write_fsync");
  let dir = open_dir_resource(&tmp);

  let (open_res, (write_res, _wbuf), sync_res) = run_model(
    &lio,
    chain().with_handle(
      api::openat(
        &dir,
        cstr("wal.log"),
        OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
        FileMode::from_octal(0o644).unwrap(),
      ),
      |file, c| {
        c.then(api::write_at(&file, b"record-1\n".to_vec(), 0))
          .then(api::fsync(&file))
          .build()
      },
    ),
  );
  drop(open_res.unwrap());
  assert_eq!(write_res.unwrap(), 9);
  sync_res.unwrap();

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
  let ((w2, _), s2) = run_model(
    &lio,
    chain()
      .push(api::write_at(&wal, b"record-2\n".to_vec(), 9))
      .then(api::fdatasync(&wal))
      .build(),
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

  let (open_res, (r1, buf1)) = run_model(
    &lio,
    chain().with_handle(
      api::openat(&dir, cstr("src.txt"), OpenFlags::READ, FileMode::empty()),
      |file, c| {
        c.then(api::read_at(&file, Vec::<u8>::with_capacity(5), 0)).build()
      },
    ),
  );
  let kept: Handle = open_res.unwrap();
  assert_eq!(r1.unwrap(), 5);
  assert_eq!(&buf1, b"01234");

  let ((r2, buf2),) = run_model(
    &lio,
    chain().push(api::read_at(&kept, Vec::<u8>::with_capacity(5), 5)).build(),
  );
  drop(kept);
  assert_eq!(r2.unwrap(), 5);
  assert_eq!(&buf2, b"56789");

  let (oa, ob, (ra, bufa), (wb, _)) = run_model(
    &lio,
    chain().with_handle(
      api::openat(&dir, cstr("src.txt"), OpenFlags::READ, FileMode::empty()),
      |fa, c| {
        c.with_handle(
          api::openat(
            &dir,
            cstr("dst.txt"),
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
            FileMode::from_octal(0o644).unwrap(),
          ),
          |fb, c| {
            c.then(api::read_at(&fa, Vec::<u8>::with_capacity(10), 0))
              .then(api::write_at(&fb, b"nested-ok".to_vec(), 0))
              .build()
          },
        )
      },
    ),
  );
  drop((oa.unwrap(), ob.unwrap()));
  assert_eq!(ra.unwrap(), 10);
  assert_eq!(&bufa, b"0123456789");
  assert_eq!(wb.unwrap(), 9);
  assert_eq!(std::fs::read(tmp.join("dst.txt")).unwrap(), b"nested-ok");

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_hard_continues_after_error_unlike_soft_link() {
  let lio = Lio::new(64).unwrap();
  let tmp = temp_dir("hardlink");
  let dir = open_dir_resource(&tmp);

  let (u1, m1) = run_model(
    &lio,
    chain()
      .push(api::unlinkat(&dir, cstr("missing"), UnlinkKind::File))
      .then(api::mkdirat(
        &dir,
        cstr("should_not_exist"),
        FileMode::from_octal(0o755).unwrap(),
      ))
      .build(),
  );
  assert_eq!(u1.unwrap_err().kind(), ErrorKind::NotFound);
  assert!(m1.is_err());
  assert!(!tmp.join("should_not_exist").exists());

  let (u2, m2) = run_model(
    &lio,
    chain()
      .push(api::unlinkat(&dir, cstr("missing"), UnlinkKind::File))
      .hard()
      .then(api::mkdirat(
        &dir,
        cstr("must_exist"),
        FileMode::from_octal(0o755).unwrap(),
      ))
      .build(),
  );
  assert_eq!(u2.unwrap_err().kind(), ErrorKind::NotFound);
  m2.unwrap();
  assert!(tmp.join("must_exist").is_dir());

  let (o1, m3) = run_model(
    &lio,
    chain().with_handle(
      api::openat(&dir, cstr("missing"), OpenFlags::READ, FileMode::empty()),
      |_, c| {
        c.then(api::mkdirat(
          &dir,
          cstr("open_soft_no"),
          FileMode::from_octal(0o755).unwrap(),
        ))
        .build()
      },
    ),
  );
  assert_eq!(o1.unwrap_err().kind(), ErrorKind::NotFound);
  assert!(m3.is_err());
  assert!(!tmp.join("open_soft_no").exists());

  let (o2, m4) = run_model(
    &lio,
    chain().with_handle(
      api::openat(&dir, cstr("missing"), OpenFlags::READ, FileMode::empty()),
      |_, c| {
        c.hard()
          .then(api::mkdirat(
            &dir,
            cstr("open_hard_yes"),
            FileMode::from_octal(0o755).unwrap(),
          ))
          .build()
      },
    ),
  );
  assert_eq!(o2.unwrap_err().kind(), ErrorKind::NotFound);
  m4.unwrap();
  assert!(tmp.join("open_hard_yes").is_dir());

  let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn chain_tcp_accept_recv_and_socket_connect_send() {
  let lio = Lio::new(64).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let server_out: Rc<RefCell<Option<_>>> = Rc::new(RefCell::new(None));
  let s_slot = Rc::clone(&server_out);
  let _server = chain()
    .with_handle(api::accept(&listener), |conn, c| {
      c.then(api::recv(&conn, Vec::<u8>::with_capacity(32), None)).build()
    })
    .with_lio(&lio)
    .when_done(move |res| *s_slot.borrow_mut() = Some(res));

  let client_out: Rc<RefCell<Option<_>>> = Rc::new(RefCell::new(None));
  let c_slot = Rc::clone(&client_out);
  let _client = chain()
    .with_handle(
      api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
      |sock, c| {
        c.then(api::connect(&sock, addr))
          .then(api::send(&sock, b"ping-chain".to_vec(), None))
          .build()
      },
    )
    .with_lio(&lio)
    .when_done(move |res| *c_slot.borrow_mut() = Some(res));

  while server_out.borrow().is_none() || client_out.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }

  let (acc_res, (recv_res, rbuf)) = server_out.borrow_mut().take().unwrap();
  let (server_conn, _peer) = acc_res.unwrap();
  assert_eq!(recv_res.unwrap(), 10);
  assert_eq!(&rbuf, b"ping-chain");

  let (sock_res, conn_res, (send_res, _)) =
    client_out.borrow_mut().take().unwrap();
  let client_sock = sock_res.unwrap();
  conn_res.unwrap();
  assert_eq!(send_res.unwrap(), 10);

  let ((sres, _), shut_res) = run_model(
    &lio,
    chain()
      .push(api::send(&server_conn, b"pong".to_vec(), None))
      .then(api::shutdown(&server_conn, ShutdownHow::Write))
      .build(),
  );
  drop(server_conn);
  assert_eq!(sres.unwrap(), 4);
  shut_res.unwrap();

  let (cr, cbuf) = run_model(
    &lio,
    api::recv(&client_sock, Vec::<u8>::with_capacity(16), None),
  );
  assert_eq!(cr.unwrap(), 4);
  assert_eq!(&cbuf, b"pong");
}

#[test]
fn chain_step_timeout_fires_and_does_not_fire() {
  let lio = Lio::new(64).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let client = run_model(
    &lio,
    api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
  )
  .unwrap();
  let acc_out = Rc::new(RefCell::new(None));
  let a_slot = Rc::clone(&acc_out);
  let _a = api::accept(&listener)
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

  let ((r_res, buf),) = run_model(
    &lio,
    chain()
      .push(api::recv(&server, Vec::<u8>::with_capacity(16), None))
      .step_timeout(Duration::from_millis(30))
      .build(),
  );
  assert_eq!(r_res.unwrap_err().kind(), ErrorKind::TimedOut);
  assert_eq!(buf.capacity(), 16);

  let (s_res, _) = run_model(&lio, api::send(&client, b"fast".to_vec(), None));
  assert_eq!(s_res.unwrap(), 4);

  let ((r2, buf2),) = run_model(
    &lio,
    chain()
      .push(api::recv(&server, Vec::<u8>::with_capacity(16), None))
      .step_timeout(Duration::from_secs(5))
      .build(),
  );
  assert_eq!(r2.unwrap(), 4);
  assert_eq!(&buf2, b"fast");
}

#[test]
fn chain_cancel_mid_flight_cleans_up_cleanly() {
  let lio = Lio::new(64).unwrap();
  let (listener, _addr) = bind_loopback_listener(&lio);

  let task = chain()
    .with_handle(api::accept(&listener), |conn, c| {
      c.then(api::recv(&conn, Vec::<u8>::with_capacity(32), None)).build()
    })
    .with_lio(&lio)
    .when_done(|_| panic!("cancelled chain must not deliver"));

  lio.try_run().unwrap();
  task.cancel();
  lio.run_timeout(Duration::from_millis(20)).unwrap();
}

#[test]
fn accept_multi_handles_multiple_connections() {
  let lio = Lio::new(128).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let accepted: Rc<RefCell<Vec<Handle>>> = Rc::new(RefCell::new(Vec::new()));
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
    let msg = format!("msg-{i:02}").into_bytes();
    let (conn_res, (send_res, _)) = run_model(
      &lio,
      chain()
        .push(api::connect(&client, addr))
        .then(api::send(&client, msg, None))
        .build(),
    );
    conn_res.unwrap();
    assert_eq!(send_res.unwrap(), 6);
    clients.push(client);
  }

  while accepted.borrow().len() < N {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }

  let server_conns: Vec<Handle> = std::mem::take(&mut *accepted.borrow_mut());
  assert_eq!(server_conns.len(), N);

  let mut received = Vec::with_capacity(N);
  for conn in server_conns {
    let (n, buf) =
      run_model(&lio, api::recv(&conn, Vec::<u8>::with_capacity(16), None));
    assert_eq!(n.unwrap(), 6);
    received.push(String::from_utf8(buf).unwrap());
  }
  received.sort();
  let expected: Vec<String> = (0..N).map(|i| format!("msg-{i:02}")).collect();
  assert_eq!(received, expected);

  drop(clients);
  stream_task.cancel();
  lio.run_timeout(Duration::from_millis(20)).unwrap();
}

#[test]
fn chain_low_capacity_falls_back_cleanly() {
  let lio = Lio::new(1).unwrap();
  let tmp = temp_dir("low_cap");
  let dir = open_dir_resource(&tmp);

  let (open_res, (w_res, _), sync_res) = run_model(
    &lio,
    chain().with_handle(
      api::openat(
        &dir,
        cstr("tiny.txt"),
        OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
        FileMode::from_octal(0o644).unwrap(),
      ),
      |file, c| {
        c.then(api::write_at(&file, b"ok".to_vec(), 0))
          .then(api::fsync(&file))
          .build()
      },
    ),
  );
  drop(open_res.unwrap());
  assert_eq!(w_res.unwrap(), 2);
  sync_res.unwrap();
  assert_eq!(std::fs::read(tmp.join("tiny.txt")).unwrap(), b"ok");

  let _ = std::fs::remove_dir_all(&tmp);
}
