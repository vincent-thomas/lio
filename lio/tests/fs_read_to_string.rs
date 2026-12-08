//! `fs::read_to_string` reads a whole file, whatever its size: one that fits
//! the first read, one exactly that size, and one the stat after the first
//! read has to size.
#![cfg(feature = "backend_impls")]

#[path = "common.rs"]
mod common;

use common::{poll_local, temp_path};
use lio::{ErrorKind, Lio, LioOsExt, fs, path};

/// The room of the first read.
const FIRST_READ: usize = 64 * 1024;

fn read_back(name: &str, contents: &[u8]) -> lio::Result<String> {
  let mut lio = Lio::new(8).unwrap();
  let file_path = temp_path(name);
  std::fs::write(&file_path, contents).unwrap();
  let recv = fs::read_to_string(path(&file_path)).with_lio(&lio).send_local();
  let result = poll_local(&mut lio, &recv).map(|s| s.as_str().to_owned());
  std::fs::remove_file(&file_path).unwrap();
  result
}

/// Text of `len` bytes that differs along its length, so a byte read twice
/// or out of place shows.
fn text(len: usize) -> String {
  (0..len).map(|i| char::from(b'a' + (i % 23) as u8)).collect()
}

#[test]
fn read_to_string_reads_files_of_every_size() {
  for len in [0, 100, FIRST_READ - 1, FIRST_READ, FIRST_READ + 1, 1 << 20] {
    let expected = text(len);
    let read = read_back(&format!("read_to_string_{len}"), expected.as_bytes())
      .unwrap_or_else(|err| panic!("{len} bytes: {err}"));
    assert_eq!(read.len(), len);
    assert!(read == expected, "{len} bytes read back differently");
  }
}

#[test]
fn read_to_string_rejects_invalid_utf8() {
  let mut contents = text(FIRST_READ + 10).into_bytes();
  contents[FIRST_READ + 5] = 0xff;
  let err = read_back("read_to_string_invalid_utf8", &contents).unwrap_err();
  assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
}

#[test]
fn read_to_string_reports_a_missing_file() {
  let mut lio = Lio::new(8).unwrap();
  let file_path = temp_path("read_to_string_missing");
  let recv = fs::read_to_string(path(&file_path)).with_lio(&lio).send_local();
  let err = poll_local(&mut lio, &recv).unwrap_err();
  assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
}

/// A FIFO has no offsets: the reads fall back to where it is.
#[cfg(unix)]
#[test]
fn read_to_string_reads_a_fifo() {
  read_fifo(Lio::new(8).unwrap(), "default");
}

/// The polling backend reports a read at an offset of a FIFO as an error,
/// where `io_uring` reads it from where it is.
#[cfg(target_os = "linux")]
#[test]
fn read_to_string_reads_a_fifo_on_the_polling_backend() {
  let lio = Lio::new_with_backend(lio::backend::impls::Poller::new(), 8);
  read_fifo(lio.unwrap(), "polling");
}

#[cfg(unix)]
fn create_fifo(path: &std::path::Path) {
  #[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    all(target_os = "android", target_pointer_width = "32"),
  ))]
  type ModeT = u16;
  #[cfg(not(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    all(target_os = "android", target_pointer_width = "32"),
  )))]
  type ModeT = u32;

  unsafe extern "C" {
    fn mkfifo(path: *const std::ffi::c_char, mode: ModeT) -> std::ffi::c_int;
  }

  let c_path =
    std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
  // SAFETY: `c_path` is a valid NUL-terminated path for `mkfifo(3)`.
  let rc = unsafe { mkfifo(c_path.as_ptr(), 0o600) };
  assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
}

#[cfg(unix)]
fn read_fifo(mut lio: Lio, backend: &str) {
  use std::io::Write;

  let path = temp_path(&format!("read_to_string_fifo_{backend}"));
  std::fs::remove_file(&path).ok();
  create_fifo(&path);
  let expected = text(FIRST_READ * 3 + 7);
  let writer = {
    let (path, expected) = (path.clone(), expected.clone());
    std::thread::spawn(move || {
      std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut fifo| fifo.write_all(expected.as_bytes()))
    })
  };
  let recv = fs::read_to_string(lio::path(&path)).with_lio(&lio).send_local();
  let read = poll_local(&mut lio, &recv);
  writer.join().unwrap().unwrap();
  std::fs::remove_file(&path).unwrap();
  let read = read.unwrap();
  assert_eq!(read.len(), expected.len());
  assert!(read.as_str() == expected, "the FIFO read back differently");
}
