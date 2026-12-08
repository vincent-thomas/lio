#![allow(clippy::pedantic, clippy::nursery)]
use std::io;
use std::mem;
use std::os::fd::RawFd;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant as StdInstant};

use lio_uring::{
  Completion, Entry, KernelTimespec, LioUring, Params, SqeFlags,
  operation::{
    Accept, AcceptMulti, AsyncCancel, Bind, Close, Connect, Fsync, FsyncFlags,
    Ftruncate, LinkAt, LinkTimeout, Listen, MkDirAt, Nop, OpenAt, Read, Readv,
    Recv, RecvMsg, RecvMulti, RenameAt, Send, SendMsg, Shutdown, Socket, Statx,
    SymlinkAt, UnlinkAt, Write, Writev,
  },
};

use crate::alloc::AllocHandle;
use crate::backend::IoBackend;
use crate::backend::sys::{
  BufRings, CapFlags, Caps, Completions, Cqe, CqeFlags, DirEntryRef, FileStat,
  FileTime, Link, LinkKind, NetAddr, OpId, OpMask, OpaqueDrop, OpaqueDropFn,
  PathOrFd, ReadDirResult, SendFlags, ShutdownHow, Submission, SysOp,
  UnlinkKind, is_valid_file_offset, is_valid_file_time,
};
use crate::buf::{BufSlice, BufSliceMut};
use crate::errno::{
  decode_raw_result, from_os_code, last_os_error, monotonic_now,
};
use crate::error::{Error, Result};
use crate::handle::{OpTarget, RawCloseFn};
use crate::native::{
  file_mode, from_raw_fd_val, open_flags, os_raw_close, recv_flags, send_flags,
  to_raw_fd, write_flags,
};
use crate::sockaddr::{
  self, SockLen, Storage, net_addr_from_storage, net_addr_to_storage,
};
use crate::time::Instant;
use crate::unix_ops;
use crate::unix_stat::{file_type_from_dirent_dtype, file_type_from_mode};

const STATX_ATIME: u32 = 0x0000_0020;
const STATX_MTIME: u32 = 0x0000_0040;
const STATX_CTIME: u32 = 0x0000_0080;
const STATX_INO: u32 = 0x0000_0100;
const STATX_BASIC_STATS: u32 = 0x0000_07ff;
const CANCEL_USER_DATA: u64 = u64::MAX - 1;
const DRAIN_GRACE: Duration = Duration::from_millis(500);
const LINUX_DIRENT64_NAME_OFFSET: usize = 19;
const IORING_REGISTER_PBUF_RING: libc::c_uint = 22;
const IORING_UNREGISTER_PBUF_RING: libc::c_uint = 23;

type CurrentDirent<'a> = (u64, u8, usize, &'a [u8]);

#[repr(C)]
struct IoUringBuf {
  addr: u64,
  len: u32,
  bid: u16,
  resv: u16,
}

#[repr(C)]
struct IoUringBufReg {
  ring_addr: u64,
  ring_entries: u32,
  bgid: u16,
  flags: u16,
  resv: [u64; 3],
}

struct BufRingEntry {
  group: u16,
  ptr: NonNull<IoUringBuf>,
  mmap_len: usize,
  mask: u16,
  tail: u16,
}

impl BufRingEntry {
  unsafe fn write_slot(&mut self, buf_id: u16, addr: *mut u8, len: u32) {
    let idx = usize::from(self.tail & self.mask);
    // SAFETY: `idx <= mask < ring_entries` is within the `mmap`ped buffer ring.
    let slot = unsafe { self.ptr.as_ptr().add(idx) };
    // SAFETY: writing `addr`, `len`, `bid` leaves `bufs[0].resv` (`tail`) intact.
    unsafe {
      (*slot).addr = addr as usize as u64;
      (*slot).len = len;
      (*slot).bid = buf_id;
    }
    self.tail = self.tail.wrapping_add(1);
  }

  fn publish_tail(&self) {
    // SAFETY: `bufs[0].resv` is the shared-memory `io_uring_buf_ring.tail` field.
    let tail_atom =
      unsafe { AtomicU16::from_ptr(&raw mut (*self.ptr.as_ptr()).resv) };
    tail_atom.store(self.tail, Ordering::Release);
  }
}

struct MsgScratch {
  inline_iov: libc::iovec,
  extra_iovs: Vec<libc::iovec>,
  storage: Storage,
  addr_len: SockLen,
  from_out: Option<*mut Option<NetAddr>>,
  hdr: libc::msghdr,
}

impl MsgScratch {
  fn new_boxed() -> Box<Self> {
    Box::new(Self {
      inline_iov: libc::iovec { iov_base: ptr::null_mut(), iov_len: 0 },
      extra_iovs: Vec::new(),
      storage: sockaddr::zeroed_storage(),
      addr_len: 0,
      from_out: None,
      // SAFETY: `msghdr` is a plain C struct valid when zeroed.
      hdr: unsafe { mem::zeroed() },
    })
  }

  fn set_iovs<I>(&mut self, iter: I)
  where
    I: ExactSizeIterator<Item = libc::iovec>,
  {
    let count = iter.len();
    // SAFETY: `msghdr` is a plain C struct valid when zeroed.
    self.hdr = unsafe { mem::zeroed() };
    if count == 0 {
      return;
    }
    if count == 1 {
      let mut it = iter;
      if let Some(first) = it.next() {
        self.inline_iov = first;
      }
      self.hdr.msg_iov = &raw mut self.inline_iov;
      self.hdr.msg_iovlen = 1;
    } else {
      self.extra_iovs.clear();
      self.extra_iovs.extend(iter);
      self.hdr.msg_iov = self.extra_iovs.as_mut_ptr();
      self.hdr.msg_iovlen = count as _;
    }
  }
}

struct AcceptScratch {
  storage: Storage,
  len: SockLen,
  peer_out: Option<*mut Option<NetAddr>>,
}

struct AddrScratch {
  storage: Storage,
  len: SockLen,
}

struct StatxScratch {
  statx: lio_uring::statx,
  out: *mut FileStat,
}

#[allow(dead_code, reason = "pins SQE pointees on the heap until CQE")]
enum Scratch {
  None,
  Iovecs(Box<[libc::iovec]>),
  Msg(Box<MsgScratch>),
  Accept(Box<AcceptScratch>),
  Addr(Box<AddrScratch>),
  Statx(Box<StatxScratch>),
  Timespec(Box<KernelTimespec>),
}

#[allow(clippy::vec_box)]
#[derive(Default)]
struct ScratchPool {
  msg: Vec<Box<MsgScratch>>,
  accept: Vec<Box<AcceptScratch>>,
  addr: Vec<Box<AddrScratch>>,
  statx: Vec<Box<StatxScratch>>,
  ts: Vec<Box<KernelTimespec>>,
}

impl ScratchPool {
  fn take_msg(&mut self) -> Box<MsgScratch> {
    self.msg.pop().unwrap_or_else(MsgScratch::new_boxed)
  }

  fn take_accept(
    &mut self,
    peer_out: Option<*mut Option<NetAddr>>,
  ) -> Box<AcceptScratch> {
    let mut b = self.accept.pop().unwrap_or_else(|| {
      Box::new(AcceptScratch {
        storage: sockaddr::zeroed_storage(),
        len: 0,
        peer_out: None,
      })
    });
    b.storage = sockaddr::zeroed_storage();
    b.len = mem::size_of::<Storage>() as SockLen;
    b.peer_out = peer_out;
    b
  }

  fn take_addr(&mut self, storage: Storage, len: SockLen) -> Box<AddrScratch> {
    let mut b = self.addr.pop().unwrap_or_else(|| {
      Box::new(AddrScratch { storage: sockaddr::zeroed_storage(), len: 0 })
    });
    b.storage = storage;
    b.len = len;
    b
  }

  fn take_statx(&mut self, out: *mut FileStat) -> Box<StatxScratch> {
    let mut b = self.statx.pop().unwrap_or_else(|| {
      Box::new(StatxScratch {
        // SAFETY: `statx` is plain old data valid when zeroed.
        statx: unsafe { mem::zeroed() },
        out: ptr::null_mut(),
      })
    });
    // SAFETY: `statx` is plain old data valid when zeroed.
    b.statx = unsafe { mem::zeroed() };
    b.out = out;
    b
  }

