use super::common;

use lio::{Lio, LioOsExt, api, mpsc_sender};
use std::sync::mpsc;

use common::poll_until_recv;

#[test]
fn test_spawn_basic() {
  let mut lio = Lio::new(64).unwrap();
  let exe = common::path_to_cstring(&std::env::current_exe().unwrap());
  let argv = vec![
    exe.clone(),
    common::path_to_cstring(std::path::Path::new("--list")),
    common::path_to_cstring(std::path::Path::new("--format")),
    common::path_to_cstring(std::path::Path::new("terse")),
    common::path_to_cstring(std::path::Path::new("__lio_spawn_noop__")),
  ];

  let (sender, receiver) = mpsc::channel();
  api::spawn(exe, argv, None).with_lio(&lio).send_with(mpsc_sender(sender));

  let result = poll_until_recv(&mut lio, &receiver);
  let pid = result.unwrap();
  assert!(pid.as_raw() > 0);
}

#[test]
fn test_spawn_missing_path_fails() {
  let mut lio = Lio::new(64).unwrap();
  let path = "/definitely/missing/spawn-binary";
  let argv = vec!["spawn-binary"];

  let (sender, receiver) = mpsc::channel();
  api::spawn(path, argv, None)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender));

  let result = poll_until_recv(&mut lio, &receiver);
  assert!(result.is_err(), "spawn should fail for a missing executable");
}
