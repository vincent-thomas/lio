#![cfg(feature = "backend_impls")]
#![allow(clippy::unnecessary_mut_passed, clippy::expect_fun_call)]

mod ops {
  mod accept;
  mod bind;
  #[path = "../common.rs"]
  mod common;
  mod connect;
  mod getcwd;
  mod interval;
  mod linkat;
  mod listen;
  mod mkdirat;
  mod openat;
  mod readdir;
  mod readlinkat;
  mod recv;
  mod recvfrom;
  mod renameat;
  mod rw;
  mod send;
  mod sendto;
  mod shutdown;
  mod sleep;
  mod socket;
  mod spawn;
  mod unlinkat;
}
