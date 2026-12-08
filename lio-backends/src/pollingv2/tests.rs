#![allow(clippy::unnecessary_safety_comment)]

use super::{Interest, Poller, ReadinessPoll};
use crate::backend::sys::{
  Completions, Cqe, OpId, RecvFlags, Submission, SysOp,
};
use crate::backend::{Checked, IoBackend};
use crate::buf::BufSliceMut;
use crate::error::ErrorKind;
use crate::handle::Handle;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn pair(nonblocking: bool) -> (Handle, UnixStream) {
  let (socket, peer) = UnixStream::pair().unwrap();
  socket.set_nonblocking(nonblocking).unwrap();
  // SAFETY: `socket.into_raw_fd()` transfers ownership to `Handle`.
  let handle = unsafe {
    Handle::from_raw_in(
      crate::native::from_raw_fd(socket.into_raw_fd()),
      crate::native::os_raw_close(),
      crate::test_alloc(),
    )
  };
  (handle, peer)
}

fn checked_poller() -> Checked<Poller> {
  let mut io = Checked::new(Poller::new());
  io.init(16, crate::test_alloc()).unwrap();
  io
}

#[test]
fn ready_receive_completes_in_submit_without_parking() {
  let (socket, mut peer) = pair(true);
  peer.write_all(b"hello").unwrap();
  let mut io = checked_poller();
  let mut data = [0u8; 5];
  let mut out = alloc_crate::vec::Vec::new_in(crate::test_alloc());
  {
    let mut slices = [BufSliceMut::from_slice(&mut data)];
    let batch = [Submission::new(
      OpId(1),
      SysOp::Recv {
        fd: socket.target(),
        bufs: &mut slices,
        from: None,
        flags: RecvFlags::empty(),
      },
    )];
    io.submit(&batch, &mut Completions::new(&mut out)).unwrap();
  }
  assert_eq!(io.inner().parked_len(), 0);
  assert_eq!(out, [Cqe::ok(OpId(1), 5)]);
  assert_eq!(&data, b"hello");
}

#[test]
fn parked_receive_wakes_on_readiness_and_cancel_clears_waiter() {
  let (socket, mut peer) = pair(true);
  let mut io = checked_poller();
  let mut data_a = [0u8; 5];
  let mut data_b = [0u8; 5];
  let mut out = alloc_crate::vec::Vec::new_in(crate::test_alloc());
  {
    let mut s1 = [BufSliceMut::from_slice(&mut data_a)];
    let mut s2 = [BufSliceMut::from_slice(&mut data_b)];
    let batch = [
      Submission::new(
        OpId(2),
        SysOp::Recv {
          fd: socket.target(),
          bufs: &mut s1,
          from: None,
          flags: RecvFlags::empty(),
        },
      ),
      Submission::new(
        OpId(3),
        SysOp::Recv {
          fd: socket.target(),
          bufs: &mut s2,
          from: None,
          flags: RecvFlags::empty(),
        },
      ),
    ];
    io.submit(&batch, &mut Completions::new(&mut out)).unwrap();
  }
  assert_eq!(out, [] as [lio_core::backend::Cqe; 0]);
  assert_eq!(io.inner().parked_len(), 2);

  io.cancel(OpId(2), &mut Completions::new(&mut out));
  assert_eq!(out.len(), 1);
  assert_eq!(out[0].id, OpId(2));
  assert_eq!(out[0].result.unwrap_err().kind(), ErrorKind::Cancelled);
  out.clear();

  peer.write_all(b"world").unwrap();
  io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
    .unwrap();
  assert_eq!(out, [Cqe::ok(OpId(3), 5)]);
  assert_eq!(&data_b, b"world");
}

