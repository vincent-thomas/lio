//! State-machine traits ([`OpModel`], [`OpStream`]), linear [`Cx`], and channel/future adapters.
//!
//! [`OpModel::poll`] takes a move-only [`Cx<'a>`] by value and returns either
//! [`Step::Pending(Parked<'a>)`](Step::Pending) or [`Step::Done(item, Cx<'a>)`](Step::Done),
//! enforcing at compile time that a model registers at most one active waiter
//! per turn. [`Io`] and [`IoStream`] wrap any model
//! so callers can run it via `.await`, [`.when_done(cb)`](Io::when_done),
//! or channels without coupling the model to a specific consumption mode.

#[cfg_attr(verus_keep_ghost, verifier::external)]
pub(crate) mod io;
pub(crate) mod timed_state;

pub(crate) use io::{Io, IoStream};
pub use io::{IoFuture, Items, Unbound};

#[allow(clippy::redundant_pub_crate)]
#[cfg_attr(verus_keep_ghost, verifier::external)]
mod imp {
  use core::cell::{Cell, RefCell};
  use core::fmt;
  use core::marker::PhantomData;
  use core::time::Duration;

  use crate::alloc::{AllocHandle, AllocRc};
  use crate::backend::sys::{
    CapFlags, Caps, Completions, Cqe, Link, OpId, Submission, SysOp,
  };
  use crate::driver::ops::{NO_IDX, OpKind, RacedCleanup};
  use crate::driver::tasks::{TaskFlavor, TaskPollFn};
  use crate::driver::{DriverInner, WeakDriver, drain_pending_wakers};
  use crate::error::{Error, ErrorKind, Result};
  use crate::handle::{FixedSlot, Handle, OpTarget, RawHandle};
  use crate::slab::SlabKey;
  use crate::time::Instant;
  use sealed::Sealed;

  pub struct Parked<'a>(
    PhantomData<fn(&'a ()) -> &'a ()>,
    PhantomData<*const ()>,
  );

  pub enum Step<'a, T> {
    Pending(Parked<'a>),
    Done(T, Cx<'a>),
  }

  impl<'a, T> Step<'a, T> {
    #[inline]
    pub const fn is_pending(&self) -> bool {
      matches!(self, Self::Pending(_))
    }

    #[inline]
    pub const fn is_done(&self) -> bool {
      matches!(self, Self::Done(_, _))
    }

    #[inline]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Step<'a, U> {
      match self {
        Self::Pending(p) => Step::Pending(p),
        Self::Done(val, cx) => Step::Done(f(val), cx),
      }
    }
  }

  pub enum Next<'a, T> {
    Pending(Parked<'a>),
    Item(T, Cx<'a>),
    End(Cx<'a>),
  }

  pub enum Transition<S, T> {
    Next(S),
    Done(T),
  }

  /// State machine driven by a linear [`Cx`].
  ///
  /// Reusing `cx` across loop iterations without rebinding through [`crate::ready!`]
  /// is rejected at compile time:
  ///
  /// ```compile_fail
  /// use lio_core::model::{Cx, OpModel, Step};
  ///
  /// fn bad_loop<'a, M: OpModel>(items: &mut [M], cx: Cx<'a>) -> Step<'a, ()> {
  ///   for item in items {
  ///     let _ = item.poll(cx);
  ///   }
  ///   unreachable!()
  /// }
  /// ```
  pub trait OpModel {
    type Item;

    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item>;
  }

  impl<M: OpModel + ?Sized> OpModel for &mut M {
    type Item = M::Item;

    #[inline]
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
      (**self).poll(cx)
    }
  }

  pub trait OpStream {
    type Item;

    fn poll_next<'a>(&mut self, cx: Cx<'a>) -> Next<'a, Self::Item>;
  }

  impl<S: OpStream + ?Sized> OpStream for &mut S {
    type Item = S::Item;

