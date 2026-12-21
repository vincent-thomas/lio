//! Single-threaded I/O driver, bounded slot configuration, and global installation.
//!
//! [`Lio`] owns the [`IoBackend`], pre-allocated operation and task slabs,
//! registered buffer groups, and a monotonic timer wheel. Progress happens
//! only inside [`Lio::try_run`], [`Lio::run`], or [`Lio::run_timeout`].

pub mod fixed_table;
mod op_flags;
pub use op_flags::SingleOwnership;
#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod ops;
#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod tasks;

use core::alloc::{AllocError, Allocator, Layout};
use core::cell::{Cell, RefCell};
use core::fmt;
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::task::{Context, Poll, Waker};
use core::time::Duration;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::{
  AllocDeque, AllocHandle, AllocRc, AllocWeak, CoreBox, CoreVec,
};
use crate::backend::IoBackend;
use crate::backend::sys::{
  BufRings, Caps, Completions, Cqe, OpId, Submission, SysOp,
};
use crate::driver::ops::{
  BufGroupTable, ErasedBuildFn, FixedTable, MultiOpState, NO_IDX, OpKind,
  OpPool, RacedCleanup, cleanup_raced_cqe,
};
use crate::driver::tasks::{TaskFlavor, TaskPool, TaskStep};
use crate::error::{Error, ErrorKind, Result};
use crate::handle::{DriverLease, FixedSlot, RawCloseFn};
use crate::model::{Cx, Io, OpModel};
use crate::slab::SlabKey;
use crate::time::{Instant, TimeManager};
use crate::verus_vec::AllocVec;

/// Returned by non-panicking `try_*` submission APIs when [`Lio`] has no free
/// task slots and [`LioConfig::growable_tasks`] is `false`, handing the caller's
/// value back untouched.
#[derive(Copy, Clone, Eq, PartialEq)]
pub struct Full<T>(pub T);

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<T> fmt::Debug for Full<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("Full(..)")
  }
}

impl<T> Full<T> {
  #[inline]
  pub fn into_inner(self) -> T {
    self.0
  }
}

/// Pre-allocated operation and task slot bounds for [`Lio`].
///
/// By default (`growable_tasks: false`), slab capacity is fixed at initialization
/// and never grows on the hot path.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LioConfig {
  pub op_capacity: usize,
  pub task_capacity: usize,
  pub growable_tasks: bool,
}

impl Default for LioConfig {
  fn default() -> Self {
    Self { op_capacity: 1024, task_capacity: 1024, growable_tasks: false }
  }
}

impl LioConfig {
  #[inline]
  pub const fn with_capacity(capacity: usize) -> Self {
    Self {
      op_capacity: capacity,
      task_capacity: capacity,
      growable_tasks: false,
    }
  }

  #[inline]
  pub const fn growable_tasks(mut self, growable: bool) -> Self {
    self.growable_tasks = growable;
    self
  }
}

struct DeferredReturns {
  fixed_closes: AllocVec<FixedSlot>,
  fixed_unused: AllocVec<FixedSlot>,
  buf_returns: AllocVec<(u16, u16, *mut u8, u32)>,
}

#[cfg(verus_keep_ghost)]
verus! {
fn snapshot_fixed(v: &AllocVec<FixedSlot>) -> (r: Ghost<Seq<FixedSlot>>)
  ensures
    r@ == v@,
{
  Ghost(v@)
}

impl DeferredReturns {
  pub closed spec fn slots_set(slots: Seq<FixedSlot>) -> Set<u32> {
    slots.map_values(|s: FixedSlot| s.raw_spec()).to_set()
  }

  pub closed spec fn queue_valid_for(
    slots: Seq<FixedSlot>,
    fixed: &FixedTable,
  ) -> bool {
    (forall|i: int| #![auto] 0 <= i < slots.len()
      ==> fixed.owns_raw_spec(slots[i].raw_spec())
        && !fixed.free_set().contains(slots[i].raw_spec())
        && !fixed.pending_close_set().contains(slots[i].raw_spec()))
      && (forall|i: int, j: int| #![auto]
        0 <= i < slots.len() && 0 <= j < slots.len() && i != j
          ==> slots[i].raw_spec() != slots[j].raw_spec())
  }

  pub closed spec fn closes_queue_valid_for(
    slots: Seq<FixedSlot>,
    fixed: &FixedTable,
  ) -> bool {
    (forall|i: int| #![auto] 0 <= i < slots.len()
      ==> !fixed.free_set().contains(slots[i].raw_spec())
        && !fixed.pending_close_set().contains(slots[i].raw_spec()))
      && (forall|i: int, j: int| #![auto]
        0 <= i < slots.len() && 0 <= j < slots.len() && i != j
          ==> slots[i].raw_spec() != slots[j].raw_spec())
  }

  pub closed spec fn queues_disjoint(&self) -> bool {
    forall|i: int, j: int| #![auto]
      0 <= i < self.fixed_unused@.len() && 0 <= j < self.fixed_closes@.len()
        ==> self.fixed_unused@[i].raw_spec() != self.fixed_closes@[j].raw_spec()
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl DeferredReturns {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.fixed_unused@.len() == 0,
        ret.fixed_closes@.len() == 0,
        ret.queues_disjoint(),
    )
  )]
  fn new_in(alloc: AllocHandle) -> Self {
    Self {
      fixed_closes: AllocVec::new_in(alloc.clone()),
      fixed_unused: AllocVec::new_in(alloc.clone()),
      buf_returns: AllocVec::new_in(alloc),
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      ensures
        final(self).fixed_closes@ == old(self).fixed_closes@,
        final(self).fixed_unused@ == old(self).fixed_unused@,
        final(self).buf_returns@.len() <= old(self).buf_returns@.len(),
        forall|i: int| #![auto] 0 <= i < final(self).buf_returns@.len()
          ==> final(self).buf_returns@[i].0 != group,
    )
  )]
  fn purge_buf_returns(&mut self, group: u16) {
    let mut i: usize = 0;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          i <= self.buf_returns@.len(),
          self.buf_returns@.len() <= old(self).buf_returns@.len(),
          self.fixed_closes@ == old(self).fixed_closes@,
          self.fixed_unused@ == old(self).fixed_unused@,
          forall|j: int| #![auto] 0 <= j < i ==> self.buf_returns@[j].0 != group,
        decreases self.buf_returns@.len() - i,
      )
    )]
    while i < self.buf_returns.len() {
      if self.buf_returns.at(i).0 == group {
        let last = self.buf_returns.pop();
        match last {
          Some(val) if i < self.buf_returns.len() => {
            self.buf_returns.set(i, val);
          }
          _ => {}
        }
      } else {
        i += 1;
      }
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(fixed).wf(),
        Self::queue_valid_for(old(self).fixed_unused@, old(fixed)),
        Self::closes_queue_valid_for(old(self).fixed_closes@, old(fixed)),
        old(self).queues_disjoint(),
      ensures
        final(fixed).wf(),
        final(fixed).base_spec() == old(fixed).base_spec(),
        final(fixed).count_spec() == old(fixed).count_spec(),
        final(self).buf_returns@ == old(self).buf_returns@,
        final(self).fixed_unused@.len() == 0,
        final(self).fixed_closes@.len() == 0,
        final(fixed).free_spec().len()
          == old(fixed).free_spec().len() + old(self).fixed_unused@.len(),
        final(fixed).pending_closes_spec().len()
          == old(fixed).pending_closes_spec().len() + old(self).fixed_closes@.len(),
        final(fixed).free_set()
          =~= old(fixed).free_set().union(Self::slots_set(old(self).fixed_unused@)),
        final(fixed).pending_close_set()
          =~= old(fixed).pending_close_set().union(Self::slots_set(old(self).fixed_closes@)),
    )
  )]
  #[allow(clippy::too_many_lines)]
  fn drain_fixed_into(&mut self, fixed: &mut FixedTable) {
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          fixed.wf(),
          fixed.base_spec() == old(fixed).base_spec(),
          fixed.count_spec() == old(fixed).count_spec(),
          self.fixed_closes@ == old(self).fixed_closes@,
          fixed.free_spec().len() + self.fixed_unused@.len()
            == old(fixed).free_spec().len() + old(self).fixed_unused@.len(),
          fixed.free_set().union(Self::slots_set(self.fixed_unused@))
            =~= old(fixed).free_set().union(Self::slots_set(old(self).fixed_unused@)),
          fixed.pending_closes_spec() == old(fixed).pending_closes_spec(),
          fixed.pending_close_set() == old(fixed).pending_close_set(),
          Self::queue_valid_for(self.fixed_unused@, fixed),
          Self::closes_queue_valid_for(self.fixed_closes@, fixed),
          self.queues_disjoint(),
        decreases self.fixed_unused@.len(),
      )
    )]
    while !self.fixed_unused.is_empty() {
      #[cfg(verus_keep_ghost)]
      let prev_unused = snapshot_fixed(&self.fixed_unused);
      if let Some(slot) = self.fixed_unused.pop() {
        fixed.release_unused(slot);
        #[cfg(verus_keep_ghost)]
        proof! {
          let raw = slot.raw_spec();
          let prev_mapped = prev_unused@.map_values(|s: FixedSlot| s.raw_spec());
          let cur_mapped = self.fixed_unused@.map_values(|s: FixedSlot| s.raw_spec());
          assert forall|x: u32| #![auto]
            prev_mapped.contains(x) <==> (x == raw || cur_mapped.contains(x)) by {
            if prev_mapped.contains(x) {
              let j = choose|j: int| 0 <= j < prev_mapped.len() && prev_mapped[j] == x;
              if j < cur_mapped.len() {
                assert(cur_mapped[j] == x);
              }
            }
            if cur_mapped.contains(x) {
              let j = choose|j: int| 0 <= j < cur_mapped.len() && cur_mapped[j] == x;
              assert(prev_mapped[j] == x);
            }
            if x == raw {
              assert(prev_mapped[prev_mapped.len() - 1] == raw);
            }
          };
        }
      }
    }
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          fixed.wf(),
          fixed.base_spec() == old(fixed).base_spec(),
          fixed.count_spec() == old(fixed).count_spec(),
          self.fixed_unused@.len() == 0,
          fixed.free_spec().len()
            == old(fixed).free_spec().len() + old(self).fixed_unused@.len(),
          fixed.free_set()
            =~= old(fixed).free_set().union(Self::slots_set(old(self).fixed_unused@)),
          fixed.pending_closes_spec().len() + self.fixed_closes@.len()
            == old(fixed).pending_closes_spec().len() + old(self).fixed_closes@.len(),
          fixed.pending_close_set().union(Self::slots_set(self.fixed_closes@))
            =~= old(fixed).pending_close_set().union(Self::slots_set(old(self).fixed_closes@)),
          Self::closes_queue_valid_for(self.fixed_closes@, fixed),
        decreases self.fixed_closes@.len(),
      )
    )]
    while !self.fixed_closes.is_empty() {
      #[cfg(verus_keep_ghost)]
      let prev_closes = snapshot_fixed(&self.fixed_closes);
      if let Some(slot) = self.fixed_closes.pop() {
        fixed.enqueue_close(slot);
        #[cfg(verus_keep_ghost)]
        proof! {
          let raw = slot.raw_spec();
          let prev_mapped = prev_closes@.map_values(|s: FixedSlot| s.raw_spec());
          let cur_mapped = self.fixed_closes@.map_values(|s: FixedSlot| s.raw_spec());
          assert forall|x: u32| #![auto]
            prev_mapped.contains(x) <==> (x == raw || cur_mapped.contains(x)) by {
            if prev_mapped.contains(x) {
              let j = choose|j: int| 0 <= j < prev_mapped.len() && prev_mapped[j] == x;
              if j < cur_mapped.len() {
                assert(cur_mapped[j] == x);
              }
            }
            if cur_mapped.contains(x) {
              let j = choose|j: int| 0 <= j < cur_mapped.len() && cur_mapped[j] == x;
              assert(prev_mapped[j] == x);
            }
            if x == raw {
              assert(prev_mapped[prev_mapped.len() - 1] == raw);
            }
          };
        }
      }
    }
  }
}

