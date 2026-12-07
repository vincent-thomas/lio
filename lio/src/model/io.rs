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

#[cfg(feature = "std")]
impl<T: Send> Sender<T> for std::sync::mpsc::Sender<T> {
  #[inline]
  fn send(self, item: T) {
    let _ = std::sync::mpsc::Sender::send(&self, item);
  }
}

#[cfg(feature = "std")]
pub type StreamReceiver<T> = std::sync::mpsc::Receiver<T>;

#[cfg(feature = "std")]
pub struct Receiver<T> {
  rx: Option<std::sync::mpsc::Receiver<T>>,
}

#[cfg(feature = "std")]
impl<T> Receiver<T> {
  fn chan(&mut self, method: &str) -> &mut std::sync::mpsc::Receiver<T> {
    let Some(rx) = self.rx.as_mut() else {
      panic!(
        "lio consumer error: Tried running Receiver::{method} after it returned the result."
      );
    };
    rx
  }

  pub fn recv(mut self) -> T {
    match self.chan("recv").recv() {
      Ok(val) => val,
      Err(_) => {
        panic!("lio: the Lio was dropped before the operation completed")
      }
    }
  }

  pub fn recv_timeout(&mut self, duration: Duration) -> Option<T> {
    let start = std::time::Instant::now();
    match self.chan("recv_timeout").recv_timeout(duration) {
      Ok(val) => {
        self.rx = None;
        Some(val)
      }
      Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
      Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
        let rem = duration.saturating_sub(start.elapsed());
        if !rem.is_zero() {
          std::thread::sleep(rem);
        }
        None
      }
    }
  }

  pub fn try_recv(&mut self) -> Option<T> {
    match self.chan("try_recv").try_recv() {
      Ok(val) => {
        self.rx = None;
        Some(val)
      }
      Err(_) => None,
    }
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

pub struct LocalReceiver<T> {
  slot: AllocRc<Cell<Option<T>>>,
  lio: Lio,
}

impl<T> LocalReceiver<T> {
  #[inline]
  pub fn try_recv(&self) -> Option<T> {
    self.slot.take()
  }

  pub fn recv(self) -> Result<T> {
    loop {
      if let Some(val) = self.slot.take() {
        return Ok(val);
      }
      if AllocRc::strong_count(&self.slot) == 1 {
        return Err(Error::with_reason(ErrorKind::BrokenPipe, Reason::Closed));
      }
      self.lio.run()?;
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
    f.debug_struct("Task").field("key", &self.key).finish()
  }
}

#[derive(Copy, Clone, Debug, Default)]
#[doc(hidden)]
pub struct DefaultDriver;

pub(crate) trait ResolveDriver {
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

#[cfg(feature = "std")]
impl ResolveDriver for DefaultDriver {
  #[inline]
  fn resolve_lio(self) -> Lio {
    let Some(lio) = crate::driver::current_global() else {
      panic!(
        "no global Lio installed on this thread; call .with_lio(&lio) or lio::install_global"
      );
    };
    lio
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
/// [`send`](Self::send) / [`send_with`](Self::send_with), or polled inside a
/// composite [`OpModel`].
#[must_use = "an Io operation does nothing until awaited, spawned, or polled"]
pub struct Io<M, D = DefaultDriver> {
  model: M,
  driver: D,
}

impl<M> Io<M, DefaultDriver> {
  #[inline]
  pub const fn new(model: M) -> Self {
    Self { model, driver: DefaultDriver }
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
/// [`OpModel`]:
///
/// ```compile_fail
/// use core::time::Duration;
///
/// fn reject_driver_bound_arm(lio: &lio::Lio) {
///   let a = lio::api::sleep(Duration::from_millis(1)).with_lio(lio);
///   let b = lio::api::sleep(Duration::from_millis(1));
///   let _ = lio::sync::join((a, b));
/// }
/// ```
impl<M: OpModel> OpModel for Io<M, DefaultDriver> {
  type Item = M::Item;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.model.poll(cx)
  }
}

impl<M> crate::model::sealed::Sealed for Io<M, DefaultDriver>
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
    match self.try_when_done(cb) {
      Ok(task) => task,
      Err(_) => {
        panic!("Lio task capacity full; use try_when_done or growable_tasks")
      }
    }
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
    match self.try_send_with(tx) {
      Ok(task) => task,
      Err(_) => {
        panic!("Lio task capacity full; use try_send_with or growable_tasks")
      }
    }
  }

  pub fn send_local(self) -> LocalReceiver<M::Item> {
    let lio = self.driver.resolve_lio();
    let alloc: AllocHandle = lio.alloc();
    let slot = AllocRc::new_in(Cell::new(None), alloc);
    let tx = LocalSender { slot: slot.clone() };
    let _ = Io::on(self.model, lio.clone()).send_with(tx);
    LocalReceiver { slot, lio }
  }

  #[cfg(feature = "std")]
  pub fn send(self) -> Receiver<M::Item>
  where
    M::Item: Send + 'static,
  {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = self.send_with(tx);
    Receiver { rx: Some(rx) }
  }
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
      Some((d.time.cached_now(), d.alloc.clone()))
    } else {
      None
    }
  };
  if let Some((now, alloc)) = fast {
    return Ok(spawn_managed_lazy(lio, now, alloc, model, sender));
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
    if !d.tasks.has_unreserved_slot() && !d.tasks.is_growable() {
      return Err(Full((model, sender)));
    }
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

impl Drop for LazySpawnGuard<'_> {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    match self.task_slot.get() {
      None => {
        if let Ok(d) = self.driver.try_borrow() {
          d.tasks.unreserve();
        }
      }
      Some(key) => {
        let mut has_wakers = false;
        if let Ok(mut d) = self.driver.try_borrow_mut() {
          if let Some(slot) = d.tasks.slots.get_mut(key) {
            slot.polling = false;
          }
          d.tasks.release_empty(key);
          has_wakers = !d.tasks.pending_wakers.is_empty();
        }
        if has_wakers {
          let _ = drain_pending_wakers(self.driver);
        }
      }
    }
  }
}

fn spawn_managed_lazy<M, S>(
  lio: &Lio,
  mut now: crate::time::Instant,
  alloc: AllocHandle,
  model: M,
  sender: S,
) -> Task
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let mut cell = ManagedCell { model: Some(model), sender: Some(sender) };
  let poll_scope = PollScope::enter(&lio.inner);
  let task_slot = Cell::new(None);
  let mut guard =
    LazySpawnGuard { driver: &lio.inner, task_slot: &task_slot, armed: true };
  let lazy = LazyTask::Managed(poll_managed_cell::<M, S>);
  for attempt in 0..MAX_INLINE_POLLS {
    let cx = Cx::new_lazy(&lio.inner, &task_slot, lazy, now, alloc.clone());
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
        cell.sender.take().unwrap_or_else(|| unreachable!()).send(item);
        return Task {
          key: SlabKey::from_u64(0),
          driver: WeakDriver::empty(),
          _not_send: PhantomData,
        };
      }
      Step::Pending(_) => {
        let key = ensure_lazy_key(lio, &task_slot, lazy);
        if let Some(next_now) = try_repoll_or_park_inline(
          lio,
          key,
          &alloc,
          &mut cell,
          &mut guard.armed,
          attempt + 1 < MAX_INLINE_POLLS,
        ) {
          now = next_now;
          continue;
        }
        return Task { key, driver: lio.downgrade(), _not_send: PhantomData };
      }
    }
  }
  unreachable!()
}

