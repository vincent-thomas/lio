use super::*;
use crate::api::resource::Resource;
use crate::backend::op::{FileMode, OpenFlags, ReadFlags, WriteFlags};

/// Which of `count` operations `gate` admits when every try it admits fails.
fn admitted_while_failing(gate: &mut TryGate, count: usize) -> Vec<usize> {
  (0..count)
    .filter(|_| {
      let admitted = gate.admit();
      if admitted {
        gate.record(false);
      }
      admitted
    })
    .collect()
}

#[test]
fn a_gate_admits_every_try_while_they_succeed() {
  let mut gate = TryGate::default();
  for _ in 0..1000 {
    assert!(gate.admit());
    gate.record(true);
  }
}

#[test]
fn failures_in_a_row_double_the_run_sent_to_the_ring() {
  let mut gate = TryGate::default();
  // Tried, then 1 skipped, then 2, 4, ... up to 64, where it stays.
  let expected: Vec<usize> =
    [0, 2, 5, 10, 19, 36, 69, 134, 199, 264].into_iter().collect();
  assert_eq!(admitted_while_failing(&mut gate, 300), expected);
}

#[test]
fn a_success_ends_the_backoff() {
  let mut gate = TryGate::default();
  admitted_while_failing(&mut gate, 300);
  // Skipped until the next try is admitted, which then succeeds.
  while !gate.admit() {}
  gate.record(true);
  assert!(gate.admit());
  // A failure after it backs off as if it were the first.
  gate.record(false);
  assert!(!gate.admit());
  assert!(gate.admit());
}

fn read(offset: Option<u64>) -> Op {
  Op::Read {
    fd: Resource::cwd(),
    iovecs: NonNull::dangling(),
    iov_count: 1,
    offset,
    flags: ReadFlags::empty(),
  }
}

fn open() -> Op {
  Op::OpenAt {
    dir_fd: Resource::cwd(),
    path: c"file".into(),
    flags: OpenFlags::READ,
    mode: FileMode::default(),
  }
}

fn write() -> Op {
  Op::Write {
    fd: Resource::cwd(),
    iovecs: NonNull::dangling(),
    iov_count: 1,
    offset: Some(0),
    flags: WriteFlags::empty(),
  }
}

/// Whether `tries` makes the try of `op`, which then has `result`.
fn made(tries: &mut Tries, op: &Op, result: Option<isize>) -> bool {
  let mut made = false;
  let returned = tries.make(op, || {
    made = true;
    result
  });
  assert_eq!(returned, if made { result } else { None });
  made
}

#[test]
fn a_try_that_is_made_returns_its_result() {
  let mut tries = Tries::default();
  assert!(made(&mut tries, &read(Some(0)), Some(7)));
  assert!(made(&mut tries, &open(), Some(3)));
}

#[test]
fn reads_opens_and_file_starts_back_off_apart() {
  let mut tries = Tries::default();
  let start = read(Some(0));
  let within = read(Some(4096));
  // A failed read at a file's start holds back the next one there, and
  // nothing else.
  assert!(made(&mut tries, &start, None));
  assert!(made(&mut tries, &within, Some(4096)));
  assert!(made(&mut tries, &open(), Some(3)));
  assert!(!made(&mut tries, &start, Some(0)));
  assert!(made(&mut tries, &start, Some(0)));

  // The same for a read within a file, and for an open.
  assert!(made(&mut tries, &within, None));
  assert!(!made(&mut tries, &within, Some(4096)));
  assert!(made(&mut tries, &start, Some(0)));
  assert!(made(&mut tries, &open(), None));
  assert!(!made(&mut tries, &open(), Some(3)));
  assert!(made(&mut tries, &within, Some(4096)));
  assert!(made(&mut tries, &open(), Some(3)));
}

#[test]
fn other_operations_are_always_tried() {
  let mut tries = Tries::default();
  for op in [write(), read(None)] {
    for _ in 0..10 {
      assert!(made(&mut tries, &op, None));
    }
  }
}