#[test]
fn reused_fd_number_registers_under_fresh_owner_key() {
  let (sock1, mut old_peer) = UnixStream::pair().unwrap();
  sock1.set_nonblocking(true).unwrap();
  let kept = sock1.try_clone().unwrap();
  let fd = sock1.as_raw_fd();
  // SAFETY: `sock1` owns `fd` for the duration of this test.
  let first = unsafe { Handle::borrow_raw(crate::native::from_raw_fd_val(fd)) };
  let mut io = checked_poller();
  let mut buf1 = [0u8; 5];
  let mut out = alloc_crate::vec::Vec::new_in(crate::test_alloc());
  {
    let mut s1 = [BufSliceMut::from_slice(&mut buf1)];
    io.submit(
      &[Submission::new(
        OpId(0),
        SysOp::Recv {
          fd: first.target(),
          bufs: &mut s1,
          from: None,
          flags: RecvFlags::empty(),
        },
      )],
      &mut Completions::new(&mut out),
    )
    .unwrap();
  }
  old_peer.write_all(b"first").unwrap();
  io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
    .unwrap();
  assert_eq!(out, [Cqe::ok(OpId(0), 5)]);
  out.clear();

  let old_key = io.inner().registrations.get(&fd).unwrap().key;

  let (sock_new, mut new_peer) = UnixStream::pair().unwrap();
  sock_new.set_nonblocking(true).unwrap();
  syscall!(dup2(sock_new.as_raw_fd(), fd)).unwrap();
  drop(sock_new);
  // SAFETY: `fd` now refers to the duplicated socket and remains owned by `sock1`.
  let second =
    unsafe { Handle::borrow_raw(crate::native::from_raw_fd_val(fd)) };
  let mut buf2 = [0u8; 5];
  {
    let mut s2 = [BufSliceMut::from_slice(&mut buf2)];
    io.submit(
      &[Submission::new(
        OpId(1),
        SysOp::Recv {
          fd: second.target(),
          bufs: &mut s2,
          from: None,
          flags: RecvFlags::empty(),
        },
      )],
      &mut Completions::new(&mut out),
    )
    .unwrap();
  }
  let new_key = io.inner().registrations.get(&fd).unwrap().key;
  assert_ne!(new_key, old_key);
  old_peer.write_all(b"stale").unwrap();
  new_peer.write_all(b"fresh").unwrap();
  io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
    .unwrap();
  assert_eq!(out, [Cqe::ok(OpId(1), 5)]);
  assert_eq!(&buf2, b"fresh");
  drop(kept);
  drop(sock1);
}

/// A connected pair of nonblocking Unix stream sockets.
pub fn create_socket_pair() -> io::Result<(UnixStream, UnixStream)> {
  let (a, b) = UnixStream::pair()?;
  a.set_nonblocking(true)?;
  b.set_nonblocking(true)?;
  Ok((a, b))
}

fn zeroed_events<E>(len: usize) -> Vec<E> {
  (0..len)
    // SAFETY: the native event structs are plain C event records, valid
    // when zero-initialized before the poller fills them in.
    .map(|_| unsafe { std::mem::zeroed() })
    .collect()
}

// Focused test functions

/// Test that adding read interest and waiting returns no events when no data is available
pub fn test_add_read_no_data<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::READ)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;
  assert_eq!(n, 0, "Expected no events when no data is available");

  Ok(())
}

/// Test that read interest triggers when data is written
pub fn test_read_becomes_ready<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

  let mut events = zeroed_events(16);

  // Write data to sock2, making sock1 readable
  let data = b"hello";
  let written =
    syscall!(write(fd2, data.as_ptr().cast::<libc::c_void>(), data.len()))?;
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
pub fn test_write_immediately_ready<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
pub fn test_add_both_interests<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
pub fn test_delete_interest<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
pub fn test_multiple_fds<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _) = create_socket_pair()?;
  let (sock2, _) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

  let mut events = zeroed_events(16);

  poller.add(fd1, 10, Interest::WRITE)?;
  poller.add(fd2, 20, Interest::WRITE)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 2, "Expected at least 2 events for 2 fds, got {n}");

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
#[allow(clippy::unnecessary_wraps)]
pub fn test_delete_nonexistent_fd<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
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

/// Test that timeout works correctly when no events are ready
pub fn test_timeout_no_events<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
pub fn test_zero_timeout<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
pub fn test_many_fds<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let mut events = zeroed_events(128);
  #[allow(clippy::collection_is_never_read)]
  let mut sockets = Vec::new();

  // Create 20 socket pairs
  for i in 0..20 {
    let (sock, _) = create_socket_pair()?;
    let fd = sock.as_raw_fd();

    poller.add(fd, i, Interest::WRITE)?;
    sockets.push(sock);
  }

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 20, "Should get events for most/all fds, got {n}");

  Ok(())
}

/// Test rapid add/delete cycles
pub fn test_rapid_add_delete<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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

/// Test that closing a registered fd doesn't crash
pub fn test_close_registered_fd<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::WRITE)?;

  // Close the fd while it's registered
  let _ = syscall!(close(fd1));
  let _ = std::mem::ManuallyDrop::new(sock1); // Don't double-close

  // Wait should not crash
  let _n = poller.wait(&mut events, Some(Duration::from_millis(10)))?;

  Ok(())
}