fn try_repoll_or_park_inline<M, S>(
  lio: &Lio,
  key: SlabKey,
  alloc: &AllocHandle,
  cell: &mut ManagedCell<M, S>,
  guard_armed: &mut bool,
  repoll_budget_left: bool,
) -> Option<crate::time::Instant>
where
  M: OpModel + 'static,
  S: Sender<M::Item> + 'static,
{
  let has_wakers = {
    let mut d = lio.inner.borrow_mut();
    if !d.turn_batch.is_empty() || d.has_deferred() {
      let _ = d.flush_turn_batch();
    }
    let now = d.time.cached_now();
    let block = d.tasks.inline_block(key.slot());
    let Some(slot) = d.tasks.slots.get_mut(key) else { unreachable!() };
    if slot.woke_during_poll && repoll_budget_left {
      slot.woke_during_poll = false;
      return Some(now);
    }
    let moved =
      ManagedCell { model: cell.model.take(), sender: cell.sender.take() };
    // SAFETY: `key` exclusively owns `block` and `fits_inline` was verified.
    let res = unsafe { slot.storage.init(moved, block, alloc) };
    assert!(res.is_ok(), "inline TaskStorage::init cannot fail");
    *guard_armed = false;
    slot.polling = false;
    if slot.woke_during_poll && !slot.in_ready {
      slot.woke_during_poll = false;
      slot.in_ready = true;
      d.tasks.ready.push_back(key);
    }
    !d.tasks.pending_wakers.is_empty()
  };
  if has_wakers {
    let _ = drain_pending_wakers(&lio.inner);
  }
  None
}

