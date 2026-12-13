use core::cell::Cell;
use core::fmt;
use core::future::{Future, IntoFuture};
use core::marker::PhantomData;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;

use crate::alloc::{AllocHandle, AllocRc};
use crate::driver::tasks::{TaskFlavor, TaskStep};
use crate::driver::{
  Full, Lio, ManagedPollGuard, PollScope, WeakDriver, drain_pending_wakers,
  retire_finished_managed_slot,
};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::model::{
  Atomic, Cx, LazyTask, Next, OpModel, OpStream, Step, Timed,
};
use crate::slab::SlabKey;

pub trait Sender<T> {
  fn send(self, item: T);
}

impl<T, F: FnOnce(T)> Sender<T> for F {
  #[inline]
  fn send(self, item: T) {
    self(item);
  }
}

struct LocalSender<T> {
  slot: AllocRc<Cell<Option<T>>>,
}

impl<T> Sender<T> for LocalSender<T> {
  #[inline]
  fn send(self, item: T) {
    self.slot.set(Some(item));
  }
}

enum LocalReceiverInner<T> {
  Ready(Cell<Option<T>>),
  Pending { slot: AllocRc<Cell<Option<T>>>, lio: Lio },
}

pub struct LocalReceiver<T> {
  inner: LocalReceiverInner<T>,
}

impl<T> LocalReceiver<T> {
  #[inline]
  pub fn try_recv(&self) -> Option<T> {
    match &self.inner {
      LocalReceiverInner::Ready(cell) => cell.take(),
      LocalReceiverInner::Pending { slot, .. } => slot.take(),
    }
  }

  pub fn recv(self) -> Result<T> {
    match self.inner {
      LocalReceiverInner::Ready(cell) => cell.take().ok_or_else(|| {
        Error::with_reason(ErrorKind::BrokenPipe, Reason::Closed)
      }),
      LocalReceiverInner::Pending { slot, lio } => {
        #[cfg(test)]
        let mut turns = 0u32;
        loop {
          if let Some(val) = slot.take() {
            return Ok(val);
          }
          if AllocRc::strong_count(&slot) == 1 {
            return Err(Error::with_reason(
              ErrorKind::BrokenPipe,
              Reason::Closed,
            ));
          }
          let _ = lio.run()?;
          #[cfg(test)]
          crate::driver::test_budget::step(&mut turns);
        }
      }
    }
  }
}

/// Handle to a managed callback or channel operation spawned on [`Lio`].
///
/// Dropping `Task` detaches the operation so it runs to completion; call
/// [`Task::cancel`] to cancel it and release its slot once in-flight kernel
/// I/O drains.
#[derive(Clone)]
pub struct Task {
  key: SlabKey,
  driver: WeakDriver,
  _not_send: PhantomData<*const ()>,
}

impl Task {
  pub fn cancel(&self) -> bool {
    let Some(rc) = self.driver.upgrade() else {
      return false;
    };
    let detached = {
      let mut d = rc.borrow_mut();
      let Some(slot) = d.tasks.slots.get_mut(self.key) else {
        return false;
      };
      if matches!(slot.flavor, TaskFlavor::Empty) {
        return false;
      }
      if slot.polling {
        slot.cancel_after_poll = true;
        return true;
      }
      d.tasks.prepare_release(self.key)
    };
    if let Some((slot_idx, guard)) = detached {
      drop(guard);
      rc.borrow_mut().tasks.finish_release(slot_idx);
      let _ = drain_pending_wakers(&rc);
    }
    true
  }

  pub fn is_finished(&self) -> bool {
    let Some(rc) = self.driver.upgrade() else {
      return true;
    };
    let d = rc.borrow();
    d.tasks.slots.get(self.key).is_none()
  }
}

impl fmt::Debug for Task {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Task").field("key", &self.key).finish_non_exhaustive()
  }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct Unbound;

pub trait ResolveDriver {
  fn resolve_lio(self) -> Lio;
}

impl ResolveDriver for Lio {
  #[inline]
  fn resolve_lio(self) -> Lio {
    self
  }
}

impl ResolveDriver for &Lio {
  #[inline]
  fn resolve_lio(self) -> Lio {
    self.clone()
  }
}

struct ManagedCell<M, S> {
  model: Option<M>,
  sender: Option<S>,
}

unsafe fn poll_managed_cell<M, S>(ptr: *mut u8, cx: Cx<'_>) -> TaskStep
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let cell_ptr = if size_of::<ManagedCell<M, S>>() == 0 {
    core::ptr::NonNull::<ManagedCell<M, S>>::dangling().as_ptr()
  } else {
    ptr.cast::<ManagedCell<M, S>>()
  };
  // SAFETY: `slot.polling` grants exclusive access to `ManagedCell<M, S>`.
  let cell = unsafe { &mut *cell_ptr };
  let Some(model) = cell.model.as_mut() else {
    return TaskStep::Done;
  };
  match model.poll(cx) {
    Step::Pending(_) => TaskStep::Pending,
    Step::Done(item, done_cx) => {
      let driver = done_cx.driver().clone();
      let key = done_cx.task_key();
      let finished_model = cell.model.take();
      let sender = cell.sender.take();
      drop(finished_model);
      let cancelled = retire_finished_managed_slot(&driver, key);
      if !cancelled && let Some(tx) = sender {
        tx.send(item);
      }
      TaskStep::Done
    }
  }
}