  fn take_ts(&mut self, duration: Duration) -> Box<KernelTimespec> {
    let mut b = self
      .ts
      .pop()
      .unwrap_or_else(|| Box::new(KernelTimespec { tv_sec: 0, tv_nsec: 0 }));
    b.tv_sec = duration.as_secs().min(i64::MAX as u64) as i64;
    b.tv_nsec = i64::from(duration.subsec_nanos());
    b
  }

  fn recycle(&mut self, scratch: Scratch) {
    const MAX_POOLED: usize = 512;
    match scratch {
      Scratch::None | Scratch::Iovecs(_) => {}
      Scratch::Msg(b) => {
        if self.msg.len() < MAX_POOLED {
          self.msg.push(b);
        }
      }
      Scratch::Accept(b) => {
        if self.accept.len() < MAX_POOLED {
          self.accept.push(b);
        }
      }
      Scratch::Addr(b) => {
        if self.addr.len() < MAX_POOLED {
          self.addr.push(b);
        }
      }
      Scratch::Statx(b) => {
        if self.statx.len() < MAX_POOLED {
          self.statx.push(b);
        }
      }
      Scratch::Timespec(b) => {
        if self.ts.len() < MAX_POOLED {
          self.ts.push(b);
        }
      }
    }
  }
}

struct PendingEntry {
  creates_os_fd: bool,
  is_link_timeout: bool,
  is_multishot: bool,
  scratch: Scratch,
}

impl PendingEntry {
  const fn plain() -> Self {
    Self {
      creates_os_fd: false,
      is_link_timeout: false,
      is_multishot: false,
      scratch: Scratch::None,
    }
  }

  const fn os_fd(creates_os_fd: bool, scratch: Scratch) -> Self {
    Self { creates_os_fd, is_link_timeout: false, is_multishot: false, scratch }
  }

  const fn with_scratch(scratch: Scratch) -> Self {
    Self {
      creates_os_fd: false,
      is_link_timeout: false,
      is_multishot: false,
      scratch,
    }
  }

  fn finalize(&mut self, res: i32) {
    if res < 0 {
      return;
    }
    match &self.scratch {
      Scratch::Statx(st) => {
        // SAFETY: `st.out` points to live operation-owned `FileStat` storage.
        unsafe { *st.out = file_stat_from_statx(&st.statx) };
      }
      Scratch::Accept(acc) => {
        if let Some(out) = acc.peer_out
          && acc.len > 0
          && let Ok(addr) = net_addr_from_storage(&acc.storage, acc.len)
        {
          // SAFETY: `out` points to live operation-owned peer address storage.
          unsafe { *out = Some(addr) };
        }
      }
      Scratch::Msg(msg) => {
        if let Some(out) = msg.from_out
          && msg.hdr.msg_namelen > 0
          && let Ok(addr) =
            net_addr_from_storage(&msg.storage, msg.hdr.msg_namelen)
        {
          // SAFETY: `out` points to live operation-owned sender address storage.
          unsafe { *out = Some(addr) };
        }
      }
      _ => {}
    }
  }
}

#[allow(
  clippy::unnecessary_cast,
  reason = "dev_t from libc::makedev varies across Linux ABIs"
)]
fn file_stat_from_statx(statx: &lio_uring::statx) -> FileStat {
  let mask = statx.stx_mask;
  FileStat {
    file_type: file_type_from_mode(statx.stx_mode as u32),
    size: statx.stx_size,
    permissions: (statx.stx_mode as u32) & 0o7777,
    mode: statx.stx_mode as u32,
    nlink: statx.stx_nlink as u64,
    uid: statx.stx_uid,
    gid: statx.stx_gid,
    dev: Some(libc::makedev(statx.stx_dev_major, statx.stx_dev_minor) as u64),
    ino: (mask & STATX_INO != 0).then_some(statx.stx_ino),
    accessed: (mask & STATX_ATIME != 0)
      .then(|| FileTime::new(statx.stx_atime.tv_sec, statx.stx_atime.tv_nsec))
      .flatten(),
    modified: (mask & STATX_MTIME != 0)
      .then(|| FileTime::new(statx.stx_mtime.tv_sec, statx.stx_mtime.tv_nsec))
      .flatten(),
    changed: (mask & STATX_CTIME != 0)
      .then(|| FileTime::new(statx.stx_ctime.tv_sec, statx.stx_ctime.tv_nsec))
      .flatten(),
  }
}

struct ReadDirState {
  buf: Vec<u8>,
  filled: usize,
  cursor: usize,
  eof: bool,
}

impl ReadDirState {
  fn with_capacity(cap: usize) -> Self {
    Self { buf: vec![0; cap.max(256)], filled: 0, cursor: 0, eof: false }
  }

  fn ensure_capacity(&mut self, cap: usize) {
    let want = cap.max(256);
    if self.buf.len() < want {
      self.buf.resize(want, 0);
    }
  }
}

struct RingProbe {
  single_rw: bool,
  single_socket: bool,
  ftruncate_ok: bool,
  socket_ok: bool,
  bind_listen_ok: bool,
  link_timeout_ok: bool,
  accept_multi_ok: bool,
  recv_multi_ok: bool,
  fixed_files: u32,
  alloc_range_ok: bool,
}

type BuiltEntry = (OpId, (Entry, SqeFlags, PendingEntry));

#[derive(Default)]
pub struct IoUring {
  ring: Option<LioUring>,
  caps: Caps,
  deferred_completions: bool,
  single_rw: bool,
  single_socket: bool,
  ftruncate_supported: bool,
  socket_supported: bool,
  bind_listen_supported: bool,
  alloc_range_enabled: bool,
  needs_submit: bool,
  immediate_ready: bool,
  pending: Vec<Option<PendingEntry>>,
  pending_count: usize,
  scratch_pool: ScratchPool,
  built_run: Vec<BuiltEntry>,
  buf_rings: Vec<BufRingEntry>,
}

impl IoUring {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn with_deferred_completions() -> Self {
    let mut backend = Self::default();
    backend.deferred_completions = true;
    backend
  }

  fn ring_mut(&mut self) -> &mut LioUring {
    self.ring.as_mut().unwrap_or_else(|| {
      panic!("IoUring::init must be called before operations")
    })
  }

  fn set_pending(&mut self, id: OpId, entry: PendingEntry) {
    let idx = id.0 as usize;
    if idx >= self.pending.len() {
      self.pending.resize_with(idx + 1, || None);
    }
    if self.pending[idx].replace(entry).is_none() {
      self.pending_count += 1;
    }
  }

  #[inline]
  fn io_offset(offset: Option<u64>) -> u64 {
    offset.unwrap_or(u64::MAX)
  }

  #[inline]
  fn sqe_target(target: OpTarget) -> (RawFd, SqeFlags) {
    match target {
      OpTarget::Os(raw) => (to_raw_fd(raw), SqeFlags::NONE),
      OpTarget::Fixed(slot) => (slot.as_raw() as RawFd, SqeFlags::FIXED_FILE),
    }
  }

  #[inline]
  fn link_flags(link: Link) -> SqeFlags {
    match link {
      Link::None => SqeFlags::NONE,
      Link::Soft => SqeFlags::IO_LINK,
      Link::Hard => SqeFlags::IO_LINK | SqeFlags::IO_HARDLINK,
    }
  }

  // `IORING_OP_STATX` rejects `IOSQE_FIXED_FILE` (`EBADF`), so `STAT` stays out.
  fn base_chain_mask() -> OpMask {
    OpMask::NOP
      | OpMask::READ
      | OpMask::WRITE
      | OpMask::FSYNC
      | OpMask::CONNECT
      | OpMask::ACCEPT
      | OpMask::RECV
      | OpMask::SEND
      | OpMask::SHUTDOWN
      | OpMask::OPEN_AT
      | OpMask::MKDIR_AT
      | OpMask::UNLINK_AT
      | OpMask::RENAME_AT
      | OpMask::LINK_AT
  }