#[inline]
fn finish_unmaterialized_poll(lio: &Lio) {
  let dirty = {
    let d = lio.inner.borrow();
    d.tasks.unreserve();
    !d.turn_batch.is_empty()
      || d.has_deferred()
      || !d.tasks.pending_wakers.is_empty()
  };
  if dirty {
    flush_unmaterialized_slow(lio);
  }
}

#[cold]
fn flush_unmaterialized_slow(lio: &Lio) {
  let has_wakers = {
    let mut d = lio.inner.borrow_mut();
    if !d.turn_batch.is_empty() || d.has_deferred() {
      let _ = d.flush_turn_batch();
    }
    !d.tasks.pending_wakers.is_empty()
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
    if !d.turn_batch.is_empty() || d.has_deferred() {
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
  let cx = Cx::new_bound(&lio.inner, &bound, now, alloc);
  // SAFETY: `slot.polling` holds exclusive access to `ptr` while unborrowed.
  let step = unsafe { poll_managed_cell::<M, S>(ptr, cx) };
  guard.disarm();
  lio.finish_initial_spawn(key, step);
  Ok(Task { key, driver: lio.downgrade(), _not_send: PhantomData })
}

impl Lio {
  pub(crate) fn finish_initial_spawn(&self, key: SlabKey, step: TaskStep) {
    self.finish_managed_poll(key, step);
    let has_wakers = {
      let mut d = self.inner.borrow_mut();
      if !d.turn_batch.is_empty() || d.has_deferred() {
        let _ = d.flush_turn_batch();
      }
      !d.tasks.pending_wakers.is_empty()
    };
    if has_wakers {
      let _ = drain_pending_wakers(&self.inner);
    }
  }
}

impl<M: OpModel, D: ResolveDriver> IntoFuture for Io<M, D> {
  type Output = M::Item;
  type IntoFuture = IoFuture<M>;

  #[inline]
  fn into_future(self) -> Self::IntoFuture {
    let lio = self.driver.resolve_lio();
    IoFuture { model: Some(self.model), lio, task_key: None, done: false }
  }
}

pub struct IoFuture<M> {
  model: Option<M>,
  lio: Lio,
  task_key: Option<SlabKey>,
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
        if !self.was_bound
          && let Ok(d) = self.driver.try_borrow()
        {
          d.tasks.unreserve();
        }
      }
      Some(key) => {
        if let Ok(mut d) = self.driver.try_borrow_mut()
          && let Some(slot) = d.tasks.slots.get_mut(key)
        {
          slot.polling = false;
        }
      }
    }
  }
}

