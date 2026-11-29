//! `fs::read_to_string` reads a whole file, whatever its size: one that fits
//! the first read, one exactly that size, and one the stat after the first
//! read has to size.
#![cfg(feature = "high")]

#[path = "common.rs"]
mod common;

use common::{poll_recv, temp_path};
use lio::{Lio, fs};
use std::io::ErrorKind;

/// The room of the first read.
const FIRST_READ: usize = 64 * 1024;

fn read_back(name: &str, contents: &[u8]) -> std::io::Result<String> {
  let mut lio = Lio::new(8).unwrap();
  let path = temp_path(name);
  std::fs::write(&path, contents).unwrap();
  let mut recv = fs::read_to_string(&path).with_lio(&lio).send();
  let result = poll_recv(&mut lio, &mut recv);
  std::fs::remove_file(&path).unwrap();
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
  let path = temp_path("read_to_string_missing");
  let mut recv = fs::read_to_string(&path).with_lio(&lio).send();
  let err = poll_recv(&mut lio, &mut recv).unwrap_err();
  assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
}