  // Linux `io_uring/fs.c` omits `REQ_F_FAIL` on failed path ops, breaking `IO_LINK`.
  fn hard_only_chain_mask() -> OpMask {
    OpMask::MKDIR_AT | OpMask::UNLINK_AT | OpMask::RENAME_AT | OpMask::LINK_AT
  }

  fn probe_and_register(&mut self, cap: usize) {
    let sq_cap = cap.clamp(16, 4096);
    let mut flags = CapFlags::empty();
    let mut chain_ops = Self::base_chain_mask();
    let fixed_half = cap.clamp(256, 16_384) as u32;
    let empty_fds = vec![-1i32; (fixed_half * 2) as usize];
    let p = Self::probe_ring(self.ring_mut(), &empty_fds, fixed_half);
    self.single_rw = p.single_rw;
    self.single_socket = p.single_socket;
    self.ftruncate_supported = p.ftruncate_ok;
    self.socket_supported = p.socket_ok;
    self.bind_listen_supported = p.bind_listen_ok;
    self.alloc_range_enabled = p.alloc_range_ok;
    if p.fixed_files > 0 {
      flags |= CapFlags::FIXED_FILES;
      chain_ops |= OpMask::CLOSE_FIXED;
    }
    if p.link_timeout_ok {
      flags |= CapFlags::LINKED_SQES;
      chain_ops |= OpMask::LINK_TIMEOUT;
    }
    if p.ftruncate_ok {
      chain_ops |= OpMask::FTRUNCATE;
    }
    if p.socket_ok {
      chain_ops |= OpMask::SOCKET;
    }
    if p.bind_listen_ok {
      chain_ops |= OpMask::BIND | OpMask::LISTEN;
    }
    if p.accept_multi_ok {
      flags |= CapFlags::ACCEPT_MULTI;
      chain_ops |= OpMask::ACCEPT_MULTI;
    }
    if p.recv_multi_ok {
      flags |= CapFlags::RECV_MULTI;
      chain_ops |= OpMask::RECV_MULTI;
    }
    self.caps = Caps {
      flags,
      max_chain_len: (sq_cap / 2).min(16) as u16,
      chain_ops,
      hard_only_chain_ops: Self::hard_only_chain_mask(),
      fixed_base: if p.fixed_files > 0 { fixed_half } else { 0 },
      fixed_files: p.fixed_files,
    };
  }

  fn probe_ring(
    ring: &mut LioUring,
    empty_fds: &[i32],
    fixed_half: u32,
  ) -> RingProbe {
    let mut fixed_files = 0u32;
    let mut alloc_range_ok = false;
    if ring.supports_opcodes(&[Close::CODE])
      && ring.register_files(empty_fds).is_ok()
    {
      fixed_files = fixed_half;
      // Linux `io_file_bitmap_set` sets `alloc_hint = slot + 1`, so `[0..fixed_half)` avoids clobbering caller slots.
      alloc_range_ok = ring.register_file_alloc_range(0, fixed_half).is_ok();
    }
    RingProbe {
      single_rw: ring.supports_opcodes(&[Read::CODE, Write::CODE]),
      single_socket: ring.supports_opcodes(&[Send::CODE, Recv::CODE]),
      ftruncate_ok: ring.supports_opcodes(&[Ftruncate::CODE]),
      socket_ok: ring.supports_opcodes(&[Socket::CODE]),
      bind_listen_ok: ring.supports_opcodes(&[Bind::CODE, Listen::CODE]),
      link_timeout_ok: ring.supports_opcodes(&[LinkTimeout::CODE]),
      accept_multi_ok: ring.supports_opcodes(&[AcceptMulti::CODE]),
      recv_multi_ok: ring.supports_opcodes(&[RecvMulti::CODE]),
      fixed_files,
      alloc_range_ok,
    }
  }

  fn reap_cqe(
    pending: &mut [Option<PendingEntry>],
    pending_count: &mut usize,
    scratch_pool: &mut ScratchPool,
    c: Completion,
    done: Option<&mut Completions<'_>>,
  ) {
    let ud = c.user_data();
    if ud == CANCEL_USER_DATA {
      return;
    }
    let id = OpId(ud as u32);
    let res = c.result();
    let has_more = c.has_more();

    let Some(slot) = pending.get_mut(id.0 as usize) else {
      return;
    };
    let Some(entry) = slot.as_mut() else {
      return;
    };

    entry.finalize(res);
    let creates_os_fd = entry.creates_os_fd;
    let is_link_timeout = entry.is_link_timeout;
    let is_multishot = entry.is_multishot;
    if !(is_multishot && has_more)
      && let Some(removed) = slot.take()
    {
      *pending_count -= 1;
      scratch_pool.recycle(removed.scratch);
    }

    let Some(out) = done else {
      return;
    };
    let result = if is_link_timeout && res == -libc::ETIME {
      Ok(0)
    } else if res >= 0 && creates_os_fd {
      Ok(from_raw_fd_val(res as RawFd).0 as usize)
    } else if res >= 0 {
      Ok(res as usize)
    } else {
      Err(from_os_code(-res))
    };

    let mut flags = CqeFlags::empty();
    let mut aux = 0u32;
    if has_more {
      flags |= CqeFlags::MORE;
    }
    if let Some(bid) = c.buffer_id() {
      flags |= CqeFlags::HAS_BUF_ID;
      aux = u32::from(bid);
    }
    out.push(Cqe { id, result, flags, aux });
  }

  fn reap_completion(
    &mut self,
    c: Completion,
    done: Option<&mut Completions<'_>>,
  ) {
    Self::reap_cqe(
      &mut self.pending,
      &mut self.pending_count,
      &mut self.scratch_pool,
      c,
      done,
    );
  }

  fn drain_cq(
    &mut self,
    mut done: Option<&mut Completions<'_>>,
  ) -> Result<usize> {
    let mut total = 0usize;
    loop {
      let Self {
        ring: Some(ring), pending, pending_count, scratch_pool, ..
      } = self
      else {
        panic!("IoUring::init must be called before operations");
      };
      total += ring.drain_ready(|c| {
        Self::reap_cqe(
          pending,
          pending_count,
          scratch_pool,
          c,
          done.as_deref_mut(),
        );
      });
      if !ring.cq_needs_enter() {
        break;
      }
      let Some(c) = ring.try_wait().map_err(|e| from_os_code(e.raw()))? else {
        break;
      };
      total += 1;
      Self::reap_cqe(
        pending,
        pending_count,
        scratch_pool,
        c,
        done.as_deref_mut(),
      );
    }
    Ok(total)
  }

  fn ensure_sq_space(
    &mut self,
    needed: usize,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    if self.ring_mut().sq_space_left() >= needed {
      return Ok(());
    }
    self.ring_mut().submit().map_err(|e| from_os_code(e.raw()))?;
    self.needs_submit = false;
    let _ = self.drain_cq(Some(done))?;
    if self.ring_mut().sq_space_left() < needed {
      return Err(from_os_code(libc::EBUSY));
    }
    Ok(())
  }

  fn is_immediate_only(&self, sub: &Submission<'_>) -> bool {
    if sub.link != Link::None {
      return false;
    }
    match &sub.op {
      SysOp::ReadlinkAt { .. }
      | SysOp::ReadDir { .. }
      | SysOp::GetCwd { .. }
      | SysOp::SetTimes { .. }
      | SysOp::Spawn { .. }
      | SysOp::SockName { .. } => true,
      SysOp::Ftruncate { fd: OpTarget::Os(_), .. } => !self.ftruncate_supported,
      SysOp::Socket { .. } if sub.target_slot.is_none() => {
        !self.socket_supported
      }
      SysOp::Bind { fd: OpTarget::Os(_), .. }
      | SysOp::Listen { fd: OpTarget::Os(_), .. } => {
        !self.bind_listen_supported
      }
      _ => false,
    }
  }