/// Lazy, consumer-independent operation wrapper around an [`OpModel`].
///
/// Nothing is submitted until the `Io` is `.await`ed, passed to
/// [`when_done`](Self::when_done) / [`send_local`](Self::send_local) /
/// [`send_with`](Self::send_with), or polled inside a composite [`OpModel`].
#[must_use = "an Io operation does nothing until awaited, spawned, or polled"]
pub struct Io<M, D = Unbound> {
  model: M,
  driver: D,
}

impl<M> Io<M, Unbound> {
  #[inline]
  pub const fn new(model: M) -> Self {
    Self { model, driver: Unbound }
  }
}

impl<M> Io<M, Lio> {
  #[inline]
  pub fn on(model: M, lio: Lio) -> Self {
    Self { model, driver: lio }
  }
}

impl<M, D> Io<M, D> {
  #[inline]
  pub fn with_lio(self, lio: &Lio) -> Io<M, Lio> {
    Io { model: self.model, driver: lio.clone() }
  }

  #[inline]
  pub fn into_model(self) -> M {
    self.model
  }

  #[inline]
  pub fn model_mut(&mut self) -> &mut M {
    &mut self.model
  }
}

impl<M: Atomic, D> Io<M, D> {
  #[inline]
  pub fn timeout(self, duration: Duration) -> Io<Timed<M>, D> {
    Io { model: self.model.timeout(duration), driver: self.driver }
  }

  #[inline]
  pub fn cancel(&mut self) {
    self.model.cancel();
  }
}

/// Only an [`Io`] that has not been bound to a specific [`Lio`] implements
/// [`OpModel`], and an unbound [`Io`] cannot be `.await`ed without `.with_lio`:
///
/// ```compile_fail
/// use lio_core::model::{Cx, Io, OpModel, Step};
///
/// struct Nop;
/// impl OpModel for Nop {
///   type Item = ();
///   fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, ()> { Step::Done((), cx) }
/// }
///
/// fn reject_driver_bound_arm(lio: &lio_core::Lio) {
///   let a = Io::new(Nop).with_lio(lio);
///   let b = Io::new(Nop);
///   let _ = lio_core::sync::join((a, b));
/// }
/// ```
///
/// ```compile_fail
/// use lio_core::model::{Cx, Io, OpModel, Step};
///
/// struct Nop;
/// impl OpModel for Nop {
///   type Item = ();
///   fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, ()> { Step::Done((), cx) }
/// }
///
/// async fn reject_unbound_root_await() {
///   Io::new(Nop).await;
/// }
/// ```
impl<M: OpModel> OpModel for Io<M, Unbound> {
  type Item = M::Item;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.model.poll(cx)
  }
}

impl<M> crate::model::sealed::Sealed for Io<M, Unbound>
where
  M: Atomic + crate::model::sealed::Sealed<Out = M::Item>,
{
  type Out = M::Item;

  #[inline]
  fn cancel_inner(&mut self) {
    self.model.cancel_inner();
  }

  #[inline]
  fn poll_timed<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut crate::model::TimedDriverState,
  ) -> Step<'a, Self::Out> {
    self.model.poll_timed(cx, duration, timed)
  }
}

