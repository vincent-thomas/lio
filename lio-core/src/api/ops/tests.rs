use super::*;
use crate::Lio;
use crate::api;
use crate::backend::Checked;
use crate::backend::sys::{Caps, CqeFlags, FileTime, OpId};
use crate::backend::testing::{POISON, ScriptedBackend};
use alloc_crate::rc::Rc;
use core::cell::RefCell;

#[test]
fn leaf_ops_submit_expected_masks_and_validate_inputs() {
  let backend = ScriptedBackend::auto(Ok(3));
  let lio = Lio::new_with_backend(Checked::new(backend), 8).unwrap();
  let fd = Handle::stdin();
  let cwd = DirHandle::cwd();
  let addr: SocketAddr = "127.0.0.1:4000".parse().unwrap();

  lio.block_on(api::nop()).unwrap().unwrap();
  lio.block_on(api::bind(&fd, addr)).unwrap().unwrap();
  lio.block_on(api::connect(&fd, addr)).unwrap().unwrap();
  lio.block_on(api::listen(&fd, 8)).unwrap().unwrap();
  lio.block_on(api::shutdown(&fd, ShutdownHow::Write)).unwrap().unwrap();
  lio.block_on(api::fsync(&fd)).unwrap().unwrap();
  lio.block_on(api::fdatasync(&fd)).unwrap().unwrap();
  lio.block_on(api::ftruncate(&fd, 64)).unwrap().unwrap();
  lio.block_on(api::mkdirat(&cwd, "dir", FileMode::empty())).unwrap().unwrap();
  lio.block_on(api::unlinkat(&cwd, "f", UnlinkKind::File)).unwrap().unwrap();
  lio.block_on(api::renameat(&cwd, "a", &cwd, "b")).unwrap().unwrap();
  lio
    .block_on(api::linkat(&cwd, "a", &cwd, "b", LinkKind::Soft))
    .unwrap()
    .unwrap();
  lio.block_on(api::fstat(&fd)).unwrap().unwrap();
  lio.block_on(api::statat(&cwd, "a", true)).unwrap().unwrap();
  lio
    .block_on(api::readdir(
      &fd,
      ReadDirBuf::with_capacity_in(4096, 64, lio.alloc()),
    ))
    .unwrap()
    .unwrap();
  let sn = lio.block_on(api::local_addr(&fd)).unwrap().unwrap();
  assert!(sn.ip().is_loopback());
  let pn = lio.block_on(api::peer_addr(&fd)).unwrap().unwrap();
  assert!(pn.ip().is_loopback());
  let (rl_res, rl_buf) = lio
    .block_on(api::readlinkat(&cwd, "lnk", Vec::<u8>::with_capacity(8)))
    .unwrap();
  assert_eq!(rl_res.unwrap(), 3);
  assert_eq!(rl_buf, [POISON; 3]);
  let (cwd_res, cwd_buf) =
    lio.block_on(api::getcwd(Vec::<u8>::with_capacity(8))).unwrap();
  assert_eq!(cwd_res.unwrap(), 3);
  assert_eq!(cwd_buf.len(), 3);
  let pid =
    lio.block_on(api::spawn("/bin/true", ["true"], None)).unwrap().unwrap();
  assert_eq!(pid.as_raw(), 3);
}

#[test]
fn vectored_rw_and_invalid_offsets_or_timestamps_or_nul_paths() {
  let backend = ScriptedBackend::auto(Ok(5));
  let lio = Lio::new_with_backend(Checked::new(backend), 8).unwrap();
  let fd = Handle::stdin();

  let bufs = (Vec::<u8>::with_capacity(3), Vec::<u8>::with_capacity(4));
  let (res, (b0, b1)) = lio.block_on(api::read(&fd, bufs)).unwrap();
  assert_eq!(res.unwrap(), 5);
  assert_eq!((b0.len(), b1.len()), (3, 2));

  let (bad_r, rbuf) = lio
    .block_on(api::read_at(&fd, Vec::<u8>::with_capacity(4), u64::MAX))
    .unwrap();
  assert_eq!(bad_r.unwrap_err().reason(), Some(Reason::OffsetOverflow));
  assert_eq!(rbuf.capacity(), 4);

  let bad_trunc = lio.block_on(api::ftruncate(&fd, u64::MAX)).unwrap();
  assert_eq!(bad_trunc.unwrap_err().reason(), Some(Reason::OffsetOverflow));

  let bad_time = FileTimeUpdate::At(FileTime { secs: 0, nanos: 1_000_000_000 });
  let t_err = lio
    .block_on(api::futimens(&fd, bad_time, FileTimeUpdate::Omit))
    .unwrap()
    .unwrap_err();
  assert_eq!(t_err.reason(), Some(Reason::InvalidTimestamp));

  let nul_err = lio
    .block_on(api::statat(&DirHandle::cwd(), "bad\0path", true))
    .unwrap()
    .unwrap_err();
  assert_eq!(nul_err.reason(), Some(Reason::InteriorNul));
}

