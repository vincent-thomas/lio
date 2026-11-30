#![allow(clippy::unnecessary_safety_comment)]

use super::{Interest, ReadinessPoll};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

// Helper utilities

mod immediate_sockets {
  use super::super::Poller;
  use crate::api::{op::Action, resource::Resource};
  use crate::backend::Tracked;
  use crate::backend::op::{
    MsgBuf, MsgBufMut, MsgRecv, MsgSend, Op, RecvFlags, SendFlags,
  };
  use std::io::{Read, Write};
  use std::os::fd::{FromRawFd, IntoRawFd};
  use std::os::unix::net::UnixStream;
  use std::ptr::NonNull;
  use std::time::Duration;

  fn pair(nonblocking: bool) -> (Resource, UnixStream) {
    let (socket, peer) = UnixStream::pair().unwrap();
    socket.set_nonblocking(nonblocking).unwrap();
    // SAFETY: the UnixStream transfers exclusive ownership of its descriptor.
    (
      Resource::from(unsafe {
        std::os::fd::OwnedFd::from_raw_fd(socket.into_raw_fd())
      }),
      peer,
    )
  }

  fn backend() -> Tracked<Poller> {
    let mut backend = Tracked::new(Poller::new());
    backend.init(4).unwrap();
    backend
  }

  /// A five-byte receive. The test keeps it alive, boxed so the buffer and
  /// its descriptor stay in place, until the backend is finished with it.
  struct Receive {
    socket: Resource,
    bytes: [u8; 5],
    region: Option<MsgBufMut>,
  }

  impl Receive {
    fn new(socket: &Resource) -> Box<Self> {
      Box::new(Self { socket: socket.clone(), bytes: [0; 5], region: None })
    }

