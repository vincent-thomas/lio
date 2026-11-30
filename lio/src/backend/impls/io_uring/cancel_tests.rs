use super::*;
use crate::api::resource::Resource;
use crate::backend::Tracked;
use crate::backend::op::{BorrowedMsgBufMut, BorrowedOp, RecvFlags};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

fn socket_pair() -> (Resource, Resource) {
  let mut fds = [0; 2];
  // SAFETY: `fds` is two writable integers for `socketpair` to fill.
  let rc = unsafe {
    libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr())
  };
  assert_eq!(rc, 0, "socketpair: {}", io::Error::last_os_error());
  for fd in fds {
    // SAFETY: `fd` is one of the sockets just opened.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0, "fcntl: {}", io::Error::last_os_error());
    // SAFETY: same descriptor.
    let rc =
      unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(rc, 0, "fcntl: {}", io::Error::last_os_error());
  }
  // SAFETY: each descriptor is transferred into an `OwnedFd` once.
  (
    Resource::from(unsafe { OwnedFd::from_raw_fd(fds[0]) }),
    Resource::from(unsafe { OwnedFd::from_raw_fd(fds[1]) }),
  )
}

/// Fills every free submission-queue slot with a nop. The nops are not
/// submitted. Their completions are not operations.
fn fill_submission_queue(ring: &mut LioUring) {
  let room = ring.sq_space_left();
  assert!(room > 0, "submission queue was already full");
  for _ in 0..room {
    // SAFETY: a nop names no memory.
    unsafe { ring.push(Nop::new().build(), CANCEL_USER_DATA) }.unwrap();
  }
  assert_eq!(ring.sq_space_left(), 0);
}

/// One receive, and a submission queue with no free slot.
///
/// `buf` is on the heap: the receive stores that address.
struct PendingRecv {
  backend: Tracked<IoUring>,
  read: Resource,
  peer: Resource,
  buf: Box<[u8; 4]>,
}

fn pending_recv(submitted: bool) -> PendingRecv {
  let mut backend = Tracked::new(IoUring::new());
  backend.init(4).unwrap();
  let (read, peer) = socket_pair();
  let mut buf = Box::new([0; 4]);
  let bufs = [BorrowedMsgBufMut::from_slice(&mut buf[..])];
  // SAFETY: `buf`'s heap address stays put for the life of `PendingRecv`.
  unsafe {
    backend.push(1, BorrowedOp::recv(read.clone(), &bufs, RecvFlags::empty()))
  };
  assert_eq!(backend.in_flight(), 1);
  if submitted {
    let mut completed = Vec::new();
    backend.wait(Some(Duration::ZERO), &mut completed).unwrap();
    assert!(completed.is_empty(), "recv without data must stay pending");
  }
  fill_submission_queue(backend.backend_mut().ring());
  PendingRecv { backend, read, peer, buf }
}

fn finish_cancelled(pending: &mut PendingRecv, already: bool) {
  let mut completed = Vec::new();
  if !already {
    let deadline = Instant::now() + Duration::from_secs(2);
    while completed.is_empty() {
      assert!(Instant::now() < deadline, "cancel was not reported");
      pending
        .backend
        .wait(Some(Duration::from_millis(10)), &mut completed)
        .unwrap();
    }
  } else {
    pending.backend.wait(Some(Duration::ZERO), &mut completed).unwrap();
  }
  assert_eq!(completed.len(), 1, "{completed:?}");
  assert_eq!(completed[0].registration_id(), 1);
  assert!(
    completed[0].is_cancelled() && completed[0].result() < 0,
    "got {}",
    completed[0].result()
  );
  drop(completed);
  assert_eq!(pending.backend.in_flight(), 0);

  // SAFETY: `peer` owns the descriptor. `MSG_DONTWAIT` so a full buffer
  // cannot block the test.
  let sent = unsafe {
    libc::send(
      pending.peer.as_raw_fd(),
      b"late".as_ptr().cast(),
      4,
      libc::MSG_DONTWAIT,
    )
  };
  assert_eq!(sent, 4, "send: {}", io::Error::last_os_error());
  let mut extra = Vec::new();
  let until = Instant::now() + Duration::from_millis(50);
  while Instant::now() < until {
    pending.backend.wait(Some(Duration::from_millis(10)), &mut extra).unwrap();
    assert!(extra.is_empty(), "cancelled recv completed again: {extra:?}");
  }
  assert_eq!(*pending.buf, [0; 4], "a cancelled recv must not fill its buffer");
  let _ = &pending.read;
}

#[test]
#[cfg_attr(miri, ignore = "needs a real backend")]
fn cancel_reports_a_request_the_kernel_has_not_read() {
  let mut pending = pending_recv(false);
  // The submission queue is full, so an AsyncCancel cannot be pushed
  // until something is submitted. The receive itself has not been
  // submitted: cancel has to report it, not leave it in flight.
  pending.backend.cancel(1);
  assert_eq!(
    pending.backend.in_flight(),
    0,
    "cancel left the receive in flight"
  );
  finish_cancelled(&mut pending, true);
}

#[test]
#[cfg_attr(miri, ignore = "needs a real backend")]
fn cancel_reports_a_running_request_when_the_submission_queue_is_full() {
  let mut pending = pending_recv(true);
  pending.backend.cancel(1);
  finish_cancelled(&mut pending, false);
}
