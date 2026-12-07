use std::time::Duration;

use super::*;
use crate::backend::Checked;
use crate::buf::{BufSlice, BufSliceMut};

#[test]
fn nop_and_getcwd_complete_on_wasi_backend() {
  let mut io = Checked::new(Wasi::new());
  io.init(16, crate::alloc::global()).unwrap();

  let mut cwd = vec![0u8; 512];
  let mut out = alloc_crate::vec::Vec::new_in(crate::alloc::global());
  io.submit(
    &[
      Submission::new(OpId(0), SysOp::Nop),
      Submission::new(
        OpId(1),
        SysOp::GetCwd { buf: BufSliceMut::from_slice(&mut cwd) },
      ),
    ],
    &mut Completions::new(&mut out),
  )
  .unwrap();

  io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
    .unwrap();
  assert_eq!(out.len(), 2);
  assert_eq!(out[0], Cqe::ok(OpId(0), 0));
  assert!(out[1].result.unwrap() >= 1);
}

#[test]
fn file_open_write_read_roundtrip_on_wasi_backend() {
  let mut io = Checked::new(Wasi::new());
  io.init(16, crate::alloc::global()).unwrap();
  let mut out = alloc_crate::vec::Vec::new_in(crate::alloc::global());

  io.submit(
    &[Submission::new(
      OpId(0),
      SysOp::OpenAt {
        dir: RawHandle::CWD,
        path: c"lio_wasi_v2_test.txt",
        flags: OpenFlags::READ
          | OpenFlags::WRITE
          | OpenFlags::CREATE
          | OpenFlags::TRUNCATE,
        mode: crate::backend::sys::FileMode::from_octal(0o644).unwrap(),
      },
    )],
    &mut Completions::new(&mut out),
  )
  .unwrap();
  while out.is_empty() {
    io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
      .unwrap();
  }
  let raw_fd = out.pop().unwrap().result.unwrap();
  let h = unsafe {
    Handle::from_raw_in(
      RawHandle(raw_fd as u64),
      io.raw_close(),
      crate::alloc::global(),
    )
  };

  let payload = b"wasi-v2";
  io.submit(
    &[Submission::new(
      OpId(1),
      SysOp::Write {
        fd: h.target(),
        bufs: &[BufSlice::new(payload)],
        offset: Some(0),
        flags: WriteFlags::empty(),
      },
    )],
    &mut Completions::new(&mut out),
  )
  .unwrap();
  while out.is_empty() {
    io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
      .unwrap();
  }
  assert_eq!(out.pop().unwrap().result, Ok(payload.len()));

  let mut read_back = [0u8; 7];
  {
    let mut slices = [BufSliceMut::from_slice(&mut read_back)];
    io.submit(
      &[Submission::new(
        OpId(2),
        SysOp::Read {
          fd: h.target(),
          bufs: &mut slices,
          offset: Some(0),
          flags: crate::backend::sys::ReadFlags::empty(),
        },
      )],
      &mut Completions::new(&mut out),
    )
    .unwrap();
    while out.is_empty() {
      io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
        .unwrap();
    }
  }
  assert_eq!(out.pop().unwrap().result, Ok(7));
  assert_eq!(&read_back, payload);
  drop(h);

  io.submit(
    &[Submission::new(
      OpId(3),
      SysOp::UnlinkAt {
        dir: RawHandle::CWD,
        path: c"lio_wasi_v2_test.txt",
        kind: UnlinkKind::File,
      },
    )],
    &mut Completions::new(&mut out),
  )
  .unwrap();
  while out.is_empty() {
    io.wait(Some(Duration::from_secs(1)), &mut Completions::new(&mut out))
      .unwrap();
  }
}