impl<M: OpModel + 'static, D: ResolveDriver> Io<M, D> {
  pub fn try_when_done<F>(
    self,
    cb: F,
  ) -> core::result::Result<Task, Full<(M, F)>>
  where
    F: FnOnce(M::Item) + 'static,
  {
    let lio = self.driver.resolve_lio();
    spawn_managed(&lio, self.model, cb)
  }

  pub fn when_done<F>(self, cb: F) -> Task
  where
    F: FnOnce(M::Item) + 'static,
  {
    self.try_when_done(cb).unwrap_or_else(|_| {
      panic!("Lio task capacity full; use try_when_done or growable_tasks")
    })
  }

  pub fn try_send_with<Tx>(
    self,
    tx: Tx,
  ) -> core::result::Result<Task, Full<(M, Tx)>>
  where
    Tx: Sender<M::Item> + 'static,
  {
    let lio = self.driver.resolve_lio();
    spawn_managed(&lio, self.model, tx)
  }

  pub fn send_with<Tx>(self, tx: Tx) -> Task
  where
    Tx: Sender<M::Item> + 'static,
  {
    self.try_send_with(tx).unwrap_or_else(|_| {
      panic!("Lio task capacity full; use try_send_with or growable_tasks")
    })
  }

  pub fn send_local(self) -> LocalReceiver<M::Item> {
    let lio = self.driver.resolve_lio();
    let fast = {
      let d = lio.inner.borrow();
      if d.tasks.try_reserve_inline::<ManagedCell<M, LocalSender<M::Item>>>() {
        Some((d.time.cached_now(), d.alloc.clone(), d.deferred.clone()))
      } else {
        None
      }
    };
    if let Some((now, alloc, deferred)) = fast {
      let mut slot = None;
      return match poll_inline_or_park(
        &lio,
        now,
        alloc,
        deferred,
        self.model,
        |a| {
          let rc = AllocRc::new_in(Cell::new(None), a.clone());
          slot = Some(rc.clone());
          LocalSender { slot: rc }
        },
      ) {
        InlineSpawnResult::Done(item, _) => LocalReceiver {
          inner: LocalReceiverInner::Ready(Cell::new(Some(item))),
        },
        InlineSpawnResult::Parked(_) => LocalReceiver {
          inner: LocalReceiverInner::Pending {
            slot: slot.unwrap_or_else(|| unreachable!()),
            lio,
          },
        },
        InlineSpawnResult::Oom(_, _) => {
          panic!("Lio task capacity full; use try_send_with or growable_tasks");
        }
      };
    }
    let alloc: AllocHandle = lio.alloc();
    let slot = AllocRc::new_in(Cell::new(None), alloc);
    let tx = LocalSender { slot: slot.clone() };
    let _ = spawn_managed_slow(&lio, self.model, tx).unwrap_or_else(|_| {
      panic!("Lio task capacity full; use try_send_with or growable_tasks")
    });
    LocalReceiver { inner: LocalReceiverInner::Pending { slot, lio } }
  }
}

enum InlineSpawnResult<M: OpModel, S> {
  Done(M::Item, Option<S>),
  Parked(SlabKey),
  Oom(M, S),
}

fn spawn_managed<M, S>(
  lio: &Lio,
  model: M,
  sender: S,
) -> core::result::Result<Task, Full<(M, S)>>
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let fast = {
    let d = lio.inner.borrow();
    if d.tasks.try_reserve_inline::<ManagedCell<M, S>>() {
      Some((d.time.cached_now(), d.alloc.clone(), d.deferred.clone()))
    } else {
      None
    }
  };
  if let Some((now, alloc, deferred)) = fast {
    let mut sender = Some(sender);
    return match poll_inline_or_park(lio, now, alloc, deferred, model, |_| {
      sender.take().unwrap_or_else(|| unreachable!())
    }) {
      InlineSpawnResult::Done(item, parked_sender) => {
        parked_sender
          .or_else(|| sender.take())
          .unwrap_or_else(|| unreachable!())
          .send(item);
        Ok(Task {
          key: SlabKey::from_u64(0),
          driver: WeakDriver::empty(),
          _not_send: PhantomData,
        })
      }
      InlineSpawnResult::Parked(key) => {
        Ok(Task { key, driver: lio.downgrade(), _not_send: PhantomData })
      }
      InlineSpawnResult::Oom(model, sender) => Err(Full((model, sender))),
    };
  }
  spawn_managed_slow(lio, model, sender)
}

fn spawn_managed_slow<M, S>(
  lio: &Lio,
  model: M,
  sender: S,
) -> core::result::Result<Task, Full<(M, S)>>
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let (key, now, alloc) = {
    let mut d = lio.inner.borrow_mut();
    let alloc = d.alloc.clone();
    let now = d.time.cached_now();
    let Some((key, slot)) = d.tasks.try_alloc() else {
      return Err(Full((model, sender)));
    };
    slot.flavor = TaskFlavor::Managed { poll_fn: poll_managed_cell::<M, S> };
    slot.polling = true;
    slot.woke_during_poll = false;
    (key, now, alloc)
  };
  spawn_managed_boxed(lio, key, now, alloc, model, sender)
}

struct LazySpawnGuard<'a> {
  driver: &'a AllocRc<core::cell::RefCell<crate::driver::DriverInner>>,
  task_slot: &'a Cell<Option<SlabKey>>,
  armed: bool,
}

fn unreserve_on_drop(
  driver: &AllocRc<core::cell::RefCell<crate::driver::DriverInner>>,
) {
  let has_wakers = if let Ok(mut d) = driver.try_borrow_mut() {
    d.tasks.unreserve();
    d.tasks.wake_one_cap_waiter();
    !d.tasks.pending_wakers.is_empty()
  } else {
    if let Ok(d) = driver.try_borrow() {
      d.tasks.unreserve();
    }
    false
  };
  if has_wakers {
    let _ = drain_pending_wakers(driver);
  }
}

impl Drop for LazySpawnGuard<'_> {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    match self.task_slot.get() {
      None => unreserve_on_drop(self.driver),
      Some(key) => {
        if let Ok(mut d) = self.driver.try_borrow_mut() {
          if let Some(slot) = d.tasks.slots.get_mut(key) {
            slot.polling = false;
          }
          d.tasks.release_empty(key);
        }
        let _ = drain_pending_wakers(self.driver);
      }
    }
  }
}

