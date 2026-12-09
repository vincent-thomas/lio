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

// Kernel sigset_t size (_NSIG / 8 = 8 bytes on Linux x86_64/aarch64;
// glibc's libc::sigset_t is 128 bytes and rejected with EINVAL).
const KERNEL_SIGSET_SIZE: u32 = 8;

const IORING_OFF_SQ_RING: libc::off_t = 0;
const IORING_OFF_CQ_RING: libc::off_t = 0x8000_0000;
const IORING_OFF_SQES: libc::off_t = 0x1000_0000;

const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;
const IORING_SETUP_NO_SQARRAY: u32 = 1 << 16;

const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
const IORING_ENTER_SQ_WAKEUP: u32 = 1 << 1;
const IORING_ENTER_EXT_ARG: u32 = 1 << 3;

const IORING_REGISTER_BUFFERS: u32 = 0;
const IORING_UNREGISTER_BUFFERS: u32 = 1;
const IORING_REGISTER_FILES: u32 = 2;
const IORING_UNREGISTER_FILES: u32 = 3;
const IORING_REGISTER_FILES_UPDATE: u32 = 6;
const IORING_REGISTER_PROBE: u32 = 8;
const IORING_REGISTER_FILE_ALLOC_RANGE: u32 = 25;

const IORING_PROBE_OPS: usize = 256;

#[repr(C)]
struct io_uring_getevents_arg {
  sigmask: u64,
  sigmask_sz: u32,
  min_wait_usec: u32,
  ts: u64,
}

#[repr(C)]
struct io_uring_files_update {
  offset: u32,
  resv: u32,
  fds: u64,
}

#[repr(C)]
struct io_uring_file_index_range {
  off: u32,
  len: u32,
  resv: u64,
}

#[inline]
unsafe fn neg_errno() -> c_int {
  -unsafe { *libc::__errno_location() }
}

#[inline]
unsafe fn sys_io_uring_setup(
  entries: c_uint,
  p: *mut io_uring_params,
) -> c_int {
  let ret = unsafe { libc::syscall(libc::SYS_io_uring_setup, entries, p) };
  if ret < 0 { unsafe { neg_errno() } } else { ret as c_int }
}

#[inline]
unsafe fn sys_io_uring_enter(
  fd: c_int,
  to_submit: c_uint,
  min_complete: c_uint,
  flags: c_uint,
  arg: *const c_void,
  sz: usize,
) -> c_int {
  let ret = unsafe {
    libc::syscall(
      libc::SYS_io_uring_enter,
      fd,
      to_submit,
      min_complete,
      flags,
      arg,
      sz,
    )
  };
  if ret < 0 { unsafe { neg_errno() } } else { ret as c_int }
}

#[inline]
unsafe fn sys_io_uring_register(
  fd: c_int,
  opcode: c_uint,
  arg: *const c_void,
  nr_args: c_uint,
) -> c_int {
  let ret = unsafe {
    libc::syscall(libc::SYS_io_uring_register, fd, opcode, arg, nr_args)
  };
  if ret < 0 { unsafe { neg_errno() } } else { ret as c_int }
}

