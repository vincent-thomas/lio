#![cfg(all(feature = "high", feature = "backend_impls"))]

use std::ffi::CString;

use lio::{
  Lio,
  api::{FileTime, FileTimeUpdate},
  fs::OpenOptions,
};

#[path = "common.rs"]
mod common;

#[test]
fn file_metadata_reads_open_file_metadata() {
  let mut lio = Lio::new(64).unwrap();
  let temp = common::TempFile::new("fs_file_metadata_reads_open_file_metadata");
  std::fs::write(temp.path.to_str().unwrap(), b"hello metadata").unwrap();

  let mut file_rx = OpenOptions::new()
    .read(true)
    .open(CString::new(temp.path.as_bytes()).unwrap())
    .with_lio(&lio)
    .send();
  let file = common::poll_recv(&mut lio, &mut file_rx).unwrap();

  let mut stat_rx = file.metadata().with_lio(&lio).send();
  let stat = common::poll_recv(&mut lio, &mut stat_rx).unwrap();

  assert!(stat.is_file());
  assert_eq!(stat.len(), b"hello metadata".len() as u64);
  assert!(stat.dev.is_some());
  assert!(stat.ino.is_some());
  assert!(stat.accessed.is_some());
  assert!(stat.modified.is_some());
  assert!(stat.changed.is_some());
}

#[test]
fn file_sync_data_set_len_and_set_times() {
  let mut lio = Lio::new(64).unwrap();
  let temp = common::TempFile::new("fs_file_sync_len_times");
  std::fs::write(temp.path.to_str().unwrap(), b"abcdef").unwrap();

  let mut file_rx = OpenOptions::new()
    .read(true)
    .write(true)
    .open(CString::new(temp.path.as_bytes()).unwrap())
    .with_lio(&lio)
    .send();
  let file = common::poll_recv(&mut lio, &mut file_rx).unwrap();

  let mut sync_rx = file.sync_data().with_lio(&lio).send();
  common::poll_recv(&mut lio, &mut sync_rx).unwrap();

  let mut len_rx = file.set_len(3).with_lio(&lio).send();
  common::poll_recv(&mut lio, &mut len_rx).unwrap();
  assert_eq!(std::fs::read(temp.path.to_str().unwrap()).unwrap(), b"abc");

  let target_time = FileTime::new(1_700_000_500, 0).unwrap();
  let mut times_rx = file
    .set_times(FileTimeUpdate::At(target_time), FileTimeUpdate::At(target_time))
    .with_lio(&lio)
    .send();
  common::poll_recv(&mut lio, &mut times_rx).unwrap();

  let mut stat_rx = file.metadata().with_lio(&lio).send();
  let stat = common::poll_recv(&mut lio, &mut stat_rx).unwrap();
  assert_eq!(stat.len(), 3);
  assert_eq!(stat.modified.map(|t| t.secs), Some(target_time.secs));
}