#[test]
fn accept_multi_rearms_on_cancelled_and_falls_back_when_unsupported() {
  let caps = Caps {
    flags: CapFlags::ACCEPT_MULTI | CapFlags::FIXED_FILES,
    fixed_files: 4,
    ..Caps::NONE
  };
  let backend = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
  let seen = Rc::new(RefCell::new(Vec::new()));
  let sink = seen.clone();
  let task = api::accept_multi(&Handle::stdin())
    .with_lio(&lio)
    .for_each(move |item| sink.borrow_mut().push(item));
  assert_eq!(backend.in_flight().len(), 1);
  let id0 = backend.in_flight()[0];
  backend.complete_with_flags(id0, Ok(2), CqeFlags::MORE, 0);
  backend.complete_with_flags(
    id0,
    Err(Error::cancelled()),
    CqeFlags::empty(),
    0,
  );
  lio.try_run().unwrap();
  assert_eq!(seen.borrow().len(), 1);
  assert!(seen.borrow()[0].as_ref().unwrap().is_fixed());
  assert_eq!(backend.in_flight().len(), 1);

  let id1 = backend.in_flight()[0];
  backend.complete_err(id1, Error::from_os(ErrorKind::Other, 5));
  lio.try_run().unwrap();
  assert_eq!(seen.borrow().len(), 2);
  assert!(seen.borrow()[1].is_err());
  seen.borrow_mut().clear();
  assert!(!task.cancel());

  let fb_backend = ScriptedBackend::new();
  let fb_lio =
    Lio::new_with_backend(Checked::new(fb_backend.clone()), 4).unwrap();
  let fb_seen = Rc::new(RefCell::new(Vec::new()));
  let fb_sink = fb_seen.clone();
  let _t = api::accept_multi(&Handle::stdin())
    .with_lio(&fb_lio)
    .for_each(move |item| fb_sink.borrow_mut().push(item));
  fb_backend.complete_err(OpId(0), Error::from_os(ErrorKind::Other, 5));
  fb_lio.try_run().unwrap();
  assert_eq!(fb_seen.borrow().len(), 1);
  assert!(fb_seen.borrow()[0].is_err());
}

#[test]
fn unix_addr_decodes_unnamed_named_and_rejects_ip() {
  assert!(UnixAddr::from_net_addr(None).unwrap().is_unnamed());
  assert!(
    UnixAddr::from_net_addr(Some(NetAddr::unix(b"\0abstract").unwrap()))
      .unwrap()
      .is_unnamed()
  );
  let named =
    UnixAddr::from_net_addr(Some(NetAddr::unix(b"/tmp/s.sock\0").unwrap()))
      .unwrap();
  assert_eq!(named.as_bytes(), Some(&b"/tmp/s.sock"[..]));
  let ip: NetAddr = "127.0.0.1:80".parse::<SocketAddr>().unwrap().into();
  assert_eq!(
    UnixAddr::from_net_addr(Some(ip)).unwrap_err().kind(),
    ErrorKind::Unsupported
  );
}

#[test]
fn recv_multi_spurious_cancel_rearms_while_explicit_cancel_ends() {
  let caps = Caps { flags: CapFlags::RECV_MULTI, ..Caps::NONE };
  let backend = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
  lio.register_buf_group(1, 16, 4).unwrap();

  let seen = Rc::new(RefCell::new(Vec::new()));
  let sink = seen.clone();
  let task = api::recv_multi(&Handle::stdin(), 1, None)
    .with_lio(&lio)
    .for_each(move |item| sink.borrow_mut().push(item));

  assert_eq!(backend.in_flight().len(), 1);
  let id0 = backend.in_flight()[0];
  backend.complete_err(id0, Error::cancelled());
  lio.try_run().unwrap();
  assert!(seen.borrow().is_empty());
  assert_eq!(backend.in_flight().len(), 1);

  let id1 = backend.in_flight()[0];
  assert!(task.cancel());
  backend.complete_err(id1, Error::cancelled());
  lio.try_run().unwrap();
  assert!(seen.borrow().is_empty());
  assert!(backend.in_flight().is_empty());
}