pub unsafe fn io_uring_queue_init_params(
  entries: c_uint,
  ring: *mut io_uring,
  p: *mut io_uring_params,
) -> c_int {
  unsafe { ptr::write_bytes(ring, 0, 1) };
  let fd = unsafe { sys_io_uring_setup(entries, p) };
  if fd < 0 {
    return fd;
  }

  let params = unsafe { &*p };
  let cqe_size = size_of::<io_uring_cqe>()
    << usize::from(params.flags & IORING_SETUP_CQE32 != 0);
  let sqe_size = size_of::<io_uring_sqe>()
    << usize::from(params.flags & IORING_SETUP_SQE128 != 0);

  let mut sq_ring_sz = params.sq_off.array as usize
    + params.sq_entries as usize * size_of::<u32>();
  let mut cq_ring_sz =
    params.cq_off.cqes as usize + params.cq_entries as usize * cqe_size;
  let single_mmap = params.features & IORING_FEAT_SINGLE_MMAP != 0;
  if single_mmap {
    let max_sz = sq_ring_sz.max(cq_ring_sz);
    sq_ring_sz = max_sz;
    cq_ring_sz = max_sz;
  }

  let mmap_flags = libc::MAP_SHARED | libc::MAP_POPULATE;
  let mmap_prot = libc::PROT_READ | libc::PROT_WRITE;

  let sq_ptr = unsafe {
    libc::mmap(
      ptr::null_mut(),
      sq_ring_sz,
      mmap_prot,
      mmap_flags,
      fd,
      IORING_OFF_SQ_RING,
    )
  };
  if sq_ptr == libc::MAP_FAILED {
    let err = unsafe { neg_errno() };
    unsafe { libc::close(fd) };
    return err;
  }

  let cq_ptr = if single_mmap {
    sq_ptr
  } else {
    let ptr = unsafe {
      libc::mmap(
        ptr::null_mut(),
        cq_ring_sz,
        mmap_prot,
        mmap_flags,
        fd,
        IORING_OFF_CQ_RING,
      )
    };
    if ptr == libc::MAP_FAILED {
      let err = unsafe { neg_errno() };
      unsafe {
        libc::munmap(sq_ptr, sq_ring_sz);
        libc::close(fd);
      }
      return err;
    }
    ptr
  };

  let sqes_sz = sqe_size * params.sq_entries as usize;
  let sqes_ptr = unsafe {
    libc::mmap(
      ptr::null_mut(),
      sqes_sz,
      mmap_prot,
      mmap_flags,
      fd,
      IORING_OFF_SQES,
    )
  };
  if sqes_ptr == libc::MAP_FAILED {
    let err = unsafe { neg_errno() };
    unsafe {
      if !single_mmap {
        libc::munmap(cq_ptr, cq_ring_sz);
      }
      libc::munmap(sq_ptr, sq_ring_sz);
      libc::close(fd);
    }
    return err;
  }

  let sq_base = sq_ptr.cast::<u8>();
  let cq_base = cq_ptr.cast::<u8>();
  let r = unsafe { &mut *ring };

  r.sq.ring_sz = sq_ring_sz;
  r.sq.ring_ptr = sq_ptr;
  r.sq.khead = unsafe { sq_base.add(params.sq_off.head as usize) }.cast();
  r.sq.ktail = unsafe { sq_base.add(params.sq_off.tail as usize) }.cast();
  r.sq.kring_mask =
    unsafe { sq_base.add(params.sq_off.ring_mask as usize) }.cast();
  r.sq.kring_entries =
    unsafe { sq_base.add(params.sq_off.ring_entries as usize) }.cast();
  r.sq.kflags = unsafe { sq_base.add(params.sq_off.flags as usize) }.cast();
  r.sq.kdropped = unsafe { sq_base.add(params.sq_off.dropped as usize) }.cast();
  r.sq.array = unsafe { sq_base.add(params.sq_off.array as usize) }.cast();
  r.sq.sqes = sqes_ptr.cast();
  r.sq.ring_mask = unsafe { *r.sq.kring_mask };
  r.sq.ring_entries = unsafe { *r.sq.kring_entries };

  if params.flags & IORING_SETUP_NO_SQARRAY == 0 {
    for i in 0..r.sq.ring_entries {
      unsafe { *r.sq.array.add(i as usize) = i };
    }
  }

  r.cq.ring_sz = cq_ring_sz;
  r.cq.ring_ptr = cq_ptr;
  r.cq.khead = unsafe { cq_base.add(params.cq_off.head as usize) }.cast();
  r.cq.ktail = unsafe { cq_base.add(params.cq_off.tail as usize) }.cast();
  r.cq.kring_mask =
    unsafe { cq_base.add(params.cq_off.ring_mask as usize) }.cast();
  r.cq.kring_entries =
    unsafe { cq_base.add(params.cq_off.ring_entries as usize) }.cast();
  r.cq.kflags = unsafe { cq_base.add(params.cq_off.flags as usize) }.cast();
  r.cq.koverflow =
    unsafe { cq_base.add(params.cq_off.overflow as usize) }.cast();
  r.cq.cqes = unsafe { cq_base.add(params.cq_off.cqes as usize) }.cast();
  r.cq.ring_mask = unsafe { *r.cq.kring_mask };
  r.cq.ring_entries = unsafe { *r.cq.kring_entries };

  r.flags = params.flags;
  r.ring_fd = fd;
  r.enter_ring_fd = fd;
  r.features = params.features;
  0
}