#[allow(clippy::redundant_pub_crate, clippy::wildcard_imports)]
#[cfg_attr(verus_keep_ghost, verifier::external)]
mod runtime {
  use super::*;
  pub struct SharedDeferred {
    pub(crate) dirty: Cell<bool>,
    active_polls: Cell<u32>,
    queues: RefCell<DeferredReturns>,
    driver: RefCell<Option<WeakDriver>>,
  }

  impl SharedDeferred {
    fn new_in(alloc: AllocHandle) -> Self {
      Self {
        dirty: Cell::new(false),
        active_polls: Cell::new(0),
        queues: RefCell::new(DeferredReturns::new_in(alloc)),
        driver: RefCell::new(None),
      }
    }

    fn new_pair(
      handle: &AllocHandle,
    ) -> Result<(AllocRc<Self>, AllocRc<DriverLease>)> {
      let oom = |_: AllocError| Error::new(ErrorKind::OutOfMemory);
      let deferred =
        AllocRc::try_new_in(Self::new_in(handle.clone()), handle.clone())
          .map_err(oom)?;
      let deferred_ptr = AllocRc::as_ptr(&deferred).cast_mut().cast::<()>();
      let lease = AllocRc::try_new_in(
        DriverLease::new(deferred_ptr, deferred_release_fixed),
        handle.clone(),
      )
      .map_err(oom)?;
      Ok((deferred, lease))
    }

    pub(crate) fn queue_close_fixed(&self, slot: FixedSlot) {
      self.dirty.set(true);
      self.queues.borrow_mut().fixed_closes.push(slot);
      if self.active_polls.get() == 0 {
        flush_deferred_close_now(self);
      }
    }
  }

  pub struct PollScope(AllocRc<SharedDeferred>);

  impl PollScope {
    #[inline]
    pub(crate) fn enter(driver: &AllocRc<RefCell<DriverInner>>) -> Self {
      let deferred = driver.borrow().deferred.clone();
      Self::enter_deferred(deferred)
    }

    #[inline]
    pub(crate) fn enter_deferred(deferred: AllocRc<SharedDeferred>) -> Self {
      deferred.active_polls.set(deferred.active_polls.get() + 1);
      Self(deferred)
    }
  }

  impl Drop for PollScope {
    #[inline]
    fn drop(&mut self) {
      let cur = self.0.active_polls.get();
      self.0.active_polls.set(cur - 1);
    }
  }

  fn flush_deferred_close_now(shared: &SharedDeferred) {
    let rc = shared.driver.borrow().as_ref().and_then(WeakDriver::upgrade);
    let Some(rc) = rc else {
      return;
    };
    if let Ok(mut drv) = rc.try_borrow_mut() {
      let _scope = PollScope::enter_deferred(drv.deferred.clone());
      let _ = drv.flush_turn_batch();
    }
    let _ = drain_pending_wakers(&rc);
  }

  unsafe fn deferred_release_fixed(
    ptr: *mut (),
    slot: FixedSlot,
    opened: bool,
  ) {
    // SAFETY: `ptr` points to a live `SharedDeferred` until detached.
    let shared = unsafe { &*(ptr as *const SharedDeferred) };
    shared.dirty.set(true);
    {
      let mut d = shared.queues.borrow_mut();
      if opened {
        d.fixed_closes.push(slot);
      } else {
        d.fixed_unused.push(slot);
      }
    }
    if opened && shared.active_polls.get() == 0 {
      flush_deferred_close_now(shared);
    }
  }

  unsafe fn deferred_replenish_buf(
    ptr: *mut (),
    group: u16,
    buf_id: u16,
    buf_ptr: *mut u8,
    len: u32,
  ) {
    // SAFETY: `ptr` points to a live `SharedDeferred` until detached.
    let shared = unsafe { &*(ptr as *const SharedDeferred) };
    shared.dirty.set(true);
    shared.queues.borrow_mut().buf_returns.push((group, buf_id, buf_ptr, len));
  }

