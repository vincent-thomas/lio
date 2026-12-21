//! Deterministic `#![no_std]` [`ScriptedBackend`] for testing models, cancellation, and DMA safety under Miri.

#[cfg(any(feature = "alloc", test))]
use alloc_crate::vec::Vec;
use core::cell::RefCell;
use core::hint::black_box;
use core::net::Ipv4Addr;
use core::time::Duration;

use crate::alloc::{AllocDeque, AllocHandle, AllocRc, CoreVec};
use crate::backend::IoBackend;
use crate::backend::sys::{
  BufRings, CapFlags, Caps, Completions, Cqe, CqeFlags, FileStat, Link,
  NetAddr, OpId, OpMask, PathOrFd, ReadDirResult, Submission, SysOp,
};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::RawCloseFn;
use crate::time::Instant;

pub const POISON: u8 = 0xA5;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RecordedMeta {
  pub id: OpId,
  pub mask: OpMask,
  pub link: Link,
  pub target_slot: Option<crate::handle::FixedSlot>,
}

struct RecordedOp {
  meta: RecordedMeta,
  reads: CoreVec<(*const u8, usize)>,
  writes: CoreVec<(*mut u8, usize)>,
  stat_out: Option<*mut FileStat>,
  addr_out: Option<*mut Option<NetAddr>>,
  readdir_out: Option<*mut ReadDirResult>,
}

struct RingGroup {
  group: u16,
  base: *mut u8,
  buf_size: u32,
  count: u16,
  available: CoreVec<u16>,
}

struct Script {
  alloc: AllocHandle,
  init: Option<usize>,
  caps: Caps,
  now: Instant,
  pushed: CoreVec<OpId>,
  in_flight: CoreVec<RecordedOp>,
  cancelled: CoreVec<OpId>,
  ready: AllocDeque<Cqe>,
  rings: CoreVec<RingGroup>,
  auto: Option<Result<usize>>,
  bytes_read: usize,
  stuck: bool,
  no_poison: bool,
}

impl Script {
  fn new_in(alloc: AllocHandle) -> Self {
    Self {
      init: None,
      caps: Caps::NONE,
      now: Instant::ZERO,
      pushed: CoreVec::new_in(alloc.clone()),
      in_flight: CoreVec::new_in(alloc.clone()),
      cancelled: CoreVec::new_in(alloc.clone()),
      ready: AllocDeque::new_in(alloc.clone()),
      rings: CoreVec::new_in(alloc.clone()),
      auto: None,
      bytes_read: 0,
      stuck: false,
      no_poison: false,
      alloc,
    }
  }

  fn stop_cancelled(&mut self) {
    let old = core::mem::replace(
      &mut self.in_flight,
      CoreVec::new_in(self.alloc.clone()),
    );
    for rec in old {
      let id = rec.meta.id;
      if self.cancelled.contains(&id) {
        if !self.no_poison {
          // SAFETY: `rec` was still in flight, so the driver kept its memory pinned.
          unsafe { touch_op(&rec, false, &mut self.bytes_read) };
        }
        self.ready.push_back(Cqe::err(id, Error::cancelled()));
      } else {
        self.in_flight.push(rec);
      }
    }
  }
}

#[derive(Clone)]
pub struct ScriptedBackend {
  inner: AllocRc<RefCell<Script>>,
}

impl ScriptedBackend {
  #[cfg(test)]
  #[inline]
  pub(crate) fn new() -> Self {
    Self::new_in(crate::alloc::test_alloc())
  }

  pub fn new_in(alloc: AllocHandle) -> Self {
    Self {
      inner: AllocRc::new_in(
        RefCell::new(Script::new_in(alloc.clone())),
        alloc,
      ),
    }
  }

  #[cfg(test)]
  pub(crate) fn auto(result: Result<usize>) -> Self {
    Self::auto_in(result, crate::alloc::test_alloc())
  }

  pub fn auto_in(result: Result<usize>, alloc: AllocHandle) -> Self {
    let backend = Self::new_in(alloc);
    backend.inner.borrow_mut().auto = Some(result);
    backend
  }