pub unsafe fn io_uring_queue_exit(ring: *mut io_uring) {
  let r = unsafe { &mut *ring };
  let sqe_size = size_of::<io_uring_sqe>()
    << usize::from(r.flags & IORING_SETUP_SQE128 != 0);
  if !r.sq.sqes.is_null() {
    unsafe {
      libc::munmap(r.sq.sqes.cast(), sqe_size * r.sq.ring_entries as usize);
    }
  }
  if !r.cq.ring_ptr.is_null() && r.cq.ring_ptr != r.sq.ring_ptr {
    unsafe { libc::munmap(r.cq.ring_ptr, r.cq.ring_sz) };
  }
  if !r.sq.ring_ptr.is_null() {
    unsafe { libc::munmap(r.sq.ring_ptr, r.sq.ring_sz) };
  }
  unsafe { libc::close(r.ring_fd) };
}

pub unsafe fn io_uring_get_probe_ring(
  ring: *mut io_uring,
) -> *mut io_uring_probe {
  let len = size_of::<io_uring_probe>()
    + IORING_PROBE_OPS * size_of::<io_uring_probe_op>();
  let probe = unsafe { libc::calloc(1, len) };
  if probe.is_null() {
    return ptr::null_mut();
  }
  let ret = unsafe {
    sys_io_uring_register(
      (*ring).ring_fd,
      IORING_REGISTER_PROBE,
      probe,
      IORING_PROBE_OPS as c_uint,
    )
  };
  if ret < 0 {
    unsafe { libc::free(probe) };
    return ptr::null_mut();
  }
  probe.cast()
}

pub unsafe fn io_uring_free_probe(probe: *mut io_uring_probe) {
  unsafe { libc::free(probe.cast()) };
}

#[inline]
unsafe fn sq_flush(ring: *mut io_uring) -> c_uint {
  let sq = unsafe { &mut (*ring).sq };
  let tail = sq.sqe_tail;
  if sq.sqe_head != tail {
    sq.sqe_head = tail;
    unsafe { AtomicU32::from_ptr(sq.ktail) }.store(tail, Ordering::Release);
  }
  let khead = unsafe { AtomicU32::from_ptr(sq.khead) }.load(Ordering::Acquire);
  tail.wrapping_sub(khead)
}

#[inline]
unsafe fn sq_ring_needs_enter(
  ring: *mut io_uring,
  submit: c_uint,
  flags: &mut c_uint,
) -> bool {
  if submit == 0 {
    return false;
  }
  if unsafe { (*ring).flags } & IORING_SETUP_SQPOLL == 0 {
    return true;
  }
  core::sync::atomic::fence(Ordering::SeqCst);
  let kflags =
    unsafe { AtomicU32::from_ptr((*ring).sq.kflags) }.load(Ordering::Relaxed);
  if kflags & IORING_SQ_NEED_WAKEUP != 0 {
    *flags |= IORING_ENTER_SQ_WAKEUP;
    return true;
  }
  false
}

#[inline]
unsafe fn cq_ring_needs_enter(ring: *mut io_uring) -> bool {
  let kflags =
    unsafe { AtomicU32::from_ptr((*ring).sq.kflags) }.load(Ordering::Relaxed);
  let needs_flush = kflags & (IORING_SQ_CQ_OVERFLOW | IORING_SQ_TASKRUN) != 0;
  let iopoll_only = (unsafe { (*ring).flags }
    & (IORING_SETUP_IOPOLL | IORING_SETUP_SQPOLL))
    == IORING_SETUP_IOPOLL;
  needs_flush || iopoll_only
}

pub unsafe fn io_uring_submit_and_wait(
  ring: *mut io_uring,
  wait_nr: c_uint,
) -> c_int {
  let submitted = unsafe { sq_flush(ring) };
  let mut flags = 0;
  let sq_enter = unsafe { sq_ring_needs_enter(ring, submitted, &mut flags) };
  let need_enter = if wait_nr > 0 || unsafe { cq_ring_needs_enter(ring) } {
    flags |= IORING_ENTER_GETEVENTS;
    true
  } else {
    sq_enter
  };
  if !need_enter {
    return submitted as c_int;
  }
  unsafe {
    sys_io_uring_enter(
      (*ring).enter_ring_fd,
      submitted,
      wait_nr,
      flags,
      ptr::null(),
      0,
    )
  }
}