    fn action(&mut self) -> Action<'_> {
      let bytes = NonNull::from(&mut self.bytes).cast();
      // SAFETY: the region is `self.bytes`, which the test keeps alive and
      // in place until the backend is finished.
      let region =
        self.region.insert(unsafe { MsgBufMut::from_raw_parts(bytes, 5) });
      action_io!(Op::Recv {
        fd: self.socket.clone(),
        msg: MsgRecv::new(std::slice::from_ref(region)),
        flags: RecvFlags::empty(),
      })
    }
  }

  /// A send of `hello`, kept alive the same way.
  struct Send {
    socket: Resource,
    bytes: [u8; 5],
    region: Option<MsgBuf>,
  }

  impl Send {
    fn new(socket: &Resource) -> Box<Self> {
      Box::new(Self { socket: socket.clone(), bytes: *b"hello", region: None })
    }

    fn action(&mut self) -> Action<'_> {
      let region = self.region.insert(MsgBuf::from_slice(&self.bytes));
      action_io!(Op::Send {
        fd: self.socket.clone(),
        msg: MsgSend::new(std::slice::from_ref(region), None),
        flags: SendFlags::empty(),
      })
    }
  }

  fn queue(backend: &mut Tracked<Poller>, id: u64, action: Action<'_>) {
    let Action::Io(op) = action else {
      panic!("expected I/O");
    };
    // Poller does not use the step arena. The caller keeps what `action`
    // borrows boxed, so the buffers and message descriptors stay in place
    // until the backend finishes. `from_model` names that borrow.
    backend.push_model(id, op, crate::backend::Keep::new(), false);
  }

  #[test]
  fn ready_receive_does_not_register_readiness() {
    let (socket, mut peer) = pair(true);
    peer.write_all(b"hello").unwrap();
    let mut model = Receive::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 11, model.action());
    assert_eq!(backend.backend().parked.len(), 0);
    let mut completed = Vec::new();
    // It finished at the flush: a wait with a limit fails where one without
    // would hang, if it had not.
    backend.wait(Some(Duration::from_secs(2)), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].registration_id(), 11);
    assert_eq!(completed[0].result(), 5);
    assert_eq!(&model.bytes, b"hello");
  }

  #[test]
  fn unavailable_receive_is_registered_and_completes_later() {
    let (socket, mut peer) = pair(true);
    let mut model = Receive::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 12, model.action());
    assert_eq!(backend.backend().parked.len(), 1);
    let mut completed = Vec::new();
    backend.wait(Some(Duration::ZERO), &mut completed).unwrap();
    assert!(completed.is_empty());
    peer.write_all(b"hello").unwrap();
    backend.wait(Some(Duration::from_secs(1)), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].result(), 5);
    assert_eq!(backend.backend().parked.len(), 0);
  }

  #[test]
  fn blocking_socket_keeps_readiness_first_behavior() {
    let (socket, mut peer) = pair(false);
    let mut model = Receive::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 13, model.action());
    assert_eq!(backend.backend().parked.len(), 1);
    assert_eq!(backend.in_flight(), 1, "nothing was reported");
    peer.write_all(b"hello").unwrap();
    let mut completed = Vec::new();
    backend.wait(Some(Duration::from_secs(1)), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].result(), 5);
  }

  #[test]
  fn ready_send_does_not_register_readiness() {
    let (socket, mut peer) = pair(true);
    let mut model = Send::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 14, model.action());
    assert_eq!(backend.backend().parked.len(), 0);
    let mut completed = Vec::new();
    backend.wait(Some(Duration::from_secs(2)), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].result(), 5);
    let mut bytes = [0; 5];
    peer.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"hello");
  }

  #[test]
  fn immediate_completions_do_not_starve_registered_receives() {
    let (socket, mut peer) = pair(true);
    let mut model = Receive::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 15, model.action());
    assert_eq!(backend.backend().parked.len(), 1);
    peer.write_all(b"hello").unwrap();
    // SAFETY: a no-op borrows nothing.
    unsafe { backend.push(16, crate::backend::op::BorrowedOp::nop()) };
    let mut completed = Vec::new();
    backend.wait(Some(Duration::from_secs(2)), &mut completed).unwrap();
    let mut ids: Vec<_> =
      completed.iter().map(|c| c.registration_id()).collect();
    ids.sort_unstable();
    assert_eq!(ids, [15, 16]);
    assert_eq!(backend.backend().parked.len(), 0);
  }

  #[test]
  fn cancel_reports_a_registered_receive() {
    let (socket, _peer) = pair(true);
    let mut model = Receive::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 15, model.action());
    assert_eq!(backend.backend().parked.len(), 1);
    backend.cancel(15);
    assert_eq!(backend.backend().parked.len(), 0);
    let mut completed = Vec::new();
    backend.wait(Some(Duration::ZERO), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert!(completed[0].is_cancelled());
    drop(completed);
    drop(model);
  }

  #[test]
  fn cancel_reports_a_receive_that_was_never_started() {
    let (socket, _peer) = pair(true);
    let mut model = Receive::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 15, model.action());
    backend.cancel(15);
    assert_eq!(
      backend.backend().parked.len(),
      0,
      "it was not started afterwards"
    );
    let mut completed = Vec::new();
    backend.wait(Some(Duration::ZERO), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert!(completed[0].is_cancelled());
  }

  #[test]
  fn backpressured_send_is_registered_and_retried() {
    let (mut socket, mut peer) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    peer.set_nonblocking(true).unwrap();
    let fill = [1u8; 4096];
    loop {
      match socket.write(&fill) {
        Ok(n) => assert!(n > 0),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
        Err(err) => panic!("{err}"),
      }
    }
    // SAFETY: transfer the socket's owned descriptor to Resource.
    let socket = Resource::from(unsafe {
      std::os::fd::OwnedFd::from_raw_fd(socket.into_raw_fd())
    });
    let mut model = Send::new(&socket);
    let mut backend = backend();
    queue(&mut backend, 17, model.action());
    assert_eq!(backend.backend().parked.len(), 1);
    assert_eq!(backend.in_flight(), 1, "nothing was reported");
    let mut drain = [0u8; 8192];
    loop {
      match peer.read(&mut drain) {
        Ok(n) => assert!(n > 0),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
        Err(err) => panic!("{err}"),
      }
    }
    let mut completed = Vec::new();
    backend.wait(Some(Duration::from_secs(1)), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].result(), 5);
    assert_eq!(backend.backend().parked.len(), 0);
    assert_eq!(peer.read(&mut drain).unwrap(), 5);
    assert_eq!(&drain[..5], b"hello");
  }

  #[test]
  fn read_with_more_iovecs_than_the_native_array_is_rejected() {
    use crate::backend::op::{RawBufMut, ReadFlags};
    use std::ptr::NonNull;

    let (socket, mut peer) = pair(true);
    peer.write_all(b"hello").unwrap();
    let mut buffers = [[0u8; 4]; crate::buf::MAX_IOV_COUNT + 1];
    let raws: Vec<RawBufMut<'static>> = buffers
      .iter_mut()
      // SAFETY: the buffers outlive every use of the backend below.
      .map(|buf| unsafe {
        RawBufMut::from_raw_parts(buf.as_mut_ptr(), buf.len())
      })
      .collect();
    let mut backend = backend();
    // SAFETY: `raws` and `socket` stay alive until this backend finishes.
    unsafe {
      backend.push(
        18,
        crate::backend::op::BorrowedOp::from_op(Op::Read {
          fd: socket,
          iovecs: NonNull::new(raws.as_ptr().cast_mut()).unwrap(),
          iov_count: raws.len(),
          offset: None,
          flags: ReadFlags::empty(),
        }),
      );
    }
    let mut completed = Vec::new();
    backend.wait(Some(Duration::from_secs(1)), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].result(), -(libc::EINVAL as isize));
    assert!(buffers.iter().flatten().all(|&byte| byte == 0));
  }

  #[test]
  fn only_a_connect_in_progress_waits() {
    let finished = Poller::connect_finished;
    assert_eq!(finished(-(libc::EINPROGRESS as isize)), None);
    assert_eq!(finished(0), Some(0));
    // Not started: nothing would ever make the socket writable.
    assert_eq!(
      finished(-(libc::EAGAIN as isize)),
      Some(-(libc::EAGAIN as isize))
    );
    assert_eq!(
      finished(-(libc::EWOULDBLOCK as isize)),
      Some(-(libc::EWOULDBLOCK as isize))
    );
    assert_eq!(
      finished(-(libc::ECONNREFUSED as isize)),
      Some(-(libc::ECONNREFUSED as isize))
    );
  }

  /// Connects to a listener that accepts nothing until its queue is full.
  /// Linux refuses the connect that does not fit with `EAGAIN`, macOS with
  /// `ECONNREFUSED`: either way it is reported, not left waiting for a
  /// socket that never connects.
  #[test]
  fn connect_to_a_full_queue_is_reported() {
    use crate::backend::op::{BorrowedOp, unix_socket_addr_buf};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixListener;

    let path = std::env::temp_dir()
      .join(format!("lio-full-queue-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    // SAFETY: the listener's descriptor is open; listening again only
    // shortens its queue.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let addr = unix_socket_addr_buf(path.as_os_str().as_bytes()).unwrap();

    let mut backend = backend();
    let mut clients = Vec::new();
    let mut refused = None;
    for id in 0..1000 {
      // SAFETY: plain calls on a socket this test owns.
      let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
      assert!(fd >= 0);
      // SAFETY: `fd` is a new descriptor this test owns.
      assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
        0
      );
      // SAFETY: `fd` is open, and nothing else owns it.
      let client =
        Resource::from(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
      // SAFETY: a connect borrows nothing.
      unsafe { backend.push(id, BorrowedOp::connect(client.clone(), addr)) };
      clients.push(client);
      let mut completed = Vec::new();
      backend.wait(Some(Duration::from_secs(1)), &mut completed).unwrap();
      assert_eq!(completed.len(), 1, "connect {id} was left waiting");
      let result = completed[0].result();
      if result < 0 {
        refused = Some(result);
        break;
      }
      assert_eq!(result, 0);
    }
    let _ = std::fs::remove_file(&path);
    let Some(refused) = refused else {
      panic!("every connect was said to succeed, past the queue's end");
    };
    assert!(
      [-(libc::EAGAIN as isize), -(libc::ECONNREFUSED as isize)]
        .contains(&refused),
      "{refused}"
    );
    assert_eq!(backend.backend().parked.len(), 0);
  }
}

/// The OS watches a descriptor from the first operation that waits on it
/// until it is closed. These check that no operation waits forever for it.
mod persistent_registrations {
  use super::super::{Interest, MAX_SPIN, Poller};
  use crate::api::resource::Resource;
  use crate::backend::Tracked;
  use crate::backend::op::{
    BorrowedOp, MsgBufMut, MsgRecv, Op, RawBufMut, ReadFlags, RecvFlags,
  };
  use std::io::Write;
  use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
  use std::os::unix::net::UnixStream;
  use std::ptr::NonNull;
  use std::time::Duration;

  fn backend() -> Tracked<Poller> {
    let mut backend = Tracked::new(Poller::new());
    backend.init(8).unwrap();
    backend
  }

  fn owned(socket: UnixStream) -> Resource {
    socket.set_nonblocking(true).unwrap();
    Resource::from(OwnedFd::from(socket))
  }

  /// Five bytes to read into, and the region that names them, kept in
  /// place until the backend is done with them.
  struct Bytes {
    bytes: [u8; 5],
    read: [RawBufMut<'static>; 1],
    recv: [MsgBufMut; 1],
  }

  impl Bytes {
    fn new() -> Box<Self> {
      let mut this = Box::new(Self {
        bytes: [0; 5],
        read: [RawBufMut::empty()],
        // SAFETY: length 0, so the address is never used. It is replaced
        // below.
        recv: [unsafe { MsgBufMut::from_raw_parts(NonNull::dangling(), 0) }],
      });
      let start = this.bytes.as_mut_ptr();
      // SAFETY: the region is `bytes`, boxed, which outlives the backend's
      // use of it in every test.
      this.read = [unsafe { RawBufMut::from_raw_parts(start, 5) }];
      // SAFETY: as above.
      this.recv =
        [unsafe { MsgBufMut::from_raw_parts(NonNull::new(start).unwrap(), 5) }];
      this
    }
  }

  /// A read, which the poller does not try before it waits.
  fn read(backend: &mut Tracked<Poller>, id: u64, fd: &Resource, to: &Bytes) {
    // SAFETY: `to` stays in place until the backend is done with it.
    unsafe {
      backend.push(
        id,
        BorrowedOp::from_op(Op::Read {
          fd: fd.clone(),
          iovecs: NonNull::from(&to.read[0]),
          iov_count: 1,
          offset: None,
          flags: ReadFlags::empty(),
        }),
      );
    }
  }

  /// A receive, which the poller tries first.
  fn recv(backend: &mut Tracked<Poller>, id: u64, fd: &Resource, to: &Bytes) {
    recv_with(backend, id, fd, to, RecvFlags::empty());
  }

  fn recv_with(
    backend: &mut Tracked<Poller>,
    id: u64,
    fd: &Resource,
    to: &Bytes,
    flags: RecvFlags,
  ) {
    // SAFETY: `to` stays in place until the backend is done with it.
    unsafe {
      backend.push(
        id,
        BorrowedOp::from_op(Op::Recv {
          fd: fd.clone(),
          msg: MsgRecv::new(&to.recv),
          flags,
        }),
      );
    }
  }

  /// What is left unreported once a read took every byte the event said
  /// was there: nothing, for a poller that counts them (kqueue). One that
  /// does not (epoll) cannot tell that the descriptor is empty.
  fn after_reading_everything() -> Interest {
    if cfg!(target_os = "linux") { Interest::READ } else { Interest::NONE }
  }

  /// What a wait of at most `limit` completed: ids and results.
  fn wait(backend: &mut Tracked<Poller>, limit: Duration) -> Vec<(u64, isize)> {
    let mut completed = Vec::new();
    backend.wait(Some(limit), &mut completed).unwrap();
    completed.iter().map(|c| (c.registration_id(), c.result())).collect()
  }

  const SOON: Duration = Duration::from_secs(2);

  /// The registration for `fd`: its key, what is watched and unreported.
  fn registration(
    backend: &Tracked<Poller>,
    fd: RawFd,
  ) -> (u64, Interest, Interest) {
    let registration = &backend.backend().registrations[&fd];
    (registration.key, registration.watched, registration.unreported)
  }

  #[test]
  fn a_descriptor_is_registered_once() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let fd = socket.as_raw_fd();
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv(&mut backend, 1, &socket, &first);
    let (key, watched, _) = registration(&backend, fd);
    assert_eq!(watched, Interest::READ);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    assert_eq!(registration(&backend, fd).2, after_reading_everything());

    // The next one finds nothing there, and waits behind the registration
    // it had: nothing is asked of the OS.
    recv(&mut backend, 2, &socket, &second);
    assert_eq!(
      registration(&backend, fd),
      (key, Interest::READ, Interest::NONE)
    );
    assert!(wait(&mut backend, Duration::ZERO).is_empty());
    peer.write_all(b"again").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(2, 5)]);
    assert_eq!(&second.bytes, b"again");
  }

  #[test]
  fn an_event_that_comes_while_nobody_waits_is_kept() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    read(&mut backend, 1, &socket, &first);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // Its event is taken by a wait that has nobody to give it to.
    peer.write_all(b"world").unwrap();
    assert!(wait(&mut backend, Duration::from_millis(50)).is_empty());
    // A read that waits without trying first is still told.
    read(&mut backend, 2, &socket, &second);
    assert_eq!(wait(&mut backend, SOON), [(2, 5)]);
    assert_eq!(&second.bytes, b"world");
  }

  #[test]
  fn a_cancelled_waiter_leaves_the_descriptor_watched() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv(&mut backend, 1, &socket, &first);
    backend.cancel(1);
    let completed = wait(&mut backend, Duration::ZERO);
    assert_eq!(completed, [(1, -(libc::ECANCELED as isize))]);
    peer.write_all(b"hello").unwrap();
    assert!(wait(&mut backend, Duration::from_millis(50)).is_empty());
    read(&mut backend, 2, &socket, &second);
    assert_eq!(wait(&mut backend, SOON), [(2, 5)]);
    assert_eq!(&second.bytes, b"hello");
  }

  #[test]
  fn bytes_left_after_a_read_are_tried_for_at_once() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let fd = socket.as_raw_fd();
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv(&mut backend, 1, &socket, &first);
    peer.write_all(b"helloworld").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // Half of what the event reported is still there, with no event to come.
    assert_eq!(registration(&backend, fd).2, Interest::READ);
    recv(&mut backend, 2, &socket, &second);
    assert_eq!(wait(&mut backend, Duration::ZERO), [(2, 5)]);
    assert_eq!(&second.bytes, b"world");
  }

  #[test]
  fn every_datagram_queued_together_is_read() {
    let (socket, peer) = std::os::unix::net::UnixDatagram::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    let socket = Resource::from(OwnedFd::from(socket));
    let mut backend = backend();
    let bytes = [Bytes::new(), Bytes::new(), Bytes::new()];

    recv(&mut backend, 1, &socket, &bytes[0]);
    for datagram in [b"aaaaa", b"bbbbb", b"ccccc"] {
      assert_eq!(peer.send(datagram).unwrap(), 5);
    }
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // The event counted all three: one read leaves two to try for.
    recv(&mut backend, 2, &socket, &bytes[1]);
    assert_eq!(wait(&mut backend, SOON), [(2, 5)]);
    recv(&mut backend, 3, &socket, &bytes[2]);
    assert_eq!(wait(&mut backend, SOON), [(3, 5)]);
    assert_eq!(&bytes[2].bytes, b"ccccc");
  }

  #[test]
  fn an_end_after_everything_was_read_is_reported() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv(&mut backend, 1, &socket, &first);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // Nothing is left to try for: this one waits for an event, and the end
    // is one.
    recv(&mut backend, 2, &socket, &second);
    drop(peer);
    assert_eq!(wait(&mut backend, SOON), [(2, 0)]);
  }

  #[test]
  fn an_end_that_came_with_the_bytes_is_found_by_the_next_read() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let fd = socket.as_raw_fd();
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    read(&mut backend, 1, &socket, &first);
    peer.write_all(b"hello").unwrap();
    drop(peer);
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // An end is not counted: it stays for every read to find, with no
    // event to say so again.
    assert_eq!(registration(&backend, fd).2, Interest::READ);
    read(&mut backend, 2, &socket, &second);
    assert_eq!(wait(&mut backend, Duration::ZERO), [(2, 0)]);
  }

  #[test]
  fn a_peek_takes_nothing_out() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let fd = socket.as_raw_fd();
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv_with(&mut backend, 1, &socket, &first, RecvFlags::PEEK);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    assert_eq!(registration(&backend, fd).2, Interest::READ, "still there");
    recv(&mut backend, 2, &socket, &second);
    assert_eq!(wait(&mut backend, Duration::ZERO), [(2, 5)]);
    assert_eq!(&second.bytes, b"hello");
  }

  #[test]
  fn a_read_at_an_offset_is_tried_while_an_event_is_due() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv(&mut backend, 1, &socket, &first);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // An offset is for a file: on a socket it fails at once, whatever the
    // socket's registration says.
    // SAFETY: `second` stays in place until the backend is done with it.
    unsafe {
      backend.push(
        2,
        BorrowedOp::from_op(Op::Read {
          fd: socket.clone(),
          iovecs: NonNull::from(&second.read[0]),
          iov_count: 1,
          offset: Some(0),
          flags: ReadFlags::empty(),
        }),
      );
    }
    let completed = wait(&mut backend, Duration::ZERO);
    assert_eq!(completed, [(2, -(libc::ESPIPE as isize))]);
  }

  #[test]
  fn a_reply_that_comes_soon_has_the_next_wait_look_first() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let mut backend = backend();
    let first = Bytes::new();

    assert_eq!(backend.backend().spin, Duration::ZERO, "nothing came yet");
    recv(&mut backend, 1, &socket, &first);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // It was there at once: the next wait looks for a while before it
    // sleeps, never longer than the limit.
    let spin = backend.backend().spin;
    assert!(!spin.is_zero() && spin <= MAX_SPIN, "{spin:?}");
  }

  #[test]
  fn a_wait_that_finds_nothing_has_the_next_sleep_at_once() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv(&mut backend, 1, &socket, &first);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    assert!(!backend.backend().spin.is_zero());
    recv(&mut backend, 2, &socket, &second);
    assert!(wait(&mut backend, Duration::from_millis(5)).is_empty());
    assert_eq!(backend.backend().spin, Duration::ZERO);
  }

  #[test]
  fn a_wait_that_looks_first_keeps_to_its_timeout() {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let socket = owned(socket);
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    recv(&mut backend, 1, &socket, &first);
    peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    // Far longer than its timeout: it looks for as long as its timeout,
    // not as long as it was told to.
    backend.backend_mut().spin = Duration::from_secs(10);
    recv(&mut backend, 2, &socket, &second);
    let started = std::time::Instant::now();
    assert!(wait(&mut backend, Duration::from_millis(5)).is_empty());
    assert!(
      started.elapsed() < Duration::from_secs(1),
      "{:?}",
      started.elapsed()
    );
    // And a reply that comes while it sleeps is still reported.
    peer.write_all(b"again").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(2, 5)]);
  }

  /// A socket at the number `fd`, in place of what was there.
  fn replace(fd: RawFd) -> (Resource, UnixStream) {
    let (socket, peer) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    // SAFETY: `fd` is the test's own, and stays open as the new socket.
    assert_eq!(unsafe { libc::dup2(socket.as_raw_fd(), fd) }, fd);
    // SAFETY: the test keeps `fd` open while the resource is used.
    (unsafe { Resource::borrow_raw(fd) }, peer)
  }

  /// A descriptor closed while registered, its number reused: `hold` keeps
  /// the first socket open elsewhere, as a child process might.
  fn reuse(hold: bool) {
    let (socket, mut old_peer) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    let fd = socket.into_raw_fd();
    // SAFETY: closed by the test, at the end.
    let _close = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: the test keeps `fd` open while the resource is used.
    let old = unsafe { Resource::borrow_raw(fd) };
    let held = hold.then(|| {
      // SAFETY: `fd` is open.
      let copy = unsafe { libc::dup(fd) };
      // SAFETY: `dup` made it, for this.
      unsafe { OwnedFd::from_raw_fd(copy) }
    });
    let mut backend = backend();
    let (first, second) = (Bytes::new(), Bytes::new());

    read(&mut backend, 1, &old, &first);
    old_peer.write_all(b"hello").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(1, 5)]);
    let (old_key, ..) = registration(&backend, fd);
    drop(old);

    let (new, mut new_peer) = replace(fd);
    read(&mut backend, 2, &new, &second);
    let (new_key, watched, _) = registration(&backend, fd);
    assert_ne!(new_key, old_key, "a registration of its own");
    assert_eq!(watched, Interest::READ);
    // The first socket, where it is still open, is no business of the new
    // registration's.
    if hold {
      old_peer.write_all(b"stale").unwrap();
      assert!(wait(&mut backend, Duration::from_millis(50)).is_empty());
    }
    new_peer.write_all(b"fresh").unwrap();
    assert_eq!(wait(&mut backend, SOON), [(2, 5)]);
    assert_eq!(&second.bytes, b"fresh");
    drop(held);
  }

  #[test]
  fn a_reused_number_is_registered_again() {
    reuse(false);
  }

  #[test]
  fn a_reused_number_is_registered_again_while_the_old_file_is_open() {
    reuse(true);
  }
}

