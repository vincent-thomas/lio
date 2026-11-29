#![allow(
  clippy::duplicate_mod,
  clippy::unnecessary_mut_passed,
  clippy::expect_fun_call
)]

#[path = "../common.rs"]
mod common;

use common::raw_id;
use lio::{
  Lio,
  api::{self, resource::Resource},
};
use std::ffi::CString;

fn open_file(
  lio: &mut Lio,
  dir: &impl lio::api::resource::AsResource,
  path: CString,
  flags: lio::api::OpenFlags,
  mode: u32,
) -> Result<Resource, std::io::Error> {
  let mut receiver =
    api::openat(dir, path, flags, common::file_mode(mode)).with_lio(lio).send();
  common::poll_recv(lio, &mut receiver)
}

fn mkdir(lio: &mut Lio, path: CString) {
  let mut receiver =
    api::mkdirat(&Resource::cwd(), path, common::file_mode(0o755))
      .with_lio(lio)
      .send();
  common::poll_recv(lio, &mut receiver).unwrap();
}

fn unlink_file(lio: &mut Lio, path: CString) {
  let mut receiver =
    api::unlinkat(&Resource::cwd(), path, api::UnlinkKind::File)
      .with_lio(lio)
      .send();
  common::poll_recv(lio, &mut receiver).unwrap();
}

fn write_all_at(lio: &mut Lio, fd: &Resource, bytes: &[u8], offset: u64) {
  let mut written_total = 0usize;
  while written_total < bytes.len() {
    let chunk = bytes[written_total..].to_vec();
    let mut receiver =
      api::write_at(fd, chunk.clone(), offset + written_total as u64)
        .with_lio(lio)
        .send();
    let (result, returned_buf) = common::poll_recv(lio, &mut receiver);
    let bytes_written = result.unwrap();
    assert!(bytes_written > 0);
    assert!(bytes_written <= returned_buf.len());
    written_total += bytes_written;
  }
}

fn read_exact_at(
  lio: &mut Lio,
  fd: &Resource,
  len: usize,
  offset: u64,
) -> Vec<u8> {
  let mut out = Vec::with_capacity(len);
  while out.len() < len {
    let mut receiver =
      api::read_at(fd, vec![0u8; len - out.len()], offset + out.len() as u64)
        .with_lio(lio)
        .send();
    let (result, buf) = common::poll_recv(lio, &mut receiver);
    let bytes_read = result.unwrap();
    assert!(bytes_read > 0, "read_at returned EOF before expected bytes");
    out.extend_from_slice(&buf[..bytes_read]);
  }
  out
}

#[test]
fn test_openat_with_directory_fd() {
  let mut lio = Lio::new(64).unwrap();

  let dir_path = common::temp_cpath("openat_dirfd");
  mkdir(&mut lio, dir_path.clone());

  let dir_res = open_file(
    &mut lio,
    &Resource::cwd(),
    dir_path.clone(),
    lio::api::OpenFlags::READ | lio::api::OpenFlags::DIRECTORY,
    0,
  )
  .expect("Failed to open directory");

  let file_path = CString::new("child.txt").unwrap();
  let fd = open_file(
    &mut lio,
    &dir_res,
    file_path,
    lio::api::OpenFlags::READ
      | lio::api::OpenFlags::WRITE
      | lio::api::OpenFlags::CREATE
      | lio::api::OpenFlags::TRUNCATE,
    0o666,
  )
  .expect("Failed to open file with directory fd");

  let _ = raw_id(&fd);

  let child_path =
    CString::new(format!("{}/child.txt", dir_path.to_string_lossy())).unwrap();
  unlink_file(&mut lio, child_path);
  drop((fd, dir_res));
  std::fs::remove_dir(dir_path.to_str().unwrap()).unwrap();
}

