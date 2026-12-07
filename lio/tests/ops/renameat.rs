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

fn stat_path(lio: &mut Lio, path: CPath) -> lio::Result<lio::api::FileStat> {
  let mut receiver =
    api::statat(&DirHandle::cwd(), path, true).with_lio(lio).send();
  common::poll_recv(lio, &mut receiver)
}

fn unlink_file(lio: &mut Lio, path: CPath) {
  let mut receiver =
    api::unlinkat(&DirHandle::cwd(), path, api::UnlinkKind::File)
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
    &DirHandle::cwd(),
    old_path.clone(),
    &DirHandle::cwd(),
    new_path.clone(),
  )
  .with_lio(&mut lio)
  .send();
  common::poll_recv(&mut lio, &mut receiver).expect("renameat should succeed");

  let old_result = stat_path(&mut lio, old_path);
  assert_eq!(old_result.unwrap_err().kind(), ErrorKind::NotFound);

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
    api::renameat(&DirHandle::cwd(), old_path, &DirHandle::cwd(), new_path)
      .with_lio(&mut lio)
      .send();
  let result = common::poll_recv(&mut lio, &mut receiver);
  assert_eq!(result.unwrap_err().kind(), ErrorKind::NotFound);
}