/// RAII wrapper for a socket file descriptor
pub struct OwnedSocket(RawFd);

impl AsRawFd for OwnedSocket {
  fn as_raw_fd(&self) -> RawFd {
    self.0
  }
}

impl Drop for OwnedSocket {
  fn drop(&mut self) {
    let _ = syscall!(close(self.0));
  }
}

/// Create a pair of connected sockets (Unix domain socket pair)
pub fn create_socket_pair() -> io::Result<(OwnedSocket, OwnedSocket)> {
  let mut fds = [0i32; 2];

  let _ = syscall!(socketpair(
    libc::AF_UNIX,
    libc::SOCK_STREAM,
    0,
    fds.as_mut_ptr()
  ))?;

  Ok((OwnedSocket(fds[0]), OwnedSocket(fds[1])))
}

/// Make a file descriptor non-blocking
pub fn make_nonblocking(fd: RawFd) -> io::Result<()> {
  let flags = syscall!(fcntl(fd, libc::F_GETFL))?;
  syscall!(fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
  Ok(())
}

fn zeroed_events<E: Clone>(len: usize) -> Vec<E> {
  // SAFETY: these tests allocate OS event buffers exactly the same way the
  // backend does; the native event structs are plain C event records that are
  // valid when zero-initialized before the poller fills them in.
  let zeroed_event = unsafe { std::mem::zeroed() };
  vec![zeroed_event; len]
}

// Focused test functions

/// Test that adding read interest and waiting returns no events when no data is available
pub fn test_add_read_no_data<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::READ)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;
  assert_eq!(n, 0, "Expected no events when no data is available");

  Ok(())
}

