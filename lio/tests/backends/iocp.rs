use lio::backend::impls::Iocp;

lio_test::test_io_backend!(lio, Iocp::new());

#[test]
fn notify_wakes_a_blocked_wait() {
  let mut backend = lio::backend::Tracked::new(Iocp::new());
  backend.init(64).unwrap();
  backend.backend().notify().unwrap();

  let mut completed = Vec::new();
  backend.wait(Some(Duration::from_secs(5)), &mut completed).unwrap();
  assert!(completed.is_empty(), "a wake-up is not an op completion");
}

#[test]
fn drop_cancels_a_blocked_pipe_read() {
  use lio::api::resource::Resource;
  use lio::backend::op::{RawBufMut, ReadFlags};
  use std::os::windows::io::{FromRawHandle, IntoRawHandle};

  let (reader, _writer) = std::io::pipe().unwrap();
  use std::os::windows::io::OwnedHandle;
  // SAFETY: the pipe hands its handle to exactly one Resource.
  let reader = Resource::from(unsafe {
    OwnedHandle::from_raw_handle(reader.into_raw_handle())
  });
  let mut buf = [0_u8; 4];
  let raw = RawBufMut::from_mut(&mut buf);

  let mut backend = lio::backend::Tracked::new(Iocp::new());
  backend.init(8).unwrap();
  // SAFETY: `buf` stays alive until this backend is dropped.
  unsafe {
    backend.push(
      1,
      lio::backend::op::BorrowedOp::read(
        reader,
        std::slice::from_ref(&raw),
        None,
        ReadFlags::empty(),
      ),
    );
  }
  // Give a worker time to block in ReadFile on the empty pipe.
  std::thread::sleep(Duration::from_millis(50));

  // Must return: the blocked worker's read is cancelled and joined.
  let start = std::time::Instant::now();
  drop(backend);
  assert!(start.elapsed() < Duration::from_secs(5));
}

/// An empty pipe, as a `Resource`, and the write end that keeps `ReadFile`
/// blocked. Dropping the write end would complete the read with EOF.
fn blocked_pipe() -> (Resource, std::io::PipeWriter) {
  use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};

  let (reader, writer) = std::io::pipe().unwrap();
  // SAFETY: the pipe hands its handle to exactly one Resource.
  let reader = Resource::from(unsafe {
    OwnedHandle::from_raw_handle(reader.into_raw_handle())
  });
  (reader, writer)
}

#[test]
fn cancel_stops_a_blocked_pipe_read() {
  use lio::backend::op::{RawBufMut, ReadFlags};

  let (reader, _writer) = blocked_pipe();
  let mut buf = [0_u8; 4];
  let raw = RawBufMut::from_mut(&mut buf);

  let mut backend = lio::backend::Tracked::new(Iocp::new());
  backend.init(8).unwrap();
  // SAFETY: `buf` stays alive until the completion below is dropped.
  unsafe {
    backend.push(
      1,
      lio::backend::op::BorrowedOp::read(
        reader,
        std::slice::from_ref(&raw),
        None,
        ReadFlags::empty(),
      ),
    );
  }
  // Give a worker time to block in ReadFile.
  std::thread::sleep(Duration::from_millis(50));

  let start = std::time::Instant::now();
  backend.cancel(1);
  let mut completed = Vec::new();
  backend.wait(Some(Duration::from_secs(2)), &mut completed).unwrap();
  let elapsed = start.elapsed();
  assert_eq!(completed.len(), 1, "cancel must report the blocked read");
  assert_eq!(completed[0].registration_id(), 1);
  assert!(
    completed[0].is_cancelled() && completed[0].result() < 0,
    "a cancelled pipe read reports an error: {completed:?}"
  );
  assert!(
    elapsed < Duration::from_millis(400),
    "cancel left the read blocked for {elapsed:?}"
  );
  assert_eq!(buf, [0; 4], "a cancelled read must not fill its buffer");

  let mut extra = Vec::new();
  backend.wait(Some(Duration::from_millis(50)), &mut extra).unwrap();
  assert!(extra.is_empty(), "cancelled op completed again: {extra:?}");
}

#[test]
fn cancel_leaves_another_blocked_pipe_read_running() {
  use lio::backend::op::{RawBufMut, ReadFlags};

  let (first, _writer_a) = blocked_pipe();
  let (second, _writer_b) = blocked_pipe();
  let mut buf_a = [0_u8; 4];
  let mut buf_b = [0_u8; 4];
  let raw_a = RawBufMut::from_mut(&mut buf_a);
  let raw_b = RawBufMut::from_mut(&mut buf_b);

  let mut backend = lio::backend::Tracked::new(Iocp::new());
  backend.init(8).unwrap();
  // SAFETY: both buffers stay alive until their completions are dropped.
  unsafe {
    backend.push(
      1,
      lio::backend::op::BorrowedOp::read(
        first,
        std::slice::from_ref(&raw_a),
        None,
        ReadFlags::empty(),
      ),
    );
    backend.push(
      2,
      lio::backend::op::BorrowedOp::read(
        second,
        std::slice::from_ref(&raw_b),
        None,
        ReadFlags::empty(),
      ),
    );
  }
  std::thread::sleep(Duration::from_millis(50));

  backend.cancel(1);
  let mut completed = Vec::new();
  backend.wait(Some(Duration::from_secs(2)), &mut completed).unwrap();
  assert_eq!(completed.len(), 1, "only the cancelled read finishes");
  assert_eq!(completed[0].registration_id(), 1);
  assert!(completed[0].is_cancelled() && completed[0].result() < 0);
  drop(completed);

  let mut still = Vec::new();
  backend.wait(Some(Duration::ZERO), &mut still).unwrap();
  assert!(still.is_empty(), "the other read must stay blocked: {still:?}");

  backend.cancel(2);
  backend.wait(Some(Duration::from_secs(2)), &mut still).unwrap();
  assert_eq!(still.len(), 1);
  assert_eq!(still[0].registration_id(), 2);
  assert!(still[0].is_cancelled() && still[0].result() < 0);
}

#[test]
fn dropping_the_driver_cancels_a_blocked_pipe_read() {
  use std::time::Instant;

  let lio = lio::Lio::new(8).unwrap();
  let (reader, _writer) = blocked_pipe();
  // Submitted here. Shutdown discards the report, so the receiver stays
  // pending; what matters is that the blocked call is stopped.
  let _pending = lio::api::read(&reader, vec![0_u8; 4]).with_lio(&lio).send();
  std::thread::sleep(Duration::from_millis(50));

  // Without a cancel that reaches the pool, drop waits out the 500 ms
  // grace and then leaks the backend, so the read stays stuck.
  let start = Instant::now();
  drop(lio);
  let elapsed = start.elapsed();
  assert!(
    elapsed < Duration::from_millis(400),
    "drop waited {elapsed:?} and left the blocked read running"
  );
}