fn poll_inline_or_park<M, S>(
  lio: &Lio,
  mut now: crate::time::Instant,
  alloc: AllocHandle,
  deferred: AllocRc<crate::driver::SharedDeferred>,
  model: M,
  make_sender: impl FnOnce(&AllocHandle) -> S,
) -> InlineSpawnResult<M, S>
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let mut cell = ManagedCell { model: Some(model), sender: None };
  let mut make_sender = Some(make_sender);
  let poll_scope = PollScope::enter_deferred(deferred);
  let task_slot = Cell::new(None);
  let mut guard =
    LazySpawnGuard { driver: &lio.inner, task_slot: &task_slot, armed: true };
  let lazy = LazyTask::Managed(poll_managed_cell::<M, S>);
  for attempt in 0..MAX_INLINE_POLLS {
    let cx = Cx::new_lazy(&lio.inner, &task_slot, lazy, now, &alloc);
    let m_ref = cell.model.as_mut().unwrap_or_else(|| unreachable!());
    match m_ref.poll(cx) {
      Step::Done(item, _) => {
        cell.model = None;
        guard.armed = false;
        match task_slot.get() {
          None => finish_unmaterialized_poll(lio),
          Some(key) => finish_inline_spawn_done(lio, key),
        }
        drop(poll_scope);
        return InlineSpawnResult::Done(item, cell.sender.take());
      }
      Step::Pending(_) => {
        let key = ensure_lazy_key(lio, &task_slot, lazy);
        if cell.sender.is_none() {
          let f = make_sender.take().unwrap_or_else(|| unreachable!());
          cell.sender = Some(f(&alloc));
        }
        match try_repoll_or_park_inline(
          lio,
          key,
          &alloc,
          &mut cell,
          &mut guard.armed,
          has_repoll_budget(attempt),
        ) {
          InlineParkOutcome::Repoll(next_now) => now = next_now,
          InlineParkOutcome::Parked => return InlineSpawnResult::Parked(key),
          InlineParkOutcome::Oom(m, s) => return InlineSpawnResult::Oom(m, s),
        }
      }
    }
  }
  unreachable!()
}

enum InlineParkOutcome<M, S> {
  Repoll(crate::time::Instant),
  Parked,
  Oom(M, S),
}

fn try_repoll_or_park_inline<M, S>(
  lio: &Lio,
  key: SlabKey,
  alloc: &AllocHandle,
  cell: &mut ManagedCell<M, S>,
  guard_armed: &mut bool,
  repoll_budget_left: bool,
) -> InlineParkOutcome<M, S>
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let oom = {
    let mut d = lio.inner.borrow_mut();
    let _ = d.flush_turn_batch();
    let now = d.time.cached_now();
    let block = d.tasks.inline_block(key.slot());
    let Some(slot) = d.tasks.slots.get_mut(key) else { unreachable!() };
    if slot.woke_during_poll && repoll_budget_left {
      slot.woke_during_poll = false;
      return InlineParkOutcome::Repoll(now);
    }
    let moved =
      ManagedCell { model: cell.model.take(), sender: cell.sender.take() };
    // SAFETY: `key` exclusively owns `block`.
    let init_res = unsafe { slot.storage.init(moved, block, alloc) };
    match init_res {
      Ok(_) => {
        *guard_armed = false;
        slot.polling = false;
        if slot.woke_during_poll {
          slot.woke_during_poll = false;
          slot.in_ready = true;
          d.tasks.ready.push_back(key);
        }
        None
      }
      Err((_, mut recovered)) => {
        slot.polling = false;
        d.tasks.release_empty(key);
        *guard_armed = false;
        Some((
          recovered.model.take().unwrap_or_else(|| unreachable!()),
          recovered.sender.take().unwrap_or_else(|| unreachable!()),
        ))
      }
    }
  };
  let _ = drain_pending_wakers(&lio.inner);
  match oom {
    Some((model, sender)) => InlineParkOutcome::Oom(model, sender),
    None => InlineParkOutcome::Parked,
  }
}

#[inline]
fn finish_unmaterialized_poll(lio: &Lio) {
  let (needs_flush, has_wakers, has_cap_waiters) = {
    let d = lio.inner.borrow();
    d.tasks.unreserve();
    (
      !d.turn_batch.is_empty()
        || d.deferred.dirty.get()
        || d.fixed.pending_close_count() != 0,
      !d.tasks.pending_wakers.is_empty(),
      !d.tasks.cap_waiters.is_empty(),
    )
  };
  let has_wakers = if has_cap_waiters {
    let mut d = lio.inner.borrow_mut();
    d.tasks.wake_one_cap_waiter();
    !d.tasks.pending_wakers.is_empty()
  } else {
    has_wakers
  };
  if !needs_flush && !has_wakers {
    return;
  }
  let has_wakers = if needs_flush {
    let mut d = lio.inner.borrow_mut();
    let _ = d.flush_turn_batch();
    !d.tasks.pending_wakers.is_empty()
  } else {
    has_wakers
  };
  if has_wakers {
    let _ = drain_pending_wakers(&lio.inner);
  }
}