#[test]
fn test_openat_concurrent() {
  let mut lio = Lio::new(64).unwrap();
  let mut fds = Vec::new();

  for i in 0..10 {
    let path = common::temp_cpath(&format!("openat_concurrent_{i}"));
    let fd = open_file(
      &mut lio,
      &Resource::cwd(),
      path.clone(),
      lio::api::OpenFlags::READ
        | lio::api::OpenFlags::WRITE
        | lio::api::OpenFlags::CREATE
        | lio::api::OpenFlags::TRUNCATE,
      0o666,
    )
    .expect("Failed to open file");
    let _ = raw_id(&fd);
    fds.push(fd);
    unlink_file(&mut lio, path);
  }

  let raw_fds: Vec<_> = fds.iter().map(raw_id).collect();
  for i in 0..raw_fds.len() {
    for j in i + 1..raw_fds.len() {
      assert_ne!(raw_fds[i], raw_fds[j]);
    }
  }
}

#[test]
fn test_openat_append_mode() {
  let mut lio = Lio::new(64).unwrap();
  let path = common::temp_cpath("openat_append");

  let writer = open_file(
    &mut lio,
    &Resource::cwd(),
    path.clone(),
    lio::api::OpenFlags::READ
      | lio::api::OpenFlags::WRITE
      | lio::api::OpenFlags::CREATE
      | lio::api::OpenFlags::TRUNCATE,
    0o644,
  )
  .unwrap();
  write_all_at(&mut lio, &writer, b"Hello", 0);

  let append_fd = open_file(
    &mut lio,
    &Resource::cwd(),
    path.clone(),
    lio::api::OpenFlags::WRITE | lio::api::OpenFlags::APPEND,
    0,
  )
  .expect("Failed to open append mode file");
  // A write at an offset need not honor APPEND (pwrite on macOS does not),
  // so this one has none.
  let mut receiver =
    api::write(&append_fd, b"World".to_vec()).with_lio(&mut lio).send();
  let (result, _) = common::poll_recv(&mut lio, &mut receiver);
  assert_eq!(result.unwrap(), 5);

  let reader = open_file(
    &mut lio,
    &Resource::cwd(),
    path.clone(),
    lio::api::OpenFlags::READ,
    0,
  )
  .unwrap();
  let read_back = read_exact_at(&mut lio, &reader, 10, 0);
  assert_eq!(read_back, b"HelloWorld");

  unlink_file(&mut lio, path);
}

#[test]
fn test_openat_excl_flag() {
  let mut lio = Lio::new(64).unwrap();
  let path = common::temp_cpath("openat_excl");

  let fd = open_file(
    &mut lio,
    &Resource::cwd(),
    path.clone(),
    lio::api::OpenFlags::READ | lio::api::OpenFlags::WRITE | lio::api::OpenFlags::CREATE | lio::api::OpenFlags::EXCLUSIVE,
    0o666,
  )
  .expect("First lio::api::OpenFlags::READ | lio::api::OpenFlags::EXCLUSIVE create should succeed");
  drop(fd);

  let result = open_file(
    &mut lio,
    &Resource::cwd(),
    path.clone(),
    lio::api::OpenFlags::READ
      | lio::api::OpenFlags::WRITE
      | lio::api::OpenFlags::CREATE
      | lio::api::OpenFlags::EXCLUSIVE,
    0o666,
  );
  assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);

  unlink_file(&mut lio, path);
}

#[test]
fn test_openat_directory() {
  let mut lio = Lio::new(64).unwrap();
  let path = common::path_to_cstring(&std::env::temp_dir());

  let fd = open_file(
    &mut lio,
    &Resource::cwd(),
    path,
    lio::api::OpenFlags::READ | lio::api::OpenFlags::DIRECTORY,
    0,
  )
  .expect("Failed to open directory");
  let _ = raw_id(&fd);
}

#[test]
fn test_openat_directory_flag_on_file() {
  let mut lio = Lio::new(64).unwrap();
  let path = common::temp_cpath("openat_dir_flag");
  let _fd = open_file(
    &mut lio,
    &Resource::cwd(),
    path.clone(),
    lio::api::OpenFlags::READ
      | lio::api::OpenFlags::WRITE
      | lio::api::OpenFlags::CREATE
      | lio::api::OpenFlags::TRUNCATE,
    0o644,
  )
  .unwrap();

  let result = open_file(
    &mut lio,
    &Resource::cwd(),
    path.clone(),
    lio::api::OpenFlags::READ | lio::api::OpenFlags::DIRECTORY,
    0,
  );
  assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotADirectory);

  unlink_file(&mut lio, path);
}