/// Test that read interest triggers when data is written
pub fn test_read_becomes_ready<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  // Write data to sock2, making sock1 readable
  let data = b"hello";
  let written =
    syscall!(write(fd2, data.as_ptr() as *const libc::c_void, data.len()))?;
  assert!(written > 0, "Failed to write data");

  poller.add(fd1, 1, Interest::READ)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert_eq!(n, 1, "Expected 1 read event");

  let key = P::event_key(&events[0]);
  let interest = P::event_interest(&events[0]);
  assert_eq!(key, 1);
  assert!(interest.is_readable(), "Event should be readable");

  Ok(())
}

/// Test that write interest triggers immediately (sockets are usually writable)
pub fn test_write_immediately_ready<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 2, Interest::WRITE)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Expected at least 1 write event");

  let mut found_write = false;
  for event in events.iter().take(n) {
    let key = P::event_key(event);
    let interest = P::event_interest(event);
    if key == 2 && interest.is_writable() {
      found_write = true;
      break;
    }
  }
  assert!(found_write, "Expected writable event with key 2");

  Ok(())
}

/// Test adding both read and write interest simultaneously
pub fn test_add_both_interests<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  let both = Interest::READ_AND_WRITE;
  poller.add(fd1, 3, both)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Expected at least 1 event");

  // Should get at least write event (sockets are usually writable)
  let mut found_event = false;
  for event in events.iter().take(n) {
    let key = P::event_key(event);
    if key == 3 {
      found_event = true;
      break;
    }
  }
  assert!(found_event, "Expected event with key 3");

  Ok(())
}

/// Test deleting interest prevents further events
pub fn test_delete_interest<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 5, Interest::WRITE)?;
  poller.delete(fd1)?;

  // After delete, should not get events for fd1
  let n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;
  for event in events.iter().take(n) {
    let key = P::event_key(event);
    assert_ne!(key, 5, "Should not get events after delete");
  }

  Ok(())
}

/// Test monitoring multiple file descriptors simultaneously
pub fn test_multiple_fds<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _) = create_socket_pair()?;
  let (sock2, _) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 10, Interest::WRITE)?;
  poller.add(fd2, 20, Interest::WRITE)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 2, "Expected at least 2 events for 2 fds, got {}", n);

  let mut found_fd1 = false;
  let mut found_fd2 = false;
  for event in events.iter().take(n) {
    let key = P::event_key(event);
    if key == 10 {
      found_fd1 = true;
    }
    if key == 20 {
      found_fd2 = true;
    }
  }
  assert!(found_fd1, "Expected event for fd1 with key 10");
  assert!(found_fd2, "Expected event for fd2 with key 20");

  Ok(())
}

/// Test that deleting non-existent fd returns ENOENT error
pub fn test_delete_nonexistent_fd<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  // Delete a fd that was never registered - should fail with ENOENT
  let result = poller.delete(999);

  assert!(result.is_err(), "Deleting non-existent fd should return error");
  assert_eq!(
    result.unwrap_err().raw_os_error(),
    Some(libc::ENOENT),
    "Error should be ENOENT"
  );

  Ok(())
}

// /// Test edge case: modifying same fd with different keys
// pub fn test_reregister_same_fd<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, _sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   make_nonblocking(fd1)?;
//
//   let mut events = zeroed_events(16);
//
//   // Add with key 1
//   poller.add(fd1, 1, Interest::WRITE)?;
//
//   // Use modify to change to key 2 (add again should error)
//   poller.modify(fd1, 2, Interest::WRITE)?;
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert!(n >= 1, "Should get at least one event");
//
//   Ok(())
// }

/// Test that timeout works correctly when no events are ready
pub fn test_timeout_no_events<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  // Add read interest but don't write any data
  poller.add(fd1, 1, Interest::READ)?;

  let start = std::time::Instant::now();
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  let elapsed = start.elapsed();

  assert_eq!(n, 0, "Should get no events");
  assert!(
    elapsed >= Duration::from_millis(90),
    "Should wait close to timeout duration"
  );
  assert!(elapsed < Duration::from_millis(200), "Should not wait too long");

  Ok(())
}

/// Test that zero timeout returns immediately
pub fn test_zero_timeout<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::READ)?;

  let start = std::time::Instant::now();
  let _n = poller.wait(&mut events, Some(Duration::from_millis(0)))?;
  let elapsed = start.elapsed();

  assert!(
    elapsed < Duration::from_millis(50),
    "Zero timeout should return immediately"
  );

  Ok(())
}

/// Test handling many file descriptors
pub fn test_many_fds<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let mut events = zeroed_events(128);
  let mut sockets = Vec::new();

  // Create 20 socket pairs
  for i in 0..20 {
    let (sock, _) = create_socket_pair()?;
    let fd = sock.as_raw_fd();
    make_nonblocking(fd)?;

    poller.add(fd, i, Interest::WRITE)?;
    sockets.push(sock);
  }

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 20, "Should get events for most/all fds, got {}", n);

  Ok(())
}

// /// Test that reads work with partial data
// pub fn test_partial_read<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   let fd2 = sock2.as_raw_fd();
//   make_nonblocking(fd1)?;
//   make_nonblocking(fd2)?;
//
//   let mut events = zeroed_events(16);
//
//   // Write some data
//   let data = b"hello world";
//   let _ =
//     syscall!(write(fd2, data.as_ptr() as *const libc::c_void, data.len()));
//
//   poller.add(fd1, 1, Interest::READ)?;
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert_eq!(n, 1, "Should get read event");
//
//   // Read only partial data
//   let mut buf = [0u8; 5];
//   let ret =
//     syscall!(read(fd1, buf.as_mut_ptr() as *mut libc::c_void, buf.len()))?;
//   assert_eq!(ret, 5, "Should read 5 bytes");
//
//   // Re-arm interest with modify (ONESHOT requires re-registration after event)
//   poller.modify(fd1, 2, Interest::READ)?;
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert_eq!(n, 1, "Should still have more data to read");
//
//   Ok(())
// }

/// Test rapid add/delete cycles
pub fn test_rapid_add_delete<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  // Rapidly add and delete
  for i in 0..10 {
    poller.add(fd1, i, Interest::WRITE)?;
    poller.delete(fd1)?;
  }

  // Add one more time and verify it works
  poller.add(fd1, 100, Interest::WRITE)?;
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Should get event after rapid add/delete cycles");

  Ok(())
}

