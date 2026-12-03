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
  // Skipped until the next try is admitted, which then succeeds. No more
  // than the longest backoff is skipped.
  let skipped = (0..=TRY_BACKOFF_MAX).take_while(|_| !gate.admit()).count();
  assert!(skipped <= usize::from(TRY_BACKOFF_MAX), "never admitted");
  gate.record(true);
  assert!(gate.admit());
  // A failure after it backs off as if it were the first.
  gate.record(false);
  assert!(!gate.admit());
  assert!(gate.admit());
}

fn read(offset: Option<u64>) -> Op {
  read_on(&Resource::cwd(), offset)
}

fn read_on(fd: &Resource, offset: Option<u64>) -> Op {
  Op::Read {
    fd: OpFd::Os(fd.clone()),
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

fn write(offset: Option<u64>) -> Op {
  Op::Write {
    fd: OpFd::Os(Resource::cwd()),
    iovecs: NonNull::dangling(),
    iov_count: 1,
    offset,
    flags: WriteFlags::empty(),
  }
}

/// A file of its own, and the number of its descriptor.
fn file() -> (Resource, isize) {
  let fd =
    std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
  let number = fd.as_raw_fd() as isize;
  (Resource::from(fd), number)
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
fn reads_and_file_starts_back_off_apart() {
  let mut tries = Tries::default();
  let start = read(Some(0));
  let within = read(Some(4096));
  // A failed read at a file's start holds back the next one there, and
  // nothing else.
  assert!(made(&mut tries, &start, None));
  assert!(made(&mut tries, &within, Some(4096)));
  assert!(!made(&mut tries, &start, Some(0)));
  assert!(made(&mut tries, &start, Some(0)));

  // The same for a read within a file.
  assert!(made(&mut tries, &within, None));
  assert!(!made(&mut tries, &within, Some(4096)));
  assert!(made(&mut tries, &start, Some(0)));
  assert!(made(&mut tries, &within, Some(4096)));
}

#[test]
fn writes_back_off_apart_from_reads() {
  let mut tries = Tries::default();
  let write_pos = write(Some(0));
  let read_pos = read(Some(0));
  assert!(made(&mut tries, &write_pos, None));
  assert!(made(&mut tries, &read_pos, Some(4096)));
  assert!(!made(&mut tries, &write_pos, Some(4096)));
  assert!(made(&mut tries, &write_pos, Some(4096)));
  // A success resets backoff.
  assert!(made(&mut tries, &write_pos, Some(4096)));
}

#[test]
fn other_operations_are_always_tried() {
  let mut tries = Tries::default();
  for op in [write(None), read(None), open()] {
    for _ in 0..10 {
      assert!(made(&mut tries, &op, None));
    }
  }
}

#[test]
fn the_first_read_of_a_file_opened_through_the_ring_is_not_tried() {
  let mut tries = Tries::default();
  let (cold, cold_fd) = file();
  let (warm, _) = file();
  tries.opened(cold_fd, true);
  assert!(!made(&mut tries, &read_on(&cold, Some(0)), Some(0)));
  // That was no failure: the next read at a file's start is tried.
  assert!(made(&mut tries, &read_on(&warm, Some(0)), Some(0)));
  // Nor are the file's later reads held back.
  assert!(made(&mut tries, &read_on(&cold, Some(0)), Some(0)));

  // At any offset.
  tries.opened(cold_fd, true);
  assert!(!made(&mut tries, &read_on(&cold, Some(4096)), Some(0)));
  assert!(made(&mut tries, &read_on(&cold, Some(4096)), Some(0)));
}

#[test]
fn an_open_that_returns_the_number_again_clears_it() {
  let mut tries = Tries::default();
  let (file, fd) = file();
  // Opened by a try.
  tries.opened(fd, true);
  assert!(made(&mut tries, &open(), Some(fd)));
  assert!(made(&mut tries, &read_on(&file, Some(0)), Some(0)));
  // Opened by a call that may create the file.
  tries.opened(fd, true);
  tries.opened(fd, false);
  assert!(made(&mut tries, &read_on(&file, Some(0)), Some(0)));
}

#[test]
fn what_is_no_descriptor_marks_nothing() {
  let mut tries = Tries::default();
  // An open that failed, and the descriptor of the working directory.
  tries.opened(-(libc::ENOENT as isize), true);
  tries.opened(libc::AT_FDCWD as isize, true);
  assert!(made(&mut tries, &read(Some(0)), Some(0)));
  assert!(tries.cold.words.is_empty());
}

#[test]
fn numbers_past_the_first_word_are_kept() {
  let mut cold = ColdFiles::default();
  cold.set(1000, true);
  cold.set(63, true);
  assert!(!cold.take(64));
  assert!(cold.take(1000));
  assert!(!cold.take(1000));
  assert!(cold.take(63));
  // Clearing a number past the end allocates nothing.
  let mut cold = ColdFiles::default();
  cold.set(1000, false);
  assert!(cold.words.is_empty());
  assert!(!cold.take(1000));
}

#[test]
fn direct_close_user_data_does_not_collide_with_op_keys() {
  for slot in [0u32, 1, 256, 32_767, u32::MAX] {
    let encoded = direct_close_user_data(slot);
    assert_ne!(encoded, CANCEL_USER_DATA);
    assert_eq!(decode_direct_close_user_data(encoded), Some(slot));
  }
  assert_eq!(decode_direct_close_user_data(CANCEL_USER_DATA), None);

  for generation in [0u32, 1, 0xFFFF_FFFD, 0xFFFF_FFFE, 0xFFFF_FFFF] {
    for op_slot in [0u32, 1, 256, 16_384, 32_767] {
      let key =
        OpKey::from_u64((u64::from(generation) << 32) | u64::from(op_slot));
      assert_op_user_data(key);
    }
  }
}

#[test]
fn reap_in_disambiguates_high_generation_op_keys_from_direct_closes() {
  let op_key = OpKey::from_u64((0xFFFF_FFFEu64 << 32) | 300);
  let mut pending = PerOp::new(512);
  pending.insert(
    op_key,
    InFlightOp { keep: PendingKeep::None, lowered: LoweredState::Plain },
  );
  let mut tries = Tries::default();
  let mut fixed = FixedFiles {
    enabled: true,
    alloc_range_enabled: true,
    alloc_count: 256,
    total: 512,
    ..FixedFiles::default()
  };

  let mut provided = ProvidedBufs::default();

  IoUring::reap_in(
    &mut pending,
    &mut tries,
    &mut fixed,
    &mut provided,
    ReapEvent {
      user_data: op_key.as_u64(),
      result: 0,
      has_more: false,
      buf_id: None,
    },
    None,
  );
  assert!(pending.is_empty());
  assert!(fixed.free_slots.is_empty());

  IoUring::reap_in(
    &mut pending,
    &mut tries,
    &mut fixed,
    &mut provided,
    ReapEvent {
      user_data: direct_close_user_data(300),
      result: 0,
      has_more: false,
      buf_id: None,
    },
    None,
  );
  assert_eq!(fixed.free_slots, vec![300]);
}

#[test]
fn direct_open_async_gate_backs_off_when_opens_remain_pending_and_resets() {
  let mut tries = Tries::default();
  let open_op = open();

  assert_eq!(tries.open_async_flag(&open_op, true), (true, false));
  assert_eq!(tries.open_async_flag(&read(Some(0)), false), (false, false));

  assert_eq!(tries.open_async_flag(&open_op, false), (false, true));
  tries.start_sync_direct_open();
  tries.finish_sync_direct_open();
  tries.record_direct_open_batch();
  assert_eq!(tries.open_async_flag(&open_op, false), (false, true));

  tries.start_sync_direct_open();
  tries.record_direct_open_batch();
  assert_eq!(tries.open_async_flag(&open_op, false), (true, false));
  tries.finish_sync_direct_open();
  assert_eq!(tries.open_async_flag(&open_op, false), (true, false));

  assert_eq!(tries.open_async_flag(&open_op, false), (false, true));
  tries.start_sync_direct_open();
  assert_eq!(tries.open_async_flag(&open_op, false), (true, false));
  tries.finish_sync_direct_open();
  tries.record_direct_open_batch();
  assert_eq!(tries.open_async_flag(&open_op, false), (false, true));
  assert_eq!(tries.open_async_flag(&open_op, false), (false, true));
}

#[test]
fn config_defaults_are_non_blocking_and_throughput_opts_in() {
  let default = IoUringConfig::new();
  assert!(!default.deferred_completions);
  assert!(!default.inline_blocking_ops);
  assert!(default.speculative_nowait);
  assert_eq!(default.fixed_files_cap, None);

  let throughput = IoUringConfig::throughput();
  assert!(throughput.deferred_completions);
  assert!(throughput.inline_blocking_ops);
  assert!(throughput.speculative_nowait);
}

#[test]
fn attempt_handles_socket_bind_listen_inline_when_configured() {
  use crate::backend::Tracked;
  use crate::backend::op::{
    SockDomain, SockProto, SockType, SocketAddrBuf, socket_addr_into_buf,
  };
  use std::net::SocketAddr;
  use std::os::fd::{FromRawFd, OwnedFd};

  let mut default_backend = Tracked::new(IoUring::new());
  default_backend.init(8).unwrap();
  assert_eq!(
    default_backend.attempt(&Op::Socket {
      domain: SockDomain::IPV4,
      ty: SockType::STREAM,
      proto: SockProto::TCP,
    }),
    None
  );

  let mut backend = Tracked::new(IoUring::with_config(
    IoUringConfig::new().inline_blocking_ops(true),
  ));
  backend.init(8).unwrap();

  let fd = backend
    .attempt(&Op::Socket {
      domain: SockDomain::IPV4,
      ty: SockType::STREAM,
      proto: SockProto::TCP,
    })
    .unwrap();
  assert!(fd >= 0);
  // SAFETY: `fd` is a fresh socket returned by `attempt`.
  let sock = Resource::from(unsafe { OwnedFd::from_raw_fd(fd as i32) });

  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
  let bind_op =
    Op::Bind { fd: OpFd::Os(sock.clone()), addr: socket_addr_into_buf(addr) };
  assert_eq!(backend.attempt(&bind_op), Some(0));

  let listen_op = Op::Listen { fd: OpFd::Os(sock.clone()), backlog: 16 };
  assert_eq!(backend.attempt(&listen_op), Some(0));

  let bad_bind =
    Op::Bind { fd: OpFd::Os(sock), addr: SocketAddrBuf::unspecified() };
  assert_eq!(backend.attempt(&bad_bind), None);
}