fn ensure_lazy_key(
  lio: &Lio,
  task_slot: &Cell<Option<SlabKey>>,
  lazy: LazyTask,
) -> SlabKey {
  if let Some(k) = task_slot.get() {
    return k;
  }
  let mut d = lio.inner.borrow_mut();
  let (key, slot) = d.tasks.alloc_reserved();
  slot.flavor = match lazy {
    LazyTask::Managed(poll_fn) => TaskFlavor::Managed { poll_fn },
    LazyTask::External => TaskFlavor::ExternalFuture { waker: None },
    LazyTask::Bound => unreachable!(),
  };
  slot.polling = true;
  slot.woke_during_poll = false;
  task_slot.set(Some(key));
  key
}

fn finish_inline_spawn_done(lio: &Lio, key: SlabKey) {
  let has_wakers = {
    let mut d = lio.inner.borrow_mut();
    if !d.turn_batch.is_empty()
      || d.deferred.dirty.get()
      || d.fixed.pending_close_count() != 0
    {
      let _ = d.flush_turn_batch();
    }
    if let Some(slot) = d.tasks.slots.get_mut(key) {
      slot.polling = false;
    }
    d.tasks.release_empty(key);
    !d.tasks.pending_wakers.is_empty()
  };
  if has_wakers {
    let _ = drain_pending_wakers(&lio.inner);
  }
}

fn spawn_managed_boxed<M, S>(
  lio: &Lio,
  key: SlabKey,
  now: crate::time::Instant,
  alloc: AllocHandle,
  model: M,
  sender: S,
) -> core::result::Result<Task, Full<(M, S)>>
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let ptr = {
    let mut d = lio.inner.borrow_mut();
    let block = d.tasks.inline_block(key.slot());
    let Some(slot) = d.tasks.slots.get_mut(key) else { unreachable!() };
    let cell = ManagedCell { model: Some(model), sender: Some(sender) };
    // SAFETY: `key` was freshly allocated and has exclusive access to `block`.
    let init_res = unsafe { slot.storage.init(cell, block, &alloc) };
    let Ok(cell_ptr) = init_res else {
      let Err((_, failed_cell)) = init_res else { unreachable!() };
      slot.polling = false;
      d.tasks.release_empty(key);
      let (Some(m_back), Some(s_back)) =
        (failed_cell.model, failed_cell.sender)
      else {
        unreachable!()
      };
      return Err(Full((m_back, s_back)));
    };
    cell_ptr.cast::<u8>()
  };
  let _poll_scope = PollScope::enter(&lio.inner);
  let guard = ManagedPollGuard::new(&lio.inner, key);
  let bound = Cell::new(Some(key));
  let cx = Cx::new_bound(&lio.inner, &bound, now, &alloc);
  // SAFETY: `slot.polling` holds exclusive access to `ptr` while unborrowed.
  let step = unsafe { poll_managed_cell::<M, S>(ptr, cx) };
  guard.disarm();
  lio.finish_initial_spawn(key, step);
  Ok(Task { key, driver: lio.downgrade(), _not_send: PhantomData })
}

impl Lio {
  pub(crate) fn finish_initial_spawn(&self, key: SlabKey, step: TaskStep) {
    self.finish_managed_poll(key, step);
    let _ = self.inner.borrow_mut().flush_turn_batch();
    let _ = drain_pending_wakers(&self.inner);
  }
}

impl<M: OpModel, D: ResolveDriver> IntoFuture for Io<M, D> {
  type Output = M::Item;
  type IntoFuture = IoFuture<M>;

  #[inline]
  fn into_future(self) -> Self::IntoFuture {
    let lio = self.driver.resolve_lio();
    IoFuture {
      model: Some(self.model),
      lio,
      task_key: None,
      cap_waiter_id: None,
      done: false,
    }
  }
}

pub struct IoFuture<M> {
  model: Option<M>,
  lio: Lio,
  task_key: Option<SlabKey>,
  cap_waiter_id: Option<u64>,
  done: bool,
}

impl<M> Unpin for IoFuture<M> {}

impl<M: Atomic> IoFuture<M> {
  #[inline]
  pub fn cancel(&mut self) {
    if let Some(m) = &mut self.model {
      m.cancel();
    }
  }
}

const MAX_INLINE_POLLS: usize = 64;

#[inline]
const fn has_repoll_budget(attempt: usize) -> bool {
  attempt + 1 < MAX_INLINE_POLLS
}

struct ExternalPollGuard<'a> {
  driver: &'a AllocRc<core::cell::RefCell<crate::driver::DriverInner>>,
  task_slot: &'a Cell<Option<SlabKey>>,
  _scope: PollScope,
  was_bound: bool,
  armed: bool,
}

