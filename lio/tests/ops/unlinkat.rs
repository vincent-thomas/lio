use super::common;

use lio::{
  DirHandle, ErrorKind, Handle, IoStdExt, Lio, LioOsExt, api, api::CPath,
};

fn open_file(
  lio: &mut Lio,
  path: CPath,
  flags: lio::api::OpenFlags,
  mode: u32,
) -> Handle {
  let receiver =
    api::openat(&DirHandle::cwd(), path, flags, common::file_mode(mode))
      .with_lio(lio)
      .send_local();
  common::poll_local(lio, &receiver).unwrap()
}

fn mkdir(lio: &mut Lio, path: CPath) {
  let mut receiver =
    api::mkdirat(&DirHandle::cwd(), path, common::file_mode(0o755))
      .with_lio(lio)
      .send();
  common::poll_recv(lio, &mut receiver).unwrap();
}

fn stat_path(lio: &mut Lio, path: CPath) -> lio::Result<lio::api::FileStat> {
  let mut receiver =
    api::statat(&DirHandle::cwd(), path, true).with_lio(lio).send();
  common::poll_recv(lio, &mut receiver)
}

#[test]
fn test_unlinkat_file() {
  let mut lio = Lio::new(64).unwrap();
  let path = common::temp_cpath("unlinkat_file");

  let file = open_file(
    &mut lio,
    path.clone(),
    lio::api::OpenFlags::WRITE
      | lio::api::OpenFlags::CREATE
      | lio::api::OpenFlags::TRUNCATE,
    0o644,
  );
  drop(file);

  let mut receiver =
    api::unlinkat(&DirHandle::cwd(), path.clone(), api::UnlinkKind::File)
      .with_lio(&mut lio)
      .send();
  common::poll_recv(&mut lio, &mut receiver).expect("unlinkat should succeed");

  let result = stat_path(&mut lio, path);
  assert_eq!(result.unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn test_unlinkat_directory() {
  let mut lio = Lio::new(64).unwrap();
  let path = common::temp_cpath("unlinkat_dir");

  mkdir(&mut lio, path.clone());

  let mut receiver =
    api::unlinkat(&DirHandle::cwd(), path.clone(), api::UnlinkKind::Directory)
      .with_lio(&mut lio)
      .send();
  common::poll_recv(&mut lio, &mut receiver)
    .expect("unlinkat AT_REMOVEDIR should succeed");

  let result = stat_path(&mut lio, path);
  assert_eq!(result.unwrap_err().kind(), ErrorKind::NotFound);
}
