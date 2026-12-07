use super::common;

use lio::{Lio, LioOsExt, api, mpsc_sender};
use std::sync::mpsc;

use common::poll_until_recv;

/// A shell command that exits successfully, as `(program, argv)`.
fn exit_zero_command() -> (&'static str, Vec<&'static str>) {
  #[cfg(unix)]
  return ("/bin/sh", vec!["sh", "-c", "exit 0"]);
  #[cfg(windows)]
  return (r"C:\Windows\System32\cmd.exe", vec!["cmd", "/C", "exit 0"]);
}

#[test]
fn test_spawn_basic() {
  let mut lio = Lio::new(64).unwrap();
  let (path, argv) = exit_zero_command();

  let (sender, receiver) = mpsc::channel();
  api::spawn(path, argv, None)
    .with_lio(&mut lio)
    .send_with(mpsc_sender(sender));

  let result = poll_until_recv(&mut lio, &receiver);
  let pid = result.unwrap();
  assert!(pid.as_raw() > 0);

  // Reap the child so it does not linger as a zombie.
  #[cfg(unix)]
  // SAFETY: `pid` is our child and is waited on exactly once.
  unsafe {
    libc::waitpid(pid.as_raw() as libc::pid_t, std::ptr::null_mut(), 0);
  }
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