impl<'a> ExternalPollGuard<'a> {
  #[inline]
  fn enter(
    driver: &'a AllocRc<core::cell::RefCell<crate::driver::DriverInner>>,
    task_slot: &'a Cell<Option<SlabKey>>,
    was_bound: bool,
  ) -> Self {
    Self {
      driver,
      task_slot,
      _scope: PollScope::enter(driver),
      was_bound,
      armed: true,
    }
  }
}

impl Drop for ExternalPollGuard<'_> {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    match self.task_slot.get() {
      None => {
        if !self.was_bound {
          unreserve_on_drop(self.driver);
        }
      }
      Some(key) => {
        let has_wakers = if let Ok(mut d) = self.driver.try_borrow_mut() {
          if let Some(slot) = d.tasks.slots.get_mut(key) {
            slot.polling = false;
          }
          if !self.was_bound {
            d.tasks.release_empty(key);
          }
          !d.tasks.pending_wakers.is_empty()
        } else {
          false
        };
        if has_wakers {
          let _ = drain_pending_wakers(self.driver);
        }
      }
    }
  }
}

fn cancel_cap_waiter(lio: &Lio, cap_waiter_id: &mut Option<u64>) {
  if cap_waiter_id.is_none() {
    return;
  }
  let has_wakers = match lio.inner.try_borrow_mut() {
    Ok(mut d) => d.tasks.unregister_cap_waiter(cap_waiter_id),
    Err(_) => false,
  };
  if has_wakers {
    let _ = crate::driver::drain_pending_wakers(&lio.inner);
  }
}

fn begin_external_poll(
  lio: &Lio,
  task_key: &mut Option<SlabKey>,
  cap_waiter_id: &mut Option<u64>,
  waker: &core::task::Waker,
) -> Option<(Option<SlabKey>, crate::time::Instant, AllocHandle)> {
  if task_key.is_none() {
    let fast = if cap_waiter_id.is_some() {
      let mut d = lio.inner.borrow_mut();
      if d.tasks.try_reserve() {
        d.tasks.clear_cap_waiter_on_acquire(cap_waiter_id);
        Some((d.time.cached_now(), d.alloc.clone()))
      } else {
        None
      }
    } else {
      let d = lio.inner.borrow();
      if d.tasks.try_reserve() {
        Some((d.time.cached_now(), d.alloc.clone()))
      } else {
        None
      }
    };
    if let Some((now, alloc)) = fast {
      return Some((None, now, alloc));
    }
  }
  let mut d = lio.inner.borrow_mut();
  let now = d.time.cached_now();
  let alloc = d.alloc.clone();
  let key = if let Some(k) = *task_key {
    if let Some(slot) = d.tasks.slots.get_mut(k) {
      slot.polling = true;
      slot.woke_during_poll = false;
    }
    k
  } else {
    let Some((k, slot)) = d.tasks.try_alloc() else {
      d.register_cap_waiter(cap_waiter_id, waker);
      return None;
    };
    slot.flavor = TaskFlavor::ExternalFuture { waker: None };
    slot.polling = true;
    slot.woke_during_poll = false;
    d.tasks.clear_cap_waiter_on_acquire(cap_waiter_id);
    *task_key = Some(k);
    k
  };
  Some((Some(key), now, alloc))
}

fn after_external_pending(
  lio: &Lio,
  key: SlabKey,
  waker: &core::task::Waker,
  repoll_budget_left: bool,
) -> Option<crate::time::Instant> {
  let mut old_waker = None;
  let repoll_now = {
    let mut d = lio.inner.borrow_mut();
    let _ = d.flush_turn_batch();
    let now = d.time.cached_now();
    let mut repoll = None;
    if let Some(slot) = d.tasks.slots.get_mut(key) {
      if slot.woke_during_poll && repoll_budget_left {
        slot.woke_during_poll = false;
        repoll = Some(now);
      } else {
        slot.polling = false;
        if slot.woke_during_poll {
          slot.woke_during_poll = false;
          if let TaskFlavor::ExternalFuture { waker: sw } = &mut slot.flavor {
            old_waker = sw.take();
          }
          d.immediate_completions = true;
          d.tasks.pending_wakers.push_back(waker.clone());
        } else if let TaskFlavor::ExternalFuture { waker: sw } =
          &mut slot.flavor
        {
          match sw {
            Some(existing) if existing.will_wake(waker) => {}
            _ => old_waker = sw.replace(waker.clone()),
          }
        }
      }
    }
    repoll
  };
  drop(old_waker);
  if repoll_now.is_none() {
    let _ = drain_pending_wakers(&lio.inner);
  }
  repoll_now
}

fn finish_external_ready(lio: &Lio, key: SlabKey, release: bool) {
  let mut old_waker = None;
  {
    let mut d = lio.inner.borrow_mut();
    let _ = d.flush_turn_batch();
    if let Some(slot) = d.tasks.slots.get_mut(key) {
      slot.polling = false;
      if release
        && let TaskFlavor::ExternalFuture { waker: sw } = &mut slot.flavor
      {
        old_waker = sw.take();
      }
    }
    if release {
      d.tasks.release_empty(key);
    }
  }
  drop(old_waker);
  let _ = drain_pending_wakers(&lio.inner);
}