  fn exec_immediate(
    &mut self,
    sub: &Submission<'_>,
    done: &mut Completions<'_>,
  ) {
    let (raw_res, creates_fd) = Self::run_immediate_op(&sub.op);
    self.immediate_ready = true;
    let result = if creates_fd && raw_res >= 0 {
      Ok(from_raw_fd_val(raw_res as RawFd).0 as usize)
    } else {
      decode_raw_result(raw_res)
    };
    done.push(Cqe { id: sub.id, result, flags: CqeFlags::empty(), aux: 0 });
  }

  fn run_immediate_op(op: &SysOp<'_>) -> (isize, bool) {
    match op {
      SysOp::ReadlinkAt { dir, path, buf } => {
        (unix_ops::readlinkat(*dir, path, buf), false)
      }
      SysOp::ReadDir { fd, buf } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => {
          // SAFETY: `buf` is uniquely owned by this submission until CQE.
          let buf_mut = unsafe { &mut *buf.as_mut_ptr() };
          (unix_ops::read_dir(raw_fd, buf_mut, Self::read_dir_entries), false)
        }
        Err(code) => (code, false),
      },
      SysOp::GetCwd { buf } => (unix_ops::getcwd(buf), false),
      SysOp::SetTimes { target, accessed, modified } => {
        if !is_valid_file_time(*accessed) || !is_valid_file_time(*modified) {
          (-(libc::EINVAL as isize), false)
        } else {
          (unix_ops::set_times(*target, *accessed, *modified), false)
        }
      }
      SysOp::Spawn { program, args, env } => {
        (unix_ops::spawn(program, args, *env), false)
      }
      SysOp::SockName { fd, peer, out } => {
        (crate::sockaddr::exec_sock_name(*fd, *peer, out.as_mut_ptr()), false)
      }
      other => Self::run_fallback_op(other),
    }
  }

  fn run_fallback_op(op: &SysOp<'_>) -> (isize, bool) {
    match op {
      SysOp::Ftruncate { fd, len } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => (unix_ops::ftruncate(raw_fd, *len), false),
        Err(code) => (code, false),
      },
      SysOp::Socket { domain, ty, proto } => {
        match sockaddr::socket_to_raw(*domain, *ty, *proto) {
          Ok((d, t, p)) => {
            (syscall!(raw socket(d, t | libc::SOCK_CLOEXEC, p)), true)
          }
          Err(err) => {
            (-(err.raw_os_error().unwrap_or(libc::EINVAL) as isize), false)
          }
        }
      }
      SysOp::Bind { fd, addr } => {
        match (unix_ops::resolve_fd(*fd), net_addr_to_storage(*addr)) {
          (Ok(raw_fd), Ok((st, len))) => (
            syscall!(raw bind(raw_fd, (&st as *const Storage).cast(), len)),
            false,
          ),
          (Err(code), _) => (code, false),
          (_, Err(err)) => {
            (-(err.raw_os_error().unwrap_or(libc::EINVAL) as isize), false)
          }
        }
      }
      SysOp::Listen { fd, backlog } => match unix_ops::resolve_fd(*fd) {
        Ok(raw_fd) => (syscall!(raw listen(raw_fd, *backlog)), false),
        Err(code) => (code, false),
      },
      _ => (-(libc::ENOTSUP as isize), false),
    }
  }

  fn lower_rw_slices(bufs: &[BufSlice<'_>]) -> Box<[libc::iovec]> {
    bufs
      .iter()
      .map(|b| libc::iovec {
        iov_base: b.as_ptr().cast_mut().cast(),
        iov_len: b.len(),
      })
      .collect::<Vec<_>>()
      .into_boxed_slice()
  }

  fn lower_rw_slices_mut(bufs: &[BufSliceMut<'_>]) -> Box<[libc::iovec]> {
    bufs
      .iter()
      .map(|b| libc::iovec {
        iov_base: b.as_mut_ptr().cast(),
        iov_len: b.len(),
      })
      .collect::<Vec<_>>()
      .into_boxed_slice()
  }

  fn build_entry(
    &mut self,
    sub: &Submission<'_>,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    let link_sqe = Self::link_flags(sub.link);
    let target_slot = sub.target_slot.map(|s| s.as_raw());
    match &sub.op {
      SysOp::Nop => Ok((
        Nop::new().build(),
        link_sqe,
        PendingEntry {
          creates_os_fd: false,
          is_link_timeout: false,
          is_multishot: false,
          scratch: Scratch::None,
        },
      )),
      SysOp::Read { fd, bufs, offset, .. } => {
        self.build_read(*fd, bufs, *offset, link_sqe)
      }
      SysOp::Write { fd, bufs, offset, flags } => {
        self.build_write(*fd, bufs, *offset, *flags, link_sqe)
      }
      SysOp::Recv { fd, bufs, from, flags } => {
        let from_out = from.as_ref().map(|r| r.as_mut_ptr());
        self.build_recv(*fd, bufs, from_out, *flags, link_sqe)
      }
      SysOp::Send { fd, bufs, to, flags } => {
        self.build_send(*fd, bufs, *to, *flags, sub.link, link_sqe)
      }
      other => self.build_misc_entry(other, target_slot, link_sqe),
    }
  }

  fn build_read(
    &self,
    fd: OpTarget,
    bufs: &[BufSliceMut<'_>],
    offset: Option<u64>,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    if !is_valid_file_offset(offset) {
      return Err(from_os_code(libc::EINVAL));
    }
    let (raw_fd, fd_flag) = Self::sqe_target(fd);
    if self.single_rw
      && bufs.len() == 1
      && let Ok(len) = u32::try_from(bufs[0].len())
    {
      let entry = Read::new(raw_fd, bufs[0].as_mut_ptr(), len)
        .offset(Self::io_offset(offset))
        .build();
      return Ok((
        entry,
        fd_flag | link_sqe,
        PendingEntry {
          creates_os_fd: false,
          is_link_timeout: false,
          is_multishot: false,
          scratch: Scratch::None,
        },
      ));
    }
    let count =
      u32::try_from(bufs.len()).map_err(|_| from_os_code(libc::EINVAL))?;
    let iov = Self::lower_rw_slices_mut(bufs);
    let entry = Readv::new(raw_fd, iov.as_ptr(), count)
      .offset(Self::io_offset(offset))
      .build();
    Ok((
      entry,
      fd_flag | link_sqe,
      PendingEntry {
        creates_os_fd: false,
        is_link_timeout: false,
        is_multishot: false,
        scratch: Scratch::Iovecs(iov),
      },
    ))
  }

  fn build_write(
    &self,
    fd: OpTarget,
    bufs: &[BufSlice<'_>],
    offset: Option<u64>,
    flags: crate::backend::sys::WriteFlags,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    if !is_valid_file_offset(offset) {
      return Err(from_os_code(libc::EINVAL));
    }
    let (raw_fd, fd_flag) = Self::sqe_target(fd);
    let rw_fl = write_flags(flags);
    if self.single_rw
      && bufs.len() == 1
      && let Ok(len) = u32::try_from(bufs[0].len())
    {
      let entry = Write::new(raw_fd, bufs[0].as_ptr(), len)
        .offset(Self::io_offset(offset))
        .rw_flags(rw_fl)
        .build();
      return Ok((
        entry,
        fd_flag | link_sqe,
        PendingEntry {
          creates_os_fd: false,
          is_link_timeout: false,
          is_multishot: false,
          scratch: Scratch::None,
        },
      ));
    }
    let count =
      u32::try_from(bufs.len()).map_err(|_| from_os_code(libc::EINVAL))?;
    let iov = Self::lower_rw_slices(bufs);
    let entry = Writev::new(raw_fd, iov.as_ptr(), count)
      .offset(Self::io_offset(offset))
      .rw_flags(rw_fl)
      .build();
    Ok((
      entry,
      fd_flag | link_sqe,
      PendingEntry {
        creates_os_fd: false,
        is_link_timeout: false,
        is_multishot: false,
        scratch: Scratch::Iovecs(iov),
      },
    ))
  }

  fn build_recv(
    &mut self,
    fd: OpTarget,
    bufs: &[BufSliceMut<'_>],
    from_out: Option<*mut Option<NetAddr>>,
    flags: crate::backend::sys::RecvFlags,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    let (raw_fd, fd_flag) = Self::sqe_target(fd);
    let os_fl = recv_flags(flags);
    if self.single_socket
      && bufs.len() == 1
      && from_out.is_none()
      && let Ok(len) = u32::try_from(bufs[0].len())
    {
      let entry =
        Recv::new(raw_fd, bufs[0].as_mut_ptr(), len).flags(os_fl).build();
      return Ok((
        entry,
        fd_flag | link_sqe,
        PendingEntry {
          creates_os_fd: false,
          is_link_timeout: false,
          is_multishot: false,
          scratch: Scratch::None,
        },
      ));
    }
    let mut box_msg = self.scratch_pool.take_msg();
    box_msg.set_iovs(bufs.iter().map(|b| libc::iovec {
      iov_base: b.as_mut_ptr().cast(),
      iov_len: b.len(),
    }));
    box_msg.storage = sockaddr::zeroed_storage();
    box_msg.addr_len = mem::size_of::<Storage>() as SockLen;
    box_msg.from_out = from_out;
    if from_out.is_some() {
      box_msg.hdr.msg_name = (&mut box_msg.storage as *mut Storage).cast();
      box_msg.hdr.msg_namelen = box_msg.addr_len;
    }
    let entry =
      RecvMsg::new(raw_fd, &mut box_msg.hdr).flags(os_fl as u32).build();
    Ok((
      entry,
      fd_flag | link_sqe,
      PendingEntry {
        creates_os_fd: false,
        is_link_timeout: false,
        is_multishot: false,
        scratch: Scratch::Msg(box_msg),
      },
    ))
  }

  fn build_send(
    &mut self,
    fd: OpTarget,
    bufs: &[BufSlice<'_>],
    to: Option<NetAddr>,
    flags: SendFlags,
    link: Link,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    let (raw_fd, fd_flag) = Self::sqe_target(fd);
    let mut os_fl = send_flags(flags);
    if link == Link::Soft {
      os_fl |= libc::MSG_WAITALL;
    }
    if self.single_socket
      && bufs.len() == 1
      && to.is_none()
      && let Ok(len) = u32::try_from(bufs[0].len())
    {
      let entry = Send::new(raw_fd, bufs[0].as_ptr(), len).flags(os_fl).build();
      return Ok((
        entry,
        fd_flag | link_sqe,
        PendingEntry {
          creates_os_fd: false,
          is_link_timeout: false,
          is_multishot: false,
          scratch: Scratch::None,
        },
      ));
    }
    let (storage, addr_len) = match to {
      Some(addr) => net_addr_to_storage(addr)?,
      None => (sockaddr::zeroed_storage(), 0),
    };
    let mut box_msg = self.scratch_pool.take_msg();
    box_msg.set_iovs(bufs.iter().map(|b| libc::iovec {
      iov_base: b.as_ptr().cast_mut().cast(),
      iov_len: b.len(),
    }));
    box_msg.storage = storage;
    box_msg.addr_len = addr_len;
    box_msg.from_out = None;
    if to.is_some() {
      box_msg.hdr.msg_name = (&mut box_msg.storage as *mut Storage).cast();
      box_msg.hdr.msg_namelen = box_msg.addr_len;
    }
    let entry = SendMsg::new(raw_fd, &box_msg.hdr).flags(os_fl as u32).build();
    Ok((
      entry,
      fd_flag | link_sqe,
      PendingEntry {
        creates_os_fd: false,
        is_link_timeout: false,
        is_multishot: false,
        scratch: Scratch::Msg(box_msg),
      },
    ))
  }

  fn build_misc_entry(
    &mut self,
    op: &SysOp<'_>,
    target_slot: Option<u32>,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    match op {
      SysOp::Fsync { fd, data_only } => {
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        let mut e = Fsync::new(raw_fd);
        if *data_only {
          e = e.flags(FsyncFlags::DATASYNC);
        }
        Ok((e.build(), fd_flag | link_sqe, PendingEntry::plain()))
      }
      SysOp::Ftruncate { fd, len } => {
        if !is_valid_file_offset(Some(*len)) {
          return Err(from_os_code(libc::EINVAL));
        }
        if !self.ftruncate_supported {
          return Err(Error::unsupported());
        }
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        Ok((
          Ftruncate::new(raw_fd, *len).build(),
          fd_flag | link_sqe,
          PendingEntry::plain(),
        ))
      }
      SysOp::Socket { domain, ty, proto } => {
        if !self.socket_supported {
          return Err(Error::unsupported());
        }
        let (d, t, p) = sockaddr::socket_to_raw(*domain, *ty, *proto)?;
        let sock_ty =
          if target_slot.is_some() { t } else { t | libc::SOCK_CLOEXEC };
        let entry = Socket::new(d, sock_ty, p).file_index(target_slot).build();
        Ok((
          entry,
          link_sqe,
          PendingEntry::os_fd(target_slot.is_none(), Scratch::None),
        ))
      }
      SysOp::Bind { fd, addr } => {
        if !self.bind_listen_supported {
          return Err(Error::unsupported());
        }
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        let (storage, len) = net_addr_to_storage(*addr)?;
        let box_addr = self.scratch_pool.take_addr(storage, len);
        let entry = Bind::new(
          raw_fd,
          (&box_addr.storage as *const Storage).cast(),
          box_addr.len,
        )
        .build();
        Ok((
          entry,
          fd_flag | link_sqe,
          PendingEntry::with_scratch(Scratch::Addr(box_addr)),
        ))
      }
      other => self.build_path_or_net_entry(other, target_slot, link_sqe),
    }
  }

  fn build_path_or_net_entry(
    &mut self,
    op: &SysOp<'_>,
    target_slot: Option<u32>,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    match op {
      SysOp::Listen { fd, backlog } => {
        if !self.bind_listen_supported {
          return Err(Error::unsupported());
        }
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        Ok((
          Listen::new(raw_fd, *backlog).build(),
          fd_flag | link_sqe,
          PendingEntry::plain(),
        ))
      }
      SysOp::Connect { fd, addr } => {
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        let (storage, len) = net_addr_to_storage(*addr)?;
        let box_addr = self.scratch_pool.take_addr(storage, len);
        let entry = Connect::new(
          raw_fd,
          (&box_addr.storage as *const Storage).cast(),
          box_addr.len,
        )
        .build();
        Ok((
          entry,
          fd_flag | link_sqe,
          PendingEntry::with_scratch(Scratch::Addr(box_addr)),
        ))
      }
      SysOp::Accept { fd, peer } => {
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        let peer_out = peer.as_ref().map(|r| r.as_mut_ptr());
        let mut box_acc = self.scratch_pool.take_accept(peer_out);
        let acc_fl = if target_slot.is_some() { 0 } else { libc::SOCK_CLOEXEC };
        let entry = Accept::new(
          raw_fd,
          (&mut box_acc.storage as *mut Storage).cast(),
          &mut box_acc.len,
        )
        .flags(acc_fl)
        .file_index(target_slot)
        .build();
        Ok((
          entry,
          fd_flag | link_sqe,
          PendingEntry::os_fd(target_slot.is_none(), Scratch::Accept(box_acc)),
        ))
      }
      SysOp::Shutdown { fd, how } => {
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        let h = match how {
          ShutdownHow::Read => libc::SHUT_RD,
          ShutdownHow::Write => libc::SHUT_WR,
          ShutdownHow::Both => libc::SHUT_RDWR,
        };
        Ok((
          Shutdown::new(raw_fd, h).build(),
          fd_flag | link_sqe,
          PendingEntry::plain(),
        ))
      }
      other => self.build_fs_or_multi_entry(other, target_slot, link_sqe),
    }
  }

  fn build_fs_or_multi_entry(
    &mut self,
    op: &SysOp<'_>,
    target_slot: Option<u32>,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    match op {
      SysOp::OpenAt { dir, path, flags, mode } => {
        let mut bits = open_flags(*flags)?;
        if target_slot.is_some() {
          bits &= !libc::O_CLOEXEC;
        }
        let entry = OpenAt::new(to_raw_fd(*dir), path.as_ptr())
          .flags(bits)
          .mode(file_mode(*mode))
          .file_index(target_slot)
          .build();
        Ok((
          entry,
          link_sqe,
          PendingEntry::os_fd(target_slot.is_none(), Scratch::None),
        ))
      }
      SysOp::Stat { target, out } => {
        let (dir_fd, fd_flag, path_ptr, fl) = match target {
          PathOrFd::Path { dir, path, follow_symlinks } => (
            to_raw_fd(*dir),
            SqeFlags::NONE,
            path.as_ptr(),
            if *follow_symlinks { 0 } else { libc::AT_SYMLINK_NOFOLLOW },
          ),
          PathOrFd::Fd(OpTarget::Fixed(_)) => {
            return Err(Error::unsupported());
          }
          PathOrFd::Fd(OpTarget::Os(raw)) => {
            (to_raw_fd(*raw), SqeFlags::NONE, c"".as_ptr(), libc::AT_EMPTY_PATH)
          }
        };
        let mut box_st = self.scratch_pool.take_statx(out.as_mut_ptr());
        let entry = Statx::new(dir_fd, path_ptr, &raw mut box_st.statx)
          .flags(fl)
          .mask(STATX_BASIC_STATS)
          .build();
        Ok((
          entry,
          fd_flag | link_sqe,
          PendingEntry::with_scratch(Scratch::Statx(box_st)),
        ))
      }
      SysOp::MkdirAt { dir, path, mode } => Ok((
        MkDirAt::new(to_raw_fd(*dir), path.as_ptr())
          .mode(file_mode(*mode))
          .build(),
        link_sqe,
        PendingEntry::plain(),
      )),
      SysOp::UnlinkAt { dir, path, kind } => {
        let fl = match kind {
          UnlinkKind::File => 0,
          UnlinkKind::Directory => libc::AT_REMOVEDIR,
        };
        Ok((
          UnlinkAt::new(to_raw_fd(*dir), path.as_ptr()).flags(fl).build(),
          link_sqe,
          PendingEntry::plain(),
        ))
      }
      other => self.build_link_or_special_entry(other, link_sqe),
    }
  }

  fn build_link_or_special_entry(
    &mut self,
    op: &SysOp<'_>,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    match op {
      SysOp::RenameAt { old_dir, old_path, new_dir, new_path } => Ok((
        RenameAt::new(
          to_raw_fd(*old_dir),
          old_path.as_ptr(),
          to_raw_fd(*new_dir),
          new_path.as_ptr(),
        )
        .build(),
        link_sqe,
        PendingEntry::plain(),
      )),
      SysOp::LinkAt { kind, source_dir, source_path, new_dir, new_path } => {
        let entry = match kind {
          LinkKind::Hard => LinkAt::new(
            to_raw_fd(*source_dir),
            source_path.as_ptr(),
            to_raw_fd(*new_dir),
            new_path.as_ptr(),
          )
          .build(),
          LinkKind::Soft => SymlinkAt::new(
            to_raw_fd(*new_dir),
            source_path.as_ptr(),
            new_path.as_ptr(),
          )
          .build(),
        };
        Ok((entry, link_sqe, PendingEntry::plain()))
      }
      SysOp::CloseFixed { slot } => Ok((
        Close::new(0).file_index(Some(slot.as_raw())).build(),
        link_sqe,
        PendingEntry::plain(),
      )),
      SysOp::LinkTimeout { duration } => {
        let ts = self.scratch_pool.take_ts(*duration);
        Ok((
          LinkTimeout::new(&*ts).build(),
          link_sqe,
          PendingEntry {
            creates_os_fd: false,
            is_link_timeout: true,
            is_multishot: false,
            scratch: Scratch::Timespec(ts),
          },
        ))
      }
      other => self.build_multishot_entry(other, link_sqe),
    }
  }

  fn build_multishot_entry(
    &self,
    op: &SysOp<'_>,
    link_sqe: SqeFlags,
  ) -> core::result::Result<(Entry, SqeFlags, PendingEntry), Error> {
    match op {
      SysOp::AcceptMulti { fd, allocate_fixed } => {
        if *allocate_fixed && !self.alloc_range_enabled {
          return Err(Error::unsupported());
        }
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        let acc_fl = if *allocate_fixed { 0 } else { libc::SOCK_CLOEXEC };
        let entry = AcceptMulti::new(raw_fd)
          .allocate_file_index(*allocate_fixed)
          .flags(acc_fl)
          .build();
        Ok((
          entry,
          fd_flag | link_sqe,
          PendingEntry {
            creates_os_fd: !*allocate_fixed,
            is_link_timeout: false,
            is_multishot: true,
            scratch: Scratch::None,
          },
        ))
      }
      SysOp::RecvMulti { fd, buf_group, flags } => {
        let (raw_fd, fd_flag) = Self::sqe_target(*fd);
        let entry =
          RecvMulti::new(raw_fd, *buf_group).flags(recv_flags(*flags)).build();
        Ok((
          entry,
          fd_flag | link_sqe,
          PendingEntry {
            creates_os_fd: false,
            is_link_timeout: false,
            is_multishot: true,
            scratch: Scratch::None,
          },
        ))
      }
      _ => Err(Error::unsupported()),
    }
  }

  fn push_built_sqe(
    &mut self,
    id: OpId,
    entry: Entry,
    sqe_flags: SqeFlags,
    pending: PendingEntry,
    done: &mut Completions<'_>,
  ) {
    let ud = u64::from(id.0);
    assert_ne!(ud, CANCEL_USER_DATA);
    // SAFETY: `pending` keeps scratch memory pinned on the heap until CQE,
    // and caller keeps DMA payload buffers pinned until CQE.
    let res = unsafe { self.ring_mut().push_with_flags(entry, ud, sqe_flags) };
    match res {
      Ok(()) => {
        self.set_pending(id, pending);
        self.needs_submit = true;
      }
      Err(e) => {
        self.scratch_pool.recycle(pending.scratch);
        self.immediate_ready = true;
        done.push(Cqe::err(id, from_os_code(e.raw())));
      }
    }
  }

  fn submit_single(
    &mut self,
    sub: &Submission<'_>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    if self.is_immediate_only(sub) {
      self.exec_immediate(sub, done);
      return Ok(());
    }
    let (entry, sqe_flags, pending) = match self.build_entry(sub) {
      Ok(triple) => triple,
      Err(err) => {
        self.immediate_ready = true;
        done.push(Cqe::err(sub.id, err));
        return Ok(());
      }
    };
    self.ensure_sq_space(1, done)?;
    self.push_built_sqe(sub.id, entry, sqe_flags, pending, done);
    Ok(())
  }

  fn submit_run(
    &mut self,
    run: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let mut built = mem::take(&mut self.built_run);
    built.clear();
    for (idx, sub) in run.iter().enumerate() {
      match self.build_entry(sub) {
        Ok(triple) => built.push((sub.id, triple)),
        Err(err) => {
          self.fail_unpushed_run(run, idx, err, &mut built, done);
          self.built_run = built;
          return Ok(());
        }
      }
    }
    if let Err(err) = self.ensure_sq_space(built.len(), done) {
      for (_, (_, _, pending)) in built.drain(..) {
        self.scratch_pool.recycle(pending.scratch);
      }
      self.built_run = built;
      return Err(err);
    }
    for (id, (entry, sqe_flags, pending)) in built.drain(..) {
      self.push_built_sqe(id, entry, sqe_flags, pending, done);
    }
    self.built_run = built;
    Ok(())
  }

  fn fail_unpushed_run(
    &mut self,
    run: &[Submission<'_>],
    failed_idx: usize,
    err: Error,
    built: &mut Vec<BuiltEntry>,
    done: &mut Completions<'_>,
  ) {
    for (_, (_, _, pending)) in built.drain(..) {
      self.scratch_pool.recycle(pending.scratch);
    }
    for (i, sub) in run.iter().enumerate() {
      self.immediate_ready = true;
      let e = if i == failed_idx { err } else { from_os_code(libc::ECANCELED) };
      done.push(Cqe::err(sub.id, e));
    }
  }

  unsafe fn drop_read_dir_state(state: *mut ()) {
    if !state.is_null() {
      // SAFETY: `state` was allocated via `Box::into_raw(Box::<ReadDirState>::new(..))`.
      unsafe { drop(Box::from_raw(state.cast::<ReadDirState>())) };
    }
  }

  fn refill_read_dir_state(
    fd: RawFd,
    state: &mut ReadDirState,
  ) -> io::Result<()> {
    if state.eof || state.buf.is_empty() {
      return Ok(());
    }
    state.cursor = 0;
    // SAFETY: `state.buf` is valid writable storage for `SYS_getdents64`.
    let nread = unsafe {
      libc::syscall(
        libc::SYS_getdents64,
        fd,
        state.buf.as_mut_ptr().cast::<libc::c_void>(),
        state.buf.len(),
      )
    };
    if nread < 0 {
      return Err(io::Error::last_os_error());
    }
    state.filled = nread as usize;
    state.eof = state.filled == 0;
    Ok(())
  }

  fn current_dirent(
    state: &ReadDirState,
  ) -> io::Result<Option<CurrentDirent<'_>>> {
    if state.cursor == state.filled {
      return Ok(None);
    }
    let rem = &state.buf[state.cursor..state.filled];
    if rem.len() < LINUX_DIRENT64_NAME_OFFSET {
      return Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "short linux_dirent64 record",
      ));
    }
    // SAFETY: `rem.len() >= 19` guarantees bytes `0..8` and `16..18` are in bounds.
    let ino = unsafe { ptr::read_unaligned(rem.as_ptr().cast::<u64>()) };
    // SAFETY: as above.
    let reclen =
      unsafe { ptr::read_unaligned(rem.as_ptr().add(16).cast::<u16>()) }
        as usize;
    let dtype = rem[18];
    if reclen < LINUX_DIRENT64_NAME_OFFSET || reclen > rem.len() {
      return Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid linux_dirent64 reclen",
      ));
    }
    let name_field = &rem[LINUX_DIRENT64_NAME_OFFSET..reclen];
    let name_len =
      name_field.iter().position(|&b| b == 0).unwrap_or(name_field.len());
    Ok(Some((ino, dtype, reclen, &name_field[..name_len])))
  }

  fn read_dir_entries(
    fd: RawFd,
    opaque: &mut *mut (),
    opaque_drop: &mut Option<OpaqueDropFn>,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    let had_state = !opaque.is_null();
    let mut local =
      (!had_state).then(|| ReadDirState::with_capacity(raw.len()));
    let state = match local.as_mut() {
      Some(s) => s,
      // SAFETY: `opaque` points to a live `ReadDirState` owned by `ReadDirBuf`.
      None => unsafe { &mut *opaque.cast::<ReadDirState>() },
    };
    state.ensure_capacity(raw.len());
    match Self::read_dir_fill(fd, state, raw, out) {
      Ok(entries) => {
        if entries.eof {
          if had_state {
            let ptr = mem::replace(opaque, ptr::null_mut());
            *opaque_drop = None;
            // SAFETY: `ptr` was created via `Box::into_raw`.
            unsafe { drop(Box::from_raw(ptr.cast::<ReadDirState>())) };
          }
        } else if let Some(s) = local.take() {
          *opaque = Box::into_raw(Box::new(s)).cast();
          // SAFETY: `drop_read_dir_state` frees `ReadDirState` once on drop.
          *opaque_drop =
            Some(unsafe { OpaqueDrop::new(Self::drop_read_dir_state) });
        }
        Ok(entries)
      }
      Err(err) => {
        if had_state && !(*opaque).is_null() {
          let ptr = mem::replace(opaque, ptr::null_mut());
          *opaque_drop = None;
          // SAFETY: `ptr` was created via `Box::into_raw`.
          unsafe { drop(Box::from_raw(ptr.cast::<ReadDirState>())) };
        }
        Err(err)
      }
    }
  }

  fn read_dir_fill(
    fd: RawFd,
    state: &mut ReadDirState,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    let mut written = 0usize;
    let mut raw_written = 0usize;
    while written < out.len() && raw_written < raw.len() {
      if state.cursor == state.filled {
        Self::refill_read_dir_state(fd, state)?;
        if state.cursor == state.filled {
          break;
        }
      }
      let Some((ino, dtype, reclen, name)) = Self::current_dirent(state)?
      else {
        break;
      };
      if name == b"." || name == b".." {
        state.cursor += reclen;
        continue;
      }
      if raw_written + name.len() > raw.len() {
        break;
      }
      raw[raw_written..raw_written + name.len()].copy_from_slice(name);
      out[written] = DirEntryRef {
        name_offset: raw_written as u32,
        name_len: name.len() as u16,
        file_type: file_type_from_dirent_dtype(dtype),
        ino: Some(ino),
      };
      raw_written += name.len();
      written += 1;
      state.cursor += reclen;
    }
    Ok(ReadDirResult {
      entries: written,
      raw_written,
      eof: state.eof && state.cursor == state.filled,
    })
  }
  fn mmap_buf_ring(ring_entries: u32) -> Result<(NonNull<IoUringBuf>, usize)> {
    let mmap_len = (ring_entries as usize) * mem::size_of::<IoUringBuf>();
    // SAFETY: anonymous private `mmap` allocates zeroed page-aligned memory.
    let raw_ptr = unsafe {
      libc::mmap(
        ptr::null_mut(),
        mmap_len,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1,
        0,
      )
    };
    if raw_ptr == libc::MAP_FAILED {
      return Err(last_os_error());
    }
    match NonNull::new(raw_ptr.cast::<IoUringBuf>()) {
      Some(ptr) => Ok((ptr, mmap_len)),
      None => {
        // SAFETY: `raw_ptr` came from `mmap`.
        unsafe { libc::munmap(raw_ptr, mmap_len) };
        Err(from_os_code(libc::ENOMEM))
      }
    }
  }

  fn wait_indefinite(&mut self, done: &mut Completions<'_>) -> Result<()> {
    if self.pending_count == 0 && !self.needs_submit {
      return Ok(());
    }
    if self.needs_submit {
      loop {
        match self.ring_mut().submit_and_wait(1) {
          Ok(_) => break,
          Err(e) if e.raw() == libc::EINTR => {}
          Err(e) => return Err(from_os_code(e.raw())),
        }
      }
      self.needs_submit = false;
      let _ = self.drain_cq(Some(done))?;
    } else {
      let c = loop {
        match self.ring_mut().wait() {
          Ok(c) => break c,
          Err(e) if e.raw() == libc::EINTR => {}
          Err(e) => return Err(from_os_code(e.raw())),
        }
      };
      self.reap_completion(c, Some(done));
      let _ = self.drain_cq(Some(done))?;
    }
    Ok(())
  }

  fn wait_timeout_retry(
    &mut self,
    dur: Duration,
  ) -> Result<Option<Completion>> {
    let started = StdInstant::now();
    loop {
      let remaining = dur.saturating_sub(started.elapsed());
      let res = if self.needs_submit {
        self.ring_mut().submit_and_wait_timeout(remaining)
      } else {
        self.ring_mut().wait_timeout(remaining)
      };
      match res {
        Ok(c) => {
          self.needs_submit = false;
          return Ok(c);
        }
        Err(e) if e.raw() == libc::EINTR => {}
        Err(e) => return Err(from_os_code(e.raw())),
      }
    }
  }
}