pub unsafe fn io_uring_submit(ring: *mut io_uring) -> c_int {
  unsafe { io_uring_submit_and_wait(ring, 0) }
}

pub unsafe fn __io_uring_get_cqe(
  ring: *mut io_uring,
  cqe_ptr: *mut *mut io_uring_cqe,
  _submit: c_uint,
  wait_nr: c_uint,
  sigmask: *mut libc::sigset_t,
) -> c_int {
  unsafe {
    io_uring_submit_and_wait_timeout(
      ring,
      cqe_ptr,
      wait_nr,
      ptr::null_mut(),
      sigmask,
    )
  }
}

pub unsafe fn io_uring_submit_and_wait_timeout(
  ring: *mut io_uring,
  cqe_ptr: *mut *mut io_uring_cqe,
  wait_nr: c_uint,
  ts: *mut __kernel_timespec,
  sigmask: *mut libc::sigset_t,
) -> c_int {
  let mut to_submit = unsafe { sq_flush(ring) };
  let mut arg = io_uring_getevents_arg {
    sigmask: sigmask as usize as u64,
    sigmask_sz: if sigmask.is_null() { 0 } else { KERNEL_SIGSET_SIZE },
    min_wait_usec: 0,
    ts: ts as usize as u64,
  };

  loop {
    let err = unsafe { io_uring_peek_cqe_local(ring, cqe_ptr) };
    if err != 0 {
      return err;
    }
    let has_cqe = !unsafe { *cqe_ptr }.is_null();
    let mut flags = 0;
    let sq_enter = unsafe { sq_ring_needs_enter(ring, to_submit, &mut flags) };
    let need_enter =
      if !has_cqe && (wait_nr > 0 || unsafe { cq_ring_needs_enter(ring) }) {
        flags |= IORING_ENTER_GETEVENTS;
        true
      } else {
        sq_enter
      };

    if !need_enter {
      return if has_cqe { 0 } else { -libc::EAGAIN };
    }

    let ret = if !ts.is_null() || !sigmask.is_null() {
      if unsafe { (*ring).features } & IORING_FEAT_EXT_ARG == 0 {
        return -libc::ENOSYS;
      }
      flags |= IORING_ENTER_EXT_ARG;
      unsafe {
        sys_io_uring_enter(
          (*ring).enter_ring_fd,
          to_submit,
          if has_cqe { 0 } else { wait_nr },
          flags,
          ptr::from_ref(&arg).cast(),
          size_of::<io_uring_getevents_arg>(),
        )
      }
    } else {
      unsafe {
        sys_io_uring_enter(
          (*ring).enter_ring_fd,
          to_submit,
          if has_cqe { 0 } else { wait_nr },
          flags,
          ptr::null(),
          0,
        )
      }
    };

    if ret < 0 {
      return ret;
    }
    to_submit = to_submit.saturating_sub(ret as c_uint);
    if has_cqe {
      return 0;
    }
    if wait_nr == 0 {
      let err = unsafe { io_uring_peek_cqe_local(ring, cqe_ptr) };
      if err != 0 {
        return err;
      }
      return if unsafe { *cqe_ptr }.is_null() { -libc::EAGAIN } else { 0 };
    }
    arg.min_wait_usec = 0;
  }
}

pub unsafe fn io_uring_wait_cqe_timeout(
  ring: *mut io_uring,
  cqe_ptr: *mut *mut io_uring_cqe,
  ts: *mut __kernel_timespec,
) -> c_int {
  unsafe {
    io_uring_submit_and_wait_timeout(ring, cqe_ptr, 1, ts, ptr::null_mut())
  }
}

pub unsafe fn io_uring_register_buffers(
  ring: *mut io_uring,
  iovecs: *const iovec,
  nr_iovecs: c_uint,
) -> c_int {
  unsafe {
    sys_io_uring_register(
      (*ring).ring_fd,
      IORING_REGISTER_BUFFERS,
      iovecs.cast(),
      nr_iovecs,
    )
  }
}