enum ExternalStep<T> {
  Pending,
  Ready { val: T, keep_slot: bool },
}

fn poll_external<T>(
  lio: &Lio,
  task_key: &mut Option<SlabKey>,
  cap_waiter_id: &mut Option<u64>,
  cx: &mut Context<'_>,
  mut step_fn: impl FnMut(Cx<'_>) -> ExternalStep<T>,
) -> Poll<T> {
  let Some((init_key, mut now, alloc)) =
    begin_external_poll(lio, task_key, cap_waiter_id, cx.waker())
  else {
    return Poll::Pending;
  };
  let task_slot = Cell::new(init_key);
  let mut reset =
    ExternalPollGuard::enter(&lio.inner, &task_slot, init_key.is_some());
  for attempt in 0..MAX_INLINE_POLLS {
    let lcx =
      Cx::new_lazy(&lio.inner, &task_slot, LazyTask::External, now, &alloc);
    match step_fn(lcx) {
      ExternalStep::Pending => {
        let key = ensure_lazy_key(lio, &task_slot, LazyTask::External);
        let budget = has_repoll_budget(attempt);
        if let Some(next_now) =
          after_external_pending(lio, key, cx.waker(), budget)
        {
          now = next_now;
        } else {
          *task_key = Some(key);
          reset.armed = false;
          return Poll::Pending;
        }
      }
      ExternalStep::Ready { val, keep_slot } => {
        reset.armed = false;
        match task_slot.get() {
          None => finish_unmaterialized_poll(lio),
          Some(key) => {
            *task_key = if keep_slot { Some(key) } else { None };
            finish_external_ready(lio, key, !keep_slot);
          }
        }
        return Poll::Ready(val);
      }
    }
  }
  unreachable!()
}

impl<M: OpModel> Future for IoFuture<M> {
  type Output = M::Item;

  fn poll(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Self::Output> {
    assert!(!self.done, "IoFuture polled after completion");
    let Self { model, lio, task_key, cap_waiter_id, done } = &mut *self;
    poll_external(lio, task_key, cap_waiter_id, cx, |lcx| {
      let m = model.as_mut().unwrap_or_else(|| unreachable!());
      match m.poll(lcx) {
        Step::Pending(_) => ExternalStep::Pending,
        Step::Done(val, _) => {
          *done = true;
          *model = None;
          ExternalStep::Ready { val, keep_slot: false }
        }
      }
    })
  }
}

impl<M> Drop for IoFuture<M> {
  fn drop(&mut self) {
    self.model = None;
    cancel_cap_waiter(&self.lio, &mut self.cap_waiter_id);
    if let Some(k) = self.task_key.take() {
      finish_external_ready(&self.lio, k, true);
    }
  }
}

pub struct IoStream<S, D = Unbound> {
  stream: S,
  driver: D,
}

impl<S> IoStream<S, Unbound> {
  #[inline]
  pub const fn new(stream: S) -> Self {
    Self { stream, driver: Unbound }
  }
}

impl<S> IoStream<S, Lio> {
  #[inline]
  pub fn on(stream: S, lio: Lio) -> Self {
    Self { stream, driver: lio }
  }
}

impl<S, D> IoStream<S, D> {
  #[inline]
  pub fn with_lio(self, lio: &Lio) -> IoStream<S, Lio> {
    IoStream { stream: self.stream, driver: lio.clone() }
  }

  #[inline]
  pub fn into_stream(self) -> S {
    self.stream
  }

  #[inline]
  pub fn stream_mut(&mut self) -> &mut S {
    &mut self.stream
  }
}

impl<S: OpStream> OpStream for IoStream<S, Unbound> {
  type Item = S::Item;

  #[inline]
  fn poll_next<'a>(&mut self, cx: Cx<'a>) -> Next<'a, Self::Item> {
    self.stream.poll_next(cx)
  }
}

struct StreamLoop<S, F> {
  stream: S,
  cb: F,
}

impl<S: OpStream, F: FnMut(S::Item) -> bool> OpModel for StreamLoop<S, F> {
  type Item = ();

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
    loop {
      match self.stream.poll_next(cx.reborrow()) {
        Next::Pending(_) => return Step::Pending(cx.park()),
        Next::Item(item, _) => {
          if !(self.cb)(item) {
            return Step::Done((), cx);
          }
        }
        Next::End(_) => return Step::Done((), cx),
      }
    }
  }
}