    #[inline]
    fn poll_next<'a>(&mut self, cx: Cx<'a>) -> Next<'a, Self::Item> {
      (**self).poll_next(cx)
    }
  }

  pub struct LocalWaker {
    driver: WeakDriver,
    task: SlabKey,
    _not_send: PhantomData<*const ()>,
  }

  impl Clone for LocalWaker {
    #[inline]
    fn clone(&self) -> Self {
      Self {
        driver: self.driver.clone(),
        task: self.task,
        _not_send: PhantomData,
      }
    }
  }

  impl LocalWaker {
    #[inline]
    pub fn wake(self) {
      self.wake_by_ref();
    }

    #[inline]
    pub fn wake_by_ref(&self) {
      if let Some(rc) = self.driver.upgrade() {
        rc.borrow_mut().wake_task(self.task);
        let _ = drain_pending_wakers(&rc);
      }
    }
  }

  impl fmt::Debug for LocalWaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.debug_struct("LocalWaker")
        .field("task", &self.task)
        .finish_non_exhaustive()
    }
  }

  pub(crate) enum LazyTask {
    Bound,
    Managed(TaskPollFn),
    External,
  }

  impl Copy for LazyTask {}

  #[allow(clippy::expl_impl_clone_on_copy)]
  impl Clone for LazyTask {
    #[inline]
    fn clone(&self) -> Self {
      *self
    }
  }

  /// Move-only per-turn driver context proving single-waiter discipline.
  ///
  /// Only three methods are public (`alloc`, `now`, `waker`); child models receive
  /// `cx` through [`crate::ready!`] or [`OpModel::poll`], which either returns `cx`
  /// on immediate completion or consumes it into [`Parked`].
  pub struct Cx<'a> {
    driver: &'a AllocRc<RefCell<DriverInner>>,
    task_slot: &'a Cell<Option<SlabKey>>,
    lazy_task: LazyTask,
    now: Instant,
    alloc: &'a AllocHandle,
    _not_send: PhantomData<*const ()>,
  }

  impl<'a> Cx<'a> {
    #[inline]
    pub(crate) fn new_bound(
      driver: &'a AllocRc<RefCell<DriverInner>>,
      task_slot: &'a Cell<Option<SlabKey>>,
      now: Instant,
      alloc: &'a AllocHandle,
    ) -> Self {
      Self {
        driver,
        task_slot,
        lazy_task: LazyTask::Bound,
        now,
        alloc,
        _not_send: PhantomData,
      }
    }

    #[inline]
    pub(crate) fn new_lazy(
      driver: &'a AllocRc<RefCell<DriverInner>>,
      task_slot: &'a Cell<Option<SlabKey>>,
      lazy_task: LazyTask,
      now: Instant,
      alloc: &'a AllocHandle,
    ) -> Self {
      Self { driver, task_slot, lazy_task, now, alloc, _not_send: PhantomData }
    }

    #[inline]
    pub fn alloc(&self) -> AllocHandle {
      self.alloc.clone()
    }

    #[inline]
    pub(crate) fn alloc_ref(&self) -> &'a AllocHandle {
      self.alloc
    }

    #[inline]
    pub fn now(&self) -> Instant {
      self.now
    }

    #[inline]
    pub fn waker(&mut self) -> LocalWaker {
      LocalWaker {
        driver: WeakDriver::from_rc(self.driver),
        task: self.task_key(),
        _not_send: PhantomData,
      }
    }

    #[inline]
    pub fn reborrow(&mut self) -> Cx<'_> {
      Cx {
        driver: self.driver,
        task_slot: self.task_slot,
        lazy_task: self.lazy_task,
        now: self.now,
        alloc: self.alloc,
        _not_send: PhantomData,
      }
    }

    #[inline]
    #[allow(clippy::unused_self)]
    pub fn park(self) -> Parked<'a> {
      Parked(PhantomData, PhantomData)
    }

    #[inline]
    pub(crate) fn driver(&self) -> &'a AllocRc<RefCell<DriverInner>> {
      self.driver
    }

    #[inline]
    pub(crate) fn task_key_in(&self, d: &mut DriverInner) -> SlabKey {
      if let Some(key) = self.task_slot.get() {
        return key;
      }
      self.materialize_task_key(d)
    }

    #[cold]
    fn materialize_task_key(&self, d: &mut DriverInner) -> SlabKey {
      let (key, slot) = d.tasks.alloc_reserved();
      slot.flavor = match self.lazy_task {
        LazyTask::Managed(poll_fn) => TaskFlavor::Managed { poll_fn },
        LazyTask::External => TaskFlavor::ExternalFuture { waker: None },
        LazyTask::Bound => unreachable!("Bound Cx always has Some(key)"),
      };
      slot.polling = true;
      slot.woke_during_poll = false;
      self.task_slot.set(Some(key));
      key
    }

    #[inline]
    pub(crate) fn task_key(&self) -> SlabKey {
      if let Some(key) = self.task_slot.get() {
        return key;
      }
      let mut d = self.driver.borrow_mut();
      self.materialize_task_key(&mut d)
    }

    #[inline]
    pub fn caps(&self) -> Caps {
      self.driver.borrow().caps
    }

    #[inline]
    pub(crate) fn finish_ctx(&self) -> FinishCtx<'_> {
      FinishCtx { driver: FinishDriver::Cell(self.driver), alloc: self.alloc }
    }

    pub(crate) fn sleep(&mut self, duration: Duration) -> Option<TimerTicket> {
      let mut d = self.driver.borrow_mut();
      let raw_now = d.backend.now();
      let task = self.task_key_in(&mut d);
      let Some((key, _block, slot)) = d.ops.alloc_slot() else {
        d.tasks.push_op_waiter(task);
        return None;
      };
      slot.parent_task = task;
      slot.kind =
        OpKind::Timer { fired: false, cancelled: false, abandoned: false };
      let tid = u64::from(key.slot());
      d.time.schedule(tid, raw_now, duration);
      drop(d);
      Some(TimerTicket(OpTicket::new(key, WeakDriver::from_rc(self.driver))))
    }
  }

  pub(crate) struct BuildCtx<'a> {
    lease_id: *const (),
    alloc: &'a AllocHandle,
    raced_cleanup: Cell<Option<RacedCleanup>>,
  }

  impl BuildCtx<'_> {
    #[inline]
    pub(crate) fn check_target(&self, handle: &Handle) -> Result<OpTarget> {
      handle.checked_target(self.lease_id)
    }

    #[inline]
    pub(crate) fn alloc(&self) -> AllocHandle {
      self.alloc.clone()
    }

    #[inline]
    pub(crate) fn set_raced_cleanup(&self, cleanup: RacedCleanup) {
      self.raced_cleanup.set(Some(cleanup));
    }
  }

  enum FinishDriver<'a> {
    Cell(&'a AllocRc<RefCell<DriverInner>>),
    Ref(&'a DriverInner),
  }

  pub(crate) struct FinishCtx<'a> {
    driver: FinishDriver<'a>,
    alloc: &'a AllocHandle,
  }

  impl<'a> FinishCtx<'a> {
    #[inline]
    pub(crate) fn from_ref(
      driver: &'a DriverInner,
      alloc: &'a AllocHandle,
    ) -> Self {
      Self { driver: FinishDriver::Ref(driver), alloc }
    }

    #[inline]
    pub(crate) fn alloc(&self) -> AllocHandle {
      self.alloc.clone()
    }

    #[inline]
    pub(crate) fn adopt_raw_handle(&self, raw: usize) -> Handle {
      let raw_close = match self.driver {
        FinishDriver::Cell(rc) => rc.borrow().raw_close,
        FinishDriver::Ref(d) => d.raw_close,
      };
      // SAFETY: `raw` is a fresh descriptor produced by this driver's backend.
      unsafe {
        Handle::from_raw_in(
          RawHandle(raw as u64),
          raw_close,
          self.alloc.clone(),
        )
      }
    }

    #[inline]
    pub(crate) fn adopt_allocated_fixed(&self, idx: usize) -> Handle {
      let lease = match self.driver {
        FinishDriver::Cell(rc) => rc.borrow().lease.clone(),
        FinishDriver::Ref(d) => d.lease.clone(),
      };
      // SAFETY: `idx` is a fixed slot allocated by the kernel on this ring.
      let slot = unsafe { FixedSlot::from_raw(idx as u32) };
      Handle::from_fixed_in(slot, true, false, lease, self.alloc.clone())
    }

    #[inline]
    pub(crate) fn resolve_recv_buf(
      &self,
      group: u16,
      cqe: Cqe,
    ) -> Result<crate::buf::RecvBuf> {
      match self.driver {
        FinishDriver::Cell(rc) => rc.borrow().buf_groups.resolve(group, cqe),
        FinishDriver::Ref(d) => d.buf_groups.resolve(group, cqe),
      }
    }
  }

  struct OpTicket {
    key: SlabKey,
    driver: WeakDriver,
  }

  const _: () = assert!(
    core::mem::size_of::<OpTicket>() == 8 + core::mem::size_of::<usize>()
  );

  impl OpTicket {
    #[inline]
    fn new(key: SlabKey, driver: WeakDriver) -> Self {
      Self { key, driver }
    }

    #[inline]
    fn is_harvested(&self) -> bool {
      self.key.slot() == NO_IDX
    }

    #[inline]
    fn mark_harvested(&mut self) {
      self.key = SlabKey::from_u64(u64::MAX);
      self.driver = WeakDriver::empty();
    }

    fn cancel(&mut self) {
      if let Some(rc) = self.driver.upgrade() {
        let has_wakers = {
          let mut d = rc.borrow_mut();
          d.cancel_op_soft(self.key);
          !d.tasks.pending_wakers.is_empty()
        };
        if has_wakers {
          let _ = drain_pending_wakers(&rc);
        }
      }
    }
  }

  impl Drop for OpTicket {
    fn drop(&mut self) {
      if let Some(rc) = self.driver.upgrade() {
        let has_wakers = {
          let mut d = rc.borrow_mut();
          d.abandon_op(self.key);
          !d.tasks.pending_wakers.is_empty()
        };
        if has_wakers {
          let _ = drain_pending_wakers(&rc);
        }
      }
    }
  }

  pub(crate) struct Ticket<S: 'static>(OpTicket, PhantomData<S>);

  impl<S: 'static> Ticket<S> {
    #[inline]
    pub(crate) fn new(key: SlabKey, driver: WeakDriver) -> Self {
      Self(OpTicket::new(key, driver), PhantomData)
    }

    #[inline]
    pub(crate) fn rebind_task(
      &self,
      driver: &AllocRc<RefCell<DriverInner>>,
      task: SlabKey,
    ) {
      if let Some(slot) = driver.borrow_mut().ops.slots.get_mut(self.0.key) {
        slot.parent_task = task;
      }
    }

    pub(crate) fn rollback_unsubmitted(&mut self, d: &mut DriverInner) -> S {
      assert!(!self.0.is_harvested(), "Ticket rolled back after completion");
      let key = self.0.key;
      self.0.mark_harvested();
      let block = d.ops.inline_block(key.slot());
      let slot = d
        .ops
        .slots
        .get_mut(key)
        .unwrap_or_else(|| unreachable!("unsubmitted Ticket slot missing"));
      // SAFETY: `Ticket<S>` was created from `store::<S>`.
      let state = unsafe { slot.state.take::<S>(block, &d.alloc) };
      slot.kind = OpKind::Empty;
      slot.batch_remaining = 0;
      slot.turn_batch_idx = NO_IDX;
      let _ = d.ops.slots.try_remove(key);
      state
    }

    #[inline]
    pub(crate) fn poll_key_in(
      key: SlabKey,
      d: &mut DriverInner,
      task: SlabKey,
    ) -> Option<(Cqe, S)> {
      let block = d.ops.inline_block(key.slot());
      let slot = d.ops.slots.get_mut(key)?;
      slot.parent_task = task;
      let ready_cqe = match &mut slot.kind {
        OpKind::Single { cqe, .. } => cqe.take(),
        _ => None,
      };
      let cqe = ready_cqe?;
      // SAFETY: `key` was created from `store::<S>`.
      let state = unsafe { slot.state.take::<S>(block, &d.alloc) };
      slot.kind = OpKind::Empty;
      slot.batch_remaining = 0;
      slot.turn_batch_idx = NO_IDX;
      let _ = d.ops.slots.try_remove(key);
      d.notify_op_freed();
      Some((cqe, state))
    }

    pub(crate) fn poll_in(
      &mut self,
      d: &mut DriverInner,
      task: SlabKey,
    ) -> Option<(Cqe, S)> {
      assert!(!self.0.is_harvested(), "Ticket polled after completion");
      let res = Self::poll_key_in(self.0.key, d, task)?;
      self.0.mark_harvested();
      Some(res)
    }

    pub(crate) fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, (Cqe, S)> {
      let (taken, has_wakers) = {
        let mut d = cx.driver().borrow_mut();
        let task = cx.task_key_in(&mut d);
        let taken = self.poll_in(&mut d, task);
        (taken, !d.tasks.pending_wakers.is_empty())
      };
      match taken {
        Some((cqe, state)) => {
          if has_wakers {
            let _ = drain_pending_wakers(cx.driver());
          }
          Step::Done((cqe, state), cx)
        }
        None => Step::Pending(cx.park()),
      }
    }

    #[inline]
    pub(crate) fn cancel(&mut self) {
      self.0.cancel();
    }
  }

  pub(crate) enum MultiStep<'a, S> {
    Pending(Parked<'a>),
    More(Cqe, Cx<'a>),
    Done(Cqe, S, Cx<'a>),
  }

  pub(crate) struct MultiTicket<S: 'static>(OpTicket, PhantomData<S>);

  impl<S: 'static> MultiTicket<S> {
    #[inline]
    pub(crate) fn new(key: SlabKey, driver: WeakDriver) -> Self {
      Self(OpTicket::new(key, driver), PhantomData)
    }

    pub(crate) fn poll_next<'a>(&mut self, cx: Cx<'a>) -> MultiStep<'a, S> {
      enum Action<S> {
        Wait,
        More(Cqe),
        Done(Cqe, S),
      }
      assert!(
        !self.0.is_harvested(),
        "MultiTicket polled after terminal completion"
      );
      let (action, has_wakers) = {
        let mut d = cx.driver().borrow_mut();
        let mut more_cqe = None;
        let mut term_cqe = None;
        let task = cx.task_key_in(&mut d);
        if let Some(slot) = d.ops.slots.get_mut(self.0.key) {
          slot.parent_task = task;
          if let OpKind::Multi(multi) = &mut slot.kind {
            more_cqe = multi.cqes.pop_front();
            if more_cqe.is_none() {
              term_cqe = multi.terminal.take();
            }
          }
        }
        let action = if let Some(cqe) = more_cqe {
          Action::More(cqe)
        } else if let Some(cqe) = term_cqe {
          let driver = &mut *d;
          let block = driver.ops.inline_block(self.0.key.slot());
          let slot = driver
            .ops
            .slots
            .get_mut(self.0.key)
            .unwrap_or_else(|| unreachable!("slot verified occupied above"));
          // SAFETY: `MultiTicket<S>` was created from `store::<S>`.
          let state = unsafe { slot.state.take::<S>(block, &driver.alloc) };
          slot.kind = OpKind::Empty;
          slot.turn_batch_idx = NO_IDX;
          let _ = driver.ops.slots.try_remove(self.0.key);
          driver.notify_op_freed();
          Action::Done(cqe, state)
        } else {
          Action::Wait
        };
        (action, !d.tasks.pending_wakers.is_empty())
      };
      match action {
        Action::Wait => MultiStep::Pending(cx.park()),
        Action::More(cqe) => MultiStep::More(cqe, cx),
        Action::Done(cqe, state) => {
          self.0.mark_harvested();
          if has_wakers {
            let _ = drain_pending_wakers(cx.driver());
          }
          MultiStep::Done(cqe, state, cx)
        }
      }
    }

    #[inline]
    pub(crate) fn cancel(&mut self) {
      self.0.cancel();
    }
  }

  pub(crate) struct TimerTicket(OpTicket);

  impl TimerTicket {
    pub(crate) fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Result<()>> {
      assert!(!self.0.is_harvested(), "TimerTicket polled after completion");
      let (res, has_wakers) = {
        let mut d = cx.driver().borrow_mut();
        let mut out = None;
        let task = cx.task_key_in(&mut d);
        if let Some(slot) = d.ops.slots.get_mut(self.0.key) {
          slot.parent_task = task;
          if let OpKind::Timer { fired, cancelled, .. } = &slot.kind {
            if *fired {
              out = Some(Ok(()));
            } else if *cancelled {
              out = Some(Err(Error::cancelled()));
            }
          }
        }
        let res = if let Some(r) = out {
          d.ops.release_slot(self.0.key);
          d.notify_op_freed();
          Some(r)
        } else {
          None
        };
        (res, !d.tasks.pending_wakers.is_empty())
      };
      match res {
        Some(r) => {
          self.0.mark_harvested();
          if has_wakers {
            let _ = drain_pending_wakers(cx.driver());
          }
          Step::Done(r, cx)
        }
        None => Step::Pending(cx.park()),
      }
    }

    #[inline]
    pub(crate) fn cancel(&mut self) {
      self.0.cancel();
    }
  }

  pub(crate) mod sealed {
    use super::{Cqe, Cx, Step, Ticket, TimerTicket};
    use core::time::Duration;

    pub enum TimedStateInner {
      Init {
        cancel_requested: bool,
      },
      Linked {
        timeout_ticket: Ticket<()>,
        timeout_cqe: Option<Cqe>,
        explicit_cancel: bool,
      },
      Wheel {
        timer: Option<TimerTicket>,
        expired: bool,
        explicit_cancel: bool,
      },
    }

    pub struct TimedDriverState(pub(crate) TimedStateInner);

    pub struct Leaf<S: 'static, Out> {
      pub(super) phase: super::LeafPhase<S>,
      pub(super) build: super::LeafBuildFn<S>,
      pub(super) finish: super::LeafFinishFn<S, Out>,
      pub(super) handle_mode: super::HandleMode,
    }

    pub trait Sealed: Sized {
      fn cancel_inner(&mut self);

      fn poll_timed<'a>(
        &mut self,
        cx: Cx<'a>,
        duration: Duration,
        timed: &mut TimedDriverState,
      ) -> Step<'a, Self::Out>
      where
        Self: super::OpModel<Item = Self::Out>,
      {
        let _ = (cx, duration, timed);
        unreachable!()
      }

      type Out;
    }
  }

  pub(crate) use sealed::{Leaf, TimedDriverState, TimedStateInner};

  /// Sealed marker for single-syscall operations supporting atomic cancellation
  /// and `.timeout(duration)`.
  ///
  /// Multi-step composite [`OpModel`]s do not implement `Atomic`, so calling
  /// `.timeout(...)` on one fails at compile time:
  ///
  /// ```compile_fail
  /// use core::time::Duration;
  /// use lio_core::model::{Atomic, Cx, OpModel, Step};
  ///
  /// struct TwoStep;
  /// impl OpModel for TwoStep {
  ///   type Item = ();
  ///   fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, ()> {
  ///     Step::Done((), cx)
  ///   }
  /// }
  ///
  /// fn reject_composite_timeout(op: TwoStep) {
  ///   let _ = op.timeout(Duration::from_millis(10));
  /// }
  /// ```
  pub trait Atomic: OpModel + sealed::Sealed {
    #[inline]
    fn cancel(&mut self) {
      self.cancel_inner();
    }

    #[inline]
    fn timeout(self, duration: Duration) -> Timed<Self> {
      Timed {
        op: self,
        duration,
        state: TimedDriverState(TimedStateInner::Init {
          cancel_requested: false,
        }),
      }
    }
  }

  impl<A: OpModel + sealed::Sealed<Out = A::Item>> Atomic for A {}

  pub struct Timed<A> {
    op: A,
    duration: Duration,
    state: TimedDriverState,
  }

  impl<A: Atomic + sealed::Sealed<Out = A::Item>> OpModel for Timed<A> {
    type Item = A::Item;

    #[inline]
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
      self.op.poll_timed(cx, self.duration, &mut self.state)
    }
  }

  impl<A: Atomic + sealed::Sealed<Out = A::Item>> sealed::Sealed for Timed<A> {
    type Out = A::Item;

    fn cancel_inner(&mut self) {
      use crate::model::timed_state::{TimedPhase, decide_timed_cancel};
      let phase = match &mut self.state.0 {
        TimedStateInner::Init { cancel_requested } => {
          *cancel_requested = true;
          TimedPhase::Init
        }
        TimedStateInner::Linked { timeout_ticket, explicit_cancel, .. } => {
          *explicit_cancel = true;
          timeout_ticket.cancel();
          TimedPhase::Linked
        }
        TimedStateInner::Wheel { timer, explicit_cancel, .. } => {
          *explicit_cancel = true;
          if let Some(t) = timer {
            t.cancel();
          }
          TimedPhase::Wheel
        }
      };
      if decide_timed_cancel(phase).cancel_inner {
        self.op.cancel_inner();
      }
    }

    fn poll_timed<'a>(
      &mut self,
      cx: Cx<'a>,
      duration: Duration,
      outer: &mut TimedDriverState,
    ) -> Step<'a, Self::Out> {
      let effective = self.duration.min(duration);
      self.op.poll_timed(cx, effective, outer)
    }
  }

  pub(crate) type LeafBuildFn<S> =
    for<'b> fn(&'b mut S, &BuildCtx<'b>) -> Result<SysOp<'b>>;

  pub(crate) type LeafFinishFn<S, Out> =
    fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out;

  #[derive(Copy, Clone, Debug, Eq, PartialEq)]
  pub(crate) enum HandleMode {
    None,
    CreateOs,
    CreateAutoFixed,
  }

  enum LeafPhase<S: 'static> {
    Idle { state: Option<S>, cancel_requested: bool },
    InFlight { ticket: Ticket<S>, fixed_handle: Option<Handle> },
  }

  unsafe fn erased_leaf_build<S: 'static>(
    ptr: *mut u8,
    lease_id: *const (),
    alloc: &AllocHandle,
    build: LeafBuildFn<S>,
    cleanup: &mut RacedCleanup,
  ) -> Result<SysOp<'static>> {
    let state_ptr = if size_of::<S>() == 0 {
      core::ptr::NonNull::<S>::dangling().as_ptr()
    } else {
      ptr.cast::<S>()
    };
    let bctx = BuildCtx { lease_id, alloc, raced_cleanup: Cell::new(None) };
    // SAFETY: `state_ptr` points to the `S` pinned in `OpSlot` until terminal CQE,
    // so borrows returned in `SysOp` remain valid while the op is in flight.
    let op: SysOp<'_> = build(unsafe { &mut *state_ptr }, &bctx)?;
    if let Some(c) = bctx.raced_cleanup.take() {
      *cleanup = c;
    }
    // SAFETY: `S` stays pinned in `OpSlot` without mutation until CQE arrival,
    // outliving `backend.submit` and any asynchronous kernel access.
    Ok(unsafe { core::mem::transmute::<SysOp<'_>, SysOp<'static>>(op) })
  }

  #[inline]
  fn release_target_slot(
    d: &mut DriverInner,
    target_slot: Option<FixedSlot>,
    fixed_handle: Option<&Handle>,
  ) {
    if let Some(fslot) = target_slot {
      if let Some(fh) = fixed_handle {
        fh.mark_fixed_opened(false);
      }
      d.fixed.release_unused(fslot);
    }
  }

  fn prepare_leaf_target(
    handle_mode: HandleMode,
    d: &mut DriverInner,
  ) -> (Option<FixedSlot>, Option<Handle>, RacedCleanup) {
    match handle_mode {
      HandleMode::None => (None, None, RacedCleanup::None),
      HandleMode::CreateOs => (None, None, RacedCleanup::CloseRawHandle),
      HandleMode::CreateAutoFixed => {
        d.drain_deferred_queues();
        if d.caps.flags.contains(CapFlags::FIXED_FILES)
          && let Some(slot) = d.fixed.alloc()
        {
          let h = Handle::from_fixed_in(
            slot,
            false,
            true,
            d.lease.clone(),
            d.alloc.clone(),
          );
          (Some(slot), Some(h.clone()), RacedCleanup::FixedTarget(h))
        } else {
          (None, None, RacedCleanup::CloseRawHandle)
        }
      }
    }
  }

  impl<S: 'static, Out> Leaf<S, Out> {
    pub(crate) fn new(
      state: S,
      build: LeafBuildFn<S>,
      finish: LeafFinishFn<S, Out>,
      handle_mode: HandleMode,
    ) -> Self {
      Self {
        phase: LeafPhase::Idle { state: Some(state), cancel_requested: false },
        build,
        finish,
        handle_mode,
      }
    }

    #[inline]
    pub(crate) const fn finish_fn(&self) -> LeafFinishFn<S, Out> {
      self.finish
    }

    #[inline]
    pub(crate) const fn handle_mode(&self) -> HandleMode {
      self.handle_mode
    }

    #[inline]
    pub(crate) fn set_handle_mode(&mut self, mode: HandleMode) {
      self.handle_mode = mode;
    }

    pub(crate) fn restore_idle_state(&mut self, s: S) {
      if let LeafPhase::Idle { state, .. } = &mut self.phase {
        *state = Some(s);
      } else {
        unreachable!("restore_idle_state on non-idle Leaf");
      }
    }

    pub(crate) fn try_submit_into_batch(
      &mut self,
      d: &mut DriverInner,
      parent_task: SlabKey,
      link: Link,
      batch_leader: u32,
    ) -> SubmitStart<S> {
      let handle_mode = self.handle_mode;
      let build_fn = self.build;
      let LeafPhase::Idle { state, cancel_requested } = &mut self.phase else {
        unreachable!("try_submit_into_batch on non-idle Leaf");
      };
      let s =
        state.take().unwrap_or_else(|| unreachable!("Leaf state missing"));
      if *cancel_requested {
        return SubmitStart::EarlyErr(Error::cancelled(), s);
      }
      let (target_slot, fixed_handle, cleanup) =
        prepare_leaf_target(handle_mode, d);
      self.finish_leaf_submit(
        d,
        parent_task,
        link,
        batch_leader,
        s,
        build_fn,
        (target_slot, fixed_handle, cleanup),
      )
    }

    pub(crate) fn try_submit_with_fixed(
      &mut self,
      d: &mut DriverInner,
      parent_task: SlabKey,
      link: Link,
      slot: FixedSlot,
      handle: Handle,
    ) -> SubmitStart<S> {
      let build_fn = self.build;
      let LeafPhase::Idle { state, cancel_requested } = &mut self.phase else {
        unreachable!("try_submit_with_fixed on non-idle Leaf");
      };
      let s =
        state.take().unwrap_or_else(|| unreachable!("Leaf state missing"));
      if *cancel_requested {
        handle.mark_fixed_opened(false);
        d.fixed.release_unused(slot);
        return SubmitStart::EarlyErr(Error::cancelled(), s);
      }
      let target =
        (Some(slot), Some(handle.clone()), RacedCleanup::FixedTarget(handle));
      self.finish_leaf_submit(d, parent_task, link, NO_IDX, s, build_fn, target)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_leaf_submit(
      &mut self,
      d: &mut DriverInner,
      parent_task: SlabKey,
      link: Link,
      batch_leader: u32,
      s: S,
      build_fn: LeafBuildFn<S>,
      (target_slot, fixed_handle, mut cleanup): (
        Option<FixedSlot>,
        Option<Handle>,
        RacedCleanup,
      ),
    ) -> SubmitStart<S> {
      let lease_id = d.lease_id();
      let Some((key, block, slot)) = d.ops.alloc_slot() else {
        release_target_slot(d, target_slot, fixed_handle.as_ref());
        if let LeafPhase::Idle { state, .. } = &mut self.phase {
          *state = Some(s);
        }
        d.tasks.push_op_waiter(parent_task);
        return SubmitStart::Parked;
      };
      // SAFETY: `key` exclusively owns `block`.
      let s_ptr = unsafe { slot.state.store(s, block, &d.alloc) }.cast::<u8>();
      // SAFETY: `s_ptr` points to `S` pinned in `slot.state`.
      let built = unsafe {
        erased_leaf_build(s_ptr, lease_id, &d.alloc, build_fn, &mut cleanup)
      };
      match built {
        Ok(sys_op) => {
          slot.parent_task = parent_task;
          slot.turn_batch_idx = d.turn_batch.len() as u32;
          slot.kind = OpKind::Single {
            cqe: None,
            cleanup,
            in_backend: true,
            cancelled: false,
            ownership: crate::driver::SingleOwnership::Owned,
            batch_leader,
          };
          d.turn_batch.push(Submission {
            id: OpId(key.slot()),
            op: sys_op,
            link,
            target_slot,
          });
          SubmitStart::Submitted { key, fixed_handle }
        }
        Err(err) => {
          // SAFETY: `store::<S>` wrote `S` into `slot.state`.
          let recovered = unsafe { slot.state.take::<S>(block, &d.alloc) };
          let _ = d.ops.slots.try_remove(key);
          release_target_slot(d, target_slot, fixed_handle.as_ref());
          SubmitStart::EarlyErr(err, recovered)
        }
      }
    }

    pub(crate) fn complete_early(
      &self,
      err: Error,
      s: S,
      fctx: &FinishCtx<'_>,
    ) -> Out {
      (self.finish)(Cqe::err(OpId(0), err), s, None, fctx)
    }

    pub(crate) fn complete_cqe(
      &self,
      cqe: Cqe,
      s: S,
      fixed_handle: Option<Handle>,
      fctx: &FinishCtx<'_>,
    ) -> Out {
      (self.finish)(cqe, s, fixed_handle, fctx)
    }
  }

  pub(crate) enum SubmitStart<S> {
    Parked,
    Submitted { key: SlabKey, fixed_handle: Option<Handle> },
    EarlyErr(Error, S),
  }

  enum ImmediateStart<S> {
    Done(Cqe, S, Option<Handle>, bool),
    Parked,
    Submitted { key: SlabKey, fixed_handle: Option<Handle> },
    EarlyErr(Error, S),
  }

  impl<S: 'static, Out> Leaf<S, Out> {
    #[inline]
    fn try_submit_direct(
      &mut self,
      cx: &Cx<'_>,
      d: &mut DriverInner,
    ) -> ImmediateStart<S> {
      d.drain_deferred();
      if matches!(cx.lazy_task, LazyTask::Bound)
        || !d.turn_batch.is_empty()
        || !d.completions.is_empty()
      {
        let task = cx.task_key_in(d);
        return match self.try_submit_into_batch(d, task, Link::None, NO_IDX) {
          SubmitStart::Parked => ImmediateStart::Parked,
          SubmitStart::Submitted { key, fixed_handle } => {
            ImmediateStart::Submitted { key, fixed_handle }
          }
          SubmitStart::EarlyErr(err, s) => ImmediateStart::EarlyErr(err, s),
        };
      }
      let handle_mode = self.handle_mode;
      let build_fn = self.build;
      let LeafPhase::Idle { state, cancel_requested } = &mut self.phase else {
        unreachable!();
      };
      let s =
        state.take().unwrap_or_else(|| unreachable!("Leaf state missing"));
      if *cancel_requested {
        return ImmediateStart::EarlyErr(Error::cancelled(), s);
      }
      let target = prepare_leaf_target(handle_mode, d);
      self.finish_direct_submit(cx, d, s, build_fn, target)
    }

    fn finish_direct_submit(
      &mut self,
      cx: &Cx<'_>,
      d: &mut DriverInner,
      s: S,
      build_fn: LeafBuildFn<S>,
      (target_slot, fixed_handle, mut cleanup): (
        Option<FixedSlot>,
        Option<Handle>,
        RacedCleanup,
      ),
    ) -> ImmediateStart<S> {
      let lease_id = d.lease_id();
      let Some((key, block, slot)) = d.ops.alloc_slot() else {
        release_target_slot(d, target_slot, fixed_handle.as_ref());
        if let LeafPhase::Idle { state, .. } = &mut self.phase {
          *state = Some(s);
        }
        let task = cx.task_key_in(d);
        d.tasks.push_op_waiter(task);
        return ImmediateStart::Parked;
      };
      // SAFETY: `key` exclusively owns `block`.
      let s_ptr = unsafe { slot.state.store(s, block, &d.alloc) }.cast::<u8>();
      // SAFETY: `s_ptr` points to `S` pinned in `slot.state`.
      let sys_op = match unsafe {
        erased_leaf_build(s_ptr, lease_id, &d.alloc, build_fn, &mut cleanup)
      } {
        Ok(op) => op,
        Err(err) => {
          // SAFETY: `store::<S>` wrote `S` into `slot.state`.
          let recovered = unsafe { slot.state.take::<S>(block, &d.alloc) };
          let _ = d.ops.slots.try_remove(key);
          release_target_slot(d, target_slot, fixed_handle.as_ref());
          return ImmediateStart::EarlyErr(err, recovered);
        }
      };
      let id = OpId(key.slot());
      let sub = Submission { id, op: sys_op, link: Link::None, target_slot };
      if let Err(err) = d.backend.submit(
        core::slice::from_ref(&sub),
        &mut Completions::new(&mut d.completions),
      ) {
        let _ = d.process_completions();
        let slot = d.ops.slots.state_mut(key.slot());
        // SAFETY: `store::<S>` wrote `S` into `slot.state`.
        let recovered = unsafe { slot.state.take::<S>(block, &d.alloc) };
        let _ = d.ops.slots.try_remove(key);
        release_target_slot(d, target_slot, fixed_handle.as_ref());
        return ImmediateStart::EarlyErr(err, recovered);
      }
      Self::resolve_direct_outcome(cx, d, key, block, fixed_handle, cleanup)
    }

    fn resolve_direct_outcome(
      cx: &Cx<'_>,
      d: &mut DriverInner,
      key: SlabKey,
      block: Option<core::ptr::NonNull<crate::driver::ops::OpBlock>>,
      fixed_handle: Option<Handle>,
      cleanup: RacedCleanup,
    ) -> ImmediateStart<S> {
      let id = OpId(key.slot());
      if d.completions.len() == 1
        && d.completions[0].id == id
        && !d.completions[0].has_more()
      {
        let cqe = d.completions[0];
        d.completions.clear();
        if let RacedCleanup::FixedTarget(h) = &cleanup {
          h.mark_fixed_opened(cqe.result().is_ok());
          if cqe.result().is_err()
            && let Some(fs) = h.fixed_slot()
          {
            d.fixed.release_unused(fs);
          }
        }
        let slot = d.ops.slots.state_mut(key.slot());
        // SAFETY: `store::<S>` wrote `S` into `slot.state`.
        let state = unsafe { slot.state.take::<S>(block, &d.alloc) };
        let _ = d.ops.slots.try_remove(key);
        return ImmediateStart::Done(
          cqe,
          state,
          fixed_handle,
          !d.tasks.pending_wakers.is_empty(),
        );
      }
      let task = cx.task_key_in(d);
      let slot = d.ops.slots.state_mut(key.slot());
      slot.parent_task = task;
      slot.kind = OpKind::Single {
        cqe: None,
        cleanup,
        in_backend: true,
        cancelled: false,
        ownership: crate::driver::SingleOwnership::Owned,
        batch_leader: NO_IDX,
      };
      let _ = d.process_completions();
      let ready = d.ops.slots.get_mut(key).and_then(|s| {
        if let OpKind::Single { cqe, .. } = &mut s.kind {
          cqe.take()
        } else {
          None
        }
      });
      if let Some(cqe) = ready {
        let slot = d.ops.slots.state_mut(key.slot());
        // SAFETY: `store::<S>` wrote `S` into `slot.state`.
        let state = unsafe { slot.state.take::<S>(block, &d.alloc) };
        slot.kind = OpKind::Empty;
        let _ = d.ops.slots.try_remove(key);
        d.notify_op_freed();
        return ImmediateStart::Done(
          cqe,
          state,
          fixed_handle,
          !d.tasks.pending_wakers.is_empty(),
        );
      }
      ImmediateStart::Submitted { key, fixed_handle }
    }
  }

  impl<S: 'static, Out> OpModel for Leaf<S, Out> {
    type Item = Out;

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      if matches!(self.phase, LeafPhase::Idle { .. }) {
        let start = {
          let mut d = cx.driver().borrow_mut();
          self.try_submit_direct(&cx, &mut d)
        };
        return match start {
          ImmediateStart::Done(cqe, s, fh, has_wakers) => {
            if has_wakers {
              let _ = drain_pending_wakers(cx.driver());
            }
            let fctx = cx.finish_ctx();
            Step::Done((self.finish)(cqe, s, fh, &fctx), cx)
          }
          ImmediateStart::Parked => Step::Pending(cx.park()),
          ImmediateStart::EarlyErr(err, s) => {
            let fctx = cx.finish_ctx();
            Step::Done(self.complete_early(err, s, &fctx), cx)
          }
          ImmediateStart::Submitted { key, fixed_handle } => {
            let weak = WeakDriver::from_rc(cx.driver());
            self.phase = LeafPhase::InFlight {
              ticket: Ticket::new(key, weak),
              fixed_handle,
            };
            Step::Pending(cx.park())
          }
        };
      }
      let LeafPhase::InFlight { ticket, fixed_handle } = &mut self.phase else {
        unreachable!()
      };
      let (cqe, s) = crate::ready!(cx, TicketPoller(ticket));
      let fh = fixed_handle.take();
      let fctx = cx.finish_ctx();
      Step::Done((self.finish)(cqe, s, fh, &fctx), cx)
    }
  }

  struct TicketPoller<'t, S: 'static>(&'t mut Ticket<S>);

  impl<S: 'static> OpModel for TicketPoller<'_, S> {
    type Item = (Cqe, S);

    #[inline]
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
      self.0.poll(cx)
    }
  }

  impl<S: 'static, Out> sealed::Sealed for Leaf<S, Out> {
    type Out = Out;

    fn cancel_inner(&mut self) {
      match &mut self.phase {
        LeafPhase::Idle { cancel_requested, .. } => *cancel_requested = true,
        LeafPhase::InFlight { ticket, .. } => ticket.cancel(),
      }
    }

    fn poll_timed<'a>(
      &mut self,
      cx: Cx<'a>,
      duration: Duration,
      timed: &mut TimedDriverState,
    ) -> Step<'a, Out> {
      self.poll_timed_with_mask(
        cx,
        duration,
        timed,
        crate::backend::sys::OpMask::empty(),
      )
    }
  }

  enum LinkedStart<S> {
    Parked,
    Ready { key: SlabKey, fixed_handle: Option<Handle>, tkey: SlabKey },
    EarlyErr(Error, S),
  }

  impl<S: 'static, Out> Leaf<S, Out> {
    pub(crate) fn poll_timed_with_mask<'a>(
      &mut self,
      cx: Cx<'a>,
      duration: Duration,
      timed: &mut TimedDriverState,
      op_mask: crate::backend::sys::OpMask,
    ) -> Step<'a, Out> {
      match timed.0 {
        TimedStateInner::Linked { .. } => {
          return self.poll_timed_linked(cx, duration, timed);
        }
        TimedStateInner::Wheel { .. } => {
          return self.poll_timed_wheel(cx, duration, timed);
        }
        TimedStateInner::Init { .. } => {}
      }
      let (caps, max_cap) = {
        let d = cx.driver().borrow();
        (d.caps, d.ops.slots.max_capacity())
      };
      let chain_ops_allow =
        caps.chain_ops.contains(crate::backend::sys::OpMask::LINK_TIMEOUT)
          && caps.chain_ops.contains(op_mask);
      let op_hard_only =
        (op_mask.bits() & caps.hard_only_chain_ops.bits()) != 0;
      let can_link = super::timed_state::can_link_timed(
        caps.flags.contains(CapFlags::LINKED_SQES),
        caps.max_chain_len,
        chain_ops_allow,
        op_hard_only,
        max_cap,
      );
      if can_link {
        self.poll_timed_linked(cx, duration, timed)
      } else {
        self.poll_timed_wheel(cx, duration, timed)
      }
    }

    fn start_linked_timeout(
      &mut self,
      d: &mut DriverInner,
      task: SlabKey,
      duration: Duration,
    ) -> LinkedStart<S> {
      d.drain_deferred();
      if !d.ops.can_alloc(2) {
        d.tasks.push_op_waiter(task);
        return LinkedStart::Parked;
      }
      match self.try_submit_into_batch(d, task, Link::Soft, NO_IDX) {
        SubmitStart::Parked => unreachable!("checked can_alloc(2)"),
        SubmitStart::EarlyErr(err, s) => LinkedStart::EarlyErr(err, s),
        SubmitStart::Submitted { key, fixed_handle } => {
          let (tkey, tblock, tslot) = d
            .ops
            .alloc_slot()
            .unwrap_or_else(|| unreachable!("checked can_alloc(2)"));
          tslot.parent_task = task;
          tslot.kind = OpKind::Single {
            cqe: None,
            cleanup: RacedCleanup::None,
            in_backend: true,
            cancelled: false,
            ownership: crate::driver::SingleOwnership::Owned,
            batch_leader: NO_IDX,
          };
          // SAFETY: `tkey` exclusively owns `tblock`.
          let _ = unsafe { tslot.state.store((), tblock, &d.alloc) };
          d.push_turn_batch(Submission::new(
            OpId(tkey.slot()),
            SysOp::LinkTimeout { duration },
          ));
          LinkedStart::Ready { key, fixed_handle, tkey }
        }
      }
    }

    fn poll_timed_linked<'a>(
      &mut self,
      mut cx: Cx<'a>,
      duration: Duration,
      timed: &mut TimedDriverState,
    ) -> Step<'a, Out> {
      if let TimedStateInner::Init { cancel_requested } = timed.0 {
        if cancel_requested {
          self.cancel_inner();
          return self.poll(cx);
        }
        let linked_res = {
          let mut d = cx.driver().borrow_mut();
          let task = cx.task_key_in(&mut d);
          self.start_linked_timeout(&mut d, task, duration)
        };
        match linked_res {
          LinkedStart::Parked => return Step::Pending(cx.park()),
          LinkedStart::EarlyErr(err, s) => {
            let fctx = cx.finish_ctx();
            return Step::Done(self.complete_early(err, s, &fctx), cx);
          }
          LinkedStart::Ready { key, fixed_handle, tkey } => {
            let weak = WeakDriver::from_rc(cx.driver());
            self.phase = LeafPhase::InFlight {
              ticket: Ticket::new(key, weak.clone()),
              fixed_handle,
            };
            timed.0 = TimedStateInner::Linked {
              timeout_ticket: Ticket::new(tkey, weak),
              timeout_cqe: None,
              explicit_cancel: false,
            };
            return Step::Pending(cx.park());
          }
        }
      }
      match self.poll_linked_completion(&mut cx, timed) {
        Some(out) => Step::Done(out, cx),
        None => Step::Pending(cx.park()),
      }
    }

    fn poll_linked_completion(
      &mut self,
      cx: &mut Cx<'_>,
      timed: &mut TimedDriverState,
    ) -> Option<Out> {
      let TimedStateInner::Linked {
        timeout_ticket,
        timeout_cqe,
        explicit_cancel,
      } = &mut timed.0
      else {
        unreachable!()
      };
      let LeafPhase::InFlight { ticket, fixed_handle } = &mut self.phase else {
        unreachable!()
      };
      if timeout_cqe.is_none() {
        match timeout_ticket.poll(cx.reborrow()) {
          Step::Done((tcqe, ()), _) => *timeout_cqe = Some(tcqe),
          Step::Pending(_) => {
            ticket.rebind_task(cx.driver(), cx.task_key());
            return None;
          }
        }
      }
      let tcqe = (*timeout_cqe)?;
      let Step::Done((mut ocqe, s), _) = ticket.poll(cx.reborrow()) else {
        return None;
      };
      apply_timeout_result(
        &mut ocqe,
        *explicit_cancel,
        !matches!(tcqe.result(), Err(e) if e.kind() == ErrorKind::Cancelled),
      );
      let fctx = cx.finish_ctx();
      Some((self.finish)(ocqe, s, fixed_handle.take(), &fctx))
    }

    fn poll_timed_wheel<'a>(
      &mut self,
      mut cx: Cx<'a>,
      duration: Duration,
      timed: &mut TimedDriverState,
    ) -> Step<'a, Out> {
      if let TimedStateInner::Init { cancel_requested } = timed.0 {
        if cancel_requested {
          self.cancel_inner();
          return self.poll(cx);
        }
        let sleep_ticket = if cx.driver().borrow().ops.slots.max_capacity() >= 2
        {
          match cx.sleep(duration) {
            Some(t) => Some(t),
            None => return Step::Pending(cx.park()),
          }
        } else {
          None
        };
        timed.0 = TimedStateInner::Wheel {
          timer: sleep_ticket,
          expired: false,
          explicit_cancel: false,
        };
      }
      let TimedStateInner::Wheel { timer, expired, explicit_cancel } =
        &mut timed.0
      else {
        unreachable!()
      };
      if !*expired
        && let Some(t) = timer
        && let Step::Done(res, _) = t.poll(cx.reborrow())
      {
        *timer = None;
        if res.is_ok() {
          *expired = true;
          self.cancel_inner();
        }
      }
      if matches!(self.phase, LeafPhase::Idle { .. }) {
        let start = {
          let mut d = cx.driver().borrow_mut();
          let task = cx.task_key_in(&mut d);
          self.try_submit_into_batch(&mut d, task, Link::None, NO_IDX)
        };
        return match start {
          SubmitStart::Parked => Step::Pending(cx.park()),
          SubmitStart::EarlyErr(err, s) => {
            *timer = None;
            let mut cqe = Cqe::err(OpId(0), err);
            apply_timeout_result(&mut cqe, *explicit_cancel, *expired);
            let fctx = cx.finish_ctx();
            Step::Done((self.finish)(cqe, s, None, &fctx), cx)
          }
          SubmitStart::Submitted { key, fixed_handle } => {
            self.phase = LeafPhase::InFlight {
              ticket: Ticket::new(key, WeakDriver::from_rc(cx.driver())),
              fixed_handle,
            };
            Step::Pending(cx.park())
          }
        };
      }
      let LeafPhase::InFlight { ticket, fixed_handle } = &mut self.phase else {
        unreachable!()
      };
      let (mut ocqe, s) = crate::ready!(cx, TicketPoller(ticket));
      *timer = None;
      apply_timeout_result(&mut ocqe, *explicit_cancel, *expired);
      let fctx = cx.finish_ctx();
      Step::Done((self.finish)(ocqe, s, fixed_handle.take(), &fctx), cx)
    }
  }

  fn apply_timeout_result(
    ocqe: &mut Cqe,
    explicit_cancel: bool,
    timer_expired: bool,
  ) {
    if super::timed_state::resolve_cancelled_primary(
      matches!(ocqe.result(), Err(e) if e.kind() == ErrorKind::Cancelled),
      explicit_cancel,
      timer_expired,
    ) == super::timed_state::TimedResolution::TimedOut
    {
      ocqe.set_result(Err(Error::timed_out()));
    }
  }
}
pub use imp::*;

#[cfg(test)]
mod tests;