  pub fn with_caps(self, caps: Caps) -> Self {
    self.inner.borrow_mut().caps = caps;
    self
  }

  /// # Safety
  ///
  /// Without buffer poisoning, any operation completed with `Ok(n)` must
  /// already have `n` initialized bytes in its destination buffer.
  pub unsafe fn without_poison(self) -> Self {
    self.inner.borrow_mut().no_poison = true;
    self
  }

  pub fn set_stuck(&self, stuck: bool) {
    self.inner.borrow_mut().stuck = stuck;
  }

  pub fn capacity(&self) -> Option<usize> {
    self.inner.borrow().init
  }

  #[cfg(test)]
  pub(crate) fn bytes_read(&self) -> usize {
    self.inner.borrow().bytes_read
  }

  #[cfg(any(feature = "alloc", test))]
  pub fn pushed(&self) -> Vec<OpId, AllocHandle> {
    let s = self.inner.borrow();
    let mut out = Vec::with_capacity_in(s.pushed.len(), s.alloc.clone());
    out.extend_from_slice(&s.pushed);
    out
  }

  #[cfg(any(feature = "alloc", test))]
  pub fn in_flight(&self) -> Vec<OpId, AllocHandle> {
    let s = self.inner.borrow();
    let mut out = Vec::with_capacity_in(s.in_flight.len(), s.alloc.clone());
    for rec in &s.in_flight {
      out.push(rec.meta.id);
    }
    out
  }

  #[cfg(any(feature = "alloc", test))]
  pub fn cancelled(&self) -> Vec<OpId, AllocHandle> {
    let s = self.inner.borrow();
    let mut out = Vec::with_capacity_in(s.cancelled.len(), s.alloc.clone());
    out.extend_from_slice(&s.cancelled);
    out
  }

  pub fn op_meta(&self, id: OpId) -> Option<RecordedMeta> {
    self
      .inner
      .borrow()
      .in_flight
      .iter()
      .find(|r| r.meta.id == id)
      .map(|r| r.meta)
  }

  #[cfg(any(feature = "alloc", test))]
  pub fn available_bufs(&self, group: u16) -> Vec<u16, AllocHandle> {
    let s = self.inner.borrow();
    match s.rings.iter().find(|g| g.group == group) {
      Some(g) => {
        let mut out = Vec::with_capacity_in(g.available.len(), s.alloc.clone());
        out.extend_from_slice(&g.available);
        out
      }
      None => Vec::new_in(s.alloc.clone()),
    }
  }

  pub fn complete(&self, id: OpId, result: Result<usize>) {
    self.complete_with_flags(id, result, CqeFlags::empty(), 0);
  }

  pub fn complete_ok(&self, id: OpId, val: usize) {
    self.complete(id, Ok(val));
  }

  pub fn complete_err(&self, id: OpId, err: Error) {
    self.complete(id, Err(err));
  }

  pub fn complete_with_flags(
    &self,
    id: OpId,
    result: Result<usize>,
    flags: CqeFlags,
    aux: u32,
  ) {
    let mut s = self.inner.borrow_mut();
    let Some(pos) = s.in_flight.iter().position(|r| r.meta.id == id) else {
      panic!("ScriptedBackend::complete: OpId {} is not in flight", id.0);
    };
    let no_poison = s.no_poison;
    if flags.contains(CqeFlags::MORE) {
      if !no_poison {
        let sr = &mut *s;
        // SAFETY: `pos` is in flight, so its DMA regions remain valid.
        unsafe {
          touch_op(&sr.in_flight[pos], result.is_ok(), &mut sr.bytes_read);
        };
      }
    } else {
      let rec = s.in_flight.remove(pos);
      if !no_poison {
        // SAFETY: `rec` was in flight until this terminal completion.
        unsafe { touch_op(&rec, result.is_ok(), &mut s.bytes_read) };
      }
    }
    s.ready.push_back(Cqe { id, result, flags, aux });
  }

