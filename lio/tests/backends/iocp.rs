use lio::backend::impls::Iocp;

lio_test::test_io_backend!(lio, Iocp::new());

#[test]
fn notify_wakes_a_blocked_wait() {
  let mut backend = lio::backend::Checked::new(Iocp::new());
  backend.init(64, lio::alloc::AllocHandle::global()).unwrap();
  backend.inner().notify().unwrap();

  let mut completed = Vec::new_in(lio::alloc::AllocHandle::global());
  backend
    .wait(
      Some(Duration::from_secs(5)),
      &mut lio::backend::sys::Completions::new(&mut completed),
    )
    .unwrap();
  assert!(completed.is_empty(), "a wake-up is not an op completion");
}

#[test]
fn drop_cancels_a_blocked_pipe_read() {
  use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};

  let (reader, _writer) = std::io::pipe().unwrap();
  // SAFETY: the pipe hands its handle to `Handle` once.
  let reader = lio::Handle::from(unsafe {
    OwnedHandle::from_raw_handle(reader.into_raw_handle())
  });
  let mut buf = [0_u8; 4];
  let mut bufs = [lio::buf::BufSliceMut::from_slice(&mut buf)];

  let mut backend = Iocp::new();
  backend.init(8, lio::alloc::AllocHandle::global()).unwrap();
  let mut done = Vec::new_in(lio::alloc::AllocHandle::global());
  backend
    .submit(
      &[lio::backend::sys::Submission::new(
        lio::backend::sys::OpId(1),
        lio::backend::sys::SysOp::Read {
          fd: reader.target(),
          bufs: &mut bufs,
          offset: None,
          flags: lio::backend::sys::ReadFlags::empty(),
        },
      )],
      &mut lio::backend::sys::Completions::new(&mut done),
    )
    .unwrap();
  std::thread::sleep(Duration::from_millis(50));

  let start = std::time::Instant::now();
  drop(backend);
  assert!(start.elapsed() < Duration::from_secs(5));
}