// /// Test modifying from read to write interest
// pub fn test_modify_read_to_write<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   let fd2 = sock2.as_raw_fd();
//   make_nonblocking(fd1)?;
//   make_nonblocking(fd2)?;
//
//   let mut events = zeroed_events(16);
//
//   // Start with read interest (no data, won't trigger)
//   poller.add(fd1, 1, Interest::READ)?;
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;
//   assert_eq!(n, 0, "Should have no read events");
//
//   // Modify to write interest (should trigger immediately)
//   poller.modify(fd1, 1, Interest::WRITE)?;
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert!(n >= 1, "Should get write event");
//
//   let key = P::event_key(&events[0]);
//   let interest = P::event_interest(&events[0]);
//   assert_eq!(key, 1);
//   assert!(interest.is_writable(), "Event should be writable");
//
//   Ok(())
// }

/// Test that closing a registered fd doesn't crash
pub fn test_close_registered_fd<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::WRITE)?;

  // Close the fd while it's registered
  let _ = syscall!(close(fd1));
  std::mem::forget(sock1); // Don't double-close

  // Wait should not crash
  let _n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;

  Ok(())
}

// /// Test multiple notifies in quick succession (single-threaded)
// pub fn test_multiple_notifies<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let mut events = zeroed_events(16);
//
//   // Send multiple notifies in quick succession from the same thread
//   poller.notify()?;
//   poller.notify()?;
//   poller.notify()?;
//
//   // Should handle multiple notifies without issue
//   let start = std::time::Instant::now();
//   let _n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   let elapsed = start.elapsed();
//
//   assert!(
//     elapsed < Duration::from_millis(200),
//     "Multiple notifies should still work correctly"
//   );
//
//   Ok(())
// }

// /// Test modifying from write to read interest (opposite direction)
// pub fn test_modify_write_to_read<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   let fd2 = sock2.as_raw_fd();
//   make_nonblocking(fd1)?;
//   make_nonblocking(fd2)?;
//
//   let mut events = zeroed_events(16);
//
//   // Start with write interest (should trigger immediately)
//   poller.add(fd1, 1, Interest::WRITE)?;
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert!(n >= 1, "Should get write event");
//
//   // Modify to read interest (no data, won't trigger)
//   poller.modify(fd1, 1, Interest::READ)?;
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;
//   assert_eq!(n, 0, "Should have no read events without data");
//
//   // Now write data to trigger read
//   let data = b"test";
//   let _ =
//     syscall!(write(fd2, data.as_ptr() as *const libc::c_void, data.len()));
//
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert_eq!(n, 1, "Should get read event after data written");
//
//   Ok(())
// }

/// Test re-adding a file descriptor after deletion
pub fn test_readd_after_delete<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  // Add, delete, then re-add the same fd
  poller.add(fd1, 100, Interest::WRITE)?;
  poller.delete(fd1)?;
  poller.add(fd1, 200, Interest::WRITE)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Should get event after re-adding");

  let key = P::event_key(&events[0]);
  assert_eq!(
    key, 200,
    "Should get event with new key (200), not old key (100)"
  );

  Ok(())
}

/// Test simultaneous read and write events on the same fd
pub fn test_simultaneous_read_write<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  // Write data to make sock1 readable
  let data = b"hello";
  let _ =
    syscall!(write(fd2, data.as_ptr() as *const libc::c_void, data.len()));

  // Register for both read and write (write should be immediately ready, read should be ready too)
  let both = Interest::READ_AND_WRITE;
  poller.add(fd1, 42, both)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Should get at least one event");

  // Check that we got both interests signaled
  let interest = P::event_interest(&events[0]);
  assert!(
    interest.is_readable() || interest.is_writable(),
    "Should have at least one interest"
  );

  Ok(())
}

/// Test handling socket peer close (HUP/ERR conditions)
pub fn test_peer_closed<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::READ)?;

  // Close the peer socket
  let _ = syscall!(close(fd2));
  std::mem::forget(sock2);

  // Should get an event indicating the peer closed (usually shows as readable with 0-byte read)
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Should get event when peer closes");

  let interest = P::event_interest(&events[0]);
  // Different platforms may report this differently (readable, error, or hangup)
  // At minimum we should get some event
  assert!(
    interest.is_readable() || interest.is_writable(),
    "Should get some interest signaled on peer close"
  );

  Ok(())
}

// /// Test modifying interest to none (both false) - edge case
// pub fn test_modify_to_no_interest<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, _sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   make_nonblocking(fd1)?;
//
//   let mut events = zeroed_events(16);
//
//   // Add with write interest
//   poller.add(fd1, 1, Interest::WRITE)?;
//
//   // Modify to no interest (edge case - shouldn't get events)
//   let none = Interest::NONE;
//   poller.modify(fd1, 1, none)?;
//
//   let _n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;
//   // Should get no events or possibly still get events depending on implementation
//   // This is mostly to ensure it doesn't crash
//
//   Ok(())
// }

/// Test buffer too small for all ready events
pub fn test_buffer_smaller_than_ready_events<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  // Create 10 sockets, all will be immediately writable
  let mut sockets = Vec::new();
  for i in 0..10 {
    let (sock, _) = create_socket_pair()?;
    let fd = sock.as_raw_fd();
    make_nonblocking(fd)?;
    poller.add(fd, i as u64, Interest::WRITE)?;
    sockets.push(sock);
  }

  // Buffer can only hold 3 events, but 10 fds are ready
  let mut events = zeroed_events(3);

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;

  // Should return 3 (buffer size), not 10
  assert_eq!(n, 3, "Should return buffer size when more events are ready");

  // Verify we got valid events
  for event in events.iter().take(n) {
    let key = P::event_key(event);
    let interest = P::event_interest(event);
    assert!(key < 10, "Key should be in valid range");
    assert!(interest.is_writable(), "Event should be writable");
  }

  Ok(())
}

// /// Test ONESHOT behavior - events should not re-deliver without re-arm
// pub fn test_oneshot_no_redelivery<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   let fd2 = sock2.as_raw_fd();
//   make_nonblocking(fd1)?;
//   make_nonblocking(fd2)?;
//
//   let mut events = zeroed_events(16);
//
//   // Write data to make sock1 readable
//   let data = b"hello";
//   let _ =
//     syscall!(write(fd2, data.as_ptr() as *const libc::c_void, data.len()));
//
//   // Add read interest with ONESHOT semantics
//   poller.add(fd1, 1, Interest::READ)?;
//
//   // First wait should get the event
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert_eq!(n, 1, "Should get 1 read event on first wait");
//   assert_eq!(P::event_key(&events[0]), 1);
//
//   // Second wait should NOT get the event again (ONESHOT means one-time delivery)
//   // Even though data is still available to read
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert_eq!(n, 0, "ONESHOT: should not re-deliver event without re-arm");
//
//   // Re-arm with modify
//   poller.modify(fd1, 1, Interest::READ)?;
//
//   // Now should get event again
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert_eq!(n, 1, "Should get event after re-arm");
//
//   Ok(())
// }

/// Test infinite timeout (None) - should wait indefinitely until event or notify
pub fn test_wait_infinite_timeout<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  let mut events = zeroed_events(16);

  // Add write interest (immediately ready)
  poller.add(fd1, 1, Interest::WRITE)?;

  // Wait with None timeout - should return immediately since fd is writable
  let start = std::time::Instant::now();
  let n = poller.wait(&mut events, None)?;
  let elapsed = start.elapsed();

  assert_eq!(n, 1, "Should get 1 write event");
  assert!(
    elapsed < Duration::from_millis(100),
    "Should return quickly when event is ready, even with infinite timeout"
  );

  Ok(())
}

/// A descriptor has one registration. A second `add` is refused with
/// `EEXIST` and leaves the first as it was: whoever needs to watch for more
/// modifies it.
pub fn test_add_duplicate_fd<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::READ)?;

  let again = poller.add(fd1, 2, Interest::WRITE);
  let refused = again.err().and_then(|err| err.raw_os_error());
  assert_eq!(refused, Some(libc::EEXIST), "a second add must be refused");

  // The socket is writable, which the refused registration asked about:
  // nothing is reported for it.
  let n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;
  assert_eq!(n, 0, "the refused registration must not be active");

  // The first registration still is.
  let data = b"hello";
  let written =
    syscall!(write(fd2, data.as_ptr() as *const libc::c_void, data.len()))?;
  assert!(written > 0, "Failed to write data");
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert_eq!(n, 1, "Expected the first registration's read event");
  assert_eq!(P::event_key(&events[0]), 1);
  assert!(P::event_interest(&events[0]).is_readable());

  Ok(())
}