/// Test re-adding a file descriptor after deletion
pub fn test_readd_after_delete<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
pub fn test_simultaneous_read_write<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

  let mut events = zeroed_events(16);

  // Write data to make sock1 readable
  let data = b"hello";
  let _ =
    syscall!(write(fd2, data.as_ptr().cast::<libc::c_void>(), data.len()));

  // Register for both read and write (write should be immediately ready, read should be ready too)
  let both = Interest::READ_AND_WRITE;
  poller.add(fd1, 42, both)?;

  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Should get at least one event");

  // Check that we got both interests signaled
  let interest = P::event_interest(&events[0]);
  if !interest.is_readable() {
    assert!(interest.is_writable(), "Should have at least one interest");
  }

  Ok(())
}

/// Test handling socket peer close (HUP/ERR conditions)
pub fn test_peer_closed<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

  let mut events = zeroed_events(16);

  poller.add(fd1, 1, Interest::READ)?;

  // Close the peer socket
  let _ = syscall!(close(fd2));
  let _ = std::mem::ManuallyDrop::new(sock2);

  // Should get an event indicating the peer closed (usually shows as readable with 0-byte read)
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert!(n >= 1, "Should get event when peer closes");

  let interest = P::event_interest(&events[0]);
  // Different platforms may report this differently (readable, error, or hangup)
  // At minimum we should get some event
  if !interest.is_readable() {
    assert!(
      interest.is_writable(),
      "Should get some interest signaled on peer close"
    );
  }

  Ok(())
}

/// Test buffer too small for all ready events
pub fn test_buffer_smaller_than_ready_events<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  // Create 10 sockets, all will be immediately writable
  #[allow(clippy::collection_is_never_read)]
  let mut sockets = Vec::new();
  for i in 0..10 {
    let (sock, _) = create_socket_pair()?;
    let fd = sock.as_raw_fd();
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

/// Test infinite timeout (None) - should wait indefinitely until event or notify
pub fn test_wait_infinite_timeout<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
pub fn test_add_duplicate_fd<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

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
    syscall!(write(fd2, data.as_ptr().cast::<libc::c_void>(), data.len()))?;
  assert!(written > 0, "Failed to write data");
  let n = poller.wait(&mut events, Some(Duration::from_millis(100)))?;
  assert_eq!(n, 1, "Expected the first registration's read event");
  assert_eq!(P::event_key(&events[0]), 1);
  assert!(P::event_interest(&events[0]).is_readable());

  Ok(())
}

/// Test same key used for different fds - verify key collision handling
pub fn test_same_key_different_fds<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, _) = create_socket_pair()?;
  let (sock2, _) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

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
pub fn test_wait_empty_buffer<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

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
#[allow(clippy::unnecessary_wraps)]
pub fn test_add_invalid_fd<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  // Try to add invalid file descriptor (-1)
  let result = poller.add(-1, 1, Interest::READ);

  // Should either fail with an error or succeed but not crash
  // We just verify it doesn't panic
  match result {
    Ok(()) => {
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
pub fn test_add_closed_fd<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();

  // SAFETY: `fd1` is still the live descriptor owned by `sock1`; this test
  // intentionally closes it early to exercise closed-fd registration handling.
  unsafe {
    libc::close(fd1);
  }
  let _ = std::mem::ManuallyDrop::new(sock1); // Don't double-close

  // Try to add closed fd - should fail or handle gracefully
  let result = poller.add(fd1, 1, Interest::READ);

  // Should either fail or succeed without crashing
  // We're just verifying no panic
  if result.is_err() {
    // Expected: error when adding closed fd
  }

  Ok(())
}

/// Test edge key values (0, 1 and MAX): no key is reserved.
pub fn test_edge_key_values<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _) = create_socket_pair()?;
  let (sock2, _) = create_socket_pair()?;
  let (sock3, _) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();
  let fd3 = sock3.as_raw_fd();

  let mut events = zeroed_events(16);

  // Test key = 0
  poller.add(fd1, 0, Interest::WRITE)?;

  // Test key = 1 (another simple edge case)
  poller.add(fd2, 1, Interest::WRITE)?;

  poller.add(fd3, u64::MAX, Interest::WRITE)?;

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
    if key == u64::MAX {
      found_near_max = true;
    }
  }

  assert!(found_zero, "Should find event with key 0");
  assert!(found_one, "Should find event with key 1");
  assert!(found_near_max, "Should find event with key MAX");

  Ok(())
}