impl BufRings for IoUring {
  unsafe fn register_buf_ring(
    &mut self,
    group: u16,
    base: *mut u8,
    buf_size: u32,
    count: u16,
  ) -> Result<()> {
    if count == 0 || count > 32_768 {
      return Err(from_os_code(libc::EINVAL));
    }
    let ring_entries = u32::from(count).next_power_of_two();
    if ring_entries > 32_768 {
      return Err(from_os_code(libc::EINVAL));
    }
    let (ring_ptr, mmap_len) = Self::mmap_buf_ring(ring_entries)?;
    let reg = IoUringBufReg {
      ring_addr: ring_ptr.as_ptr() as usize as u64,
      ring_entries,
      bgid: group,
      flags: 0,
      resv: [0; 3],
    };
    let ring_fd = self.ring_mut().ring_fd();
    // SAFETY: `reg` points to page-aligned `mmap`ped ring memory of `ring_entries` slots.
    let rc = unsafe {
      libc::syscall(
        libc::SYS_io_uring_register,
        ring_fd,
        IORING_REGISTER_PBUF_RING,
        &raw const reg,
        1u32,
      )
    };
    if rc < 0 {
      let err = last_os_error();
      // SAFETY: `ring_ptr` was allocated with `mmap` of size `mmap_len`.
      unsafe { libc::munmap(ring_ptr.as_ptr().cast(), mmap_len) };
      return Err(err);
    }
    let mut entry = BufRingEntry {
      group,
      ptr: ring_ptr,
      mmap_len,
      mask: (ring_entries - 1) as u16,
      tail: 0,
    };
    for bid in 0..count {
      // SAFETY: `base` points to `count * buf_size` live bytes per trait contract.
      let buf_ptr = unsafe { base.add(usize::from(bid) * (buf_size as usize)) };
      // SAFETY: `entry` has `ring_entries >= count` slots.
      unsafe { entry.write_slot(bid, buf_ptr, buf_size) };
    }
    entry.publish_tail();
    self.buf_rings.push(entry);
    Ok(())
  }