/// Test same key used for different fds - verify key collision handling
pub fn test_same_key_different_fds<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _) = create_socket_pair()?;
  let (sock2, _) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  // Use same key (42) for both fds
  poller.add(fd1, 42, Interest::WRITE)?;
  poller.add(fd2, 42, Interest::WRITE)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;

  // Should get 2 events (one per fd), even though they share a key
  assert_eq!(n, 2, "Should get events for both fds despite key collision");

  // Both events should have key 42
  for event in events.iter().take(n) {
    let key = P::event_key(event);
    assert_eq!(key, 42, "All events should have the same key");

    let interest = P::event_interest(event);
    assert!(interest.is_writable(), "Events should be writable");
  }

  // However, we can't distinguish which fd triggered which event
  // This test verifies the system doesn't crash or lose events with key collisions

  Ok(())
}

/// Test wait with empty event buffer (zero length slice)
pub fn test_wait_empty_buffer<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  make_nonblocking(fd1)?;

  // Add writable fd
  poller.add(fd1, 1, Interest::WRITE)?;

  // Wait with empty buffer
  // Platform difference: kqueue allows this, epoll requires maxevents > 0
  let mut events = [];
  let result = poller.wait(&mut events, Some(Duration::from_millis(10)));

  match result {
    Ok(n) => {
      // kqueue allows empty buffer and returns 0
      assert_eq!(n, 0, "Empty buffer should return 0 events");
    }
    Err(e) => {
      // epoll returns EINVAL for empty buffer - this is acceptable
      assert_eq!(
        e.raw_os_error(),
        Some(libc::EINVAL),
        "Empty buffer should either succeed with 0 or fail with EINVAL"
      );
    }
  }

  Ok(())
}

/// Test adding invalid file descriptor (should fail gracefully)
pub fn test_add_invalid_fd<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  // Try to add invalid file descriptor (-1)
  let result = poller.add(-1, 1, Interest::READ);

  // Should either fail with an error or succeed but not crash
  // We just verify it doesn't panic
  match result {
    Ok(_) => {
      // Some implementations might not validate fd at add time
      // That's acceptable as long as it doesn't crash
    }
    Err(e) => {
      // Expected: should get an error for invalid fd
      assert!(e.raw_os_error().is_some(), "Should get OS error for invalid fd");
    }
  }

  Ok(())
}

/// Test using already-closed file descriptor
pub fn test_add_closed_fd<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

  // SAFETY: `fd1` is still the live descriptor owned by `sock1`; this test
  // intentionally closes it early to exercise closed-fd registration handling.
  unsafe {
    libc::close(fd1);
  }
  std::mem::forget(sock1); // Don't double-close

  // Try to add closed fd - should fail or handle gracefully
  let result = poller.add(fd1, 1, Interest::READ);

  // Should either fail or succeed without crashing
  // We're just verifying no panic
  if result.is_err() {
    // Expected: error when adding closed fd
  }

  Ok(())
}

/// Test edge key values (0 and near-MAX)
///
/// Note: u64::MAX is reserved for NOTIFY_KEY, u64::MAX-1 for WHEEL_TIMER_KEY,
/// and u64::MAX-2 for TIMEOUT_REMOVE_KEY, so we test with MAX-3.
pub fn test_edge_key_values<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _) = create_socket_pair()?;
  let (sock2, _) = create_socket_pair()?;
  let (sock3, _) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  let fd3 = sock3.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;
  make_nonblocking(fd3)?;

  let mut events = zeroed_events(16);

  // Test key = 0
  poller.add(fd1, 0, Interest::WRITE)?;

  // Test key = 1 (another simple edge case)
  poller.add(fd2, 1, Interest::WRITE)?;

  // Test key = u64::MAX - 3 (avoid reserved keys: MAX, MAX-1, MAX-2)
  poller.add(fd3, u64::MAX - 3, Interest::WRITE)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;

  // Should get 3 events
  assert!(n >= 2, "Should get at least 2 events for edge keys");
  assert!(n <= 3, "Should get at most 3 events");

  // Verify we can distinguish the keys
  let mut found_zero = false;
  let mut found_one = false;
  let mut found_near_max = false;

  for event in events.iter().take(n) {
    let key = P::event_key(event);
    if key == 0 {
      found_zero = true;
    }
    if key == 1 {
      found_one = true;
    }
    if key == u64::MAX - 3 {
      found_near_max = true;
    }
  }

  assert!(found_zero, "Should find event with key 0");
  assert!(found_one, "Should find event with key 1");
  assert!(found_near_max, "Should find event with key MAX-3");

  Ok(())
}

/// Test that READ interest never returns events for write-only readiness
pub fn test_read_interest_filtering<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  // Register fd1 with READ interest only
  poller.add(fd1, 1, Interest::READ)?;

  // fd1 should be writable (buffer available) but we only registered READ
  let n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;

  // Should get NO events because we only care about READ and no data is available
  assert_eq!(n, 0, "READ interest should not report write-only readiness");

  // Now write data to fd2 so fd1 becomes readable
  let data = b"test";
  // SAFETY: `fd2` is a live socket and `data` points to a stable buffer for
  // the duration of this synchronous write used to make `fd1` readable.
  let _ = unsafe {
    libc::write(fd2, data.as_ptr() as *const libc::c_void, data.len())
  };

  // Now we should get a read event
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n > 0, "Should get read event when data is available");

  let mut found_readable = false;
  for event in events.iter().take(n) {
    let key = P::event_key(event);
    let interest = P::event_interest(event);

    if key == 1 {
      assert!(interest.is_readable(), "Event should be readable");
      // Platform might or might not include writable flag, we just verify readable is set
      found_readable = true;
    }
  }
  assert!(found_readable, "Should find readable event");

  Ok(())
}

// /// Test that WRITE interest correctly filters and reports writable events
// pub fn test_write_interest_filtering<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   let fd2 = sock2.as_raw_fd();
//   make_nonblocking(fd1)?;
//   make_nonblocking(fd2)?;
//
//   let mut events = zeroed_events(16);
//
//   // Register fd1 with WRITE interest only
//   poller.add(fd1, 1, Interest::WRITE)?;
//
//   // fd1 should be immediately writable (buffer available)
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert!(n > 0, "Should get write event when socket is writable");
//
//   let mut found_writable = false;
//   for event in events.iter().take(n) {
//     let key = P::event_key(event);
//     let interest = P::event_interest(event);
//
//     if key == 1 {
//       assert!(interest.is_writable(), "Event should be writable");
//       found_writable = true;
//     }
//   }
//   assert!(found_writable, "Should find writable event");
//
//   // Re-arm with WRITE interest (for ONESHOT semantics)
//   poller.modify(fd1, 1, Interest::WRITE)?;
//
//   // Write data to fd2 so fd1 becomes readable too
//   let data = b"test";
//   // SAFETY: `fd2` is a live socket and `data` points to a stable buffer for
//   // the duration of this synchronous write used to add readability.
//   let _ = unsafe {
//     libc::write(fd2, data.as_ptr() as *const libc::c_void, data.len())
//   };
//
//   // Even though fd1 is now readable, we should only get WRITE event
//   let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
//   assert!(n > 0, "Should get write event");
//
//   let mut found_writable_only = false;
//   for event in events.iter().take(n) {
//     let key = P::event_key(event);
//     let interest = P::event_interest(event);
//
//     if key == 1 {
//       assert!(interest.is_writable(), "Event should be writable");
//       // We registered WRITE only, so readable flag handling is platform-specific
//       // Some platforms might include it, some might not - we just verify writable is set
//       found_writable_only = true;
//     }
//   }
//   assert!(found_writable_only, "Should find writable event");
//
//   Ok(())
// }

// /// Test that modifying a non-existent fd returns an error
// pub fn test_modify_nonexistent_fd<P>(poller: P) -> io::Result<()>
// where
//   P: ReadinessPoll,
//   P::NativeEvent: Clone,
// {
//   let (sock1, _sock2) = create_socket_pair()?;
//   let fd1 = sock1.as_raw_fd();
//   make_nonblocking(fd1)?;
//
//   // Try to modify an fd that was never added
//   let result = poller.modify(fd1, 1, Interest::READ);
//
//   assert!(result.is_err(), "Modifying non-existent fd should return error");
//
//   Ok(())
// }

