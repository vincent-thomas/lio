#![cfg(all(feature = "high", feature = "backend_impls"))]

#[path = "common.rs"]
mod common;

use common::{poll_recv, temp_path};
use lio::{ErrorKind, IoStdExt, Lio, LioOsExt, buf::IoBytes, fs};

fn payload(len: usize) -> Vec<u8> {
  (0..len).map(|i| (i.wrapping_mul(31).wrapping_add(7) % 251) as u8).collect()
}

fn run_write(
  lio: &mut Lio,
  file_path: &std::path::Path,
  contents: impl IoBytes + 'static,
  sync: bool,
) -> lio::Result<()> {
  let mut recv = if sync {
    fs::write_sync(lio::path(file_path), contents).with_lio(lio).send()
  } else {
    fs::write(lio::path(file_path), contents).with_lio(lio).send()
  };
  poll_recv(lio, &mut recv)
}

#[test]
fn write_writes_buffers_of_various_sizes() {
  let mut lio = Lio::new(8).unwrap();
  for len in [0, 100, 64 * 1024, 1 << 20] {
    let path = temp_path(&format!("fs_write_{len}"));
    let expected = payload(len);
    run_write(&mut lio, &path, expected.clone(), false).unwrap();
    let actual = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(actual.len(), expected.len());
    assert!(actual == expected, "{len} bytes read back differently");
  }
}

#[test]
fn write_truncates_longer_existing_file() {
  let mut lio = Lio::new(8).unwrap();
  let path = temp_path("fs_write_truncate");
  std::fs::write(&path, payload(4096)).unwrap();

  run_write(&mut lio, &path, "short", false).unwrap();
  assert_eq!(std::fs::read(&path).unwrap(), b"short");

  run_write(&mut lio, &path, "", false).unwrap();
  assert!(std::fs::read(&path).unwrap().is_empty());

  std::fs::remove_file(&path).unwrap();
}

#[test]
fn write_sync_writes_empty_and_non_empty_buffers() {
  let mut lio = Lio::new(8).unwrap();
  for len in [0, 128, 64 * 1024] {
    let path = temp_path(&format!("fs_write_sync_{len}"));
    let expected = payload(len);
    run_write(&mut lio, &path, expected.clone(), true).unwrap();
    let actual = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(actual.len(), expected.len());
    assert!(actual == expected, "{len} bytes read back differently");
  }
}

#[test]
fn write_reports_missing_parent_directory() {
  let mut lio = Lio::new(8).unwrap();
  let path = temp_path("fs_write_missing_dir").join("child.txt");

  let err = run_write(&mut lio, &path, b"data".as_slice(), false).unwrap_err();
  assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");

  let err = run_write(&mut lio, &path, b"data".as_slice(), true).unwrap_err();
  assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
}

#[test]
fn write_rejects_nul_path() {
  let mut lio = Lio::new(8).unwrap();
  let err = run_write(&mut lio, std::path::Path::new("lio\0nul"), "x", false)
    .unwrap_err();
  assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");

  let err = run_write(&mut lio, std::path::Path::new("lio\0nul"), "x", true)
    .unwrap_err();
  assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
}