  unsafe fn replenish_buf(
    &mut self,
    group: u16,
    buf_id: u16,
    ptr: *mut u8,
    len: u32,
  ) {
    if let Some(entry) = self.buf_rings.iter_mut().find(|e| e.group == group) {
      // SAFETY: `ptr` and `buf_id` belong to `group`'s slab per trait contract.
      unsafe { entry.write_slot(buf_id, ptr, len) };
      entry.publish_tail();
    }
  }

  fn unregister_buf_ring(&mut self, group: u16) -> Result<()> {
    let Some(pos) = self.buf_rings.iter().position(|e| e.group == group) else {
      return Err(from_os_code(libc::ENOENT));
    };
    let entry = self.buf_rings.remove(pos);
    let reg = IoUringBufReg {
      ring_addr: 0,
      ring_entries: 0,
      bgid: group,
      flags: 0,
      resv: [0; 3],
    };
    let ring_fd = self.ring_mut().ring_fd();
    // SAFETY: unregisters `group` before unmapping its ring header.
    let rc = unsafe {
      libc::syscall(
        libc::SYS_io_uring_register,
        ring_fd,
        IORING_UNREGISTER_PBUF_RING,
        &raw const reg,
        1u32,
      )
    };
    // SAFETY: kernel unregistration finished, so unmapping `entry.ptr` is safe.
    unsafe { libc::munmap(entry.ptr.as_ptr().cast(), entry.mmap_len) };
    if rc < 0 { Err(last_os_error()) } else { Ok(()) }
  }
}

