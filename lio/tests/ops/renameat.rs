#![allow(
  clippy::duplicate_mod,
  clippy::unnecessary_mut_passed,
  clippy::expect_fun_call
)]

#[path = "../common.rs"]
mod common;

use lio::{
  Lio,
  api::{self, resource::Resource},
};
use std::ffi::CString;

fn open_file(
  lio: &mut Lio,
  path: CString,
  flags: lio::api::OpenFlags,
  mode: u32,
) -> Resource {
  let mut receiver =
    api::openat(&Resource::cwd(), path, flags, common::file_mode(mode))
      .with_lio(lio)
      .send();
  common::poll_recv(lio, &mut receiver).unwrap()
}

fn stat_path(
  lio: &mut Lio,
  path: CString,
) -> Result<lio::api::FileStat, std::io::Error> {
  let mut receiver =
    api::statat(&Resource::cwd(), path, true).with_lio(lio).send();
  common::poll_recv(lio, &mut receiver)
}

fn unlink_file(lio: &mut Lio, path: CString) {
  let mut receiver =
    api::unlinkat(&Resource::cwd(), path, api::UnlinkKind::File)
      .with_lio(lio)
      .send();
  common::poll_recv(lio, &mut receiver).unwrap();
}

#[test]
fn test_renameat_basic() {
  let mut lio = Lio::new(64).unwrap();
  let old_path = common::temp_cpath("renameat_old");
  let new_path = common::temp_cpath("renameat_new");

  let file = open_file(
    &mut lio,
    old_path.clone(),
    lio::api::OpenFlags::WRITE
      | lio::api::OpenFlags::CREATE
      | lio::api::OpenFlags::TRUNCATE,
    0o644,
  );
  drop(file);

  let mut receiver = api::renameat(
    &Resource::cwd(),
    old_path.clone(),
    &Resource::cwd(),
    new_path.clone(),
  )
  .with_lio(&mut lio)
  .send();
  common::poll_recv(&mut lio, &mut receiver).expect("renameat should succeed");

  let old_result = stat_path(&mut lio, old_path);
  assert_eq!(old_result.unwrap_err().kind(), std::io::ErrorKind::NotFound);

  let new_stat =
    stat_path(&mut lio, new_path.clone()).expect("new path should exist");
  assert!(new_stat.is_file());

  unlink_file(&mut lio, new_path);
}

#[test]
fn test_renameat_missing_source_fails() {
  let mut lio = Lio::new(64).unwrap();
  let old_path = common::temp_cpath("renameat_missing");
  let new_path = common::temp_cpath("renameat_target");

  let mut receiver =
    api::renameat(&Resource::cwd(), old_path, &Resource::cwd(), new_path)
      .with_lio(&mut lio)
      .send();
  let result = common::poll_recv(&mut lio, &mut receiver);
  assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
}