fn begin_external_poll(
  lio: &Lio,
  task_key: &mut Option<SlabKey>,
  waker: &core::task::Waker,
) -> Option<(Option<SlabKey>, crate::time::Instant, AllocHandle)> {
  if task_key.is_none() {
    let fast = {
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
  let key = match *task_key {
    Some(k) => {
      if let Some(slot) = d.tasks.slots.get_mut(k) {
        slot.polling = true;
        slot.woke_during_poll = false;
      }
      k
    }
    None => {
      let Some((k, slot)) = d.tasks.try_alloc() else {
        d.set_cap_waiter(waker.clone());
        return None;
      };
      slot.flavor = TaskFlavor::ExternalFuture { waker: None };
      slot.polling = true;
      slot.woke_during_poll = false;
      *task_key = Some(k);
      k
    }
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
  let (repoll_now, has_wakers) = {
    let mut d = lio.inner.borrow_mut();
    if !d.turn_batch.is_empty() || d.has_deferred() {
      let _ = d.flush_turn_batch();
    }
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
    (repoll, !d.tasks.pending_wakers.is_empty())
  };
  drop(old_waker);
  if repoll_now.is_none() && has_wakers {
    let _ = drain_pending_wakers(&lio.inner);
  }
  repoll_now
}

fn finish_external_ready(lio: &Lio, key: SlabKey, release: bool) {
  let mut old_waker = None;
  let has_wakers = {
    let mut d = lio.inner.borrow_mut();
    if !d.turn_batch.is_empty() || d.has_deferred() {
      let _ = d.flush_turn_batch();
    }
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
    !d.tasks.pending_wakers.is_empty()
  };
  drop(old_waker);
  if has_wakers {
    let _ = drain_pending_wakers(&lio.inner);
  }
}

impl<M: OpModel> Future for IoFuture<M> {
  type Output = M::Item;

  fn poll(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Self::Output> {
    assert!(!self.done, "IoFuture polled after completion");
    let this = &mut *self;
    let Some((init_key, mut now, alloc)) =
      begin_external_poll(&this.lio, &mut this.task_key, cx.waker())
    else {
      return Poll::Pending;
    };
    let task_slot = Cell::new(init_key);
    let mut reset =
      ExternalPollGuard::enter(&this.lio.inner, &task_slot, init_key.is_some());
    for attempt in 0..MAX_INLINE_POLLS {
      let model = this.model.as_mut().unwrap_or_else(|| unreachable!());
      let lcx = Cx::new_lazy(
        &this.lio.inner,
        &task_slot,
        LazyTask::External,
        now,
        alloc.clone(),
      );
      match model.poll(lcx) {
        Step::Pending(_) => {
          let key = ensure_lazy_key(&this.lio, &task_slot, LazyTask::External);
          this.task_key = Some(key);
          match after_external_pending(
            &this.lio,
            key,
            cx.waker(),
            attempt + 1 < MAX_INLINE_POLLS,
          ) {
            Some(next_now) => now = next_now,
            None => {
              reset.armed = false;
              return Poll::Pending;
            }
          }
        }
        Step::Done(val, _) => {
          this.done = true;
          this.model = None;
          this.task_key = None;
          reset.armed = false;
          match task_slot.get() {
            None => finish_unmaterialized_poll(&this.lio),
            Some(key) => finish_external_ready(&this.lio, key, true),
          }
          return Poll::Ready(val);
        }
      }
    }
    unreachable!()
  }
}

impl<M> Drop for IoFuture<M> {
  fn drop(&mut self) {
    self.model = None;
    if let Some(k) = self.task_key.take() {
      finish_external_ready(&self.lio, k, true);
    }
  }
}

pub struct IoStream<S, D = DefaultDriver> {
  stream: S,
  driver: D,
}

impl<S> IoStream<S, DefaultDriver> {
  #[inline]
  pub const fn new(stream: S) -> Self {
    Self { stream, driver: DefaultDriver }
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

impl<S: OpStream> OpStream for IoStream<S, DefaultDriver> {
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
    match self.try_send_while(cb) {
      Ok(task) => task,
      Err(_) => {
        panic!("Lio task capacity full; use try_for_each or growable_tasks")
      }
    }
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

  #[cfg(feature = "std")]
  pub fn send_with(self, sender: std::sync::mpsc::Sender<S::Item>) -> Task
  where
    S::Item: Send + 'static,
  {
    self.send_while(move |item| {
      std::sync::mpsc::Sender::send(&sender, item).is_ok()
    })
  }

  #[cfg(feature = "std")]
  pub fn send(self) -> StreamReceiver<S::Item>
  where
    S::Item: Send + 'static,
  {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = self.send_with(tx);
    rx
  }
}

pub struct Items<S> {
  stream: Option<S>,
  lio: Lio,
  task_key: Option<SlabKey>,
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

impl<S: OpStream> Future for ItemsNextFuture<'_, S> {
  type Output = Option<S::Item>;

  fn poll(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Self::Output> {
    let items = &mut *self.items;
    if items.stream.is_none() {
      return Poll::Ready(None);
    }
    let Some((init_key, mut now, alloc)) =
      begin_external_poll(&items.lio, &mut items.task_key, cx.waker())
    else {
      return Poll::Pending;
    };
    let task_slot = Cell::new(init_key);
    let mut reset = ExternalPollGuard::enter(
      &items.lio.inner,
      &task_slot,
      init_key.is_some(),
    );
    for attempt in 0..MAX_INLINE_POLLS {
      let stream = items.stream.as_mut().unwrap_or_else(|| unreachable!());
      let lcx = Cx::new_lazy(
        &items.lio.inner,
        &task_slot,
        LazyTask::External,
        now,
        alloc.clone(),
      );
      match stream.poll_next(lcx) {
        Next::Pending(_) => {
          let key = ensure_lazy_key(&items.lio, &task_slot, LazyTask::External);
          items.task_key = Some(key);
          match after_external_pending(
            &items.lio,
            key,
            cx.waker(),
            attempt + 1 < MAX_INLINE_POLLS,
          ) {
            Some(next_now) => now = next_now,
            None => {
              reset.armed = false;
              return Poll::Pending;
            }
          }
        }
        Next::Item(val, _) => {
          reset.armed = false;
          match task_slot.get() {
            None => finish_unmaterialized_poll(&items.lio),
            Some(key) => {
              items.task_key = Some(key);
              finish_external_ready(&items.lio, key, false);
            }
          }
          return Poll::Ready(Some(val));
        }
        Next::End(_) => {
          items.stream = None;
          items.task_key = None;
          reset.armed = false;
          match task_slot.get() {
            None => finish_unmaterialized_poll(&items.lio),
            Some(key) => finish_external_ready(&items.lio, key, true),
          }
          return Poll::Ready(None);
        }
      }
    }
    unreachable!()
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
    }
  }
}

#[cfg(feature = "std")]
impl<S: OpStream> IoStream<S, DefaultDriver> {
  #[inline]
  #[allow(clippy::should_implement_trait)]
  pub fn next(&mut self) -> NextFuture<'_, S> {
    let lio = DefaultDriver.resolve_lio();
    NextFuture { stream: &mut self.stream, lio, task_key: None }
  }
}

#[doc(hidden)]
pub struct NextFuture<'s, S> {
  stream: &'s mut S,
  lio: Lio,
  task_key: Option<SlabKey>,
}

impl<S> Unpin for NextFuture<'_, S> {}

impl<S: OpStream> Future for NextFuture<'_, S> {
  type Output = Option<S::Item>;

  fn poll(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Self::Output> {
    let this = &mut *self;
    let Some((init_key, mut now, alloc)) =
      begin_external_poll(&this.lio, &mut this.task_key, cx.waker())
    else {
      return Poll::Pending;
    };
    let task_slot = Cell::new(init_key);
    let mut reset =
      ExternalPollGuard::enter(&this.lio.inner, &task_slot, init_key.is_some());
    for attempt in 0..MAX_INLINE_POLLS {
      let lcx = Cx::new_lazy(
        &this.lio.inner,
        &task_slot,
        LazyTask::External,
        now,
        alloc.clone(),
      );
      match this.stream.poll_next(lcx) {
        Next::Pending(_) => {
          let key = ensure_lazy_key(&this.lio, &task_slot, LazyTask::External);
          this.task_key = Some(key);
          match after_external_pending(
            &this.lio,
            key,
            cx.waker(),
            attempt + 1 < MAX_INLINE_POLLS,
          ) {
            Some(next_now) => now = next_now,
            None => {
              reset.armed = false;
              return Poll::Pending;
            }
          }
        }
        Next::Item(val, _) => {
          this.task_key = None;
          reset.armed = false;
          match task_slot.get() {
            None => finish_unmaterialized_poll(&this.lio),
            Some(key) => finish_external_ready(&this.lio, key, true),
          }
          return Poll::Ready(Some(val));
        }
        Next::End(_) => {
          this.task_key = None;
          reset.armed = false;
          match task_slot.get() {
            None => finish_unmaterialized_poll(&this.lio),
            Some(key) => finish_external_ready(&this.lio, key, true),
          }
          return Poll::Ready(None);
        }
      }
    }
    unreachable!()
  }
}

impl<S> Drop for NextFuture<'_, S> {
  fn drop(&mut self) {
    if let Some(k) = self.task_key.take() {
      finish_external_ready(&self.lio, k, true);
    }
  }
}