  pub fn complete_provided_buf(
    &self,
    id: OpId,
    group: u16,
    payload: &[u8],
    more: bool,
  ) {
    let (buf_id, flags) = {
      let mut s = self.inner.borrow_mut();
      let Some(ring) = s.rings.iter_mut().find(|g| g.group == group) else {
        panic!("ScriptedBackend: unknown buf group {group}");
      };
      let Some(buf_id) = ring.available.pop() else {
        let _ = more;
        s.in_flight.retain(|r| r.meta.id != id);
        let err =
          Error::with_reason(ErrorKind::ResourceBusy, Reason::NoProvidedBuf);
        s.ready.push_back(Cqe {
          id,
          result: Err(err),
          flags: CqeFlags::empty(),
          aux: 0,
        });
        return;
      };
      assert!(payload.len() <= ring.buf_size as usize);
      let offset = usize::from(buf_id) * (ring.buf_size as usize);
      // SAFETY: `ring.base` covers `count * buf_size` bytes and `buf_id` was
      // just popped from `available`.
      unsafe {
        core::ptr::copy_nonoverlapping(
          payload.as_ptr(),
          ring.base.add(offset),
          payload.len(),
        );
      }
      let mut flags = CqeFlags::HAS_BUF_ID;
      if more {
        flags |= CqeFlags::MORE;
      }
      (buf_id, flags)
    };
    self.complete_with_flags(id, Ok(payload.len()), flags, u32::from(buf_id));
  }

  pub fn complete_all(&self, result: Result<usize>) {
    let ids = {
      let s = self.inner.borrow();
      let mut out =
        CoreVec::with_capacity_in(s.in_flight.len(), s.alloc.clone());
      for rec in &s.in_flight {
        out.push(rec.meta.id);
      }
      out
    };
    for id in ids {
      self.complete(id, result);
    }
  }
}

fn record_submission(sub: &Submission<'_>, alloc: AllocHandle) -> RecordedOp {
  let mut rec = RecordedOp {
    meta: RecordedMeta {
      id: sub.id,
      mask: sub.op.mask(),
      link: sub.link,
      target_slot: sub.target_slot,
    },
    reads: CoreVec::new_in(alloc.clone()),
    writes: CoreVec::new_in(alloc),
    stat_out: None,
    addr_out: None,
    readdir_out: None,
  };
  match &sub.op {
    SysOp::Write { bufs, .. } | SysOp::Send { bufs, .. } => {
      for b in *bufs {
        rec.reads.push((b.as_ptr(), b.len()));
      }
    }
    SysOp::Read { bufs, .. } => {
      for b in bufs.iter() {
        rec.writes.push((b.as_mut_ptr(), b.len()));
      }
    }
    SysOp::Recv { bufs, from, .. } => {
      for b in bufs.iter() {
        rec.writes.push((b.as_mut_ptr(), b.len()));
      }
      if let Some(slot) = from {
        rec.addr_out = Some(slot.as_mut_ptr());
      }
    }
    SysOp::Accept { peer: Some(slot), .. }
    | SysOp::SockName { out: slot, .. } => {
      rec.addr_out = Some(slot.as_mut_ptr());
    }
    _ => record_fs_or_spawn(&sub.op, &mut rec),
  }
  rec
}

