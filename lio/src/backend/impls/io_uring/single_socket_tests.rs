use super::*;
use crate::api::resource::Resource;
use crate::backend::Tracked;
use crate::backend::op::{
  BorrowedOp, MsgBuf, MsgBufMut, MsgRecv, MsgSend, RawBuf, RawBufMut,
  ReadFlags, RecvFlags, SendFlags, SocketAddrBuf, WriteFlags,
};
use std::net::UdpSocket;
use std::os::fd::{FromRawFd, IntoRawFd};

fn pair() -> (Resource, UdpSocket) {
  let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
  let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
  receiver.connect(sender.local_addr().unwrap()).unwrap();
  sender.connect(receiver.local_addr().unwrap()).unwrap();
  sender.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  // SAFETY: ownership of this socket descriptor is transferred exactly once.
  (
    Resource::from(unsafe {
      std::os::fd::OwnedFd::from_raw_fd(receiver.into_raw_fd())
    }),
    sender,
  )
}

fn complete(backend: &mut Tracked<IoUring>, op: Op) -> isize {
  // SAFETY: `op`'s buffers stay alive until `wait` returns below.
  unsafe { backend.push(123, BorrowedOp::from_op(op)) };
  let deadline = Instant::now() + Duration::from_secs(2);
  let mut completed = Vec::new();
  loop {
    backend.wait(Some(Duration::from_millis(10)), &mut completed).unwrap();
    if !completed.is_empty() {
      assert_eq!(completed.len(), 1);
      assert_eq!(completed[0].registration_id(), 123);
      let result = completed[0].result();
      backend.wait(Some(Duration::ZERO), &mut completed).unwrap();
      assert!(completed.is_empty(), "completion must be delivered only once");
      return result;
    }
    assert!(Instant::now() < deadline, "socket operation timed out");
  }
}

#[test]
fn lowering_selects_single_buffers_without_arena_allocation() {
  let (fd, _) = pair();
  let arena = Bump::new();
  let mut data = [0; 4];
  let recv = [MsgBufMut::from_slice(&mut data)];
  let op = Op::Recv {
    fd: fd.clone(),
    msg: MsgRecv::new(&recv),
    flags: RecvFlags::empty(),
  };
  assert!(matches!(
    LoweredState::lower_in(&op, SubmitHints::default(), &arena, true, true)
      .unwrap(),
    LoweredState::SingleMsg { len: 4, .. }
  ));
  let send = [MsgBuf::from_slice(&data)];
  let op = Op::Send {
    fd: fd.clone(),
    msg: MsgSend::new(&send, None),
    flags: SendFlags::empty(),
  };
  assert!(matches!(
    LoweredState::lower_in(&op, SubmitHints::default(), &arena, true, true)
      .unwrap(),
    LoweredState::SingleMsg { len: 4, .. }
  ));
  let raw_mut = [RawBufMut::from_mut(&mut data)];
  let op = Op::Read {
    fd: fd.clone(),
    iovecs: NonNull::from(&raw_mut[0]).cast(),
    iov_count: 1,
    offset: Some(0),
    flags: ReadFlags::empty(),
  };
  assert!(matches!(
    LoweredState::lower_in(&op, SubmitHints::default(), &arena, true, true)
      .unwrap(),
    LoweredState::SingleRw { len: 4, .. }
  ));
  let raw = [RawBuf::new(&data)];
  let op = Op::Write {
    fd,
    iovecs: NonNull::from(&raw[0]).cast(),
    iov_count: 1,
    offset: Some(0),
    flags: WriteFlags::empty(),
  };
  assert!(matches!(
    LoweredState::lower_in(&op, SubmitHints::default(), &arena, true, true)
      .unwrap(),
    LoweredState::SingleRw { len: 4, .. }
  ));
  assert_eq!(arena.allocated_bytes(), 0);
}