/// Test that READ interest never returns events for write-only readiness
pub fn test_read_interest_filtering<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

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
    libc::write(fd2, data.as_ptr().cast::<libc::c_void>(), data.len())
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

/// Test that deleted fd registrations don't interfere when fd number is reused
pub fn test_fd_reuse_after_delete<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
  let fd1 = sock1.as_raw_fd();
  let fd2 = sock2.as_raw_fd();

  let mut events = zeroed_events(16);

  // Register fd1 with key 1
  poller.add(fd1, 1, Interest::READ)?;

  // Write data so fd1 becomes readable
  let data = b"test";
  // SAFETY: `fd2` is a live socket and `data` points to a stable buffer for
  // the duration of this synchronous write used to seed readability.
  let _ = unsafe {
    libc::write(fd2, data.as_ptr().cast::<libc::c_void>(), data.len())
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

  // Register the new fd with a different key (2)
  poller.add(fd3, 2, Interest::READ)?;

  // Write data to the new socket
  // SAFETY: `fd4` is a live socket and `data` points to a stable buffer for
  // the duration of this synchronous write used to seed readability.
  let _ = unsafe {
    libc::write(fd4, data.as_ptr().cast::<libc::c_void>(), data.len())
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
    syscall!(write(fd, data.as_ptr().cast::<libc::c_void>(), data.len()))?;
  assert_eq!(written as usize, data.len(), "a short write");
  Ok(())
}

/// A registration is edge-triggered: what was reported is not reported
/// again, and more data is, without registering again.
pub fn test_edge_triggered<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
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
pub fn test_modify_reports_again<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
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
pub fn test_modify_adds_a_direction<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, sock2) = create_socket_pair()?;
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
pub fn test_modify_unregistered_fd<P: ReadinessPoll>(
  poller: P,
) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let refused = poller.modify(sock1.as_raw_fd(), 1, Interest::READ);
  assert_eq!(refused.err().and_then(|e| e.raw_os_error()), Some(libc::ENOENT));
  Ok(())
}

/// A descriptor closed while watched is forgotten, and its number can be
/// watched again for the descriptor that has it now.
pub fn test_forget_closed_fd<P: ReadinessPoll>(poller: P) -> io::Result<()> {
  let (sock1, _sock2) = create_socket_pair()?;
  let (sock3, sock4) = create_socket_pair()?;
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
/// - timeout behavior
/// - edge-triggered delivery, and `modify` looking again
/// - duplicate/add/modify/delete edge cases
/// - invalid/closed fd handling
/// - event-key and interest filtering correctness
/// - fd reuse and re-registration cleanup
///
/// Usage: `test_readiness_poll_contract!(PollerExpr);`
///
/// The argument is an expression that creates a fresh poller instance for each
/// generated test. Each test runs the function of the same name in this module.
#[macro_export]
macro_rules! test_readiness_poll_contract {
  ($poller:expr) => {
    $crate::test_readiness_poll_contract!(@each $poller;
      test_add_read_no_data,
      test_read_becomes_ready,
      test_write_immediately_ready,
      test_add_both_interests,
      test_delete_interest,
      test_multiple_fds,
      test_delete_nonexistent_fd,
      test_timeout_no_events,
      test_zero_timeout,
      test_many_fds,
      test_rapid_add_delete,
      test_close_registered_fd,
      test_readd_after_delete,
      test_simultaneous_read_write,
      test_peer_closed,
      test_buffer_smaller_than_ready_events,
      test_wait_infinite_timeout,
      test_add_duplicate_fd,
      test_same_key_different_fds,
      test_wait_empty_buffer,
      test_add_invalid_fd,
      test_add_closed_fd,
      test_edge_key_values,
      test_read_interest_filtering,
      test_fd_reuse_after_delete,
      test_edge_triggered,
      test_modify_reports_again,
      test_modify_adds_a_direction,
      test_modify_unregistered_fd,
      test_forget_closed_fd,
    );
  };
  (@each $poller:expr; $($name:ident,)*) => {
    $(
      #[test]
      fn $name() {
        $crate::pollingv2::tests::$name($poller)
          .expect(stringify!($name));
      }
    )*
  };
}