/// Test that deleted fd registrations don't interfere when fd number is reused
pub fn test_fd_reuse_after_delete<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  make_nonblocking(fd1)?;
  make_nonblocking(fd2)?;

  let mut events = zeroed_events(16);

  // Register fd1 with key 1
  poller.add(fd1, 1, Interest::READ)?;

  // Write data so fd1 becomes readable
  let data = b"test";
  // SAFETY: `fd2` is a live socket and `data` points to a stable buffer for
  // the duration of this synchronous write used to seed readability.
  let _ = unsafe {
    libc::write(fd2, data.as_ptr() as *const libc::c_void, data.len())
  };

  // Verify we get the event
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n > 0, "Should get read event");

  // Delete fd1
  poller.delete(fd1)?;

  // Close the sockets - this will free the fd numbers
  drop(sock1);
  drop(sock2);

  // Create new sockets - might reuse the same fd numbers
  let (sock3, sock4) = create_socket_pair()?;
  let fd3 = sock3.as_raw_fd();
  let fd4 = sock4.as_raw_fd();
  make_nonblocking(fd3)?;
  make_nonblocking(fd4)?;

  // Register the new fd with a different key (2)
  poller.add(fd3, 2, Interest::READ)?;

  // Write data to the new socket
  // SAFETY: `fd4` is a live socket and `data` points to a stable buffer for
  // the duration of this synchronous write used to seed readability.
  let _ = unsafe {
    libc::write(fd4, data.as_ptr() as *const libc::c_void, data.len())
  };

  // Wait for events
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;

  if n > 0 {
    // If we get an event, verify it has the correct key (2, not 1)
    for event in events.iter().take(n) {
      let key = P::event_key(event);
      assert_eq!(
        key, 2,
        "Event should have new key 2, not old key 1 - fd state not properly cleaned"
      );
    }
  }

  Ok(())
}

/// Writes `data` to the socket `fd`.
fn send_bytes(fd: RawFd, data: &[u8]) -> io::Result<()> {
  let written =
    syscall!(write(fd, data.as_ptr() as *const libc::c_void, data.len()))?;
  assert_eq!(written as usize, data.len(), "a short write");
  Ok(())
}

/// A registration is edge-triggered: what was reported is not reported
/// again, and more data is, without registering again.
pub fn test_edge_triggered<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  make_nonblocking(sock1.as_raw_fd())?;
  let mut events = zeroed_events(16);
  poller.add(sock1.as_raw_fd(), 1, Interest::READ)?;

  send_bytes(sock2.as_raw_fd(), b"hello")?;
  let n = poller.wait(&mut events, Some(Duration::from_secs(1)))?;
  assert_eq!(n, 1, "the data is reported");
  let n = poller.wait(&mut events, Some(Duration::from_millis(20)))?;
  assert_eq!(n, 0, "and not again, though it is still there");

  send_bytes(sock2.as_raw_fd(), b"more")?;
  let n = poller.wait(&mut events, Some(Duration::from_secs(1)))?;
  assert_eq!(n, 1, "more data is reported, under the same registration");
  assert_eq!(P::event_key(&events[0]), 1);
  assert!(P::event_interest(&events[0]).is_readable());
  Ok(())
}

/// `modify` has the OS look again: what is ready is reported, though it
/// was before, under the new key.
pub fn test_modify_reports_again<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  make_nonblocking(sock1.as_raw_fd())?;
  let mut events = zeroed_events(16);
  poller.add(sock1.as_raw_fd(), 1, Interest::READ)?;
  send_bytes(sock2.as_raw_fd(), b"hello")?;
  assert_eq!(poller.wait(&mut events, Some(Duration::from_secs(1)))?, 1);

  poller.modify(sock1.as_raw_fd(), 2, Interest::READ)?;
  let n = poller.wait(&mut events, Some(Duration::from_secs(1)))?;
  assert_eq!(n, 1, "what is ready is reported again");
  assert_eq!(P::event_key(&events[0]), 2);
  assert!(P::event_interest(&events[0]).is_readable());
  Ok(())
}

/// `modify` adds a direction to what a descriptor is watched for, and
/// keeps the one it had.
pub fn test_modify_adds_a_direction<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, sock2) = create_socket_pair()?;
  make_nonblocking(sock1.as_raw_fd())?;
  let mut events = zeroed_events(16);
  poller.add(sock1.as_raw_fd(), 1, Interest::READ)?;
  let n = poller.wait(&mut events, Some(Duration::from_millis(20)))?;
  assert_eq!(n, 0, "nothing to read, and writing is not watched");

  poller.modify(sock1.as_raw_fd(), 1, Interest::READ | Interest::WRITE)?;
  let n = poller.wait(&mut events, Some(Duration::from_secs(1)))?;
  assert!(n >= 1, "the socket has room");
  assert!((0..n).all(|i| P::event_interest(&events[i]).is_writable()));

  send_bytes(sock2.as_raw_fd(), b"hello")?;
  let n = poller.wait(&mut events, Some(Duration::from_secs(1)))?;
  assert!(
    (0..n).any(|i| P::event_interest(&events[i]).is_readable()),
    "reading is still watched"
  );
  Ok(())
}

/// `modify` of a descriptor that is not watched is refused.
pub fn test_modify_unregistered_fd<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let refused = poller.modify(sock1.as_raw_fd(), 1, Interest::READ);
  assert_eq!(refused.err().and_then(|e| e.raw_os_error()), Some(libc::ENOENT));
  Ok(())
}

/// A descriptor closed while watched is forgotten, and its number can be
/// watched again for the descriptor that has it now.
pub fn test_forget_closed_fd<P>(poller: P) -> io::Result<()>
where
  P: ReadinessPoll,
  P::NativeEvent: Clone,
{
  let (sock1, _sock2) = create_socket_pair()?;
  let (sock3, sock4) = create_socket_pair()?;
  make_nonblocking(sock3.as_raw_fd())?;
  let fd = sock1.as_raw_fd();
  let mut events = zeroed_events(16);
  poller.add(fd, 1, Interest::READ)?;

  // The number now names the third socket: the first is closed.
  syscall!(dup2(sock3.as_raw_fd(), fd))?;
  poller.forget(fd);
  poller.add(fd, 2, Interest::READ)?;
  send_bytes(sock4.as_raw_fd(), b"hello")?;
  let n = poller.wait(&mut events, Some(Duration::from_secs(1)))?;
  assert_eq!(n, 1, "the descriptor that has the number now is watched");
  assert_eq!(P::event_key(&events[0]), 2);
  Ok(())
}