pub unsafe fn io_uring_unregister_buffers(ring: *mut io_uring) -> c_int {
  unsafe {
    sys_io_uring_register(
      (*ring).ring_fd,
      IORING_UNREGISTER_BUFFERS,
      ptr::null(),
      0,
    )
  }
}

pub unsafe fn io_uring_register_files(
  ring: *mut io_uring,
  files: *const c_int,
  nr_files: c_uint,
) -> c_int {
  unsafe {
    sys_io_uring_register(
      (*ring).ring_fd,
      IORING_REGISTER_FILES,
      files.cast(),
      nr_files,
    )
  }
}

pub unsafe fn io_uring_register_files_update(
  ring: *mut io_uring,
  off: c_uint,
  files: *const c_int,
  nr_files: c_uint,
) -> c_int {
  let up =
    io_uring_files_update { offset: off, resv: 0, fds: files as usize as u64 };
  unsafe {
    sys_io_uring_register(
      (*ring).ring_fd,
      IORING_REGISTER_FILES_UPDATE,
      ptr::from_ref(&up).cast(),
      nr_files,
    )
  }
}

pub unsafe fn io_uring_unregister_files(ring: *mut io_uring) -> c_int {
  unsafe {
    sys_io_uring_register(
      (*ring).ring_fd,
      IORING_UNREGISTER_FILES,
      ptr::null(),
      0,
    )
  }
}

pub unsafe fn io_uring_register_file_alloc_range(
  ring: *mut io_uring,
  off: c_uint,
  len: c_uint,
) -> c_int {
  let range = io_uring_file_index_range { off, len, resv: 0 };
  unsafe {
    sys_io_uring_register(
      (*ring).ring_fd,
      IORING_REGISTER_FILE_ALLOC_RANGE,
      ptr::from_ref(&range).cast(),
      0,
    )
  }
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

  // Bounded by the kernel's completion ring entries.
  let cqe = loop {
    let tail = ktail.load(Ordering::Acquire);
    let head = khead.load(Ordering::Acquire);
    if tail == head {
      break ptr::null_mut();
    }
    let entry = unsafe { cq.cqes.add(((head & mask) << shift) as usize) };
    let flags = unsafe { (*entry).flags };
    if flags & IORING_CQE_F_SKIP == 0 {
      break entry;
    }
    let nr = 1u32 << u32::from(flags & IORING_CQE_F_32 != 0);
    unsafe { io_uring_cq_advance(ring, nr) };
  };

  unsafe { *cqe_ptr = cqe };
  0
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

#[cfg(test)]
mod layout_tests {
  use super::{
    io_cqring_offsets, io_sqring_offsets, io_uring_cqe, io_uring_params,
    io_uring_sqe,
  };
  use std::mem::{align_of, offset_of, size_of};

  #[test]
  fn uapi_struct_sizes_and_offsets_match_linux_abi() {
    assert_eq!(size_of::<io_uring_sqe>(), 64);
    assert_eq!(align_of::<io_uring_sqe>(), 8);
    assert_eq!(offset_of!(io_uring_sqe, opcode), 0);
    assert_eq!(offset_of!(io_uring_sqe, flags), 1);
    assert_eq!(offset_of!(io_uring_sqe, ioprio), 2);
    assert_eq!(offset_of!(io_uring_sqe, fd), 4);
    assert_eq!(offset_of!(io_uring_sqe, user_data), 32);

    assert_eq!(size_of::<io_uring_cqe>(), 16);
    assert_eq!(align_of::<io_uring_cqe>(), 8);
    assert_eq!(offset_of!(io_uring_cqe, user_data), 0);
    assert_eq!(offset_of!(io_uring_cqe, res), 8);
    assert_eq!(offset_of!(io_uring_cqe, flags), 12);

    assert_eq!(size_of::<io_sqring_offsets>(), 40);
    assert_eq!(size_of::<io_cqring_offsets>(), 40);
    assert_eq!(size_of::<io_uring_params>(), 120);
    assert_eq!(offset_of!(io_uring_params, sq_entries), 0);
    assert_eq!(offset_of!(io_uring_params, cq_entries), 4);
    assert_eq!(offset_of!(io_uring_params, flags), 8);
    assert_eq!(offset_of!(io_uring_params, sq_off), 40);
    assert_eq!(offset_of!(io_uring_params, cq_off), 80);
  }
}