fn record_fs_or_spawn(op: &SysOp<'_>, rec: &mut RecordedOp) {
  match op {
    SysOp::Stat { target, out } => {
      if let PathOrFd::Path { path, .. } = target {
        let bytes = path.to_bytes_with_nul();
        rec.reads.push((bytes.as_ptr(), bytes.len()));
      }
      rec.stat_out = Some(out.as_mut_ptr());
    }
    #[allow(clippy::match_same_arms)]
    SysOp::OpenAt { path, .. }
    | SysOp::MkdirAt { path, .. }
    | SysOp::UnlinkAt { path, .. } => {
      let bytes = path.to_bytes_with_nul();
      rec.reads.push((bytes.as_ptr(), bytes.len()));
    }
    SysOp::ReadlinkAt { path, buf, .. } => {
      let bytes = path.to_bytes_with_nul();
      rec.reads.push((bytes.as_ptr(), bytes.len()));
      rec.writes.push((buf.as_mut_ptr(), buf.len()));
    }
    SysOp::GetCwd { buf } => {
      rec.writes.push((buf.as_mut_ptr(), buf.len()));
    }
    SysOp::RenameAt { old_path, new_path, .. }
    | SysOp::LinkAt { source_path: old_path, new_path, .. } => {
      let old_b = old_path.to_bytes_with_nul();
      let new_b = new_path.to_bytes_with_nul();
      rec.reads.push((old_b.as_ptr(), old_b.len()));
      rec.reads.push((new_b.as_ptr(), new_b.len()));
    }
    SysOp::SetTimes { target: PathOrFd::Path { path, .. }, .. } => {
      let bytes = path.to_bytes_with_nul();
      rec.reads.push((bytes.as_ptr(), bytes.len()));
    }
    SysOp::ReadDir { buf, .. } => {
      let b_ptr = buf.as_mut_ptr();
      // SAFETY: `b_ptr` uniquely owns the caller's `ReadDirBuf` until CQE.
      let (raw_ptr, raw_cap, res_ptr) = unsafe {
        let raw = &raw mut (*b_ptr).raw;
        ((*raw).as_mut_ptr(), (*raw).capacity(), &raw mut (*b_ptr).result)
      };
      rec.writes.push((raw_ptr, raw_cap));
      rec.readdir_out = Some(res_ptr);
    }
    SysOp::Spawn { program, args, env } => {
      let p = program.to_bytes_with_nul();
      rec.reads.push((p.as_ptr(), p.len()));
      for a in *args {
        let b = a.to_bytes_with_nul();
        rec.reads.push((b.as_ptr(), b.len()));
      }
      if let Some(vars) = env {
        for v in *vars {
          let b = v.to_bytes_with_nul();
          rec.reads.push((b.as_ptr(), b.len()));
        }
      }
    }
    _ => {}
  }
}

unsafe fn touch_op(rec: &RecordedOp, ok: bool, bytes_read: &mut usize) {
  for &(ptr, len) in &rec.reads {
    if len > 0 {
      // SAFETY: `ptr..ptr + len` is kept valid while the operation is in flight.
      let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
      black_box(slice[0]);
      black_box(slice[len - 1]);
      *bytes_read += len;
    }
  }
  for &(ptr, len) in &rec.writes {
    if len > 0 {
      // SAFETY: `ptr..ptr + len` is uniquely borrowed writable memory while in flight.
      unsafe { core::ptr::write_bytes(ptr, POISON, len) };
    }
  }
  if let Some(stat_ptr) = rec.stat_out {
    // SAFETY: `stat_ptr` points to the caller's pinned `FileStat`.
    unsafe { stat_ptr.write(FileStat::zeroed()) };
  }
  if let Some(addr_ptr) = rec.addr_out {
    let val = if ok { Some(NetAddr::v4(Ipv4Addr::LOCALHOST, 0)) } else { None };
    // SAFETY: `addr_ptr` points to the caller's pinned `Option<NetAddr>`.
    unsafe { addr_ptr.write(val) };
  }
  if let Some(rd_ptr) = rec.readdir_out {
    let val = ReadDirResult { entries: 0, raw_written: 0, eof: ok };
    // SAFETY: `rd_ptr` points to the caller's pinned `ReadDirResult`.
    unsafe { rd_ptr.write(val) };
  }
}

impl BufRings for ScriptedBackend {
  unsafe fn register_buf_ring(
    &mut self,
    group: u16,
    base: *mut u8,
    buf_size: u32,
    count: u16,
  ) -> Result<()> {
    let mut s = self.inner.borrow_mut();
    if !s.caps.flags.contains(CapFlags::RECV_MULTI) {
      return Err(Error::unsupported());
    }
    if s.rings.iter().any(|g| g.group == group) {
      return Err(Error::new(ErrorKind::AlreadyExists));
    }
    let mut available =
      CoreVec::with_capacity_in(usize::from(count), s.alloc.clone());
    for id in (0..count).rev() {
      available.push(id);
    }
    s.rings.push(RingGroup { group, base, buf_size, count, available });
    Ok(())
  }