  struct BackendVTable {
    now: unsafe fn(*const ()) -> Instant,
    buf_rings: for<'a> unsafe fn(
      &'a mut ErasedBackend,
    ) -> Option<&'a mut (dyn BufRings + 'a)>,
    submit:
      unsafe fn(*mut (), &[Submission<'_>], &mut Completions<'_>) -> Result<()>,
    wait:
      unsafe fn(*mut (), Option<Duration>, &mut Completions<'_>) -> Result<()>,
    cancel: unsafe fn(*mut (), OpId, &mut Completions<'_>),
    drop_backend: unsafe fn(NonNull<()>, &AllocHandle),
  }

  unsafe fn backend_now<B: IoBackend>(ptr: *const ()) -> Instant {
    // SAFETY: `ptr` points to a live `B`.
    unsafe { (*ptr.cast::<B>()).now() }
  }

  unsafe fn backend_buf_rings<'a, B: IoBackend + 'static>(
    this: &'a mut ErasedBackend,
  ) -> Option<&'a mut (dyn BufRings + 'a)> {
    // SAFETY: `this.ptr` points to a uniquely borrowed `B` for `'a`.
    unsafe { (*this.ptr.as_ptr().cast::<B>()).buf_rings() }
  }

  unsafe fn backend_submit<B: IoBackend>(
    ptr: *mut (),
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    // SAFETY: `ptr` points to a uniquely borrowed `B`.
    unsafe { (*ptr.cast::<B>()).submit(batch, done) }
  }

  unsafe fn backend_wait<B: IoBackend>(
    ptr: *mut (),
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    // SAFETY: `ptr` points to a uniquely borrowed `B`.
    unsafe { (*ptr.cast::<B>()).wait(timeout, done) }
  }

  unsafe fn backend_cancel<B: IoBackend>(
    ptr: *mut (),
    id: OpId,
    done: &mut Completions<'_>,
  ) {
    // SAFETY: `ptr` points to a uniquely borrowed `B`.
    unsafe { (*ptr.cast::<B>()).cancel(id, done) };
  }

  unsafe fn backend_drop<B: IoBackend>(ptr: NonNull<()>, alloc: &AllocHandle) {
    struct DeallocBackend<'a, B> {
      ptr: NonNull<B>,
      alloc: &'a AllocHandle,
    }
    impl<B> Drop for DeallocBackend<'_, B> {
      fn drop(&mut self) {
        let layout = Layout::new::<B>();
        if layout.size() != 0 {
          // SAFETY: `self.ptr` was allocated from `self.alloc` with `Layout::new::<B>()`.
          unsafe {
            self.alloc.deallocate(self.ptr.cast::<u8>(), layout);
          }
        }
      }
    }
    let ptr = ptr.cast::<B>();
    let _guard = DeallocBackend { ptr, alloc };
    // SAFETY: `ptr` points to a live `B` and `_guard` deallocates after drop.
    unsafe {
      ptr::drop_in_place(ptr.as_ptr());
    }
  }

  pub(crate) struct ErasedBackend {
    ptr: NonNull<()>,
    vtable: &'static BackendVTable,
    alloc: AllocHandle,
  }

  impl ErasedBackend {
    fn try_new<B: IoBackend + 'static>(
      backend: B,
      alloc: AllocHandle,
    ) -> core::result::Result<Self, AllocError> {
      let layout = Layout::new::<B>();
      let ptr = if layout.size() == 0 {
        NonNull::<B>::dangling()
      } else {
        alloc.allocate(layout)?.cast::<B>()
      };
      // SAFETY: `ptr` is valid and aligned for `B`.
      unsafe {
        ptr.as_ptr().write(backend);
      }
      Ok(Self {
        ptr: ptr.cast::<()>(),
        vtable: &BackendVTable {
          now: backend_now::<B>,
          buf_rings: backend_buf_rings::<B>,
          submit: backend_submit::<B>,
          wait: backend_wait::<B>,
          cancel: backend_cancel::<B>,
          drop_backend: backend_drop::<B>,
        },
        alloc,
      })
    }

    #[inline]
    pub(crate) fn now(&self) -> Instant {
      // SAFETY: `self.ptr` points to a live backend matching `self.vtable`.
      unsafe { (self.vtable.now)(self.ptr.as_ptr().cast_const()) }
    }

    #[inline]
    pub(crate) fn buf_rings(&mut self) -> Option<&mut dyn BufRings> {
      // SAFETY: `self.ptr` is uniquely borrowed for the returned lifetime.
      unsafe { (self.vtable.buf_rings)(self) }
    }

    #[inline]
    pub(crate) fn submit(
      &mut self,
      batch: &[Submission<'_>],
      done: &mut Completions<'_>,
    ) -> Result<()> {
      // SAFETY: `self.ptr` is uniquely borrowed and matches `self.vtable`.
      unsafe { (self.vtable.submit)(self.ptr.as_ptr(), batch, done) }
    }

    #[inline]
    pub(crate) fn wait(
      &mut self,
      timeout: Option<Duration>,
      done: &mut Completions<'_>,
    ) -> Result<()> {
      // SAFETY: `self.ptr` is uniquely borrowed and matches `self.vtable`.
      unsafe { (self.vtable.wait)(self.ptr.as_ptr(), timeout, done) }
    }

    #[inline]
    pub(crate) fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
      // SAFETY: `self.ptr` is uniquely borrowed and matches `self.vtable`.
      unsafe { (self.vtable.cancel)(self.ptr.as_ptr(), id, done) };
    }
  }

  impl Drop for ErasedBackend {
    fn drop(&mut self) {
      // SAFETY: `self.ptr` was allocated from `self.alloc` for the type in `self.vtable`.
      unsafe { (self.vtable.drop_backend)(self.ptr, &self.alloc) };
    }
  }

  pub struct DriverInner {
    pub(crate) backend: core::mem::ManuallyDrop<ErasedBackend>,
    pub(crate) caps: Caps,
    pub(crate) raw_close: RawCloseFn,
    pub(crate) ops: OpPool,
    pub(crate) tasks: TaskPool,
    pub(crate) fixed: FixedTable,
    pub(crate) buf_groups: BufGroupTable,
    pub(crate) time: TimeManager,
    pub(crate) turn_batch: CoreVec<Submission<'static>>,
    pub(crate) completions: CoreVec<Cqe>,
    scratch_cqes: CoreVec<Cqe>,
    fired_timers: CoreVec<u64>,
    pub(crate) lease: AllocRc<DriverLease>,
    pub(crate) deferred: AllocRc<SharedDeferred>,
    pub(crate) next_group_id: u32,
    pub(crate) immediate_completions: bool,
    pub(crate) alloc: AllocHandle,
  }

  impl DriverInner {
    #[inline]
    pub(crate) fn lease_id(&self) -> *const () {
      AllocRc::as_ptr(&self.deferred).cast::<()>()
    }

    #[inline]
    pub(crate) fn set_cap_waiter(&mut self, waker: Waker) {
      self.tasks.cap_waiter = Some(waker);
    }

    pub(crate) fn drain_deferred_queues(&mut self) {
      if self.deferred.dirty.get() {
        self.deferred.dirty.set(false);
        let mut d = self.deferred.queues.borrow_mut();
        d.drain_fixed_into(&mut self.fixed);
        if !d.buf_returns.is_empty() {
          if let Some(rings) = self.backend.buf_rings() {
            for &(group, buf_id, ptr, len) in d.buf_returns.as_slice() {
              // SAFETY: `ptr` and `len` came from the registered `BufPoolInner`.
              unsafe { rings.replenish_buf(group, buf_id, ptr, len) };
            }
          }
          d.buf_returns.clear();
        }
      }
    }

    pub(crate) fn drain_deferred(&mut self) {
      self.drain_deferred_queues();
      self.stage_pending_fixed_closes();
    }

    fn stage_pending_fixed_closes(&mut self) {
      if self.fixed.pending_close_count() == 0 {
        return;
      }
      while self.ops.can_alloc(1) {
        let Some(slot) = self.fixed.pop_pending_close() else {
          break;
        };
        let Some((key, _block, op_slot)) = self.ops.alloc_slot() else {
          self.fixed.enqueue_close(slot);
          break;
        };
        let flags = op_flags::stage_pending_fixed_close_flags();
        op_slot.kind = OpKind::Single {
          cqe: None,
          cleanup: RacedCleanup::ClosedFixed(slot),
          in_backend: flags.in_backend,
          cancelled: flags.cancelled,
          ownership: flags.ownership,
          batch_leader: NO_IDX,
        };
        self.push_turn_batch(Submission::new(
          OpId(key.slot()),
          SysOp::CloseFixed { slot },
        ));
      }
    }

    pub(crate) fn wake_task(&mut self, key: SlabKey) {
      self.tasks.unlink_op_waiter(key);
      let parent_to_wake = {
        let Some(slot) = self.tasks.slots.get_mut(key) else {
          return;
        };
        match &mut slot.flavor {
          TaskFlavor::Empty => return,
          TaskFlavor::ExternalFuture { waker } => {
            if slot.polling {
              slot.woke_during_poll = true;
              return;
            }
            if let Some(w) = waker.take() {
              self.tasks.pending_wakers.push_back(w);
            }
            return;
          }
          TaskFlavor::Managed { .. } => {
            if slot.polling {
              slot.woke_during_poll = true;
              return;
            }
            if slot.in_ready {
              return;
            }
            slot.in_ready = true;
            self.tasks.ready.push_back(key);
            return;
          }
          TaskFlavor::GroupChild {
            parent,
            dirty_list,
            dirty_prev,
            dirty_next,
            ..
          } => {
            if *dirty_list != super::tasks::DirtyList::None {
              return;
            }
            *dirty_list = super::tasks::DirtyList::ParentDirty;
            *dirty_prev = NO_IDX;
            *dirty_next = NO_IDX;
            *parent
          }
        }
      };
      let child_idx = key.slot();
      if let Some(parent_slot) = self.tasks.slots.get_mut(parent_to_wake) {
        if parent_slot.child_dirty_tail == NO_IDX {
          parent_slot.child_dirty_head = child_idx;
          parent_slot.child_dirty_tail = child_idx;
        } else {
          let tail = parent_slot.child_dirty_tail;
          parent_slot.child_dirty_tail = child_idx;
          if let Some(tk) = self.tasks.slots.active_key(tail)
            && let Some(ts) = self.tasks.slots.get_mut(tk)
            && let TaskFlavor::GroupChild { dirty_next, .. } = &mut ts.flavor
          {
            *dirty_next = child_idx;
          }
          if let Some(cs) = self.tasks.slots.get_mut(key)
            && let TaskFlavor::GroupChild { dirty_prev, .. } = &mut cs.flavor
          {
            *dirty_prev = tail;
          }
        }
      }
      self.wake_task(parent_to_wake);
    }

    pub(crate) fn notify_op_freed(&mut self) {
      if let Some(waiter) = self.tasks.pop_op_waiter() {
        self.wake_task(waiter);
      }
    }

    #[inline]
    pub(crate) fn push_turn_batch(&mut self, sub: Submission<'static>) {
      let idx = self.turn_batch.len() as u32;
      if let Some((_, slot)) = self.ops.slots.get_mut_by_slot(sub.id.0) {
        slot.turn_batch_idx = idx;
      }
      self.turn_batch.push(sub);
    }

    fn clear_turn_batch_from(&mut self, start: usize) {
      for i in start..self.turn_batch.len() {
        let id = self.turn_batch[i].id.0;
        if let Some((_, slot)) = self.ops.slots.get_mut_by_slot(id) {
          slot.turn_batch_idx = NO_IDX;
        }
      }
    }

    pub(crate) fn truncate_turn_batch(&mut self, new_len: usize) {
      self.clear_turn_batch_from(new_len);
      self.turn_batch.truncate(new_len);
    }

    pub(crate) fn flush_turn_batch(&mut self) -> Result<usize> {
      self.drain_deferred();
      if self.turn_batch.is_empty() {
        return Ok(0);
      }
      let res = self.backend.submit(
        &self.turn_batch,
        &mut Completions::from_core(&mut self.completions),
      );
      if let Err(err) = res {
        let mut batch = CoreVec::new_in(self.alloc.clone());
        core::mem::swap(&mut batch, &mut self.turn_batch);
        let _ = self.process_completions();
        for sub in &batch {
          let still_in_backend = self
            .ops
            .slots
            .get_mut_by_slot(sub.id.0)
            .is_some_and(|(_, slot)| slot.kind.is_in_backend());
          if still_in_backend {
            self.handle_cqe(Cqe::err(sub.id, err));
          }
        }
        batch.clear();
        if self.turn_batch.is_empty() {
          core::mem::swap(&mut batch, &mut self.turn_batch);
        }
        return Err(err);
      }
      self.turn_batch.clear();
      let completed = self.process_completions();
      Ok(completed)
    }

    pub(crate) fn process_completions(&mut self) -> usize {
      let len = self.completions.len();
      if len == 0 {
        return 0;
      }
      if len == 1 {
        let Some(cqe) = self.completions.pop() else {
          return 0;
        };
        self.handle_cqe(cqe);
        return 1;
      }
      let mut cqes = core::mem::replace(
        &mut self.scratch_cqes,
        CoreVec::new_in(self.alloc.clone()),
      );
      core::mem::swap(&mut cqes, &mut self.completions);
      let count = cqes.len();
      for &cqe in &cqes {
        self.handle_cqe(cqe);
      }
      cqes.clear();
      self.scratch_cqes = cqes;
      count
    }

    fn handle_cqe(&mut self, cqe: Cqe) {
      let (key, wake_parent, release_now, dec_leader, return_fixed) = {
        let Some((key, slot)) = self.ops.slots.get_mut_by_slot(cqe.id.0) else {
          return;
        };
        if matches!(&slot.kind, OpKind::Multi(_)) {
          self.handle_multi_cqe(key, cqe);
          return;
        }
        let parent = slot.parent_task;
        let OpKind::Single {
          cqe: out_cqe,
          cleanup,
          in_backend,
          cancelled,
          ownership,
          batch_leader,
        } = &mut slot.kind
        else {
          return;
        };
        let leader = *batch_leader;
        let flags = op_flags::SingleOpFlags {
          in_backend: *in_backend,
          cancelled: *cancelled,
          ownership: *ownership,
          has_cqe: out_cqe.is_some(),
        };
        let out = op_flags::on_single_cqe(flags, leader != NO_IDX);
        *in_backend = out.next.in_backend;
        if out.cleanup_cqe {
          let clean = cleanup.clone();
          cleanup_raced_cqe(
            cqe,
            &clean,
            self.raw_close,
            &mut self.fixed,
            &self.buf_groups,
            &self.lease,
            &self.deferred,
          );
          (key, None, out.release_now, NO_IDX, None)
        } else {
          let mut ret = None;
          if let RacedCleanup::FixedTarget(h) = cleanup {
            h.mark_fixed_opened(cqe.result.is_ok());
            if cqe.result.is_err() {
              ret = h.fixed_slot();
              *cleanup = RacedCleanup::None;
            }
          }
          if out.store_cqe {
            *out_cqe = Some(cqe);
          }
          (key, out.wake_parent.then_some(parent), out.release_now, leader, ret)
        }
      };
      if let Some(slot) = return_fixed {
        self.fixed.release_unused(slot);
      }
      self.dec_batch_leader(dec_leader);
      if let Some(p) = wake_parent {
        self.wake_task(p);
      }
      if release_now {
        self.ops.release_slot(key);
        self.notify_op_freed();
      }
    }

    fn dec_batch_leader(&mut self, dec_leader: u32) {
      if dec_leader != NO_IDX
        && let Some((_, lslot)) = self.ops.slots.get_mut_by_slot(dec_leader)
      {
        assert!(lslot.batch_remaining > 0);
        let (next, wake) =
          crate::sync_state::dec_batch_remaining(lslot.batch_remaining);
        lslot.batch_remaining = next;
        if wake {
          let p = lslot.parent_task;
          self.wake_task(p);
        }
      }
    }

    fn handle_multi_cqe(&mut self, key: SlabKey, cqe: Cqe) {
      let (wake_parent, release_now) = {
        let Some(slot) = self.ops.slots.get_mut(key) else {
          return;
        };
        let parent = slot.parent_task;
        let OpKind::Multi(multi) = &mut slot.kind else {
          return;
        };
        let MultiOpState {
          cqes,
          terminal,
          cleanup,
          in_backend,
          cancelled,
          abandoned,
        } = multi.as_mut();
        let outcome = op_flags::on_multi_cqe(
          op_flags::MultiOpFlags {
            in_backend: *in_backend,
            cancelled: *cancelled,
            abandoned: *abandoned,
          },
          cqe.has_more(),
        );
        *in_backend = outcome.next.in_backend;
        if outcome.cleanup_cqe {
          let clean = cleanup.clone();
          cleanup_raced_cqe(
            cqe,
            &clean,
            self.raw_close,
            &mut self.fixed,
            &self.buf_groups,
            &self.lease,
            &self.deferred,
          );
          (None, outcome.release_now)
        } else {
          if outcome.enqueue_more {
            cqes.push_back(cqe);
          } else if outcome.store_terminal {
            *terminal = Some(cqe);
          }
          let wake = if outcome.wake_parent { Some(parent) } else { None };
          (wake, outcome.release_now)
        }
      };
      if let Some(p) = wake_parent {
        self.wake_task(p);
      }
      if release_now {
        self.ops.release_slot(key);
        self.notify_op_freed();
      }
    }

    pub(crate) fn process_expired_timers_at(
      &mut self,
      raw_now: Instant,
    ) -> usize {
      if self.time.is_empty() {
        return 0;
      }
      self.fired_timers.clear();
      self.time.drain_expired_into(raw_now, &mut self.fired_timers);
      let len = self.fired_timers.len();
      if len == 0 {
        return 0;
      }
      let mut count = 0usize;
      for i in 0..len {
        let idx = self.fired_timers[i] as u32;
        let Some(key) = self.ops.slots.active_key(idx) else {
          continue;
        };
        let mut release = false;
        let mut wake = None;
        if let Some(slot) = self.ops.slots.get_mut(key)
          && let OpKind::Timer { fired, abandoned, cancelled } = &mut slot.kind
        {
          let outcome = op_flags::on_timer_fire(op_flags::TimerOpFlags {
            fired: *fired,
            cancelled: *cancelled,
            abandoned: *abandoned,
          });
          *fired = outcome.next.fired;
          release = outcome.release_now;
          if outcome.wake_parent {
            wake = Some(slot.parent_task);
            count += 1;
          }
        }
        if release {
          self.ops.release_slot(key);
          self.notify_op_freed();
        }
        if let Some(parent) = wake {
          self.wake_task(parent);
        }
      }
      self.fired_timers.clear();
      count
    }

    pub(crate) fn abandon_op(&mut self, key: SlabKey) {
      let mut cancel_id = None;
      let mut remove_timer = None;
      let mut release_now = false;
      let is_multi = matches!(
        self.ops.slots.get(key).map(|s| &s.kind),
        Some(OpKind::Multi(_))
      );
      if is_multi {
        (cancel_id, release_now) = self.abandon_multi_slot(key);
      } else if let Some(slot) = self.ops.slots.get_mut(key) {
        match &mut slot.kind {
          OpKind::Single {
            in_backend,
            cancelled,
            ownership,
            cleanup,
            cqe,
            ..
          } => {
            *ownership = op_flags::SingleOwnership::Abandoned;
            let decision = op_flags::decide_abandon(*in_backend, *cancelled);
            *cancelled = decision.new_cancelled;
            if decision.send_cancel {
              cancel_id = Some(OpId(key.slot()));
            }
            if decision.release_now {
              if let Some(done_cqe) = cqe.take() {
                let clean = cleanup.clone();
                cleanup_raced_cqe(
                  done_cqe,
                  &clean,
                  self.raw_close,
                  &mut self.fixed,
                  &self.buf_groups,
                  &self.lease,
                  &self.deferred,
                );
              }
              release_now = true;
            }
          }
          OpKind::Timer { fired, cancelled, abandoned } => {
            let dec = op_flags::decide_timer_abandon(op_flags::TimerOpFlags {
              fired: *fired,
              cancelled: *cancelled,
              abandoned: *abandoned,
            });
            *abandoned = dec.next.abandoned;
            if dec.remove_timer {
              remove_timer = Some(u64::from(key.slot()));
            }
            release_now = dec.release_now;
          }
          OpKind::Empty | OpKind::Multi(_) => {}
        }
      }
      if let Some(tid) = remove_timer {
        self.time.remove(tid);
      }
      if release_now {
        self.ops.release_slot(key);
        self.notify_op_freed();
      }
      if let Some(id) = cancel_id {
        self.cancel_in_backend(id);
      }
    }

    fn is_turn_batch_linked(&self, idx: usize) -> bool {
      self.turn_batch[idx].link != crate::backend::Link::None
        || (idx > 0
          && self.turn_batch[idx - 1].link != crate::backend::Link::None)
    }

    fn remove_from_turn_batch(&mut self, pos: usize, end: usize) {
      let last = self.turn_batch.len() - 1;
      if pos > 0 && self.turn_batch[pos - 1].link != crate::backend::Link::None
      {
        self.turn_batch[pos - 1].link = crate::backend::Link::None;
      }
      for sub in &self.turn_batch[pos..end] {
        if let Some((_, slot)) = self.ops.slots.get_mut_by_slot(sub.id.0) {
          slot.turn_batch_idx = NO_IDX;
        }
      }
      let preserve_order = end > pos + 1
        || self.is_turn_batch_linked(pos)
        || (last != pos && self.is_turn_batch_linked(last));
      if preserve_order {
        let count = end - pos;
        self.turn_batch[pos..].rotate_left(count);
        let new_len = self.turn_batch.len() - count;
        self.turn_batch.truncate(new_len);
        for i in pos..self.turn_batch.len() {
          let shifted_id = self.turn_batch[i].id.0;
          if let Some((_, shifted)) = self.ops.slots.get_mut_by_slot(shifted_id)
          {
            shifted.turn_batch_idx = i as u32;
          }
        }
      } else {
        self.turn_batch.swap_remove(pos);
        if pos < self.turn_batch.len() {
          let swapped_id = self.turn_batch[pos].id.0;
          if let Some((_, swapped)) = self.ops.slots.get_mut_by_slot(swapped_id)
          {
            swapped.turn_batch_idx = pos as u32;
          }
        }
      }
    }

    fn cancel_in_backend(&mut self, id: OpId) {
      if !self.turn_batch.is_empty()
        && let Some((_, slot)) = self.ops.slots.get_mut_by_slot(id.0)
        && slot.turn_batch_idx != NO_IDX
      {
        let pos = slot.turn_batch_idx as usize;
        if pos < self.turn_batch.len() && self.turn_batch[pos].id == id {
          let mut end = pos + 1;
          while end < self.turn_batch.len()
            && self.turn_batch[end - 1].link == crate::backend::Link::Soft
          {
            end += 1;
          }
          if end == pos + 1 {
            self.remove_from_turn_batch(pos, end);
            self.handle_cqe(Cqe::err(id, Error::cancelled()));
            return;
          }
          let mut cancelled =
            CoreVec::with_capacity_in(end - pos, self.alloc.clone());
          for sub in &self.turn_batch[pos..end] {
            cancelled.push(sub.id);
          }
          self.remove_from_turn_batch(pos, end);
          for cid in cancelled {
            self.handle_cqe(Cqe::err(cid, Error::cancelled()));
          }
          return;
        }
        slot.turn_batch_idx = NO_IDX;
      }
      self
        .backend
        .cancel(id, &mut Completions::from_core(&mut self.completions));
      let _ = self.process_completions();
    }

    fn abandon_multi_slot(&mut self, key: SlabKey) -> (Option<OpId>, bool) {
      let Some(slot) = self.ops.slots.get_mut(key) else {
        return (None, false);
      };
      let OpKind::Multi(multi) = &mut slot.kind else {
        return (None, false);
      };
      let MultiOpState {
        cqes,
        terminal,
        cleanup,
        in_backend,
        cancelled,
        abandoned,
      } = multi.as_mut();
      *abandoned = true;
      let clean = cleanup.clone();
      while let Some(queued) = cqes.pop_front() {
        cleanup_raced_cqe(
          queued,
          &clean,
          self.raw_close,
          &mut self.fixed,
          &self.buf_groups,
          &self.lease,
          &self.deferred,
        );
      }
      if let Some(term) = terminal.take() {
        cleanup_raced_cqe(
          term,
          &clean,
          self.raw_close,
          &mut self.fixed,
          &self.buf_groups,
          &self.lease,
          &self.deferred,
        );
      }
      let decision = op_flags::decide_abandon(*in_backend, *cancelled);
      *cancelled = decision.new_cancelled;
      if decision.send_cancel {
        (Some(OpId(key.slot())), decision.release_now)
      } else {
        (None, decision.release_now)
      }
    }

    pub(crate) fn cancel_op_soft(&mut self, key: SlabKey) {
      let mut cancel_id = None;
      let mut immediate_cancel = false;
      let mut wake = None;
      if let Some(slot) = self.ops.slots.get_mut(key) {
        match &mut slot.kind {
          OpKind::Single { in_backend, cancelled, cqe, .. } => {
            match op_flags::decide_single_cancel(
              *in_backend,
              *cancelled,
              cqe.is_some(),
            ) {
              op_flags::CancelDecision::NoOp => {}
              op_flags::CancelDecision::SendBackendCancel => {
                *cancelled = true;
                cancel_id = Some(OpId(key.slot()));
              }
              op_flags::CancelDecision::ImmediateCancel => {
                *cancelled = true;
                immediate_cancel = true;
              }
            }
          }
          OpKind::Multi(multi) => {
            let MultiOpState { in_backend, cancelled, abandoned, .. } =
              multi.as_mut();
            let dec = op_flags::decide_multi_cancel(op_flags::MultiOpFlags {
              in_backend: *in_backend,
              cancelled: *cancelled,
              abandoned: *abandoned,
            });
            *cancelled = dec.next.cancelled;
            if dec.send_cancel {
              cancel_id = Some(OpId(key.slot()));
            }
          }
          OpKind::Timer { fired, cancelled, abandoned } => {
            let dec = op_flags::decide_timer_cancel(op_flags::TimerOpFlags {
              fired: *fired,
              cancelled: *cancelled,
              abandoned: *abandoned,
            });
            *cancelled = dec.next.cancelled;
            if dec.remove_timer {
              self.time.remove(u64::from(key.slot()));
            }
            if dec.wake_parent {
              wake = Some(slot.parent_task);
            }
          }
          OpKind::Empty => {}
        }
      }
      if let Some(id) = cancel_id {
        self.cancel_in_backend(id);
      } else if immediate_cancel {
        self.handle_cqe(Cqe::err(OpId(key.slot()), Error::cancelled()));
      }
      if let Some(parent) = wake {
        self.wake_task(parent);
      }
    }

    pub(crate) fn submit_multi_in_slot<S: 'static>(
      &mut self,
      state: S,
      build: ErasedBuildFn,
      cleanup: RacedCleanup,
      parent_task: SlabKey,
    ) -> core::result::Result<SlabKey, (Error, S)> {
      let lease_id = self.lease_id();
      let alloc = self.alloc.clone();
      let Some((key, block, slot)) = self.ops.alloc_slot() else {
        return Err((Error::new(ErrorKind::ResourceBusy), state));
      };
      // SAFETY: `key` exclusively owns `block`.
      let s_ptr =
        unsafe { slot.state.store(state, block, &alloc) }.cast::<u8>();
      // SAFETY: `s_ptr` points to the pinned `S` just stored in `slot.state`.
      let op_result = unsafe { build(s_ptr, lease_id, &alloc) };
      match op_result {
        Ok(sys_op) => {
          let Ok(multi) = CoreBox::try_new_in(
            MultiOpState {
              cqes: AllocDeque::new_in(alloc.clone()),
              terminal: None,
              cleanup,
              in_backend: true,
              cancelled: false,
              abandoned: false,
            },
            alloc,
          ) else {
            // SAFETY: `store::<S>` wrote `S` into `slot.state`.
            let recovered = unsafe { slot.state.take::<S>(block, &self.alloc) };
            let _ = self.ops.slots.try_remove(key);
            return Err((Error::new(ErrorKind::OutOfMemory), recovered));
          };
          slot.parent_task = parent_task;
          slot.kind = OpKind::Multi(multi);
          self.push_turn_batch(Submission::new(OpId(key.slot()), sys_op));
          Ok(key)
        }
        Err(err) => {
          // SAFETY: `store::<S>` wrote `S` into `slot.state`.
          let recovered = unsafe { slot.state.take::<S>(block, &alloc) };
          let _ = self.ops.slots.try_remove(key);
          Err((err, recovered))
        }
      }
    }
  }

  struct DriverDropPanicGuard<'a> {
    driver: &'a mut DriverInner,
    armed: bool,
  }

  impl Drop for DriverDropPanicGuard<'_> {
    fn drop(&mut self) {
      if self.armed {
        self.driver.leak_pinned_dma_state();
      }
    }
  }

  impl DriverInner {
    fn leak_pinned_dma_state(&mut self) {
      let empty_ops =
        OpPool::try_new_in(0, self.alloc.clone()).unwrap_or_else(|_| {
          unreachable!("zero-capacity OpPool never allocates")
        });
      let stuck_ops = core::mem::replace(&mut self.ops, empty_ops);
      let _ = core::mem::ManuallyDrop::new(stuck_ops);
      let empty_bufs = BufGroupTable::new_in(self.alloc.clone());
      let stuck_bufs = core::mem::replace(&mut self.buf_groups, empty_bufs);
      let _ = core::mem::ManuallyDrop::new(stuck_bufs);
    }

    fn drop_tasks_and_cancel_ops(&mut self) {
      let mut task_keys = CoreVec::new_in(self.alloc.clone());
      self.tasks.slots.for_each_occupied_key(|key| task_keys.push(key));
      let mut task_drops =
        CoreVec::with_capacity_in(task_keys.len(), self.alloc.clone());
      for key in task_keys {
        if let Some((_sidx, guard)) = self.tasks.prepare_release(key) {
          task_drops.push(guard);
        }
      }
      drop(task_drops);
      let mut queued = CoreVec::new_in(self.alloc.clone());
      core::mem::swap(&mut queued, &mut self.turn_batch);
      for sub in queued {
        self.handle_cqe(Cqe::err(sub.id, Error::cancelled()));
      }
      let mut to_cancel = CoreVec::new_in(self.alloc.clone());
      self.ops.slots.for_each_occupied_key(|key| to_cancel.push(key));
      for key in to_cancel {
        self.abandon_op(key);
      }
      self.turn_batch.clear();
    }
    fn has_in_flight_ops(&mut self) -> bool {
      let mut pending = false;
      self.ops.slots.for_each_occupied(|slot| {
        if slot.kind.is_in_backend() {
          pending = true;
        }
      });
      pending
    }
  }

  impl Drop for DriverInner {
    fn drop(&mut self) {
      self.lease.detach();
      self.buf_groups.detach_only();
      let mut guard = DriverDropPanicGuard { driver: self, armed: true };
      guard.driver.drop_tasks_and_cancel_ops();
      let mut any_stuck = false;
      for _ in 0..8 {
        if !guard.driver.has_in_flight_ops() {
          any_stuck = false;
          break;
        }
        any_stuck = true;
        let _ = guard.driver.backend.wait(
          Some(Duration::from_millis(5)),
          &mut Completions::from_core(&mut guard.driver.completions),
        );
        let _ = guard.driver.process_completions();
      }
      if any_stuck {
        any_stuck = guard.driver.has_in_flight_ops();
      }
      guard.armed = false;
      drop(guard);
      if any_stuck {
        self.leak_pinned_dma_state();
      } else {
        // SAFETY: all in-flight operations retired; drop backend before freeing
        // pinned state and registered buffer-ring memory.
        unsafe { core::mem::ManuallyDrop::drop(&mut self.backend) };
        self.buf_groups.detach_all();
      }
    }
  }

  pub struct WeakDriver(AllocWeak<RefCell<DriverInner>>);

  impl Clone for WeakDriver {
    #[inline]
    fn clone(&self) -> Self {
      Self(self.0.clone())
    }
  }

  impl WeakDriver {
    #[inline]
    pub(crate) const fn empty() -> Self {
      Self(AllocWeak::new())
    }

    #[inline]
    pub(crate) fn from_rc(rc: &AllocRc<RefCell<DriverInner>>) -> Self {
      Self(AllocRc::downgrade(rc))
    }

    #[inline]
    pub(crate) fn upgrade(&self) -> Option<AllocRc<RefCell<DriverInner>>> {
      self.0.upgrade()
    }

    #[inline]
    pub(crate) fn is_same(
      &self,
      other: &AllocRc<RefCell<DriverInner>>,
    ) -> bool {
      self.0.ptr_eq_rc(other)
    }
  }

  impl fmt::Debug for WeakDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.write_str("WeakDriver")
    }
  }

  /// Handle to a single-threaded `!Send` I/O driver.
  ///
  /// Cloning a `Lio` creates another handle to the same driver on the current
  /// thread. Dropping the last `Lio` cancels in-flight operations and drains
  /// kernel completions before releasing pinned operation memory.
  pub struct Lio {
    pub(crate) inner: AllocRc<RefCell<DriverInner>>,
    _not_send: PhantomData<*const ()>,
  }

  impl Clone for Lio {
    #[inline]
    fn clone(&self) -> Self {
      Self { inner: self.inner.clone(), _not_send: PhantomData }
    }
  }

  impl fmt::Debug for Lio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.write_str("Lio")
    }
  }

  impl Lio {
    #[cfg(test)]
    pub(crate) fn new_with_backend<B: IoBackend + 'static>(
      backend: B,
      capacity: usize,
    ) -> Result<Self> {
      Self::new_with_allocator(backend, capacity, crate::alloc::test_alloc())
    }

    pub fn new_with_allocator<
      B: IoBackend + 'static,
      A: Allocator + 'static,
    >(
      backend: B,
      capacity: usize,
      alloc: A,
    ) -> Result<Self> {
      Self::new_with_config(backend, LioConfig::with_capacity(capacity), alloc)
    }

    pub fn new_with_config<B: IoBackend + 'static, A: Allocator + 'static>(
      mut backend: B,
      config: LioConfig,
      alloc: A,
    ) -> Result<Self> {
      if config.op_capacity == 0 || config.task_capacity == 0 {
        return Err(Error::new(ErrorKind::InvalidInput));
      }
      let handle = AllocHandle::new(alloc)
        .map_err(|AllocError| Error::new(ErrorKind::OutOfMemory))?;
      backend.init(config.op_capacity, handle.clone())?;
      let caps = backend.capabilities();
      let raw_close = backend.raw_close();
      let origin = backend.now();
      let boxed_backend = ErasedBackend::try_new(backend, handle.clone())
        .map_err(|AllocError| Error::new(ErrorKind::OutOfMemory))?;
      Self::finish_init(boxed_backend, caps, raw_close, origin, config, handle)
    }

    fn finish_init(
      backend: ErasedBackend,
      caps: Caps,
      raw_close: RawCloseFn,
      origin: Instant,
      config: LioConfig,
      handle: AllocHandle,
    ) -> Result<Self> {
      let oom = |_: AllocError| Error::new(ErrorKind::OutOfMemory);
      let ops =
        OpPool::try_new_in(config.op_capacity, handle.clone()).map_err(oom)?;
      let tasks = TaskPool::try_new_in(
        config.task_capacity,
        config.growable_tasks,
        handle.clone(),
      )
      .map_err(oom)?;
      let fixed = FixedTable::try_new_in(
        caps.fixed_base,
        caps.fixed_files,
        handle.clone(),
      )
      .map_err(oom)?;
      let buf_groups = BufGroupTable::new_in(handle.clone());
      let time = TimeManager::with_capacity_in(
        config.op_capacity,
        origin,
        handle.clone(),
      )
      .map_err(oom)?;
      let turn_batch =
        CoreVec::try_with_capacity_in(config.op_capacity, handle.clone())
          .map_err(oom)?;
      let completions =
        CoreVec::try_with_capacity_in(config.op_capacity, handle.clone())
          .map_err(oom)?;
      let scratch_cqes = CoreVec::try_with_capacity_in(
        config.op_capacity.min(64),
        handle.clone(),
      )
      .map_err(oom)?;
      let fired_timers = CoreVec::new_in(handle.clone());
      let (deferred, lease) = SharedDeferred::new_pair(&handle)?;
      let deferred_bind = deferred.clone();
      let rc_alloc = handle.clone();
      let inner = AllocRc::try_new_in(
        RefCell::new(DriverInner {
          backend: core::mem::ManuallyDrop::new(backend),
          caps,
          raw_close,
          ops,
          tasks,
          fixed,
          buf_groups,
          time,
          turn_batch,
          completions,
          scratch_cqes,
          fired_timers,
          lease,
          deferred,
          next_group_id: 1,
          immediate_completions: false,
          alloc: handle,
        }),
        rc_alloc,
      )
      .map_err(oom)?;
      *deferred_bind.driver.borrow_mut() =
        Some(WeakDriver(AllocRc::downgrade(&inner)));
      Ok(Self { inner, _not_send: PhantomData })
    }

    #[inline]
    pub(crate) fn downgrade(&self) -> WeakDriver {
      WeakDriver(AllocRc::downgrade(&self.inner))
    }

    #[inline]
    pub fn alloc(&self) -> AllocHandle {
      self.inner.borrow().alloc.clone()
    }

    #[inline]
    pub fn capabilities(&self) -> Caps {
      self.inner.borrow().caps
    }

    #[inline]
    pub fn now(&self) -> Instant {
      let mut d = self.inner.borrow_mut();
      let raw = d.backend.now();
      d.time.sample(raw)
    }

    #[inline]
    pub fn is_full(&self) -> bool {
      let d = self.inner.borrow();
      !d.ops.slots.has_free_slot() || !d.tasks.has_unreserved_slot()
    }

    pub(crate) fn pause_time(&self) {
      let mut d = self.inner.borrow_mut();
      let raw = d.backend.now();
      d.time.pause(raw);
    }

    pub(crate) fn resume_time(&self) {
      let mut d = self.inner.borrow_mut();
      let raw = d.backend.now();
      d.time.resume(raw);
    }

    pub(crate) fn advance_time(&self, duration: Duration) {
      let mut d = self.inner.borrow_mut();
      let raw = d.backend.now();
      d.time.advance(raw, duration);
    }

    pub fn register_buf_group(
      &self,
      group: u16,
      buf_size: u32,
      count: u16,
    ) -> Result<()> {
      let mut d = self.inner.borrow_mut();
      let deferred_ptr = AllocRc::as_ptr(&d.deferred).cast_mut().cast::<()>();
      let pool = d.buf_groups.insert(
        group,
        buf_size,
        count,
        deferred_ptr,
        deferred_replenish_buf,
      )?;
      let Some(rings) = d.backend.buf_rings() else {
        let _ = d.buf_groups.remove(group);
        return Err(Error::unsupported());
      };
      // SAFETY: `pool` keeps `base_ptr` valid until `unregister_buf_ring` or
      // backend drop.
      let res = unsafe {
        rings.register_buf_ring(group, pool.base_ptr(), buf_size, count)
      };
      if let Err(err) = res {
        let _ = d.buf_groups.remove(group);
        return Err(err);
      }
      Ok(())
    }

    pub fn unregister_buf_group(&self, group: u16) -> Result<()> {
      let mut d = self.inner.borrow_mut();
      if !d.buf_groups.contains(group) {
        return Err(Error::new(ErrorKind::NotFound));
      }
      if let Some(rings) = d.backend.buf_rings() {
        rings.unregister_buf_ring(group)?;
      }
      d.deferred.queues.borrow_mut().purge_buf_returns(group);
      let _ = d.buf_groups.remove(group);
      Ok(())
    }

    #[inline]
    pub fn try_run(&self) -> Result<usize> {
      self.drive(Some(Duration::ZERO))
    }

    #[inline]
    pub fn run(&self) -> Result<usize> {
      self.drive(None)
    }

    #[inline]
    pub fn run_timeout(&self, timeout: Duration) -> Result<usize> {
      self.drive(Some(timeout))
    }

    fn drive(&self, timeout: Option<Duration>) -> Result<usize> {
      let _poll_scope = PollScope::enter(&self.inner);
      let mut progressed = self.step_ready_and_wakers();
      progressed += self.flush_and_drain()?;
      if progressed > 0 {
        progressed += self.step_ready_and_wakers();
        progressed += self.flush_and_drain()?;
        return Ok(progressed);
      }
      {
        let mut d_ref = self.inner.borrow_mut();
        let d = &mut *d_ref;
        let had_immediate =
          core::mem::replace(&mut d.immediate_completions, false);
        let wait_dur = if had_immediate {
          Some(Duration::ZERO)
        } else if d.time.is_empty() {
          timeout
        } else {
          let raw_now = d.backend.now();
          d.time.wait_timeout(raw_now, timeout)
        };
        d.backend
          .wait(wait_dur, &mut Completions::from_core(&mut d.completions))?;
        progressed += d.process_completions();
        let raw_after = d.backend.now();
        if d.time.is_empty() {
          let _ = d.time.sample(raw_after);
        } else {
          progressed += d.process_expired_timers_at(raw_after);
        }
      }
      progressed += self.step_ready_and_wakers();
      progressed += self.flush_and_drain()?;
      Ok(progressed)
    }

    fn flush_and_drain(&self) -> Result<usize> {
      let (count, has_wakers) = {
        let mut d = self.inner.borrow_mut();
        let count = d.flush_turn_batch()?;
        (count, !d.tasks.pending_wakers.is_empty())
      };
      if has_wakers {
        Ok(count + drain_pending_wakers(&self.inner))
      } else {
        Ok(count)
      }
    }

    pub(crate) fn step_ready_and_wakers(&self) -> usize {
      let (max_turns, mut has_wakers) = {
        let d = self.inner.borrow();
        let w = !d.tasks.pending_wakers.is_empty();
        if d.tasks.ready.is_empty() && !w {
          return 0;
        }
        ((d.tasks.slots.total_slots().max(1) as usize) * 4 + 4, w)
      };
      let mut count = 0usize;
      for _ in 0..max_turns {
        if has_wakers {
          count += drain_pending_wakers(&self.inner);
        }
        let next = {
          let mut d = self.inner.borrow_mut();
          has_wakers = !d.tasks.pending_wakers.is_empty();
          let Some(key) = d.tasks.ready.pop_front() else {
            if has_wakers {
              continue;
            }
            break;
          };
          let block = d.tasks.inline_block(key.slot());
          let now = d.time.cached_now();
          let alloc = d.alloc.clone();
          let Some(slot) = d.tasks.slots.get_mut(key) else {
            continue;
          };
          slot.in_ready = false;
          let TaskFlavor::Managed { poll_fn } = slot.flavor else {
            continue;
          };
          assert!(!slot.polling, "re-entrant poll of task slot");
          slot.polling = true;
          slot.woke_during_poll = false;
          let ptr = slot.storage.data_ptr(block);
          Some((key, ptr, poll_fn, now, alloc))
        };
        let Some((key, ptr, poll_fn, now, alloc)) = next else {
          continue;
        };
        count += 1;
        let guard = ManagedPollGuard::new(&self.inner, key);
        let bound_task = Cell::new(Some(key));
        let cx = Cx::new_bound(&self.inner, &bound_task, now, &alloc);
        // SAFETY: `slot.polling` holds exclusive access to `ptr` while
        // `DriverInner` is unborrowed.
        let step = unsafe { poll_fn(ptr, cx) };
        guard.disarm();
        has_wakers = self.finish_managed_poll_inner(key, step);
      }
      count
    }

    pub(crate) fn release_task_safe(&self, key: SlabKey) {
      let detached = self.inner.borrow_mut().tasks.prepare_release(key);
      let has_wakers = if let Some((slot_idx, guard)) = detached {
        drop(guard);
        let mut d = self.inner.borrow_mut();
        d.tasks.finish_release(slot_idx);
        !d.tasks.pending_wakers.is_empty()
      } else {
        false
      };
      if has_wakers {
        let _ = drain_pending_wakers(&self.inner);
      }
    }

    pub(crate) fn finish_managed_poll(&self, key: SlabKey, step: TaskStep) {
      let _ = self.finish_managed_poll_inner(key, step);
    }

    fn finish_managed_poll_inner(&self, key: SlabKey, step: TaskStep) -> bool {
      match step {
        TaskStep::Done => true,
        TaskStep::Pending => {
          let mut cancel_now = false;
          let has_wakers = {
            let mut d = self.inner.borrow_mut();
            let mut requeue = false;
            if let Some(slot) = d.tasks.slots.get_mut(key) {
              slot.polling = false;
              if slot.cancel_after_poll {
                cancel_now = true;
              } else if slot.woke_during_poll {
                slot.woke_during_poll = false;
                slot.in_ready = true;
                requeue = true;
              }
            }
            if requeue {
              d.tasks.ready.push_back(key);
            }
            !d.tasks.pending_wakers.is_empty()
          };
          if cancel_now {
            self.release_task_safe(key);
          }
          has_wakers
        }
      }
    }

    pub fn block_on<M: OpModel>(&self, model: M) -> Result<M::Item> {
      self.block_on_future(Io::on(model, self.clone()))
    }

    pub fn block_on_future<F: core::future::IntoFuture>(
      &self,
      fut: F,
    ) -> Result<F::Output> {
      let mut cx = Context::from_waker(Waker::noop());
      let mut fut = core::pin::pin!(fut.into_future());
      #[cfg(test)]
      let mut turns = 0u32;
      loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
          let _ = self.flush_and_drain()?;
          return Ok(out);
        }
        let _ = self.run()?;
        #[cfg(test)]
        test_budget::step(&mut turns);
      }
    }
  }

  pub fn drain_pending_wakers(rc: &AllocRc<RefCell<DriverInner>>) -> usize {
    let mut count = 0usize;
    loop {
      let next = match rc.try_borrow_mut() {
        Ok(mut d) => d.tasks.pending_wakers.pop_front(),
        Err(_) => break,
      };
      let Some(waker) = next else {
        break;
      };
      count += 1;
      waker.wake();
    }
    count
  }

  pub fn retire_finished_managed_slot(
    driver: &AllocRc<RefCell<DriverInner>>,
    key: SlabKey,
  ) -> bool {
    let (cancelled, detached) = {
      let mut d = driver.borrow_mut();
      let Some(slot) = d.tasks.slots.get_mut(key) else {
        return true;
      };
      let cancelled = slot.cancel_after_poll;
      slot.polling = false;
      (cancelled, d.tasks.prepare_release(key))
    };
    if let Some((slot_idx, guard)) = detached {
      drop(guard);
      let has_wakers = {
        let mut d = driver.borrow_mut();
        d.tasks.finish_release(slot_idx);
        !d.tasks.pending_wakers.is_empty()
      };
      if has_wakers {
        let _ = drain_pending_wakers(driver);
      }
    }
    cancelled
  }

  pub struct ManagedPollGuard<'a> {
    driver: &'a AllocRc<RefCell<DriverInner>>,
    key: SlabKey,
    armed: bool,
  }

  impl<'a> ManagedPollGuard<'a> {
    #[inline]
    pub(crate) fn new(
      driver: &'a AllocRc<RefCell<DriverInner>>,
      key: SlabKey,
    ) -> Self {
      Self { driver, key, armed: true }
    }

    #[inline]
    pub(crate) fn disarm(mut self) {
      self.armed = false;
    }
  }

  impl Drop for ManagedPollGuard<'_> {
    fn drop(&mut self) {
      if !self.armed {
        return;
      }
      let detached = match self.driver.try_borrow_mut() {
        Ok(mut d) => {
          if let Some(slot) = d.tasks.slots.get_mut(self.key) {
            slot.polling = false;
            d.tasks.prepare_release(self.key)
          } else {
            None
          }
        }
        Err(_) => None,
      };
      if let Some((slot_idx, guard)) = detached {
        drop(guard);
        if let Ok(mut d) = self.driver.try_borrow_mut() {
          d.tasks.finish_release(slot_idx);
        }
        let _ = drain_pending_wakers(self.driver);
      }
    }
  }

  #[cfg(test)]
  pub fn resolve_recv_buf(
    driver: &AllocRc<RefCell<DriverInner>>,
    group: u16,
    cqe: Cqe,
  ) -> Result<crate::buf::RecvBuf> {
    driver.borrow().buf_groups.resolve(group, cqe)
  }

  #[cfg(kani)]
  mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn poll_scope_nested_depth_returns_to_zero() {
      let alloc = crate::alloc::test_alloc();
      let shared =
        AllocRc::try_new_in(SharedDeferred::new_in(alloc.clone()), alloc)
          .unwrap();
      assert_eq!(shared.active_polls.get(), 0);
      {
        shared.active_polls.set(shared.active_polls.get() + 1);
        let _outer = PollScope(shared.clone());
        assert_eq!(shared.active_polls.get(), 1);
        {
          shared.active_polls.set(shared.active_polls.get() + 1);
          let _inner = PollScope(shared.clone());
          assert_eq!(shared.active_polls.get(), 2);
        }
        assert_eq!(shared.active_polls.get(), 1);
      }
      assert_eq!(shared.active_polls.get(), 0);
    }

    #[kani::proof]
    fn lio_config_with_capacity_sets_capacity() {
      let cap: usize = kani::any();
      let cfg = LioConfig::with_capacity(cap);
      assert_eq!(cfg.op_capacity, cap);
    }
  }
}
pub use runtime::*;

#[cfg(test)]
pub(crate) mod test_budget {
  pub(crate) fn step(turns: &mut u32) {
    *turns += 1;
    assert!(*turns < 4096, "driver loop exceeded test turn budget");
  }
}