#[test]
fn lowering_preserves_general_path_and_unsupported_kernel_fallback() {
  let (fd, peer) = pair();
  let arena = Bump::new();
  let data = [0; 4];
  let send = [MsgBuf::from_slice(&data), MsgBuf::from_slice(&data)];
  for (bufs, to, supported) in [
    (&send[..], None, true),
    (&send[..1], Some(peer.local_addr().unwrap()), true),
    (&send[..1], None, false),
  ] {
    let op = Op::Send {
      fd: fd.clone(),
      msg: MsgSend::new(bufs, to),
      flags: SendFlags::empty(),
    };
    assert!(matches!(
      LoweredState::lower_in(
        &op,
        SubmitHints::default(),
        &arena,
        supported,
        true
      )
      .unwrap(),
      LoweredState::Msg(_)
    ));
  }
  let mut data = [0; 4];
  let recv = [MsgBufMut::from_slice(&mut data)];
  let mut from = SocketAddrBuf::unspecified();
  let op = Op::Recv {
    fd: fd.clone(),
    msg: MsgRecv::with_from(&recv, NonNull::from(&mut from)),
    flags: RecvFlags::empty(),
  };
  assert!(matches!(
    LoweredState::lower_in(&op, SubmitHints::default(), &arena, true, true)
      .unwrap(),
    LoweredState::Msg(_)
  ));
  let op = Op::Recv {
    fd: fd.clone(),
    msg: MsgRecv::new(&recv),
    flags: RecvFlags::empty(),
  };
  assert!(matches!(
    LoweredState::lower_in(&op, SubmitHints::default(), &arena, false, true)
      .unwrap(),
    LoweredState::Msg(_)
  ));
  let raw = [RawBuf::new(&data), RawBuf::new(&data)];
  for (count, supported) in [(2, true), (1, false)] {
    let op = Op::Write {
      fd: fd.clone(),
      iovecs: NonNull::from(&raw[0]).cast(),
      iov_count: count,
      offset: Some(0),
      flags: WriteFlags::empty(),
    };
    assert!(matches!(
      LoweredState::lower_in(
        &op,
        SubmitHints::default(),
        &arena,
        true,
        supported
      )
      .unwrap(),
      LoweredState::Rw(_)
    ));
  }
}

#[test]
fn oversized_buffers_are_not_truncated_to_u32() {
  let (fd, _) = pair();
  let arena = Bump::new();
  // A 32-bit `usize` cannot hold a length past `u32::MAX`, so the cast
  // cannot truncate there.
  let Some(len) = (u32::MAX as usize).checked_add(1) else { return };
  // Metadata-only check: these descriptors are never submitted. Lowering
  // copies the pointer and the full length. The pointer is dangling and
  // must not be dereferenced.
  let bufs = [MsgBuf { ptr: NonNull::dangling(), len }];
  let op = Op::Send {
    fd: fd.clone(),
    msg: MsgSend::new(&bufs, None),
    flags: SendFlags::empty(),
  };
  assert_lowered_len(&arena, &op, len);
  let bufs = [MsgBufMut { ptr: NonNull::dangling(), len }];
  let op = Op::Recv { fd, msg: MsgRecv::new(&bufs), flags: RecvFlags::empty() };
  assert_lowered_len(&arena, &op, len);
}

fn assert_lowered_len(arena: &Bump, op: &Op, len: usize) {
  let lowered =
    LoweredState::lower_in(op, SubmitHints::default(), arena, true, true)
      .unwrap();
  let LoweredState::Msg(state) = lowered else {
    panic!("a length above u32::MAX must stay on the message path");
  };
  // SAFETY: `arena` owns `state` for this assertion. Only the stored length
  // is read. The buffer address is dangling and is not dereferenced.
  let state = unsafe { state.as_ref() };
  assert_eq!(state.iov_count, 1);
  assert_eq!(state.iovecs.as_slice()[0].iov_len, len);
}

#[test]
fn udp_peek_truncation_and_zero_length_match_general_path() {
  for general in [false, true] {
    let mut backend = Tracked::new(IoUring::default());
    backend.init(8).unwrap();
    if general {
      backend.backend_mut().single_socket = false;
    }
    let (fd, peer) = pair();
    peer.send(b"payload").unwrap();
    // A peek leaves the datagram queued; the plain recv then truncates it.
    for flags in [RecvFlags::PEEK, RecvFlags::empty()] {
      let mut data = [0; 3];
      let bufs = [MsgBufMut::from_slice(&mut data)];
      let op = Op::Recv { fd: fd.clone(), msg: MsgRecv::new(&bufs), flags };
      assert_eq!(complete(&mut backend, op), 3);
      assert_eq!(&data, b"pay");
    }
    // A zero-length datagram must still be sent and consumed as a message.
    let bufs = [MsgBuf::from_slice(&[])];
    let op = Op::Send {
      fd: fd.clone(),
      msg: MsgSend::new(&bufs, None),
      flags: SendFlags::empty(),
    };
    assert_eq!(complete(&mut backend, op), 0);
    assert_eq!(peer.recv(&mut [0; 1]).unwrap(), 0);
    peer.send(&[]).unwrap();
    let mut empty = [];
    let bufs = [MsgBufMut::from_slice(&mut empty)];
    let op =
      Op::Recv { fd, msg: MsgRecv::new(&bufs), flags: RecvFlags::empty() };
    assert_eq!(complete(&mut backend, op), 0);
  }
}