impl IoBackend for IoUring {
  fn init(&mut self, cap: usize, _alloc: AllocHandle) -> Result<()> {
    let sq_entries = (cap.clamp(16, 4096) as u32).next_power_of_two();
    let base = Params { sq_entries, ..Params::default() };
    let preferred = if self.deferred_completions {
      base.clone().deferred_taskrun()
    } else {
      base.clone().coop_taskrun()
    };
    let ring = LioUring::with_params(preferred)
      .or_else(|_| LioUring::with_params(base.clone().coop_taskrun()))
      .or_else(|_| LioUring::with_params(base))
      .map_err(|e| from_os_code(e.raw()))?;
    self.ring = Some(ring);
    self.pending.clear();
    self.pending.resize_with(cap, || None);
    self.pending_count = 0;
    self.built_run.reserve(16);
    self.needs_submit = false;
    self.immediate_ready = false;
    self.probe_and_register(cap);
    Ok(())
  }

  #[inline]
  fn now(&self) -> Instant {
    monotonic_now()
  }

  #[inline]
  fn raw_close(&self) -> RawCloseFn {
    os_raw_close()
  }

  #[inline]
  fn capabilities(&self) -> Caps {
    self.caps
  }

  #[inline]
  fn buf_rings(&mut self) -> Option<&mut dyn BufRings> {
    Some(self)
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let mut i = 0;
    while i < batch.len() {
      if batch[i].link == Link::None {
        self.submit_single(&batch[i], done)?;
        i += 1;
      } else {
        let start = i;
        while i < batch.len() && batch[i].link != Link::None {
          i += 1;
        }
        if i < batch.len() {
          i += 1;
        }
        self.submit_run(&batch[start..i], done)?;
      }
    }
    if self.needs_submit
      && batch.iter().any(|s| matches!(s.op, SysOp::CloseFixed { .. }))
    {
      self.ring_mut().submit().map_err(|e| from_os_code(e.raw()))?;
      self.needs_submit = false;
      let _ = self.drain_cq(Some(done))?;
    }
    Ok(())
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let had_immediate = mem::replace(&mut self.immediate_ready, false);
    let before = done.len();
    let _ = self.drain_cq(Some(done))?;
    if (had_immediate || done.len() > before) && !self.needs_submit {
      return Ok(());
    }

    let effective_timeout = if had_immediate || done.len() > before {
      Some(Duration::ZERO)
    } else {
      timeout
    };

    match effective_timeout {
      Some(dur) if dur.is_zero() => {
        if self.needs_submit {
          self.ring_mut().submit().map_err(|e| from_os_code(e.raw()))?;
          self.needs_submit = false;
        }
        let _ = self.drain_cq(Some(done))?;
      }
      Some(dur) => {
        let first = self.wait_timeout_retry(dur)?;
        if let Some(c) = first {
          self.reap_completion(c, Some(done));
          let _ = self.drain_cq(Some(done))?;
        }
      }
      None => self.wait_indefinite(done)?,
    }
    Ok(())
  }

  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
    let has_pending =
      self.pending.get(id.0 as usize).is_some_and(Option::is_some);
    if !has_pending {
      return;
    }
    if self.ensure_sq_space(1, done).is_err() {
      return;
    }
    let entry = AsyncCancel::new(u64::from(id.0)).build();
    // SAFETY: `AsyncCancel` references no user pointers.
    if unsafe { self.ring_mut().push(entry, CANCEL_USER_DATA) }.is_ok() {
      if self.ring_mut().submit().is_ok() {
        self.needs_submit = false;
        let _ = self.drain_cq(Some(done));
      } else {
        self.needs_submit = true;
      }
    }
  }
}