/// Shared contract tests for [`ReadinessPoll`] implementations.
///
/// Pollers that pass `test_readiness_poll_contract!` conform to the standard
/// observable contract for the deterministic readiness scenarios covered here.
///
/// The contract covers:
/// - registering read/write/both interests
/// - modifying and deleting registrations
/// - readiness delivery for one or many fds
/// - notify and timeout behavior
/// - edge-triggered delivery, and `modify` looking again
/// - duplicate/add/modify/delete edge cases
/// - invalid/closed fd handling
/// - event-key and interest filtering correctness
/// - fd reuse and re-registration cleanup
///
/// Usage: `test_readiness_poll_contract!(PollerExpr);`
///
/// The argument is an expression that creates a fresh poller instance for each
/// generated test.
#[macro_export]
macro_rules! test_readiness_poll_contract {
  ($poller:expr) => {
    #[test]
    fn test_add_read_no_data() {
      println!("Running test: add read interest with no data available");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_add_read_no_data(poller)
        .expect("test_add_read_no_data: failed to add read interest with no data");
    }

    #[test]
    fn test_read_becomes_ready() {
      println!("Running test: read interest triggers when data is written");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_read_becomes_ready(poller)
        .expect("test_read_becomes_ready: failed when testing read interest triggers on data write");
    }

    #[test]
    fn test_write_immediately_ready() {
      println!("Running test: write interest triggers immediately");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_write_immediately_ready(poller)
        .expect("test_write_immediately_ready: failed when testing immediate write readiness");
    }

    #[test]
    fn test_add_both_interests() {
      println!("Running test: adding both read and write interests simultaneously");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_add_both_interests(poller)
        .expect("test_add_both_interests: failed when adding both read and write interests");
    }

    // #[test]
    // fn test_modify_interest() {
    //   println!("Running test: modifying interest on existing fd");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_modify_interest(poller)
    //     .expect("test_modify_interest: failed when modifying interest on existing fd");
    // }

    #[test]
    fn test_delete_interest() {
      println!("Running test: deleting interest prevents further events");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_delete_interest(poller)
        .expect("test_delete_interest: failed when testing delete prevents events");
    }

    #[test]
    fn test_multiple_fds() {
      println!("Running test: monitoring multiple file descriptors simultaneously");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_multiple_fds(poller)
        .expect("test_multiple_fds: failed when monitoring multiple file descriptors");
    }

    // #[test]
    // fn test_notify_works() {
    //   println!("Running test: notify() can be called without error");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_notify_works(poller)
    //     .expect("test_notify_works: failed when testing notify()");
    // }

    #[test]
    fn test_delete_nonexistent_fd() {
      println!("Running test: deleting non-existent fd returns ENOENT");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_delete_nonexistent_fd(poller)
        .expect("test_delete_nonexistent_fd: failed when testing deletion of non-existent fd");
    }

    // #[test]
    // fn test_reregister_same_fd() {
    //   println!("Running test: modifying same fd with different keys");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_reregister_same_fd(poller)
    //     .expect("test_reregister_same_fd: failed when modifying same fd with different keys");
    // }

    #[test]
    fn test_timeout_no_events() {
      println!("Running test: timeout works correctly when no events are ready");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_timeout_no_events(poller)
        .expect("test_timeout_no_events: failed when testing timeout with no events");
    }

    #[test]
    fn test_zero_timeout() {
      println!("Running test: zero timeout returns immediately");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_zero_timeout(poller)
        .expect("test_zero_timeout: failed when testing zero timeout immediate return");
    }

    #[test]
    fn test_many_fds() {
      println!("Running test: handling many file descriptors");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_many_fds(poller)
        .expect("test_many_fds: failed when handling many file descriptors");
    }

    // #[test]
    // fn test_partial_read() {
    //   println!("Running test: reads work with partial data");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_partial_read(poller)
    //     .expect("test_partial_read: failed when testing partial read handling");
    // }

    #[test]
    fn test_rapid_add_delete() {
      println!("Running test: rapid add/delete cycles");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_rapid_add_delete(poller)
        .expect("test_rapid_add_delete: failed when testing rapid add/delete cycles");
    }

    // #[test]
    // fn test_modify_read_to_write() {
    //   println!("Running test: modifying from read to write interest");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_modify_read_to_write(poller)
    //     .expect("test_modify_read_to_write: failed when modifying from read to write interest");
    // }

    #[test]
    fn test_close_registered_fd() {
      println!("Running test: closing a registered fd doesn't crash");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_close_registered_fd(poller)
        .expect("test_close_registered_fd: failed when testing closing registered fd");
    }

    // #[test]
    // fn test_multiple_notifies() {
    //   println!("Running test: multiple notifies in quick succession");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_multiple_notifies(poller)
    //     .expect("test_multiple_notifies: failed when testing multiple notifies in succession");
    // }

    // #[test]
    // fn test_modify_write_to_read() {
    //   println!("Running test: modifying from write to read interest");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_modify_write_to_read(poller)
    //     .expect("test_modify_write_to_read: failed when modifying from write to read interest");
    // }

    #[test]
    fn test_readd_after_delete() {
      println!("Running test: re-adding file descriptor after deletion");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_readd_after_delete(poller)
        .expect("test_readd_after_delete: failed when re-adding fd after deletion");
    }

    #[test]
    fn test_simultaneous_read_write() {
      println!("Running test: simultaneous read and write events on same fd");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_simultaneous_read_write(poller)
        .expect("test_simultaneous_read_write: failed when testing simultaneous read/write events");
    }

    #[test]
    fn test_peer_closed() {
      println!("Running test: handling socket peer close (HUP/ERR conditions)");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_peer_closed(poller)
        .expect("test_peer_closed: failed when testing socket peer close handling");
    }

    // #[test]
    // fn test_modify_to_no_interest() {
    //   println!("Running test: modifying interest to none (edge case)");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_modify_to_no_interest(poller)
    //     .expect("test_modify_to_no_interest: failed when modifying interest to none");
    // }

    #[test]
    fn test_buffer_smaller_than_ready_events() {
      println!("Running test: buffer too small for all ready events");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_buffer_smaller_than_ready_events(poller)
        .expect("test_buffer_smaller_than_ready_events: failed when testing small buffer with many ready events");
    }

    // #[test]
    // fn test_oneshot_no_redelivery() {
    //   println!("Running test: ONESHOT events should not re-deliver without re-arm");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_oneshot_no_redelivery(poller)
    //     .expect("test_oneshot_no_redelivery: failed when verifying ONESHOT semantics");
    // }

    #[test]
    fn test_wait_infinite_timeout() {
      println!("Running test: infinite timeout (None) should wait indefinitely");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_wait_infinite_timeout(poller)
        .expect("test_wait_infinite_timeout: failed when testing None timeout");
    }

    #[test]
    fn test_add_duplicate_fd() {
      println!("Running test: adding already-registered fd");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_add_duplicate_fd(poller)
        .expect("test_add_duplicate_fd: failed when testing duplicate fd registration");
    }

    #[test]
    fn test_same_key_different_fds() {
      println!("Running test: same key used for different fds");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_same_key_different_fds(poller)
        .expect("test_same_key_different_fds: failed when testing key collision");
    }

    #[test]
    fn test_wait_empty_buffer() {
      println!("Running test: wait with empty event buffer");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_wait_empty_buffer(poller)
        .expect("test_wait_empty_buffer: failed when testing empty buffer");
    }

    #[test]
    fn test_add_invalid_fd() {
      println!("Running test: adding invalid file descriptor (-1)");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_add_invalid_fd(poller)
        .expect("test_add_invalid_fd: failed when testing invalid fd");
    }

    #[test]
    fn test_add_closed_fd() {
      println!("Running test: adding already-closed file descriptor");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_add_closed_fd(poller)
        .expect("test_add_closed_fd: failed when testing closed fd");
    }

    #[test]
    fn test_edge_key_values() {
      println!("Running test: edge key values (0, MAX, MAX-1)");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_edge_key_values(poller)
        .expect("test_edge_key_values: failed when testing edge key values");
    }

    #[test]
    fn test_read_interest_filtering() {
      println!("Running test: READ interest filtering");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_read_interest_filtering(poller)
        .expect("test_read_interest_filtering: failed when testing READ interest filtering");
    }

    // #[test]
    // fn test_write_interest_filtering() {
    //   println!("Running test: WRITE interest filtering");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_write_interest_filtering(poller)
    //     .expect("test_write_interest_filtering: failed when testing WRITE interest filtering");
    // }

    // #[test]
    // fn test_modify_nonexistent_fd() {
    //   println!("Running test: modifying non-existent fd");
    //   let poller = $poller;
    //   $crate::backend::impls::pollingv2::tests::test_modify_nonexistent_fd(poller)
    //     .expect("test_modify_nonexistent_fd: failed when testing modify on non-existent fd");
    // }

    #[test]
    fn test_fd_reuse_after_delete() {
      println!("Running test: fd reuse after delete");
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_fd_reuse_after_delete(poller)
        .expect("test_fd_reuse_after_delete: failed when testing fd reuse after delete");
    }

    #[test]
    fn test_edge_triggered() {
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_edge_triggered(poller)
        .expect("test_edge_triggered");
    }

    #[test]
    fn test_modify_reports_again() {
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_modify_reports_again(poller)
        .expect("test_modify_reports_again");
    }

    #[test]
    fn test_modify_adds_a_direction() {
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_modify_adds_a_direction(poller)
        .expect("test_modify_adds_a_direction");
    }

    #[test]
    fn test_modify_unregistered_fd() {
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_modify_unregistered_fd(poller)
        .expect("test_modify_unregistered_fd");
    }

    #[test]
    fn test_forget_closed_fd() {
      let poller = $poller;
      $crate::backend::impls::pollingv2::tests::test_forget_closed_fd(poller)
        .expect("test_forget_closed_fd");
    }

  };
}

#[macro_export]
macro_rules! generate_tests {
  ($poller:expr) => {
    $crate::test_readiness_poll_contract!($poller);
  };
}
