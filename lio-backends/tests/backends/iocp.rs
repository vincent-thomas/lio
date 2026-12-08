use lio_backends::Iocp;

lio_test::test_io_backend!(lio_core, Iocp::new());

#[test]
fn notify_wakes_a_blocked_wait() {
  let mut backend = lio_core::backend::Checked::new(Iocp::new());
  backend.init(64, test_alloc()).unwrap();
  backend.inner().notify().unwrap();

  let mut completed = Vec::new_in(test_alloc());
  backend
    .wait(
      Some(Duration::from_secs(5)),
      &mut lio_core::backend::Completions::new(&mut completed),
    )
    .unwrap();
  assert!(completed.is_empty(), "a wake-up is not an op completion");
}

#[test]
fn drop_cancels_a_blocked_pipe_read() {
  use std::os::windows::io::AsRawHandle;

  let (reader, _writer) = std::io::pipe().unwrap();
  let mut buf = [0_u8; 4];
  let mut bufs = [lio_core::buf::BufSliceMut::from_slice(&mut buf)];

  let mut backend = Iocp::new();
  backend.init(8, test_alloc()).unwrap();
  let mut done = Vec::new_in(test_alloc());
  backend
    .submit(
      &[lio_core::backend::Submission::new(
        lio_core::backend::OpId(1),
        lio_core::backend::SysOp::Read {
          fd: lio_core::backend::OpTarget::Os(lio_core::backend::RawHandle(
            reader.as_raw_handle() as u64,
          )),
          bufs: &mut bufs,
          offset: None,
          flags: lio_core::api::ReadFlags::empty(),
        },
      )],
      &mut lio_core::backend::Completions::new(&mut done),
    )
    .unwrap();
  std::thread::sleep(Duration::from_millis(50));

  let start = std::time::Instant::now();
  drop(backend);
  assert!(start.elapsed() < Duration::from_secs(5));
}