impl<S: OpStream + 'static, D: ResolveDriver> IoStream<S, D> {
  #[inline]
  pub fn start(self) -> Items<S> {
    Items {
      stream: Some(self.stream),
      lio: self.driver.resolve_lio(),
      task_key: None,
      cap_waiter_id: None,
    }
  }

  pub fn try_send_while<F>(
    self,
    cb: F,
  ) -> core::result::Result<Task, Full<(S, F)>>
  where
    F: FnMut(S::Item) -> bool + 'static,
  {
    let lio = self.driver.resolve_lio();
    match spawn_managed(&lio, StreamLoop { stream: self.stream, cb }, |()| {}) {
      Ok(task) => Ok(task),
      Err(Full((loop_state, _))) => {
        Err(Full((loop_state.stream, loop_state.cb)))
      }
    }
  }

  pub fn send_while<F>(self, cb: F) -> Task
  where
    F: FnMut(S::Item) -> bool + 'static,
  {
    self.try_send_while(cb).unwrap_or_else(|_| {
      panic!("Lio task capacity full; use try_for_each or growable_tasks")
    })
  }

  pub fn try_for_each<F>(self, mut cb: F) -> core::result::Result<Task, Full<S>>
  where
    F: FnMut(S::Item) + 'static,
  {
    match self.try_send_while(move |item| {
      cb(item);
      true
    }) {
      Ok(task) => Ok(task),
      Err(Full((stream, _))) => Err(Full(stream)),
    }
  }

  #[inline]
  pub fn for_each<F>(self, mut cb: F) -> Task
  where
    F: FnMut(S::Item) + 'static,
  {
    self.send_while(move |item| {
      cb(item);
      true
    })
  }
}

pub struct Items<S> {
  stream: Option<S>,
  lio: Lio,
  task_key: Option<SlabKey>,
  cap_waiter_id: Option<u64>,
}

impl<S: OpStream> Items<S> {
  #[inline]
  #[allow(clippy::should_implement_trait)]
  pub fn next(&mut self) -> ItemsNextFuture<'_, S> {
    ItemsNextFuture { items: self }
  }
}

impl<S> Drop for Items<S> {
  fn drop(&mut self) {
    self.stream = None;
    cancel_cap_waiter(&self.lio, &mut self.cap_waiter_id);
    if let Some(k) = self.task_key.take() {
      finish_external_ready(&self.lio, k, true);
    }
  }
}

#[doc(hidden)]
pub struct ItemsNextFuture<'s, S> {
  items: &'s mut Items<S>,
}

impl<S> Unpin for ItemsNextFuture<'_, S> {}

impl<S> Drop for ItemsNextFuture<'_, S> {
  fn drop(&mut self) {
    cancel_cap_waiter(&self.items.lio, &mut self.items.cap_waiter_id);
  }
}

impl<S: OpStream> Future for ItemsNextFuture<'_, S> {
  type Output = Option<S::Item>;

  fn poll(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Self::Output> {
    let Items { stream, lio, task_key, cap_waiter_id } = &mut *self.items;
    if stream.is_none() {
      return Poll::Ready(None);
    }
    poll_external(lio, task_key, cap_waiter_id, cx, |lcx| {
      let s = stream.as_mut().unwrap_or_else(|| unreachable!());
      match s.poll_next(lcx) {
        Next::Pending(_) => ExternalStep::Pending,
        Next::Item(val, _) => {
          ExternalStep::Ready { val: Some(val), keep_slot: true }
        }
        Next::End(_) => {
          *stream = None;
          ExternalStep::Ready { val: None, keep_slot: false }
        }
      }
    })
  }
}

impl<S: OpStream> IoStream<S, Lio> {
  #[inline]
  #[allow(clippy::should_implement_trait)]
  pub fn next(&mut self) -> NextFuture<'_, S> {
    NextFuture {
      stream: &mut self.stream,
      lio: self.driver.clone(),
      task_key: None,
      cap_waiter_id: None,
    }
  }
}

#[doc(hidden)]
pub struct NextFuture<'s, S> {
  stream: &'s mut S,
  lio: Lio,
  task_key: Option<SlabKey>,
  cap_waiter_id: Option<u64>,
}

impl<S> Unpin for NextFuture<'_, S> {}

impl<S: OpStream> Future for NextFuture<'_, S> {
  type Output = Option<S::Item>;

  fn poll(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Self::Output> {
    let Self { stream, lio, task_key, cap_waiter_id } = &mut *self;
    poll_external(lio, task_key, cap_waiter_id, cx, |lcx| {
      match stream.poll_next(lcx) {
        Next::Pending(_) => ExternalStep::Pending,
        Next::Item(val, _) => {
          ExternalStep::Ready { val: Some(val), keep_slot: false }
        }
        Next::End(_) => ExternalStep::Ready { val: None, keep_slot: false },
      }
    })
  }
}

impl<S> Drop for NextFuture<'_, S> {
  fn drop(&mut self) {
    cancel_cap_waiter(&self.lio, &mut self.cap_waiter_id);
    if let Some(k) = self.task_key.take() {
      finish_external_ready(&self.lio, k, true);
    }
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;
  use crate::slab::SlabKey;

  #[kani::proof]
  fn task_cancel_with_empty_driver_returns_false() {
    let raw: u64 = kani::any();
    let task = Task {
      key: SlabKey::from_u64(raw),
      driver: WeakDriver::empty(),
      _not_send: PhantomData,
    };
    assert!(!task.cancel());
  }
}