impl Drop for IoUring {
  fn drop(&mut self) {
    if self.ring.is_none() {
      return;
    }
    let ids: Vec<u32> = self
      .pending
      .iter()
      .enumerate()
      .filter_map(|(idx, slot)| slot.as_ref().map(|_| idx as u32))
      .collect();
    for raw_id in ids {
      if self.ring_mut().sq_space_left() == 0 {
        let _ = self.ring_mut().submit();
        let _ = self.drain_cq(None);
      }
      let entry = AsyncCancel::new(u64::from(raw_id)).build();
      // SAFETY: `AsyncCancel` references no user pointers.
      if unsafe { self.ring_mut().push(entry, CANCEL_USER_DATA) }.is_ok() {
        self.needs_submit = true;
      }
    }
    if self.needs_submit {
      let _ = self.ring_mut().submit();
      self.needs_submit = false;
    }
    let deadline = StdInstant::now() + DRAIN_GRACE;
    while self.pending_count > 0 {
      let _ = self.drain_cq(None);
      if self.pending_count == 0 {
        break;
      }
      let Some(rem) = deadline.checked_duration_since(StdInstant::now()) else {
        break;
      };
      match self.ring_mut().wait_timeout(rem) {
        Ok(Some(c)) => self.reap_completion(c, None),
        _ => break,
      }
    }
    let groups: Vec<u16> = self.buf_rings.iter().map(|e| e.group).collect();
    for g in groups {
      let _ = self.unregister_buf_ring(g);
    }
  }
}
