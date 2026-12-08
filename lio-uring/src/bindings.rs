#![allow(clippy::pub_underscore_fields, clippy::undocumented_unsafe_blocks)]
#![allow(
  dead_code,
  non_upper_case_globals,
  non_snake_case,
  non_camel_case_types
)]

use core::ffi::{c_int, c_uint, c_void};
use core::mem::size_of;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

use libc::iovec;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct __kernel_timespec {
  pub tv_sec: i64,
  pub tv_nsec: i64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct statx_timestamp {
  pub tv_sec: i64,
  pub tv_nsec: u32,
  pub __reserved: i32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct statx {
  pub stx_mask: u32,
  pub stx_blksize: u32,
  pub stx_attributes: u64,
  pub stx_nlink: u32,
  pub stx_uid: u32,
  pub stx_gid: u32,
  pub stx_mode: u16,
  pub __spare0: [u16; 1],
  pub stx_ino: u64,
  pub stx_size: u64,
  pub stx_blocks: u64,
  pub stx_attributes_mask: u64,
  pub stx_atime: statx_timestamp,
  pub stx_btime: statx_timestamp,
  pub stx_ctime: statx_timestamp,
  pub stx_mtime: statx_timestamp,
  pub stx_rdev_major: u32,
  pub stx_rdev_minor: u32,
  pub stx_dev_major: u32,
  pub stx_dev_minor: u32,
  pub stx_mnt_id: u64,
  pub stx_dio_mem_align: u32,
  pub stx_dio_offset_align: u32,
  pub stx_subvol: u64,
  pub stx_atomic_write_unit_min: u32,
  pub stx_atomic_write_unit_max: u32,
  pub stx_atomic_write_segments_max: u32,
  pub stx_dio_read_offset_align: u32,
  pub stx_atomic_write_unit_max_opt: u32,
  pub __spare2: [u32; 1],
  pub __spare3: [u64; 8],
}

const _: () = assert!(size_of::<statx>() == 256);

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct open_how {
  pub flags: u64,
  pub mode: u64,
  pub resolve: u64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct futex_waitv {
  pub val: u64,
  pub uaddr: u64,
  pub flags: u32,
  pub __reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct io_uring_sqe_anon1_cmd {
  pub cmd_op: u32,
  pub __pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union io_uring_sqe_anon1 {
  pub off: u64,
  pub addr2: u64,
  pub __bindgen_anon_1: io_uring_sqe_anon1_cmd,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct io_uring_sqe_anon2_sockopt {
  pub level: u32,
  pub optname: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union io_uring_sqe_anon2 {
  pub addr: u64,
  pub splice_off_in: u64,
  pub __bindgen_anon_1: io_uring_sqe_anon2_sockopt,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union io_uring_sqe_anon3 {
  pub rw_flags: c_int,
  pub fsync_flags: u32,
  pub poll_events: u16,
  pub poll32_events: u32,
  pub sync_range_flags: u32,
  pub msg_flags: u32,
  pub timeout_flags: u32,
  pub accept_flags: u32,
  pub cancel_flags: u32,
  pub open_flags: u32,
  pub statx_flags: u32,
  pub fadvise_advice: u32,
  pub splice_flags: u32,
  pub rename_flags: u32,
  pub unlink_flags: u32,
  pub hardlink_flags: u32,
  pub xattr_flags: u32,
  pub msg_ring_flags: u32,
  pub uring_cmd_flags: u32,
  pub waitid_flags: u32,
  pub futex_flags: u32,
  pub install_fd_flags: u32,
  pub nop_flags: u32,
  pub pipe_flags: u32,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub union io_uring_sqe_anon4 {
  pub buf_index: u16,
  pub buf_group: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct io_uring_sqe_anon5_addr {
  pub addr_len: u16,
  pub __pad3: [u16; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union io_uring_sqe_anon5 {
  pub splice_fd_in: i32,
  pub file_index: u32,
  pub zcrx_ifq_idx: u32,
  pub optlen: u32,
  pub __bindgen_anon_1: io_uring_sqe_anon5_addr,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct io_uring_sqe_anon6_addr3 {
  pub addr3: u64,
  pub __pad2: [u64; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union io_uring_sqe_anon6 {
  pub __bindgen_anon_1: io_uring_sqe_anon6_addr3,
  pub optval: u64,
  pub cmd: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct io_uring_sqe {
  pub opcode: u8,
  pub flags: u8,
  pub ioprio: u16,
  pub fd: i32,
  pub __bindgen_anon_1: io_uring_sqe_anon1,
  pub __bindgen_anon_2: io_uring_sqe_anon2,
  pub len: u32,
  pub __bindgen_anon_3: io_uring_sqe_anon3,
  pub user_data: u64,
  pub __bindgen_anon_4: io_uring_sqe_anon4,
  pub personality: u16,
  pub __bindgen_anon_5: io_uring_sqe_anon5,
  pub __bindgen_anon_6: io_uring_sqe_anon6,
}

const _: () = assert!(size_of::<io_uring_sqe>() == 64);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct io_uring_cqe {
  pub user_data: u64,
  pub res: i32,
  pub flags: u32,
}

const _: () = assert!(size_of::<io_uring_cqe>() == 16);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct io_sqring_offsets {
  pub head: u32,
  pub tail: u32,
  pub ring_mask: u32,
  pub ring_entries: u32,
  pub flags: u32,
  pub dropped: u32,
  pub array: u32,
  pub resv1: u32,
  pub user_addr: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct io_cqring_offsets {
  pub head: u32,
  pub tail: u32,
  pub ring_mask: u32,
  pub ring_entries: u32,
  pub overflow: u32,
  pub cqes: u32,
  pub flags: u32,
  pub resv1: u32,
  pub user_addr: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct io_uring_params {
  pub sq_entries: u32,
  pub cq_entries: u32,
  pub flags: u32,
  pub sq_thread_cpu: u32,
  pub sq_thread_idle: u32,
  pub features: u32,
  pub wq_fd: u32,
  pub resv: [u32; 3],
  pub sq_off: io_sqring_offsets,
  pub cq_off: io_cqring_offsets,
}

const _: () = assert!(size_of::<io_uring_params>() == 120);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct io_uring_probe_op {
  pub op: u8,
  pub resv: u8,
  pub flags: u16,
  pub resv2: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct io_uring_probe {
  pub last_op: u8,
  pub ops_len: u8,
  pub resv: u16,
  pub resv2: [u32; 3],
  pub ops: [io_uring_probe_op; 0],
}

#[repr(C)]
pub struct io_uring_sq {
  pub khead: *mut c_uint,
  pub ktail: *mut c_uint,
  pub kring_mask: *mut c_uint,
  pub kring_entries: *mut c_uint,
  pub kflags: *mut c_uint,
  pub kdropped: *mut c_uint,
  pub array: *mut c_uint,
  pub sqes: *mut io_uring_sqe,
  pub sqe_head: c_uint,
  pub sqe_tail: c_uint,
  pub ring_sz: usize,
  pub ring_ptr: *mut c_void,
  pub ring_mask: c_uint,
  pub ring_entries: c_uint,
  pub pad: [c_uint; 2],
}

#[repr(C)]
pub struct io_uring_cq {
  pub khead: *mut c_uint,
  pub ktail: *mut c_uint,
  pub kring_mask: *mut c_uint,
  pub kring_entries: *mut c_uint,
  pub kflags: *mut c_uint,
  pub koverflow: *mut c_uint,
  pub cqes: *mut io_uring_cqe,
  pub ring_sz: usize,
  pub ring_ptr: *mut c_void,
  pub ring_mask: c_uint,
  pub ring_entries: c_uint,
  pub pad: [c_uint; 2],
}

#[repr(C)]
pub struct io_uring {
  pub sq: io_uring_sq,
  pub cq: io_uring_cq,
  pub flags: c_uint,
  pub ring_fd: c_int,
  pub features: c_uint,
  pub enter_ring_fd: c_int,
  pub int_flags: u8,
  pub pad: [u8; 3],
  pub pad2: c_uint,
}

pub const IORING_FILE_INDEX_ALLOC: u32 = !0u32;

pub const io_uring_sqe_flags_bit_IOSQE_FIXED_FILE_BIT: u32 = 0;
pub const io_uring_sqe_flags_bit_IOSQE_IO_DRAIN_BIT: u32 = 1;
pub const io_uring_sqe_flags_bit_IOSQE_IO_LINK_BIT: u32 = 2;
pub const io_uring_sqe_flags_bit_IOSQE_IO_HARDLINK_BIT: u32 = 3;
pub const io_uring_sqe_flags_bit_IOSQE_ASYNC_BIT: u32 = 4;
pub const io_uring_sqe_flags_bit_IOSQE_BUFFER_SELECT_BIT: u32 = 5;
pub const io_uring_sqe_flags_bit_IOSQE_CQE_SKIP_SUCCESS_BIT: u32 = 6;

pub const IORING_SETUP_IOPOLL: u32 = 1 << 0;
pub const IORING_SETUP_SQPOLL: u32 = 1 << 1;
pub const IORING_SETUP_SUBMIT_ALL: u32 = 1 << 7;
pub const IORING_SETUP_COOP_TASKRUN: u32 = 1 << 8;
pub const IORING_SETUP_TASKRUN_FLAG: u32 = 1 << 9;
pub const IORING_SETUP_SQE128: u32 = 1 << 10;
pub const IORING_SETUP_CQE32: u32 = 1 << 11;
pub const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
pub const IORING_SETUP_DEFER_TASKRUN: u32 = 1 << 13;

pub const io_uring_op_IORING_OP_NOP: u32 = 0;
pub const io_uring_op_IORING_OP_READV: u32 = 1;
pub const io_uring_op_IORING_OP_WRITEV: u32 = 2;
pub const io_uring_op_IORING_OP_FSYNC: u32 = 3;
pub const io_uring_op_IORING_OP_READ_FIXED: u32 = 4;
pub const io_uring_op_IORING_OP_WRITE_FIXED: u32 = 5;
pub const io_uring_op_IORING_OP_POLL_ADD: u32 = 6;
pub const io_uring_op_IORING_OP_POLL_REMOVE: u32 = 7;
pub const io_uring_op_IORING_OP_SYNC_FILE_RANGE: u32 = 8;
pub const io_uring_op_IORING_OP_SENDMSG: u32 = 9;
pub const io_uring_op_IORING_OP_RECVMSG: u32 = 10;
pub const io_uring_op_IORING_OP_TIMEOUT: u32 = 11;
pub const io_uring_op_IORING_OP_TIMEOUT_REMOVE: u32 = 12;
pub const io_uring_op_IORING_OP_ACCEPT: u32 = 13;
pub const io_uring_op_IORING_OP_ASYNC_CANCEL: u32 = 14;
pub const io_uring_op_IORING_OP_LINK_TIMEOUT: u32 = 15;
pub const io_uring_op_IORING_OP_CONNECT: u32 = 16;
pub const io_uring_op_IORING_OP_FALLOCATE: u32 = 17;
pub const io_uring_op_IORING_OP_OPENAT: u32 = 18;
pub const io_uring_op_IORING_OP_CLOSE: u32 = 19;
pub const io_uring_op_IORING_OP_FILES_UPDATE: u32 = 20;
pub const io_uring_op_IORING_OP_STATX: u32 = 21;
pub const io_uring_op_IORING_OP_READ: u32 = 22;
pub const io_uring_op_IORING_OP_WRITE: u32 = 23;
pub const io_uring_op_IORING_OP_FADVISE: u32 = 24;
pub const io_uring_op_IORING_OP_MADVISE: u32 = 25;
pub const io_uring_op_IORING_OP_SEND: u32 = 26;
pub const io_uring_op_IORING_OP_RECV: u32 = 27;
pub const io_uring_op_IORING_OP_OPENAT2: u32 = 28;
pub const io_uring_op_IORING_OP_EPOLL_CTL: u32 = 29;
pub const io_uring_op_IORING_OP_SPLICE: u32 = 30;
pub const io_uring_op_IORING_OP_PROVIDE_BUFFERS: u32 = 31;
pub const io_uring_op_IORING_OP_REMOVE_BUFFERS: u32 = 32;
pub const io_uring_op_IORING_OP_TEE: u32 = 33;
pub const io_uring_op_IORING_OP_SHUTDOWN: u32 = 34;
pub const io_uring_op_IORING_OP_RENAMEAT: u32 = 35;
pub const io_uring_op_IORING_OP_UNLINKAT: u32 = 36;
pub const io_uring_op_IORING_OP_MKDIRAT: u32 = 37;
pub const io_uring_op_IORING_OP_SYMLINKAT: u32 = 38;
pub const io_uring_op_IORING_OP_LINKAT: u32 = 39;
pub const io_uring_op_IORING_OP_MSG_RING: u32 = 40;
pub const io_uring_op_IORING_OP_FSETXATTR: u32 = 41;
pub const io_uring_op_IORING_OP_SETXATTR: u32 = 42;
pub const io_uring_op_IORING_OP_FGETXATTR: u32 = 43;
pub const io_uring_op_IORING_OP_GETXATTR: u32 = 44;
pub const io_uring_op_IORING_OP_SOCKET: u32 = 45;
pub const io_uring_op_IORING_OP_URING_CMD: u32 = 46;
pub const io_uring_op_IORING_OP_SEND_ZC: u32 = 47;
pub const io_uring_op_IORING_OP_SENDMSG_ZC: u32 = 48;
pub const io_uring_op_IORING_OP_READ_MULTISHOT: u32 = 49;
pub const io_uring_op_IORING_OP_WAITID: u32 = 50;
pub const io_uring_op_IORING_OP_FUTEX_WAIT: u32 = 51;
pub const io_uring_op_IORING_OP_FUTEX_WAKE: u32 = 52;
pub const io_uring_op_IORING_OP_FUTEX_WAITV: u32 = 53;
pub const io_uring_op_IORING_OP_FIXED_FD_INSTALL: u32 = 54;
pub const io_uring_op_IORING_OP_FTRUNCATE: u32 = 55;
pub const io_uring_op_IORING_OP_BIND: u32 = 56;
pub const io_uring_op_IORING_OP_LISTEN: u32 = 57;
pub const io_uring_op_IORING_OP_RECV_ZC: u32 = 58;
pub const io_uring_op_IORING_OP_EPOLL_WAIT: u32 = 59;
pub const io_uring_op_IORING_OP_READV_FIXED: u32 = 60;
pub const io_uring_op_IORING_OP_WRITEV_FIXED: u32 = 61;
pub const io_uring_op_IORING_OP_PIPE: u32 = 62;

pub const IORING_URING_CMD_FIXED: u32 = 1 << 0;
pub const IORING_FSYNC_DATASYNC: u32 = 1 << 0;

pub const IORING_TIMEOUT_ABS: u32 = 1 << 0;
pub const IORING_TIMEOUT_UPDATE: u32 = 1 << 1;
pub const IORING_TIMEOUT_BOOTTIME: u32 = 1 << 2;
pub const IORING_TIMEOUT_REALTIME: u32 = 1 << 3;
pub const IORING_LINK_TIMEOUT_UPDATE: u32 = 1 << 4;
pub const IORING_TIMEOUT_ETIME_SUCCESS: u32 = 1 << 5;
pub const IORING_TIMEOUT_MULTISHOT: u32 = 1 << 6;

pub const IORING_POLL_ADD_MULTI: u32 = 1 << 0;

pub const IORING_RECV_MULTISHOT: u32 = 1 << 1;
pub const IORING_RECVSEND_FIXED_BUF: u32 = 1 << 2;
pub const IORING_RECVSEND_BUNDLE: u32 = 1 << 4;

pub const IORING_ACCEPT_MULTISHOT: u32 = 1 << 0;

pub const io_uring_op_IORING_MSG_DATA: u32 = 0;
pub const io_uring_op_IORING_MSG_SEND_FD: u32 = 1;
pub const IORING_MSG_RING_FLAGS_PASS: u32 = 1 << 1;

pub const IORING_CQE_F_BUFFER: u32 = 1 << 0;
pub const IORING_CQE_F_MORE: u32 = 1 << 1;
pub const IORING_CQE_F_SKIP: u32 = 1 << 5;
pub const IORING_CQE_F_32: u32 = 1 << 15;
pub const IORING_CQE_BUFFER_SHIFT: u32 = 16;

pub const IORING_SQ_NEED_WAKEUP: u32 = 1 << 0;
pub const IORING_SQ_CQ_OVERFLOW: u32 = 1 << 1;
pub const IORING_SQ_TASKRUN: u32 = 1 << 2;

pub const IORING_FEAT_EXT_ARG: u32 = 1 << 8;

pub const IO_URING_OP_SUPPORTED: u16 = 1 << 0;

pub const SOCKET_URING_OP_SETSOCKOPT: u32 = 3;

const LIBURING_UDATA_TIMEOUT: u64 = u64::MAX;

macro_rules! liburing_extern {
  ($(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?;)*) => {
    unsafe extern "C" {
      $(
        #[link_name = concat!(
          "lio_uring_",
          env!("CARGO_PKG_VERSION_MAJOR"),
          "_",
          env!("CARGO_PKG_VERSION_MINOR"),
          "_",
          stringify!($name),
        )]
        pub fn $name($($arg: $ty),*) $(-> $ret)?;
      )*
    }
  };
}

liburing_extern! {
  fn io_uring_queue_init_params(
    entries: c_uint,
    ring: *mut io_uring,
    p: *mut io_uring_params,
  ) -> c_int;
  fn io_uring_queue_exit(ring: *mut io_uring);
  fn io_uring_get_probe_ring(ring: *mut io_uring) -> *mut io_uring_probe;
  fn io_uring_free_probe(probe: *mut io_uring_probe);
  fn io_uring_submit(ring: *mut io_uring) -> c_int;
  fn io_uring_submit_and_wait(ring: *mut io_uring, wait_nr: c_uint) -> c_int;
  fn io_uring_submit_and_wait_timeout(
    ring: *mut io_uring,
    cqe_ptr: *mut *mut io_uring_cqe,
    wait_nr: c_uint,
    ts: *mut __kernel_timespec,
    sigmask: *mut libc::sigset_t,
  ) -> c_int;
  fn io_uring_wait_cqe_timeout(
    ring: *mut io_uring,
    cqe_ptr: *mut *mut io_uring_cqe,
    ts: *mut __kernel_timespec,
  ) -> c_int;
  fn __io_uring_get_cqe(
    ring: *mut io_uring,
    cqe_ptr: *mut *mut io_uring_cqe,
    submit: c_uint,
    wait_nr: c_uint,
    sigmask: *mut libc::sigset_t,
  ) -> c_int;
  fn io_uring_register_buffers(
    ring: *mut io_uring,
    iovecs: *const iovec,
    nr_iovecs: c_uint,
  ) -> c_int;
  fn io_uring_unregister_buffers(ring: *mut io_uring) -> c_int;
  fn io_uring_register_files(
    ring: *mut io_uring,
    files: *const c_int,
    nr_files: c_uint,
  ) -> c_int;
  fn io_uring_register_files_update(
    ring: *mut io_uring,
    off: c_uint,
    files: *const c_int,
    nr_files: c_uint,
  ) -> c_int;
  fn io_uring_unregister_files(ring: *mut io_uring) -> c_int;
  fn io_uring_register_file_alloc_range(
    ring: *mut io_uring,
    off: c_uint,
    len: c_uint,
  ) -> c_int;
}

#[inline]
pub unsafe fn io_uring_opcode_supported(
  p: *const io_uring_probe,
  op: c_int,
) -> c_int {
  if op < 0 || op > c_int::from(unsafe { (*p).last_op }) {
    return 0;
  }
  let ops = unsafe { ptr::addr_of!((*p).ops).cast::<io_uring_probe_op>() };
  let flags = unsafe { (*ops.add(op as usize)).flags };
  c_int::from((flags & IO_URING_OP_SUPPORTED) != 0)
}

#[inline]
unsafe fn io_uring_cq_advance(ring: *mut io_uring, nr: u32) {
  if nr != 0 {
    let khead = unsafe { AtomicU32::from_ptr((*ring).cq.khead) };
    let next = khead.load(Ordering::Relaxed).wrapping_add(nr);
    khead.store(next, Ordering::Release);
  }
}

#[inline]
pub unsafe fn io_uring_cqe_seen(ring: *mut io_uring, cqe: *mut io_uring_cqe) {
  if !cqe.is_null() {
    let nr = 1u32 << u32::from(unsafe { (*cqe).flags } & IORING_CQE_F_32 != 0);
    unsafe { io_uring_cq_advance(ring, nr) };
  }
}

#[inline]
unsafe fn io_uring_peek_cqe_local(
  ring: *mut io_uring,
  cqe_ptr: *mut *mut io_uring_cqe,
) -> c_int {
  let cq = unsafe { &(*ring).cq };
  let mask = cq.ring_mask;
  let shift = u32::from(unsafe { (*ring).flags } & IORING_SETUP_CQE32 != 0);
  let ktail = unsafe { AtomicU32::from_ptr(cq.ktail) };
  let khead = unsafe { AtomicU32::from_ptr(cq.khead) };
  let mut err = 0;

  // Bounded by the kernel's completion ring entries.
  let cqe = loop {
    let tail = ktail.load(Ordering::Acquire);
    let head = khead.load(Ordering::Acquire);
    if tail == head {
      break ptr::null_mut();
    }
    let entry = unsafe { cq.cqes.add(((head & mask) << shift) as usize) };
    let flags = unsafe { (*entry).flags };
    let skip = if flags & IORING_CQE_F_SKIP != 0 {
      true
    } else if unsafe { (*ring).features } & IORING_FEAT_EXT_ARG != 0 {
      false
    } else if unsafe { (*entry).user_data } == LIBURING_UDATA_TIMEOUT {
      let res = unsafe { (*entry).res };
      if res < 0 {
        err = res;
      }
      true
    } else {
      false
    };
    if !skip {
      break entry;
    }
    let nr = 1u32 << u32::from(flags & IORING_CQE_F_32 != 0);
    unsafe { io_uring_cq_advance(ring, nr) };
    if err != 0 {
      break ptr::null_mut();
    }
  };

  unsafe { *cqe_ptr = cqe };
  err
}

#[inline]
pub unsafe fn io_uring_peek_cqe(
  ring: *mut io_uring,
  cqe_ptr: *mut *mut io_uring_cqe,
) -> c_int {
  let err = unsafe { io_uring_peek_cqe_local(ring, cqe_ptr) };
  if err != 0 {
    return err;
  }
  if !unsafe { *cqe_ptr }.is_null() {
    return 0;
  }
  unsafe { __io_uring_get_cqe(ring, cqe_ptr, 0, 0, ptr::null_mut()) }
}

#[inline]
pub unsafe fn io_uring_wait_cqe(
  ring: *mut io_uring,
  cqe_ptr: *mut *mut io_uring_cqe,
) -> c_int {
  let err = unsafe { io_uring_peek_cqe_local(ring, cqe_ptr) };
  if err != 0 {
    return err;
  }
  if !unsafe { *cqe_ptr }.is_null() {
    return 0;
  }
  unsafe { __io_uring_get_cqe(ring, cqe_ptr, 0, 1, ptr::null_mut()) }
}