  unsafe fn replenish_buf(
    &mut self,
    group: u16,
    buf_id: u16,
    _ptr: *mut u8,
    _len: u32,
  ) {
    let mut s = self.inner.borrow_mut();
    if let Some(ring) = s.rings.iter_mut().find(|g| g.group == group) {
      assert!(buf_id < ring.count);
      ring.available.push(buf_id);
    }
  }

  fn unregister_buf_ring(&mut self, group: u16) -> Result<()> {
    let mut s = self.inner.borrow_mut();
    let Some(pos) = s.rings.iter().position(|g| g.group == group) else {
      return Err(Error::new(ErrorKind::NotFound));
    };
    s.rings.remove(pos);
    Ok(())
  }
}

impl IoBackend for ScriptedBackend {
  fn init(&mut self, cap: usize, alloc: AllocHandle) -> Result<()> {
    let mut s = self.inner.borrow_mut();
    s.init = Some(cap);
    s.alloc = alloc;
    Ok(())
  }

  #[inline]
  fn now(&self) -> Instant {
    self.inner.borrow().now
  }

  #[inline]
  fn raw_close(&self) -> RawCloseFn {
    RawCloseFn::noop()
  }

  #[inline]
  fn capabilities(&self) -> Caps {
    self.inner.borrow().caps
  }

  fn buf_rings(&mut self) -> Option<&mut dyn BufRings> {
    if self.inner.borrow().caps.flags.contains(CapFlags::RECV_MULTI) {
      Some(self)
    } else {
      None
    }
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    _done: &mut Completions<'_>,
  ) -> Result<()> {
    let auto_ids = {
      let mut s = self.inner.borrow_mut();
      assert!(s.init.is_some(), "ScriptedBackend: submit before init");
      let alloc = s.alloc.clone();
      let no_poison = s.no_poison;
      for sub in batch {
        let rec = record_submission(sub, alloc.clone());
        if !no_poison {
          // SAFETY: `sub` borrows memory valid during `submit` and until CQE.
          unsafe { touch_op(&rec, false, &mut s.bytes_read) };
        }
        s.pushed.push(sub.id);
        s.in_flight.push(rec);
      }
      s.auto.map(|res| {
        let mut ids = CoreVec::with_capacity_in(batch.len(), alloc);
        for sub in batch {
          ids.push(sub.id);
        }
        (ids, res)
      })
    };
    if let Some((ids, res)) = auto_ids {
      for id in ids {
        self.complete(id, res);
      }
    }
    Ok(())
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let mut s = self.inner.borrow_mut();
    if s.ready.is_empty() && done.is_empty() && timeout != Some(Duration::ZERO)
    {
      if s.stuck {
        if let Some(dur) = timeout {
          s.now = s.now.saturating_add(dur);
        }
        return Ok(());
      }
      s.stop_cancelled();
      if s.ready.is_empty() {
        match timeout {
          Some(dur) => s.now = s.now.saturating_add(dur),
          None => return Err(Error::new(ErrorKind::WouldBlock)),
        }
      }
    }
    while let Some(cqe) = s.ready.pop_front() {
      done.push(cqe);
    }
    Ok(())
  }

  fn cancel(&mut self, id: OpId, _done: &mut Completions<'_>) {
    let mut s = self.inner.borrow_mut();
    if s.in_flight.iter().any(|r| r.meta.id == id) && !s.cancelled.contains(&id)
    {
      s.cancelled.push(id);
    }
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  #[kani::unwind(6)]
  fn scripted_backend_init_and_now() {
    let cap: usize = kani::any();
    let now_ns: u64 = kani::any();
    kani::assume(cap >= 1);
    kani::assume(cap <= 4);

    let alloc = crate::alloc::test_alloc();
    let mut backend = ScriptedBackend::new_in(alloc.clone());
    assert!(backend.init(cap, alloc).is_ok());
    assert_eq!(backend.capacity(), Some(cap));
    assert_eq!(backend.now(), Instant::ZERO);
    backend.inner.borrow_mut().now = Instant::from_nanos(now_ns);
    assert_eq!(backend.now(), Instant::from_nanos(now_ns));
  }
}
