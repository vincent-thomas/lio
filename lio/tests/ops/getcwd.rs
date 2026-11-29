#![allow(
  clippy::duplicate_mod,
  clippy::unnecessary_mut_passed,
  clippy::expect_fun_call
)]

#[path = "../common.rs"]
mod common;

use lio::{Lio, api};

#[test]
fn test_getcwd_basic() {
  let cwd = std::env::current_dir().unwrap();
  let expected = cwd.to_str().unwrap().as_bytes();
  let mut lio = Lio::new(64).unwrap();

  let mut receiver = api::getcwd(vec![0; 512]).with_lio(&mut lio).send();
  let (result, buf) = common::poll_recv(&mut lio, &mut receiver);
  let bytes = result.unwrap();
  assert_eq!(&buf[..bytes], expected);
}

#[test]
fn test_getcwd_small_buffer_fails() {
  let mut lio = Lio::new(64).unwrap();

  let mut receiver = api::getcwd(vec![0; 1]).with_lio(&mut lio).send();
  let (result, _buf) = common::poll_recv(&mut lio, &mut receiver);
  assert_eq!(
    result.unwrap_err().raw_os_error(),
    Some(common::BUFFER_TOO_SMALL)
  );
}
