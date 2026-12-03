use crate::{
  alloc::{
    AllocDeque, AllocHandle, AllocRc, AllocWeak, Arena, try_box_in,
    try_vec_with_capacity_in,
  },
  api::op::{
    Action, ChainOp, Completion, CompletionFlags, DirectOp, MultishotOp,
  },
  backend::{
    IoBackend, OpCompleted, Tracked,
    store::{Detached, OpStore},
  },
  model::{Cx, Drive, Turn},
  registration::{
    Abandon, AfterPoll, Mail, RawTask, Registration, SubmitTarget, Task,
  },
  time::TimeManager,
};

use std::{
  alloc::{Allocator, Global},
  cell::{Cell, RefCell, RefMut},
  io,
  mem::ManuallyDrop,
  task::Waker,
  time::{Duration, Instant},
};

thread_local! {
  static GLOBAL_LIO: RefCell<Option<Lio>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
  static STORE_DROPPED: std::cell::Cell<bool> =
    const { std::cell::Cell::new(false) };
}

/// Guard returned by [`install_global`].
///
/// Dropping the guard uninstalls the thread-local global [`Lio`] it
/// installed. If that one was already uninstalled, and possibly replaced by
/// another, the guard leaves the global alone.
#[must_use = "Dropping the guard immediately uninstalls the global Lio"]
pub struct GlobalLioGuard {
  /// The driver this guard installed, without keeping it alive.
  installed: AllocWeak<RefCell<LioInner>>,
}

impl Drop for GlobalLioGuard {
  fn drop(&mut self) {
    // The thread-local may already be gone if this runs during thread exit.
    let ours = GLOBAL_LIO.try_with(|global| {
      let mut global = global.borrow_mut();
      let installed = &self.installed;
      if global.as_ref().is_some_and(|lio| {
        std::ptr::eq(AllocRc::as_ptr(&lio.inner), installed.as_ptr())
      }) {
        global.take()
      } else {
        None
      }
    });
    // Dropped outside the thread-local's borrow: if this was the last
    // handle, tearing the driver down runs user code that may look it up.
    drop(ours);
  }
}

/// Installs a global Lio instance for the current thread.
///
/// After calling this, operations can be used without explicitly calling `.with_lio()`.
/// This is useful for thread-per-core designs where each thread has its own Lio instance.
///
/// Returns a guard that uninstalls the global driver when dropped.
///
/// # Panics
///
/// Panics if a global Lio is already installed on this thread.
pub fn install_global(lio: Lio) -> GlobalLioGuard {
  GLOBAL_LIO.with(|global| {
    let mut global = global.borrow_mut();
    if global.is_some() {
      panic!(
        "Global Lio already installed on this thread. Drop the existing GlobalLioGuard or call uninstall_global() first."
      );
    }
    let installed = AllocRc::downgrade(&lio.inner);
    *global = Some(lio);
    GlobalLioGuard { installed }
  })
}

/// Uninstalls the global Lio instance for the current thread.
///
/// Returns the previously installed Lio, or `None` if no global was installed.
pub fn uninstall_global() -> Option<Lio> {
  GLOBAL_LIO.with(|global| global.borrow_mut().take())
}

/// Returns a clone of the global Lio instance for the current thread.
///
/// Returns `None` if no global Lio has been installed.
pub(crate) fn get_global() -> Option<Lio> {
  GLOBAL_LIO.with(|global| global.borrow().clone())
}

struct LioInner {
  // The backend, and the table of what it was given, which holds the step
  // arenas. Dropped by hand in `Drop`: the backend must have reported what
  // was in flight before `store` frees the memory that work points into,
  // and both are leaked when it has not.
  io: ManuallyDrop<Tracked<Box<dyn IoBackend, AllocHandle>>>,
  store: ManuallyDrop<OpStore>,
  /// Allocator backing all driver bookkeeping containers.
  alloc: AllocHandle,
  /// The backend's close for resources its completions carry.
  resource_close: crate::api::resource::ResourceClose,
  time: TimeManager,
  /// Reused buffer the backend reports completions into.
  completed: Vec<OpCompleted, AllocHandle>,
  /// Completions and expired timers waiting to be routed, in order.
  ///
  /// They live here rather than in the run that collected them so that a
  /// nested run (from a handler) routes the rest instead of waiting on the
  /// backend, and so that what a panicking handler left behind is simply
  /// still queued for the next run.
  ready_io: AllocDeque<OpCompleted>,
  ready_timers: AllocDeque<u64>,
  /// Registrations removed while the driver was borrowed, to be dropped
  /// once it is not (see [`Lio::bury`]). Their slots stay reserved until then.
  dying: Vec<Detached, AllocHandle>,
  /// Registrations taken from `dying` and being dropped right now; their
  /// slots are released once they are gone.
  burying: usize,
  /// Slots retired while a backend still held their lease. The registration
  /// is leaked, and the slot is never released, so the buffers stay valid.
  leaked: usize,
  /// Submissions made while every slot was taken, scheduled in order as
  /// slots free up. Only allocates when the driver is over capacity.
  overflow: AllocDeque<Queued>,
  /// Queued submissions whose consumer was dropped before a slot freed up.
  /// They hold user values, so they are dropped once the driver is not
  /// borrowed.
  abandoned: Vec<Queued, AllocHandle>,
  /// Slots whose model has something to do: it was just started from the
  /// queue, or one of its operations finished. Polled once the driver is
  /// not borrowed.
  woken: AllocDeque<u64>,
  /// Futures waiting for a free slot.
  capacity_waiters: Vec<Waker, AllocHandle>,
  /// How many more operations the model being polled may have finished
  /// as they are started. See [`Lio::finish_started`].
  started_left: u32,
  /// How many models are being polled, one inside another.
  polling: u32,
  chain_pool: crate::model::ChainPool,
  recv_buf_pool: crate::buf::RecvBufPool,
}

/// Starts what was waiting for a slot. Runs with the driver borrowed.
///
/// Given `None` it takes a free slot. Given the slot of the model that
/// started it, it uses that slot, which must be able to hold an operation.
/// Returns the slot it is in and its sequence number there.
trait PendingInit {
  fn run(&mut self, inner: &mut LioInner, home: Option<u64>) -> (u64, u64);
}

impl<F> PendingInit for Option<F>
where
  F: FnOnce(&mut LioInner, Option<u64>) -> (u64, u64),
{
  fn run(&mut self, inner: &mut LioInner, home: Option<u64>) -> (u64, u64) {
    let Some(init) = self.take() else {
      unreachable!("driver: queued submission ran twice");
    };
    init(inner, home)
  }
}

type PendingSubmission = Box<dyn PendingInit, AllocHandle>;

/// A submission waiting for a slot.
struct Queued {
  init: PendingSubmission,
  /// Shared with a consumer that may give up before a slot frees up.
  token: Option<AllocRc<QueueToken>>,
  /// For an operation: the slot of the model that started it. It can run
  /// there too, once that slot's own operation is out of the way, so a
  /// model never waits on a slot only it could free.
  home: Option<u64>,
}

/// Where a model that was asked to run is.
pub(crate) enum Spawned {
  /// Done already: it never needed a slot.
  Done,
  /// In this slot.
  Now(u64),
  /// Waiting for a slot.
  Queued(AllocRc<QueueToken>),
}

impl Spawned {
  /// The slot it is in, once it has one.
  fn id(&self) -> Option<u64> {
    match self {
      Spawned::Done => None,
      Spawned::Now(id) => Some(*id),
      Spawned::Queued(token) => token.id(),
    }
  }
}

/// Moves the memory of one operation into a slot's step arena and records
/// it as that slot's operation, for the model in the given slot. Returns
/// the operation's sequence number there.
pub(crate) trait PlaceOp: 'static {
  fn place(self, reg: &mut Registration, arena: &mut Arena, waiter: u64)
  -> u64;
}

impl<F> PlaceOp for F
where
  F: FnOnce(&mut Registration, &mut Arena, u64) -> u64 + 'static,
{
  #[inline]
  fn place(
    self,
    reg: &mut Registration,
    arena: &mut Arena,
    waiter: u64,
  ) -> u64 {
    self(reg, arena, waiter)
  }
}

struct DriverSubmit<'a, F> {
  io: &'a mut Tracked<Box<dyn IoBackend, AllocHandle>>,
  time: &'a mut TimeManager,
  id: u64,
  keep: crate::backend::Keep,
  attempted: bool,
  on_dispatch: F,
}

impl<F: FnMut()> SubmitTarget for DriverSubmit<'_, F> {
  fn submit_action(&mut self, action: Action<'_>) {
    (self.on_dispatch)();
    match action {
      Action::Io(op) => {
        self.io.push_model(self.id, op, self.keep.clone(), self.attempted)
      }
      Action::Sleep(duration) => self.time.schedule(self.id, duration),
    }
  }

  fn submit_direct(&mut self, op: DirectOp<'_>) {
    (self.on_dispatch)();
    match op {
      DirectOp::Create(op, slot) => {
        self.io.push_create_direct(self.id, op, slot, self.keep.clone())
      }
      DirectOp::Close(slot) => {
        self.io.push_close_direct(self.id, slot, self.keep.clone())
      }
    }
  }

  fn submit_chain(&mut self, op: ChainOp<'_>) {
    (self.on_dispatch)();
    match op {
      ChainOp::Io(op, edge) => {
        self.io.push_chained(self.id, op, edge, self.keep.clone())
      }
      ChainOp::LinkTimeout(duration, link) => {
        self.io.push_link_timeout(self.id, duration, link, self.keep.clone())
      }
      ChainOp::CloseDirect(slot, link) => {
        self.io.push_chain_close_direct(self.id, slot, link, self.keep.clone())
      }
    }
  }

  fn submit_multishot(&mut self, op: MultishotOp) {
    (self.on_dispatch)();
    match op {
      MultishotOp::Accept { fd, direct } => {
        self.io.push_accept_multi(self.id, fd, direct, self.keep.clone())
      }
      MultishotOp::Recv { fd, buf_group, flags } => self.io.push_recv_multi(
        self.id,
        fd,
        buf_group,
        flags,
        self.keep.clone(),
      ),
    }
  }
}

/// What to do with a model that was marked busy.
enum Begun {
  Poll(RawTask),
  /// It was asked to stop: drop it.
  Drop(RawTask),
}

/// The operation a ticket stands for.
pub(crate) enum OpRef {
  /// The backend performed it as it was offered: it never had a slot.
  Finished,
  /// Started by a model that had no slot yet, with every slot taken: it is
  /// started once that model has one.
  Unplaced(Option<BoxedPlace>),
  /// Operation `seq` of slot `id`.
  At { id: u64, seq: u64 },
  /// Waiting for a slot of its own, where it will be the first operation.
  Queued(AllocRc<QueueToken>),
}

trait PlaceOnce {
  fn place_once(
    &mut self,
    reg: &mut Registration,
    arena: &mut Arena,
    waiter: u64,
  ) -> u64;
}

impl<P: PlaceOp> PlaceOnce for Option<P> {
  fn place_once(
    &mut self,
    reg: &mut Registration,
    arena: &mut Arena,
    waiter: u64,
  ) -> u64 {
    let Some(place) = self.take() else {
      unreachable!("driver: unplaced operation placed twice");
    };
    place.place(reg, arena, waiter)
  }
}

/// [`PlaceOp`], kept for later.
pub(crate) struct BoxedPlace(Box<dyn PlaceOnce, AllocHandle>);

impl BoxedPlace {
  fn new_in<P: PlaceOp>(place: P, alloc: AllocHandle) -> Self {
    Self(Box::new_in(Some(place), alloc))
  }
}

impl PlaceOp for BoxedPlace {
  fn place(
    mut self,
    reg: &mut Registration,
    arena: &mut Arena,
    waiter: u64,
  ) -> u64 {
    self.0.place_once(reg, arena, waiter)
  }
}

/// How a model's first poll, made before it has a slot, ended.
pub(crate) enum Trial<'a, M> {
  /// The model is done, and dropped.
  Finished,
  /// It has to wait. With a slot, that slot holds the operation it waits
  /// for, and takes the model: see [`Lio::adopt`].
  Waiting(M, Option<Home<'a>>),
  /// It was not polled: every slot is taken.
  Skipped(M),
}

/// The slot a model that waits is to be given, with the driver borrowed
/// already: the poll that found it waiting ends, the slot is checked, and
/// the model goes in, under one borrow.
pub(crate) struct Home<'a> {
  id: u64,
  inner: RefMut<'a, LioInner>,
}

/// Counts one model being polled, until dropped.
struct Polling<'a>(&'a Lio);

impl Polling<'_> {
  /// The poll is over, with the driver borrowed.
  fn leave(self, inner: &mut LioInner) {
    assert!(inner.polling > 0, "driver: a poll ended that never began");
    inner.polling -= 1;
    std::mem::forget(self);
  }
}

// For a poll that unwinds, or ends with the driver not borrowed.
impl Drop for Polling<'_> {
  fn drop(&mut self) {
    if let Ok(mut inner) = self.0.inner.try_borrow_mut() {
      inner.polling -= 1;
    }
  }
}

/// What the backend made of an operation it was offered before it had a
/// slot.
pub(crate) enum Attempt {
  /// Performed: this is its result.
  Done(Completion),
  /// It has to be started.
  Declined,
  /// The model has had its share of results for this poll.
  NotOffered,
}

/// The sequence number of a slot's first operation.
const FIRST_OP: u64 = 1;

// A slot that has held no operation is at sequence number 0, which no
// ticket may name.
const _: () = assert!(FIRST_OP > 0);

/// How many operations one poll of a model may have finished as they are
/// started. See [`Lio::finish_started`].
const STARTED_PER_POLL: u32 = 32;

/// What a queued submission and its consumer tell each other.
#[derive(Default)]
pub(crate) struct QueueToken {
  /// Set by the consumer: do not submit this.
  abandoned: Cell<bool>,
  /// Set by the driver once the submission has a slot: the slot, and its
  /// sequence number there.
  at: Cell<Option<(u64, u64)>>,
  /// Set by a model that asked for the result while the submission was
  /// still queued: the slot of that model, which is the one to poll.
  waiter: Cell<Option<u64>>,
}

impl OpRef {
  /// The slot and sequence number, once the operation has a slot.
  fn resolved(&self) -> Option<(u64, u64)> {
    match self {
      OpRef::Finished | OpRef::Unplaced(_) => None,
      OpRef::At { id, seq } => {
        assert!(*seq >= FIRST_OP, "driver: a ticket names no operation");
        Some((*id, *seq))
      }
      OpRef::Queued(token) => token.at.get(),
    }
  }
}

impl QueueToken {
  /// The slot it is in, once it has left the queue.
  pub(crate) fn id(&self) -> Option<u64> {
    self.at.get().map(|(id, _)| id)
  }

  /// Keeps the submission from ever reaching the backend. Only has an
  /// effect while it is still queued.
  pub(crate) fn abandon(&self) {
    self.abandoned.set(true);
  }
}

/// How long a dropped driver waits for its backend to report what is still
/// in flight, before it leaks that memory instead.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// How long one wait of that shutdown blocks before the driver asks again.
const SHUTDOWN_STEP: Duration = Duration::from_millis(10);

// The backend is asked more than once before the driver gives up on it.
const _: () = assert!(SHUTDOWN_STEP.as_nanos() < SHUTDOWN_GRACE.as_nanos());

impl LioInner {
  /// Whether a new submission has to queue: one is queued already, or
  /// every slot is taken.
  #[inline]
  fn is_full(&self) -> bool {
    !self.overflow.is_empty() || self.store.is_full()
  }

  /// Asks the backend to finish everything it has not reported, and waits
  /// up to [`SHUTDOWN_GRACE`] for those completions.
  ///
  /// The backend is told nothing it is not told while the driver runs: a
  /// cancel for each operation, then waits. What it has not reported when
  /// this returns still holds its lease.
  fn stop_backend(&mut self) {
    // Set at the first wait: the grace is time spent waiting on the
    // backend, not time the driver took to ask.
    let mut deadline = None;
    let mut held = Vec::new_in(self.alloc.clone());
    // Bounded by the grace: once the deadline has passed, the round that
    // finds an operation still held returns.
    loop {
      // Completions the driver never routed hold a share of their
      // operations' leases. Nothing reads them any more.
      self.completed.clear();
      self.ready_io.clear();
      held.clear();
      self.store.leases_held(&mut held);
      if held.is_empty() {
        return;
      }
      // Asked again each round: a backend may only be able to stop the step
      // an operation is at, and the operation has moved on since, or the
      // request may have come before there was anything to stop.
      for &id in held.as_slice() {
        self.io.cancel(id);
      }
      let now = Instant::now();
      let remaining = deadline
        .get_or_insert(now + SHUTDOWN_GRACE)
        .saturating_duration_since(now);
      if remaining.is_zero() {
        return;
      }
      let mut timeout = remaining.min(SHUTDOWN_STEP);
      // Then whatever else is ready, so the next round asks about less.
      // Bounded by the backend: each pass that goes round took at least one
      // completion, and it reports each operation it holds once.
      loop {
        if self.io.wait_into(Some(timeout), &mut self.completed).is_err() {
          return;
        }
        if self.completed.is_empty() {
          break;
        }
        self.completed.clear();
        timeout = Duration::ZERO;
      }
    }
  }
}

impl Drop for LioInner {
  fn drop(&mut self) {
    // They point into the store's arenas, so they go before it.
    self.dying.clear();
    self.stop_backend();
    self.completed.clear();
    self.ready_io.clear();
    // A lease still held belongs to an operation the backend has not
    // reported: it may still be running in the kernel or on a backend
    // thread, writing into buffers owned by the store and lowered state in
    // the table's arenas. Leaking both keeps that memory valid, and keeps
    // the backend from waiting again in its own `Drop`.
    if !self.store.any_lease_held() {
      // SAFETY: this field is not used again.
      let io = unsafe { ManuallyDrop::take(&mut self.io) };
      // The step arenas hold the operations' memory, which registrations
      // point into: they go after the store, and stay if the store does.
      let (backend, arenas) = io.into_parts();
      drop(backend);
      // `leaked` counts registrations forgotten while a backend still held
      // their lease. Their arenas live in the store, so the store stays.
      if self.leaked == 0 {
        #[cfg(test)]
        STORE_DROPPED.with(|dropped| dropped.set(true));
        // SAFETY: every registration was dropped, and this field is not
        // used again.
        unsafe { ManuallyDrop::drop(&mut self.store) };
        drop(arenas);
      } else {
        std::mem::forget(arenas);
      }
    }
  }
}

#[derive(Clone)]
pub struct Lio {
  inner: AllocRc<RefCell<LioInner>>,
  deferred_buf_returns: AllocRc<RefCell<Vec<(u16, u16), AllocHandle>>>,
}

/// A handle that does not keep the driver alive.
///
/// What the driver itself stores (a model waiting on its operations) holds
/// this, so dropping the last [`Lio`] still drops the driver.
#[derive(Clone)]
pub(crate) struct WeakLio {
  inner: AllocWeak<RefCell<LioInner>>,
  deferred_buf_returns: AllocWeak<RefCell<Vec<(u16, u16), AllocHandle>>>,
}

impl WeakLio {
  /// A handle to no driver.
  pub(crate) fn none() -> Self {
    Self { inner: AllocWeak::new(), deferred_buf_returns: AllocWeak::new() }
  }

  /// Whether this is a handle to `lio`.
  pub(crate) fn is(&self, lio: &Lio) -> bool {
    std::ptr::eq(self.inner.as_ptr(), AllocRc::as_ptr(&lio.inner))
  }

  pub(crate) fn upgrade(&self) -> Option<Lio> {
    Some(Lio {
      inner: self.inner.upgrade()?,
      deferred_buf_returns: self.deferred_buf_returns.upgrade()?,
    })
  }

  #[inline]
  pub(crate) fn alloc_handle(&self) -> AllocHandle {
    self.inner.alloc_handle()
  }
}

impl Lio {
  pub(crate) fn downgrade(&self) -> WeakLio {
    WeakLio {
      inner: AllocRc::downgrade(&self.inner),
      deferred_buf_returns: AllocRc::downgrade(&self.deferred_buf_returns),
    }
  }

  #[inline]
  pub(crate) fn alloc_handle(&self) -> AllocHandle {
    AllocRc::alloc_handle(&self.inner)
  }

  #[inline]
  pub(crate) fn supports_direct_fds(&self) -> bool {
    self.inner.borrow_mut().io.backend_mut().direct_fds().is_some()
  }

  #[inline]
  pub(crate) fn prepare_chain(
    &self,
    steps: &[crate::backend::ChainStepDesc],
  ) -> bool {
    self
      .inner
      .borrow_mut()
      .io
      .backend_mut()
      .chains()
      .is_some_and(|chains| chains.prepare_chain(steps))
  }

  #[inline]
  pub(crate) fn abort_chain(&self) {
    if let Ok(mut inner) = self.inner.try_borrow_mut()
      && let Some(chains) = inner.io.backend_mut().chains()
    {
      chains.abort_chain();
    }
  }

  #[inline]
  pub(crate) fn supports_multishot_accept(&self, direct: bool) -> bool {
    self
      .inner
      .borrow_mut()
      .io
      .backend_mut()
      .multishot()
      .is_some_and(|ms| ms.supports_accept(direct))
  }

  #[inline]
  pub(crate) fn supports_multishot_recv(&self) -> Option<u16> {
    self
      .inner
      .borrow_mut()
      .io
      .backend_mut()
      .buf_rings()
      .map(|rings| rings.default_buf_group())
  }

  #[inline]
  pub(crate) fn take_provided_buf(
    &self,
    buf_group: u16,
    buf_id: u16,
    len: usize,
  ) -> Option<crate::backend::ProvidedBuf> {
    let mut inner = self.inner.borrow_mut();
    self.flush_deferred_buf_returns(&mut inner);
    inner
      .io
      .backend_mut()
      .buf_rings()
      .and_then(|rings| rings.take_buf(buf_group, buf_id, len))
  }

  #[inline]
  fn flush_deferred_buf_returns(&self, inner: &mut LioInner) {
    let mut deferred = self.deferred_buf_returns.borrow_mut();
    if let Some(rings) = inner.io.backend_mut().buf_rings() {
      for &(buf_group, buf_id) in deferred.iter() {
        rings.return_buf(buf_group, buf_id);
      }
    }
    deferred.clear();
  }

  #[inline]
  pub(crate) fn return_provided_buf(&self, buf_group: u16, buf_id: u16) {
    if let Ok(mut inner) = self.inner.try_borrow_mut() {
      self.flush_deferred_buf_returns(&mut inner);
      if let Some(rings) = inner.io.backend_mut().buf_rings() {
        rings.return_buf(buf_group, buf_id);
      }
    } else {
      self.deferred_buf_returns.borrow_mut().push((buf_group, buf_id));
    }
  }

  #[inline]
  pub(crate) fn take_recv_buf(&self) -> Vec<u8> {
    self.inner.borrow_mut().recv_buf_pool.take()
  }

  #[inline]
  pub(crate) fn recycle_recv_buf(&self, buf: Vec<u8>) {
    if let Ok(mut inner) = self.inner.try_borrow_mut() {
      inner.recv_buf_pool.recycle(buf);
    }
  }

  #[inline]
  pub(crate) fn has_free_slots(&self, count: usize) -> bool {
    let inner = self.inner.borrow();
    inner.overflow.is_empty() && inner.store.has_free_slots(count)
  }

  #[inline]
  pub(crate) fn alloc_fixed_slot(
    &self,
  ) -> Option<crate::backend::op::FixedSlot> {
    self
      .inner
      .borrow_mut()
      .io
      .backend_mut()
      .direct_fds()
      .and_then(|direct| direct.alloc_slot())
  }

  #[inline]
  pub(crate) fn release_fixed_slot(&self, slot: crate::backend::op::FixedSlot) {
    if let Ok(mut inner) = self.inner.try_borrow_mut()
      && let Some(direct) = inner.io.backend_mut().direct_fds()
    {
      direct.release_slot(slot);
    }
  }

  #[inline]
  pub(crate) fn close_fixed_slot(&self, slot: crate::backend::op::FixedSlot) {
    if let Ok(mut inner) = self.inner.try_borrow_mut()
      && let Some(direct) = inner.io.backend_mut().direct_fds()
    {
      direct.schedule_close(slot);
    }
  }

  #[inline]
  pub(crate) fn take_chain_buf(
    &self,
    min_size: usize,
  ) -> crate::model::RawChainBuf {
    self.inner.borrow_mut().chain_pool.take(min_size)
  }

  #[inline]
  pub(crate) fn recycle_chain_buf(&self, buf: crate::model::RawChainBuf) {
    if let Ok(mut inner) = self.inner.try_borrow_mut() {
      inner.chain_pool.recycle(buf);
    } else {
      buf.dealloc();
    }
  }

  /// Requests early cancellation of an in-flight operation without abandoning
  /// its ticket, so the caller can still receive the cancelled completion and
  /// recover any owned buffers.
  pub(crate) fn cancel_op(&self, op: &OpRef) {
    let Some((id, _seq)) = op.resolved() else {
      return;
    };
    let mut inner = self.inner.borrow_mut();
    inner.io.cancel(id);
  }

  pub(crate) fn pause_time(&self) {
    self.inner.borrow_mut().time.pause();
  }

  pub(crate) fn resume_time(&self) {
    self.inner.borrow_mut().time.resume();
  }

  #[cfg(test)]
  pub(crate) fn advance_time_by_ticks(&self, ticks: u64) {
    self.inner.borrow_mut().time.advance_by_ticks(ticks);
  }

  /// Creates a new Lio driver with the default backend and specified capacity.
  ///
  /// # Arguments
  ///
  /// * `cap` - The number of operations that can be in flight at once
  ///
  /// All memory for `cap` operations is reserved up front, so a driver sized
  /// for its peak load does not allocate per operation. Beyond `cap`, futures
  /// wait for a free slot, while [`Io::when_done`](crate::api::Io::when_done)
  /// and [`Io::send`](crate::api::Io::send) queue the operation, which
  /// allocates; see [`Lio::is_full`].
  ///
  /// # Errors
  ///
  /// As for [`Lio::new_with_backend`]; in particular `cap` must not be zero.
  ///
  /// # Example
  ///
  /// ```
  /// use lio::Lio;
  ///
  /// let mut lio = Lio::new(1024).unwrap();
  /// ```
  #[cfg(feature = "backend_impls")]
  pub fn new(cap: usize) -> io::Result<Self> {
    Self::with_allocator(cap, Global)
  }

  /// Creates a new Lio driver with the default backend, specified capacity,
  /// and custom allocator.
  ///
  /// All core driver bookkeeping (slots, arenas, queues, timers, and the boxed
  /// backend) is allocated through `alloc`.
  ///
  /// # Errors
  ///
  /// [`io::ErrorKind::InvalidInput`] if `cap` is zero,
  /// [`io::ErrorKind::OutOfMemory`] if `alloc` fails during initialization, or
  /// whatever initializing the backend reports.
  #[cfg(feature = "backend_impls")]
  pub fn with_allocator<A>(cap: usize, alloc: A) -> io::Result<Self>
  where
    A: Allocator + 'static,
  {
    Self::new_with_allocator(
      crate::backend::impls::DefaultBackend::new(),
      cap,
      alloc,
    )
  }

  /// Creates a new Lio driver with the specified backend and capacity.
  ///
  /// # Arguments
  ///
  /// * `backend` - The I/O backend implementation (e.g., io_uring, epoll/kqueue)
  /// * `cap` - The number of operations that can be in flight at once; see
  ///   [`Lio::new`]
  ///
  /// # Errors
  ///
  /// [`io::ErrorKind::InvalidInput`] if `cap` is zero: such a driver could
  /// never run an operation. Otherwise, whatever initializing the backend
  /// reports.
  pub fn new_with_backend<D>(backend: D, cap: usize) -> io::Result<Self>
  where
    D: IoBackend + 'static,
  {
    Self::new_with_allocator(backend, cap, Global)
  }

  /// Creates a new Lio driver with the specified backend, capacity, and custom
  /// allocator.
  ///
  /// All core driver bookkeeping (slots, arenas, queues, timers, and the boxed
  /// backend) is allocated through `alloc`.
  ///
  /// # Errors
  ///
  /// [`io::ErrorKind::InvalidInput`] if `cap` is zero,
  /// [`io::ErrorKind::OutOfMemory`] if `alloc` fails during initialization, or
  /// whatever initializing the backend reports.
  pub fn new_with_allocator<D, A>(
    backend: D,
    cap: usize,
    alloc: A,
  ) -> io::Result<Self>
  where
    D: IoBackend + 'static,
    A: Allocator + 'static,
  {
    if cap == 0 {
      return Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "lio capacity must be at least 1",
      ));
    }
    let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
    let alloc = AllocHandle::new(alloc).map_err(oom)?;
    let backend: Box<dyn IoBackend, AllocHandle> =
      try_box_in(backend, alloc.clone()).map_err(oom)?;
    let mut io = Tracked::new_in(backend, alloc.clone());
    io.init(cap)?;

    let store =
      OpStore::try_with_capacity_in(cap, alloc.clone()).map_err(oom)?;
    let time =
      TimeManager::with_capacity_in(cap, alloc.clone()).map_err(oom)?;
    let ready_cap = cap.checked_next_power_of_two().unwrap_or(cap);
    let completed =
      try_vec_with_capacity_in(ready_cap, alloc.clone()).map_err(oom)?;
    let ready_io = AllocDeque::try_with_capacity_in(ready_cap, alloc.clone())
      .map_err(oom)?;
    let dying = try_vec_with_capacity_in(cap, alloc.clone()).map_err(oom)?;
    let inner = LioInner {
      resource_close: io.backend().resource_close(),
      io: ManuallyDrop::new(io),
      store: ManuallyDrop::new(store),
      alloc: alloc.clone(),
      time,
      completed,
      ready_io,
      ready_timers: AllocDeque::new_in(alloc.clone()),
      dying,
      burying: 0,
      leaked: 0,
      overflow: AllocDeque::new_in(alloc.clone()),
      abandoned: Vec::new_in(alloc.clone()),
      woken: AllocDeque::new_in(alloc.clone()),
      capacity_waiters: Vec::new_in(alloc.clone()),
      started_left: 0,
      polling: 0,
      chain_pool: crate::model::ChainPool::with_capacity_in(cap, alloc.clone()),
      recv_buf_pool: crate::buf::RecvBufPool::with_capacity_in(
        cap,
        alloc.clone(),
      ),
    };
    let deferred_buf_returns = AllocRc::try_new_in(
      RefCell::new(Vec::new_in(alloc.clone())),
      alloc.clone(),
    )
    .map_err(oom)?;
    let inner = AllocRc::try_new_in(RefCell::new(inner), alloc).map_err(oom)?;
    Ok(Self { inner, deferred_buf_returns })
  }

  /// Runs `model`, passing every item it produces to `sink` until the model
  /// is done or `sink` returns `false`.
  ///
  /// The model moves into a slot and is polled for the first time here.
  /// Over capacity it waits in a queue (see [`Lio::is_full`]).
  pub(crate) fn spawn<M, F>(&self, model: M, sink: F) -> Spawned
  where
    M: Drive + 'static,
    F: FnMut(M::Item) -> bool + 'static,
  {
    self.spawn_in(
      move |arena| Registration::running_task(arena, model, sink),
      None,
    )
  }

  /// Runs `model` for a future: its item waits in the slot until
  /// [`take_awaited`](Self::take_awaited) returns it.
  ///
  /// `waker` is woken when the item is there, unless it is already when
  /// this returns.
  ///
  /// The slot is not given back before the item is taken or
  /// [`drop_awaited`](Self::drop_awaited) is called.
  pub(crate) fn spawn_awaited<M>(&self, model: M, waker: &Waker) -> Spawned
  where
    M: Drive + 'static,
  {
    self.spawn_in(
      move |arena| Registration::awaited_task(arena, model),
      Some(waker),
    )
  }

  /// The item of a model started with
  /// [`spawn_awaited`](Self::spawn_awaited), once, when it is there. Until
  /// then, `waker` is what is woken when it is.
  ///
  /// # Safety
  ///
  /// `spawned` came from a `spawn_awaited` on this driver, of a model whose
  /// item is `T`, and [`drop_awaited`](Self::drop_awaited) was not called
  /// for it.
  pub(crate) unsafe fn take_awaited<T>(
    &self,
    spawned: &Spawned,
    waker: &Waker,
  ) -> Option<T> {
    let id = spawned.id()?;
    let mut inner = self.inner.borrow_mut();
    let inner_ref = &mut *inner;
    let reg = inner_ref.store.get_mut(id)?;
    // SAFETY: a slot id is never reused with the same generation, so `id`
    // names the slot `spawn_awaited` filled, for a model whose item is `T`.
    match unsafe { reg.take_mail::<T>(waker) } {
      Mail::Item(item, waker) => {
        // Still running when its own waker polled the future: whoever
        // polls the model gives the slot back.
        let spent = reg.is_spent();
        if spent {
          Self::retire(inner_ref, id);
        }
        let settle = spent && Self::slot_is_wanted(inner_ref);
        drop(inner);
        // A waker's drop is the caller's code.
        drop(waker);
        if settle {
          // The slot goes to a model that was waiting for one, which is
          // polled now: no run is under way to do it.
          self.bury_and_wake();
          self.poll_woken();
        }
        Some(item)
      }
      Mail::Waiting(replaced) => {
        drop(inner);
        // A waker's drop is the caller's code.
        drop(replaced);
        None
      }
    }
  }

  /// The future of a model started with
  /// [`spawn_awaited`](Self::spawn_awaited) is gone: the model is stopped,
  /// an item nobody took is dropped, and the slot is given back.
  ///
  /// # Safety
  ///
  /// As for [`take_awaited`](Self::take_awaited). Called at most once.
  pub(crate) unsafe fn drop_awaited<T>(&self, spawned: &Spawned) {
    if let Spawned::Queued(token) = spawned {
      // Still queued: it never starts.
      token.abandon();
    }
    let Some(id) = spawned.id() else { return };
    let (mail, spent, wanted) = {
      let mut inner = self.inner.borrow_mut();
      let inner_ref = &mut *inner;
      let Some(reg) = inner_ref.store.get_mut(id) else { return };
      // SAFETY: as in `take_awaited`.
      let mail = unsafe { reg.release_mail::<T>() };
      let spent = reg.is_spent();
      if spent {
        Self::retire(inner_ref, id);
      }
      (mail, spent, spent && Self::slot_is_wanted(inner_ref))
    };
    if wanted {
      // As in `take_awaited`.
      self.bury_and_wake();
      self.poll_woken();
    }
    // The item and the waker are the caller's: dropped with the driver not
    // borrowed.
    drop(mail);
    if !spent {
      // A model that is still running is dropped, and its slot given back.
      self.cancel_task(id);
    }
  }

  /// Whether giving a slot back leaves anything to do: something waits for
  /// a slot, or for the driver to be free of its borrow.
  #[inline]
  fn slot_is_wanted(inner: &LioInner) -> bool {
    !(inner.overflow.is_empty()
      && inner.capacity_waiters.is_empty()
      && inner.dying.is_empty()
      && inner.abandoned.is_empty()
      && inner.woken.is_empty())
  }

  /// Fills a slot with what `make` builds in its arena, and polls its model
  /// for the first time. Over capacity it waits in a queue.
  ///
  /// `mail` is what wakes the future of a model that runs for one.
  fn spawn_in(
    &self,
    make: impl FnOnce(&mut Arena) -> Task + 'static,
    mail: Option<&Waker>,
  ) -> Spawned {
    let mut inner = self.inner.borrow_mut();
    // Queued submissions go first.
    if inner.is_full() {
      let token = AllocRc::new_in(QueueToken::default(), inner.alloc.clone());
      let mail = mail.cloned();
      let start = move |inner: &mut LioInner, _home: Option<u64>| {
        let id = Self::insert_task(inner, make);
        if let Some(waker) = mail
          && let Some(reg) = inner.store.get_mut(id)
        {
          reg.arm_mail(waker);
        }
        Self::wake(inner, id);
        (id, FIRST_OP)
      };
      Self::enqueue(&mut inner, start, Some(AllocRc::clone(&token)), None);
      return Spawned::Queued(token);
    }
    let id = Self::insert_task(&mut inner, make);
    let begun = Self::begin(&mut inner, id);
    let Some(begun) = begun else {
      unreachable!("driver: a model that was just started cannot be polled");
    };
    let (mut inner, freed) = self.poll_begun(inner, id, begun);
    // Armed after the poll, so that a model done already has woken
    // nothing: whoever spawned it asks for its item next.
    if let Some(waker) = mail
      && let Some(reg) = inner.store.get_mut(id)
    {
      reg.arm_mail(waker.clone());
    }
    drop(inner);
    if freed {
      self.bury_and_wake();
    }
    Spawned::Now(id)
  }

  /// Stops a model started with [`spawn`](Self::spawn): it is dropped, and
  /// what it has in flight is cancelled.
  pub(crate) fn cancel(&self, spawned: &Spawned) {
    if let Spawned::Queued(token) = spawned {
      // Still queued: it never starts.
      token.abandon();
    }
    if let Some(id) = spawned.id() {
      self.cancel_task(id);
    }
  }

  /// Moves a model into a free slot. The store must have one.
  fn insert_task(
    inner: &mut LioInner,
    make: impl FnOnce(&mut Arena) -> Task,
  ) -> u64 {
    assert!(!inner.store.is_full(), "driver: a model was started in no slot");
    let make = |arena: &mut Arena| Registration::with_task(make(arena));
    let inserted =
      inner.store.insert_submitting(make, |_id, _reg, _lease, insert| {
        insert.keep_on_panic()
      });
    let Some(id) = inserted else {
      unreachable!("driver: a slot that was kept was not claimed");
    };
    id
  }

  /// Queues the model in slot `id` to be polled, unless it already is.
  fn wake(inner: &mut LioInner, id: u64) {
    if inner.store.get_mut(id).is_some_and(|reg| reg.notify()) {
      inner.woken.push_back(id);
    }
  }

  /// Polls the models that have something to do.
  fn poll_woken(&self) {
    let mut inner = self.inner.borrow_mut();
    // Bounded by the work the models make: each round polls what the last
    // one woke, and goes round only when a slot went back.
    loop {
      let mut freed = false;
      // One at a time: a poll may run the driver, which polls the rest.
      while let Some(id) = inner.woken.pop_front() {
        if let Some(begun) = Self::begin(&mut inner, id) {
          let polled;
          (inner, polled) = self.poll_begun(inner, id, begun);
          freed |= polled;
        }
      }
      if freed {
        // Slots went back: that may start models that were waiting for
        // one, which are polled next.
        drop(inner);
        self.bury_and_wake();
        inner = self.inner.borrow_mut();
      } else {
        return;
      }
    }
  }

  /// Marks the model in slot `id` busy and returns what polls it, or what
  /// drops it if it was asked to stop while it could not be dropped.
  #[inline]
  fn begin(inner: &mut LioInner, id: u64) -> Option<Begun> {
    Self::begin_in(inner.store.get_mut(id)?)
  }

  /// [`begin`](Self::begin) for a slot that is in hand.
  #[inline]
  fn begin_in(reg: &mut Registration) -> Option<Begun> {
    if reg.is_cancelled() {
      return reg.cancel_task().map(Begun::Drop);
    }
    reg.begin_poll().map(Begun::Poll)
  }

  /// Polls the model in slot `id`, which [`begin`](Self::begin) marked
  /// busy, until it has nothing more to do. The driver is not borrowed
  /// while the model runs: it starts operations through it.
  ///
  /// Returns the borrow, taken again, and whether the slot was emptied: it
  /// is given back by the next [`bury_and_wake`](Self::bury_and_wake).
  fn poll_begun<'a>(
    &'a self,
    mut inner: RefMut<'a, LioInner>,
    id: u64,
    begun: Begun,
  ) -> (RefMut<'a, LioInner>, bool) {
    let (raw, mut dropping) = match begun {
      Begun::Poll(raw) => (raw, false),
      Begun::Drop(raw) => (raw, true),
    };
    assert!(
      inner.store.get_mut(id).is_some(),
      "driver: polled slot {id}, which is not taken"
    );
    let polling = Self::enter_poll(self, &mut inner);
    // Bounded by the model: it goes round only when it was woken during its
    // own poll, or asked to stop, and a model that is dropped is finished.
    loop {
      drop(inner);
      let finished = if dropping {
        // SAFETY: the registration is alive and marked busy, which keeps
        // its slot from being given back. Dropped with the driver not
        // borrowed: dropping the model drops its tickets, which cancel.
        unsafe { raw.drop_model() };
        true
      } else {
        let mut guard = PollGuard { lio: self, id, armed: true };
        // SAFETY: as above.
        let finished = unsafe { raw.poll(&mut Cx::new(self, id)) };
        guard.armed = false;
        finished
      };

      inner = self.inner.borrow_mut();
      let inner_ref = &mut *inner;
      let Some(reg) = inner_ref.store.get_mut(id) else {
        panic!("driver: slot {id} was given back while its model was busy");
      };
      let after = reg.end_poll(finished);
      if finished {
        assert!(
          matches!(after, AfterPoll::Finished),
          "driver: the model in slot {id} finished and is still running"
        );
      }
      match after {
        AfterPoll::Again => {}
        AfterPoll::Cancelled => dropping = true,
        AfterPoll::Pending => {
          polling.leave(inner_ref);
          return (inner, false);
        }
        AfterPoll::Finished => {
          let spent = reg.is_spent();
          if spent {
            Self::retire(inner_ref, id);
          }
          polling.leave(inner_ref);
          return (inner, spent);
        }
      }
    }
  }

  /// Whether the model in slot `id` was asked to stop and is not dropped
  /// yet.
  pub(crate) fn is_stopped(&self, id: u64) -> bool {
    let mut inner = self.inner.borrow_mut();
    inner.store.get_mut(id).is_some_and(|reg| reg.is_cancelled())
  }

  /// Drops the model in slot `id`. Its consumer is gone.
  fn cancel_task(&self, id: u64) {
    let mut inner = self.inner.borrow_mut();
    let Some(raw) = inner.store.get_mut(id).and_then(|reg| reg.cancel_task())
    else {
      return;
    };
    let (inner, freed) = self.poll_begun(inner, id, Begun::Drop(raw));
    drop(inner);
    if freed {
      self.bury_and_wake();
    }
  }

  /// Starts an operation for the model in slot `task`: `place` moves the
  /// memory the operation uses into a slot and records the operation
  /// there, and what it records is submitted.
  ///
  /// The operation goes into the model's own slot when that holds none, and
  /// otherwise into a slot of its own, waiting for one over capacity.
  ///
  /// Also returns whether the backend finished it as it started, and its
  /// result is in its slot to be taken now. Otherwise it is in flight or
  /// queued, and the model is polled once there is a result.
  pub(crate) fn submit_op(
    &self,
    task: u64,
    place: impl PlaceOp,
    attempted: bool,
  ) -> (OpRef, bool) {
    let inner = self.inner.borrow_mut();
    self.submit_at(inner, task, place, attempted)
  }

  /// [`submit_op`](Self::submit_op) for a model that is polled before it
  /// has a slot. `home` is the slot it will get: the slot of the first
  /// operation it started that has to wait, once there is one.
  pub(crate) fn submit_detached(
    &self,
    home: &mut Option<u64>,
    place: impl PlaceOp,
    attempted: bool,
  ) -> (OpRef, bool) {
    let mut inner = self.inner.borrow_mut();
    // Its operation there may be over, and the slot given back.
    if home.is_some_and(|home| inner.store.get_mut(home).is_none()) {
      *home = None;
    }
    if let Some(home) = *home {
      return self.submit_at(inner, home, place, attempted);
    }
    if inner.is_full() {
      // Queued, it could get the slot its model then waits for.
      let boxed = BoxedPlace::new_in(place, inner.alloc.clone());
      return (OpRef::Unplaced(Some(boxed)), false);
    }
    // The operation's slot is the model's, so the model is the one polled
    // when it is over.
    let id = Self::insert_op(&mut inner, None, place, attempted);
    *home = Some(id);
    let delivered = self.finish_started(inner, id);
    (OpRef::At { id, seq: FIRST_OP }, delivered)
  }

  /// Polls `model` for the first time, here, before it has a slot. What
  /// the backend performs as the model starts it needs none, and a model
  /// that is done after that never had one.
  ///
  /// Items go to `sink`, as in a slot.
  pub(crate) fn trial<M: Drive>(
    &self,
    mut model: M,
    sink: &mut impl FnMut(M::Item) -> bool,
  ) -> Trial<'_, M> {
    let polling = {
      let mut inner = self.inner.borrow_mut();
      if inner.is_full() {
        return Trial::Skipped(model);
      }
      Self::enter_poll(self, &mut inner)
    };
    let mut cx = Cx::detached(self);
    // Bounded by the model: only a stream's item goes round.
    loop {
      match model.drive(&mut cx) {
        Turn::Pending => {
          let mut inner = self.inner.borrow_mut();
          polling.leave(&mut inner);
          // Its operation there may be over, and the slot given back.
          let home = cx
            .home()
            .filter(|&home| inner.store.get_mut(home).is_some())
            .map(|id| Home { id, inner });
          return Trial::Waiting(model, home);
        }
        Turn::Yield(item) => {
          if !sink(item) {
            return Trial::Finished;
          }
        }
        Turn::End => return Trial::Finished,
        Turn::Done(item) => {
          // Dropped before its item is delivered, as in a slot.
          drop(model);
          sink(item);
          return Trial::Finished;
        }
      }
    }
  }

  /// Gives slot `home`, which holds the operation a model waits for, that
  /// model: what `make` builds in the slot's arena. `mail` is what wakes
  /// the future of a model that runs for one.
  pub(crate) fn adopt(
    home: Home<'_>,
    make: impl FnOnce(&mut Arena) -> Task,
    mail: Option<&Waker>,
  ) -> Spawned {
    let Home { id: home, mut inner } = home;
    let Some(reg) = inner.store.adopt(home, make) else {
      unreachable!("driver: the slot a model waits in was given back");
    };
    if let Some(waker) = mail {
      reg.arm_mail(waker.clone());
    }
    Spawned::Now(home)
  }

  /// Counts a poll that is starting. The first of a nest gets the share of
  /// results models may have at their submits: polls inside it (a callback
  /// that submits, whose callback submits) draw on the same share, so they
  /// cannot nest without end.
  fn enter_poll<'a>(lio: &'a Lio, inner: &mut LioInner) -> Polling<'a> {
    if inner.polling == 0 {
      inner.started_left = STARTED_PER_POLL;
    }
    inner.polling += 1;
    assert!(
      inner.started_left <= STARTED_PER_POLL,
      "driver: a poll has more results to give than its share"
    );
    Polling(lio)
  }

  fn submit_at(
    &self,
    mut inner: RefMut<'_, LioInner>,
    task: u64,
    place: impl PlaceOp,
    attempted: bool,
  ) -> (OpRef, bool) {
    let place = match Self::start_in_slot(&mut inner, task, place, attempted) {
      Ok(seq) => {
        let delivered = self.finish_started(inner, task);
        return (OpRef::At { id: task, seq }, delivered);
      }
      Err(place) => place,
    };
    if inner.is_full() {
      let token = AllocRc::new_in(QueueToken::default(), inner.alloc.clone());
      let start = move |inner: &mut LioInner, home: Option<u64>| {
        let Some(home) = home else {
          let id = Self::insert_op(inner, Some(task), place, attempted);
          return (id, FIRST_OP);
        };
        match Self::start_in_slot(inner, home, place, attempted) {
          Ok(seq) => (home, seq),
          Err(_) => unreachable!(
            "driver: a queued operation was sent to a slot that holds one"
          ),
        }
      };
      Self::enqueue(
        &mut inner,
        start,
        Some(AllocRc::clone(&token)),
        Some(task),
      );
      return (OpRef::Queued(token), false);
    }
    let id = Self::insert_op(&mut inner, Some(task), place, attempted);
    let delivered = self.finish_started(inner, id);
    (OpRef::At { id, seq: FIRST_OP }, delivered)
  }

  /// Offers the backend `op` before it has a slot or a place in the table.
  ///
  /// `op` borrows its memory for this call only: a backend that performs
  /// it is done with that memory when this returns. One poll of a model
  /// gets [`STARTED_PER_POLL`] results at its submits, from here or from
  /// [`finish_started`](Self::finish_started).
  pub(crate) fn attempt(&self, op: &crate::backend::op::Op) -> Attempt {
    let mut inner = self.inner.borrow_mut();
    assert!(
      inner.polling > 0,
      "driver: an operation was offered outside a poll"
    );
    if inner.started_left == 0 {
      return Attempt::NotOffered;
    }
    let Some(result) = inner.io.attempt(op) else {
      return Attempt::Declined;
    };
    inner.started_left -= 1;
    Attempt::Done(
      Completion::new(result).with_resource_close(inner.resource_close),
    )
  }

  /// Reads the result of operation `id`, which was just started, into its
  /// slot, if the backend finished it there and then. The model that
  /// submitted it is being polled, and takes the result next. Returns
  /// whether there is one.
  ///
  /// One poll of a model gets [`STARTED_PER_POLL`] results this way. After
  /// that they wait for the next run like any other, so a model whose
  /// operations never wait still lets the rest of the program run.
  fn finish_started(&self, mut inner: RefMut<'_, LioInner>, id: u64) -> bool {
    assert!(
      inner.polling > 0,
      "driver: an operation was started outside a poll"
    );
    if inner.started_left == 0 {
      return false;
    }
    let Some(done) = inner.io.take_started(id) else {
      return false;
    };
    inner.started_left -= 1;
    let cancelled = done.is_cancelled();
    let completion = Completion::new(done.result())
      .with_buf_id(done.buf_id())
      .with_resource_close(inner.resource_close);
    // The table's share of the operation's memory goes with its report.
    drop(done);
    let begun = inner.store.get_mut(id).and_then(|reg| reg.begin_completion());
    let Some(raw) = begun else {
      unreachable!("driver: operation {id} was started and is not in flight");
    };
    drop(inner);
    let mut batch = Batch { lio: self, current: Some(id) };
    // SAFETY: the registration is alive and its operation was just marked
    // busy, which keeps the slot from being given back.
    unsafe { raw.complete(completion) };
    batch.current = None;
    let mut inner = self.inner.borrow_mut();
    let Some(reg) = inner.store.get_mut(id) else {
      panic!("driver: slot {id} was given back while its result was read");
    };
    // Its ticket is still being made: the result waits for it.
    let _waiter = reg.end_completion(cancelled);
    true
  }

  /// Starts an operation in slot `id`, which is taken already. Gives
  /// `place` back when that slot cannot hold another operation right now.
  fn start_in_slot<P: PlaceOp>(
    inner: &mut LioInner,
    id: u64,
    place: P,
    attempted: bool,
  ) -> Result<u64, P> {
    let LioInner { io, store, time, .. } = inner;
    let started = store.with_slot(id, move |reg, lease| {
      // A backend that still holds the lease may still use the memory of
      // the operation before this one.
      if !reg.can_start_op() || lease.held_elsewhere() {
        return Err(place);
      }
      // The operation before this one is finished and its result taken:
      // nothing points into the arena any more.
      let step_arena = io.arena(id);
      step_arena.reset();
      let seq = place.place(reg, step_arena, id);
      assert!(seq >= FIRST_OP, "driver: an operation was started as none");
      let mut abort = AbortOp { reg, armed: true };
      let AbortOp { reg, armed } = &mut abort;
      let mut target = DriverSubmit {
        io,
        time,
        id,
        keep: lease.clone(),
        attempted,
        on_dispatch: || {
          // After this, a panic must not free the operation's memory: the
          // table has a copy of its addresses. A panic while building the
          // submission happens first, and frees it.
          *armed = false;
        },
      };
      reg.submit_to(&mut target);
      Ok(seq)
    });
    let Some(started) = started else {
      unreachable!("driver: slot {id} is gone while its model starts work");
    };
    started
  }

  /// Starts an operation in a slot of its own, for the model in slot
  /// `waiter`, or for one that will be given this very slot. The store
  /// must have a free slot.
  fn insert_op(
    inner: &mut LioInner,
    waiter: Option<u64>,
    place: impl PlaceOp,
    attempted: bool,
  ) -> u64 {
    assert!(
      !inner.store.is_full(),
      "driver: an operation was started in no slot"
    );
    let LioInner { io, store, time, .. } = inner;
    let inserted = store.insert_submitting(
      |_arena| Registration::vacant(),
      |id, reg, lease, insert| {
        // The slot's last operation is long gone: nothing points into the
        // arena any more.
        let step_arena = io.arena(id);
        step_arena.reset();
        let seq = place.place(reg, step_arena, waiter.unwrap_or(id));
        // What callers of a fresh slot hand out as its operation.
        assert_eq!(
          seq, FIRST_OP,
          "driver: a fresh slot's operation is not its first"
        );
        let mut target = DriverSubmit {
          io,
          time,
          id,
          keep: lease.clone(),
          attempted,
          on_dispatch: || {
            // After this, a panic must not free the operation's memory: the
            // table has a copy of its addresses. A panic while building
            // the submission happens first and still frees the slot.
            insert.keep_on_panic();
          },
        };
        reg.submit_to(&mut target);
      },
    );
    let Some(id) = inserted else {
      unreachable!("driver: an operation was submitted and its slot not kept");
    };
    id
  }

  /// The result of the operation `op` stands for, once, when it is in.
  /// Until then, the model in slot `waiter` is the one polled when it
  /// arrives.
  ///
  /// # Safety
  /// Takes the result of the operation named by `op`, once, when it is in,
  /// paired with whether the backend reported the completion as cancelled.
  ///
  /// # Safety
  ///
  /// `op` must have come from a [`submit_op`](Self::submit_op) on this
  /// driver whose `complete` returns `Out`.
  pub(crate) unsafe fn take_op_with_cancelled<Out>(
    &self,
    op: &OpRef,
    waiter: u64,
  ) -> Option<(Out, bool)> {
    let Some((id, seq)) = op.resolved() else {
      // Still waiting for a slot, and maybe handed to another model since
      // it was submitted: the one asking now is the one to poll.
      if let OpRef::Queued(token) = op {
        token.waiter.set(Some(waiter));
      }
      return None;
    };
    let mut inner = self.inner.borrow_mut();
    let inner_ref = &mut *inner;
    let reg = inner_ref.store.get_mut(id)?;
    // SAFETY: a slot id is never reused with the same generation, and
    // `seq` is this slot's count of operations, so `(id, seq)` names the
    // one operation the caller's `submit_op` started, whose result is `Out`.
    let out = unsafe { reg.take_with_cancelled::<Out>(seq, waiter) }?;
    let spent = reg.is_spent();
    Self::settle(inner_ref, id, spent);
    drop(inner);
    if spent {
      self.bury_and_wake();
    }
    Some(out)
  }

  /// The ticket for `op` is gone: nobody will take its result.
  ///
  /// An operation still in the backend is asked to finish early, and stays
  /// in its slot, with its memory, until it has.
  pub(crate) fn drop_op(&self, op: &OpRef) {
    if let OpRef::Queued(token) = op {
      // Still queued: it never reaches the backend.
      token.abandon();
    }
    let Some((id, seq)) = op.resolved() else { return };
    let raw = {
      let mut inner = self.inner.borrow_mut();
      let LioInner { io, store, time, ready_timers, .. } = &mut *inner;
      let Some(reg) = store.get_mut(id) else { return };
      match reg.abandon(seq) {
        Abandon::Stale => return,
        Abandon::Ready => reg.begin_drop(),
        Abandon::InFlight if time.remove(id) => {
          // A timer lives in the driver: nothing will report it. If it
          // fired already, its firing must not reach the slot's next
          // operation.
          ready_timers.retain(|&fired| fired != id);
          reg.begin_drop()
        }
        Abandon::InFlight => {
          reg.abandon_in_flight();
          io.cancel(id);
          return;
        }
      }
    };
    // SAFETY: the registration is alive and its operation was just marked
    // busy. Dropped with the driver not borrowed: this runs user code.
    unsafe { raw.drop_payload() };
    let spent = {
      let mut inner = self.inner.borrow_mut();
      let inner = &mut *inner;
      let Some(reg) = inner.store.get_mut(id) else { return };
      reg.end_drop();
      let spent = reg.is_spent();
      Self::settle(inner, id, spent);
      spent
    };
    if spent {
      self.bury_and_wake();
    }
  }

  /// Queues a submission until a slot frees up. Kept out of line: it only
  /// runs when the driver is over capacity.
  #[cold]
  #[inline(never)]
  fn enqueue(
    inner: &mut LioInner,
    init: impl FnOnce(&mut LioInner, Option<u64>) -> (u64, u64) + 'static,
    token: Option<AllocRc<QueueToken>>,
    home: Option<u64>,
  ) {
    assert!(
      inner.is_full(),
      "driver: queued a submission while a slot is free"
    );
    if let Some(token) = &token {
      assert!(token.at.get().is_none(), "driver: queued a submission twice");
    }
    if let Some(home) = home {
      assert!(
        inner.store.get_mut(home).is_some(),
        "driver: queued an operation for a model in no slot"
      );
    }
    let init: PendingSubmission = Box::new_in(Some(init), inner.alloc.clone());
    inner.overflow.push_back(Queued { init, token, home });
  }

  /// A queued submission now has a slot: tells its consumer where, and the
  /// slot which model asked for the result meanwhile.
  fn left_the_queue(
    inner: &mut LioInner,
    token: Option<AllocRc<QueueToken>>,
    at: (u64, u64),
  ) {
    assert!(at.1 >= FIRST_OP, "driver: a submission left the queue as none");
    assert!(
      inner.store.get_mut(at.0).is_some(),
      "driver: a submission left the queue for slot {}, which is not taken",
      at.0
    );
    let Some(token) = token else { return };
    assert!(
      token.at.get().is_none(),
      "driver: a submission left the queue twice"
    );
    token.at.set(Some(at));
    if let Some(waiter) = token.waiter.take()
      && let Some(reg) = inner.store.get_mut(at.0)
    {
      reg.set_waiter(waiter);
    }
  }

  /// Slot `home` can hold an operation again: starts there the first
  /// operation its model has waiting for a slot, if any.
  #[inline]
  fn start_waiting_at_home(inner: &mut LioInner, home: u64) {
    // Nearly always: nothing is waiting for a slot.
    if inner.overflow.is_empty() {
      return;
    }
    Self::start_queued_at_home(inner, home);
  }

  #[cold]
  #[inline(never)]
  fn start_queued_at_home(inner: &mut LioInner, home: u64) {
    assert!(
      inner.store.get_mut(home).is_some(),
      "driver: slot {home} takes an operation, but is not taken"
    );
    // A backend that still holds the lease may still use the memory of the
    // operation that was here.
    if inner.store.lease_held(home) {
      return;
    }
    // Each pass takes a submission out of the queue, so it is over by the
    // time the queue has none left.
    let queued_count = inner.overflow.len();
    for _ in 0..queued_count {
      let waiting =
        inner.overflow.iter().position(|queued| queued.home == Some(home));
      let Some(queued) = waiting.and_then(|at| inner.overflow.remove(at))
      else {
        return;
      };
      if queued.token.as_ref().is_some_and(|token| token.abandoned.get()) {
        inner.abandoned.push(queued);
        continue;
      }
      let Queued { mut init, token, .. } = queued;
      let at = init.run(inner, Some(home));
      Self::left_the_queue(inner, token, at);
      return;
    }
  }

  /// The operation in slot `id` is done with: a `spent` slot is retired,
  /// and any other waits at home again.
  #[inline]
  fn settle(inner: &mut LioInner, id: u64, spent: bool) {
    if spent {
      Self::retire(inner, id);
    } else {
      Self::start_waiting_at_home(inner, id);
    }
  }

  /// Gives back slot `id`, which is spent.
  #[inline]
  fn retire(inner: &mut LioInner, id: u64) {
    assert!(
      !inner.time.contains(id),
      "driver: removed registration {id} with its timer still scheduled"
    );
    let Some(leaked) = inner.store.retire_in_place(id) else {
      unreachable!("driver: retired slot {id}, which is not taken");
    };
    if leaked {
      inner.leaked += 1;
    }
    assert!(
      inner.store.get_mut(id).is_none(),
      "driver: slot {id} still resolves after it was retired"
    );
    Self::assert_retired_slots_tracked(inner);
  }

  /// Every retired slot belongs to a registration waiting in `dying` or
  /// being dropped by [`bury_and_wake`](Self::bury_and_wake). One that
  /// belongs to neither was detached without being queued for release, and
  /// is never reused.
  #[inline]
  fn assert_retired_slots_tracked(inner: &LioInner) {
    let tracked = inner.dying.len() + inner.burying + inner.leaked;
    assert_eq!(
      inner.store.retired(),
      tracked,
      "driver: {} slots are retired, but {tracked} registrations are waiting \
       to be dropped, so a slot is never released",
      inner.store.retired()
    );
  }

  /// Whether a new operation would have to wait for a free slot.
  ///
  /// [`Lio::new`] reserves capacity for `cap` operations in flight at once.
  /// Futures over capacity wait for a slot; [`Io::when_done`],
  /// [`Io::send`] and [`Io::send_with`] queue the operation instead, which
  /// allocates. Callers that want strict, allocation-free backpressure can
  /// check this before submitting.
  ///
  /// [`Io::when_done`]: crate::api::Io::when_done
  /// [`Io::send`]: crate::api::Io::send
  /// [`Io::send_with`]: crate::api::Io::send_with
  pub fn is_full(&self) -> bool {
    let inner = self.inner.borrow();
    inner.is_full()
  }

  /// Wakes `waker` once a slot frees up.
  pub(crate) fn wait_for_capacity(&self, waker: &Waker) {
    let mut inner = self.inner.borrow_mut();
    // Only freeing a slot wakes the waiters, so with one free already
    // nothing ever would.
    assert!(
      inner.is_full(),
      "driver: waiting for capacity while a slot is free"
    );
    if !inner.capacity_waiters.iter().any(|w| w.will_wake(waker)) {
      inner.capacity_waiters.push(waker.clone());
    }
  }

  /// Hands freed slots to queued submissions, then (if slots remain) returns
  /// the futures waiting for capacity, to be woken without the borrow.
  fn release_capacity(inner: &mut LioInner) -> Vec<Waker, AllocHandle> {
    if inner.overflow.is_empty() && inner.capacity_waiters.is_empty() {
      return Vec::new_in(inner.alloc.clone());
    }
    // Each pass takes a submission out of the queue, and starting one
    // queues nothing.
    let queued_count = inner.overflow.len();
    for _ in 0..queued_count {
      if inner.store.is_full() {
        break;
      }
      let Some(queued) = inner.overflow.pop_front() else {
        unreachable!("driver: a queued submission left the queue unstarted");
      };
      if queued.token.as_ref().is_some_and(|token| token.abandoned.get()) {
        inner.abandoned.push(queued);
        continue;
      }
      let Queued { mut init, token, .. } = queued;
      let at = init.run(inner, None);
      Self::left_the_queue(inner, token, at);
    }
    if !inner.store.is_full() {
      assert!(
        inner.overflow.is_empty(),
        "driver: a submission waits in the queue while a slot is free"
      );
    }
    if inner.store.is_full() {
      Vec::new_in(inner.alloc.clone())
    } else {
      let empty = Vec::new_in(inner.alloc.clone());
      std::mem::replace(&mut inner.capacity_waiters, empty)
    }
  }

  /// Non-blocking poll for completed operations.
  ///
  /// Returns immediately, processing any completions that are ready, and
  /// how many that was. An operation the backend finished as it was
  /// submitted was delivered then, and is not counted here.
  #[inline]
  pub fn try_run(&self) -> io::Result<usize> {
    self.run_inner(Some(Duration::ZERO))
  }

  /// Block until at least one operation completes.
  ///
  /// Returns at once, with 0, when nothing is in flight and no timer is
  /// set: an operation the backend finished as it was submitted was
  /// delivered then, and there is nothing to wait for.
  #[inline]
  pub fn run(&self) -> io::Result<usize> {
    self.run_inner(None)
  }

  /// Run the event loop with a timeout.
  ///
  /// Waits for at least one operation to complete or until the timeout expires,
  /// whichever comes first. Returns how many completions were processed: 0
  /// when the timeout expired with none.
  #[inline]
  pub fn run_timeout(&self, timeout: Duration) -> io::Result<usize> {
    self.run_inner(Some(timeout))
  }

  fn run_inner(&self, timeout: Option<Duration>) -> io::Result<usize> {
    let mut inner = self.inner.borrow_mut();
    self.flush_deferred_buf_returns(&mut inner);
    // Nothing in flight, nothing queued, no timer: a turn would bring
    // nothing. Only a run that was asked to wait a while still does.
    if timeout.is_none_or(|timeout| timeout.is_zero()) && Self::is_idle(&inner)
    {
      return Ok(0);
    }
    let ran = self.run_with(inner, timeout);
    // After an error, what this run removed is still dropped. After a run
    // that left nothing behind, there is nothing to do.
    if ran.as_ref().map_or(true, |ran| ran.2) {
      self.bury_and_wake();
      self.poll_woken();
    }
    let (processed, waiters, _) = ran?;
    for waker in waiters {
      waker.wake();
    }
    Ok(processed)
  }

  /// Whether the driver has nothing in flight and nothing left to do.
  #[inline]
  fn is_idle(inner: &LioInner) -> bool {
    inner.io.is_idle()
      && inner.time.is_empty()
      && inner.ready_io.is_empty()
      && inner.ready_timers.is_empty()
      && !Self::slot_is_wanted(inner)
  }

  /// Drops the registrations removed while the driver was borrowed, then
  /// hands the slots that frees to queued submissions and wakes the futures
  /// waiting for capacity.
  ///
  /// Dropping a registration runs user code (its op model, callback and
  /// buffers), which may use this `Lio`, so it happens with the driver not
  /// borrowed. Each slot is released only after its registration is gone: the
  /// registration points into the slot's arenas, which reuse would reset.
  ///
  /// Each registration waiting in `dying` is dropped, and its slot released,
  /// before anything else is woken.
  fn bury_and_wake(&self) {
    // Bounded by the registrations to drop: each pass that goes round drops
    // one. Dropping one may retire others (its tickets cancel), which follow.
    loop {
      let mut inner = self.inner.borrow_mut();
      if !inner.abandoned.is_empty() {
        // Queued submissions nobody waits for any more hold user values:
        // dropped here, with the driver not borrowed.
        let empty = Vec::new_in(inner.alloc.clone());
        let abandoned = std::mem::replace(&mut inner.abandoned, empty);
        drop(inner);
        drop(abandoned);
        inner = self.inner.borrow_mut();
      }
      let Some(Detached { registration, slot }) = inner.dying.pop() else {
        // Slots given back since the last time may be wanted.
        let waiters = Self::release_capacity(&mut inner);
        drop(inner);
        for waker in waiters {
          waker.wake();
        }
        return;
      };
      inner.burying += 1;
      drop(inner);
      {
        // Released even if the drop panics.
        let _release = ReleaseSlot { lio: self, slot };
        drop(registration);
      }

      // Scheduling queued submissions may remove ops without a first action,
      // so go around again until nothing is left to bury.
      let waiters = {
        let mut inner = self.inner.borrow_mut();
        Self::release_capacity(&mut inner)
      };
      for waker in waiters {
        waker.wake();
      }
    }
  }

  /// One driver turn.
  ///
  /// Submitting and waiting run under the borrow. Routing completions holds
  /// it only for bookkeeping: each handler runs with it released, because
  /// handlers run user code (callbacks, and wakers that may poll inline)
  /// which may schedule, drop or drive operations on this `Lio`.
  fn run_with<'a>(
    &'a self,
    mut inner: RefMut<'a, LioInner>,
    timeout: Option<Duration>,
  ) -> io::Result<(usize, Vec<Waker, AllocHandle>, bool)> {
    Self::wait_for_ready(&mut inner, timeout)?;
    let processed;
    (inner, processed) = self.route_ready(inner);
    let waiters = Self::release_capacity(&mut inner);
    // Whether this run left something to drop or a model to poll, which
    // happens with the driver not borrowed.
    let unfinished = !inner.dying.is_empty()
      || !inner.abandoned.is_empty()
      || !inner.woken.is_empty();
    Ok((processed, waiters, unfinished))
  }

  /// Waits on the backend for a run, up to `timeout`, and queues what it
  /// reports and the timers that fire. With work queued already, it only
  /// looks, without waiting.
  ///
  /// A wait that a timer cut short and that brought nothing is waited
  /// again, for what is left of the caller's timeout: the timer was not due
  /// yet (the clock only knew no timer was due before then).
  fn wait_for_ready(
    inner: &mut LioInner,
    timeout: Option<Duration>,
  ) -> io::Result<()> {
    let started = timeout.filter(|t| !t.is_zero()).map(|_| Instant::now());
    let mut left = timeout;
    // Work already queued is ready now; don't block on the backend first.
    // A wait does not take it out of the queue, so it holds for every pass.
    let queued = !inner.ready_io.is_empty()
      || !inner.ready_timers.is_empty()
      || !inner.woken.is_empty();
    // Bounded by the caller's timeout and the next timer's deadline: a pass
    // goes round only when it brought nothing before that deadline.
    loop {
      if !queued {
        // Only a pass that brought nothing goes round.
        assert!(inner.ready_io.is_empty(), "driver: waited with work queued");
        assert!(
          inner.ready_timers.is_empty(),
          "driver: waited with a fired timer queued"
        );
      }
      let effective_timeout = if queued {
        Some(Duration::ZERO)
      } else {
        inner.time.wait_timeout(left)
      };
      let before = inner.ready_timers.len();
      Self::collect_ready(inner, effective_timeout)?;
      if queued {
        break; // It did not wait.
      }
      let brought =
        !inner.ready_io.is_empty() || inner.ready_timers.len() > before;
      if brought || effective_timeout == left {
        break;
      }
      left = match timeout {
        None => None,
        Some(timeout) => {
          // A zero timeout never waits, so never comes here.
          let Some(started) = started else { break };
          let left = timeout.saturating_sub(started.elapsed());
          if left.is_zero() {
            break;
          }
          Some(left)
        }
      };
    }
    Ok(())
  }

  /// One wait of [`wait_for_ready`](Self::wait_for_ready): waits on the
  /// backend for up to `timeout`, then queues what it reported and the
  /// timers that fired.
  #[inline]
  fn collect_ready(
    inner: &mut LioInner,
    timeout: Option<Duration>,
  ) -> io::Result<()> {
    inner.completed.clear();
    let (io, completed) = (&mut inner.io, &mut inner.completed);
    let waited = io.wait_into(timeout, completed);
    // Queue what the backend reported even if it then failed, so those
    // operations are not lost.
    inner.ready_io.extend_from_vec(&mut inner.completed);
    waited?;

    let ready_timers = &mut inner.ready_timers;
    // `for_each` takes the expiry iterator's `fold`, which skips the
    // per-timer staleness check when no fired timer went stale; `extend`
    // would step it with `next`.
    inner.time.poll_expired().for_each(|id| ready_timers.push_back(id));
    Ok(())
  }

  /// Routes the completions and fired timers queued when it starts, not
  /// what nested runs queue meanwhile, so handlers that keep producing work
  /// cannot keep a run going forever. Returns the borrow, taken again, and
  /// how many registrations it reached.
  fn route_ready<'a>(
    &'a self,
    mut inner: RefMut<'a, LioInner>,
  ) -> (RefMut<'a, LioInner>, usize) {
    let resource_close = inner.resource_close;
    let budget = inner.ready_io.len() + inner.ready_timers.len();
    let mut batch = Batch { lio: self, current: None };
    let mut processed = 0;
    for _ in 0..budget {
      let (id, completion, timer, more, cancelled) = if let Some(c) =
        inner.ready_io.pop_front()
      {
        let flags = if c.has_more() {
          CompletionFlags::MORE
        } else {
          CompletionFlags::empty()
        };
        let completion = Completion::with_flags(c.result(), flags)
          .with_buf_id(c.buf_id())
          .with_resource_close(resource_close);
        (c.registration_id(), completion, false, c.has_more(), c.is_cancelled())
      } else if let Some(id) = inner.ready_timers.pop_front() {
        (id, TimeManager::fired_completion(), true, false, false)
      } else {
        // A nested run routed the rest.
        break;
      };
      let routed;
      (inner, routed) =
        self.route(inner, &mut batch, id, completion, timer, more, cancelled);
      if routed {
        processed += 1;
      }
    }
    assert!(processed <= budget, "driver: a run routed more than was queued");
    (inner, processed)
  }

  /// Routes one completion to its registration, releasing `inner` only while
  /// the registration's handler runs. Returns the reacquired borrow and
  /// whether the registration still existed.
  #[inline(always)]
  #[allow(clippy::too_many_arguments)]
  fn route<'a>(
    &'a self,
    mut inner: RefMut<'a, LioInner>,
    batch: &mut Batch<'_>,
    id: u64,
    completion: Completion,
    timer: bool,
    more: bool,
    cancelled: bool,
  ) -> (RefMut<'a, LioInner>, bool) {
    if timer {
      inner.time.remove(id);
    }
    let begun = inner.store.get_mut(id).and_then(|reg| reg.begin_completion());
    let Some(raw) = begun else {
      // An earlier handler may have cancelled a sleep whose timer already
      // fired. An I/O operation, though, stays in its slot until its
      // completion arrives: one without it was completed twice, or never
      // pushed.
      assert!(
        timer,
        "driver: backend completed operation {id}, which is not in flight"
      );
      return (inner, false);
    };

    drop(inner);
    batch.current = Some(id);
    // SAFETY: the registration was alive above and its operation was just
    // marked busy, which keeps the slot from being given back. An
    // abandoned operation's result is still read, so what it produced (an
    // accepted socket, say) is released.
    unsafe { raw.complete(completion) };
    batch.current = None;
    let mut inner = self.inner.borrow_mut();

    let inner_ref = &mut *inner;
    let Some(reg) = inner_ref.store.get_mut(id) else {
      panic!("driver: slot {id} was given back while its result was read");
    };
    let next = if more {
      reg.end_multi_completion()
    } else {
      reg.end_completion(cancelled)
    };
    match next {
      // The model that was waiting for it takes it now. A model that is
      // busy further up the stack is polled again when it is not.
      Some(waiter) => {
        // Usually its own slot's model, which is in hand already.
        let begun = if waiter == id {
          Self::begin_in(reg)
        } else {
          Self::begin(inner_ref, waiter)
        };
        if let Some(begun) = begun {
          // A slot this empties is given back when the run is over.
          (inner, _) = self.poll_begun(inner, waiter, begun);
        }
      }
      None if reg.is_spent() => {
        // Dropped by `bury_and_wake` once the driver is not borrowed.
        Self::retire(inner_ref, id);
      }
      // An abandoned operation of a model that is still running (or an
      // abandoned multishot op whose lease is still held until its terminal
      // completion).
      None => Self::start_waiting_at_home(inner_ref, id),
    }
    (inner, true)
  }
}

/// Tracks the registration whose handler is running during a run.
///
/// If the handler panics, dropping the batch removes that registration: its
/// state is unknown. It is dropped on the next run rather than during the
/// unwind, where a second panic would abort. The entries the run did not
/// reach stay queued in `LioInner`, so their operations still complete on the
/// next run.
struct Batch<'a> {
  lio: &'a Lio,
  /// The registration whose handler is running.
  current: Option<u64>,
}

impl Drop for Batch<'_> {
  #[inline]
  fn drop(&mut self) {
    if let Some(id) = self.current.take() {
      self.unwound(id);
    }
  }
}

impl Batch<'_> {
  /// The handler of operation `id` panicked.
  #[cold]
  #[inline(never)]
  fn unwound(&mut self, id: u64) {
    if let Ok(mut inner) = self.lio.inner.try_borrow_mut()
      && let Some(reg) = inner.store.get_mut(id)
    {
      reg.completion_panicked();
      if reg.is_spent()
        && let Some(detached) = inner.store.detach(id)
      {
        inner.dying.push(detached);
      }
    }
  }
}

/// Marks a model as broken if polling it unwinds: it is dropped by the next
/// run, not during the unwind, where a second panic would abort.
struct PollGuard<'a> {
  lio: &'a Lio,
  id: u64,
  armed: bool,
}

impl Drop for PollGuard<'_> {
  #[inline]
  fn drop(&mut self) {
    if self.armed {
      self.unwound();
    }
  }
}

impl PollGuard<'_> {
  /// The model panicked while it was polled.
  #[cold]
  #[inline(never)]
  fn unwound(&mut self) {
    if let Ok(mut inner) = self.lio.inner.try_borrow_mut() {
      let inner = &mut *inner;
      if let Some(reg) = inner.store.get_mut(self.id) {
        reg.poll_panicked();
        Lio::wake(inner, self.id);
      }
    }
  }
}

/// Frees an operation's memory if building its action unwinds, before the
/// backend has seen it.
struct AbortOp<'a> {
  reg: &'a mut Registration,
  armed: bool,
}

impl Drop for AbortOp<'_> {
  #[inline]
  fn drop(&mut self) {
    if self.armed {
      self.reg.abort_op();
    }
  }
}

/// Releases a buried registration's slot, also if dropping it panicked.
struct ReleaseSlot<'a> {
  lio: &'a Lio,
  slot: u32,
}

impl Drop for ReleaseSlot<'_> {
  fn drop(&mut self) {
    let panicking = std::thread::panicking();
    let Ok(mut inner) = self.lio.inner.try_borrow_mut() else {
      // The slot leaks. Only a panic, already reporting a bug, can leave
      // the driver borrowed here; panicking again would abort.
      assert!(
        panicking,
        "driver: slot {} is never released: the driver is borrowed",
        self.slot
      );
      return;
    };
    // Counted before the guard was made, so this holds while unwinding too.
    assert!(inner.burying > 0, "driver: released a slot nobody buried");
    inner.store.release(self.slot);
    inner.burying -= 1;
    if !panicking {
      Lio::assert_retired_slots_tracked(&inner);
    }
  }
}

#[cfg(test)]
#[path = "lio_model_tests.rs"]
mod model_tests;

#[cfg(test)]
#[path = "lio_lifecycle_tests.rs"]
mod lifecycle_tests;

/// A [`ScriptedBackend`](crate::backend::testing::ScriptedBackend) as a test
/// scripts it: the kernel under a driver.
#[cfg(test)]
pub(crate) type Kernel = crate::backend::testing::ScriptedBackend;

/// A driver over a scripted backend, and its kernel.
#[cfg(test)]
pub(crate) fn scripted_lio(cap: usize) -> (Kernel, Lio) {
  let backend = Kernel::new();
  let lio = match Lio::new_with_backend(backend.clone(), cap) {
    Ok(lio) => lio,
    Err(err) => panic!("a scripted backend initializes: {err}"),
  };
  (backend, lio)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::backend::testing::ScriptedBackend;
  use crate::backend::{Done, OpKey, Queued, Started};
  use std::rc::Rc;

  fn lio(cap: usize) -> (Kernel, Lio) {
    scripted_lio(cap)
  }

  #[test]
  #[should_panic(expected = "with its timer still scheduled")]
  fn removing_a_registration_with_a_live_timer_panics() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let id = backend.pushed()[0];
    let mut inner = lio.inner.borrow_mut();
    inner.time.schedule(id, Duration::from_secs(60));
    Lio::retire(&mut inner, id);
  }

  #[test]
  #[should_panic(expected = "so a slot is never released")]
  fn a_slot_detached_without_release_panics() {
    let (backend, lio) = lio(2);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let (lost, other) = (backend.pushed()[0], backend.pushed()[1]);
    // `lost` is detached and dropped with no slot release. Dropped with the
    // driver not borrowed: it holds a model.
    let detached = lio.inner.borrow_mut().store.detach(lost).unwrap();
    drop(detached.registration);
    let detached = lio.inner.borrow_mut().store.detach(other).unwrap();
    let mut inner = lio.inner.borrow_mut();
    inner.dying.push(detached);
    Lio::assert_retired_slots_tracked(&inner);
  }

  #[test]
  #[should_panic(expected = "so a slot is never released")]
  fn releasing_a_slot_checks_every_retired_slot_is_tracked() {
    let (backend, lio) = lio(2);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let (lost, other) = (backend.pushed()[0], backend.pushed()[1]);
    let detached = lio.inner.borrow_mut().store.detach(lost).unwrap();
    drop(detached.registration);
    // Queued for release without the check `retire` makes.
    let detached = lio.inner.borrow_mut().store.detach(other).unwrap();
    lio.inner.borrow_mut().dying.push(detached);
    lio.bury_and_wake();
  }

  #[test]
  fn retiring_while_a_registration_is_dropped_keeps_slots_accounted() {
    use std::future::{Future, IntoFuture};
    use std::task::Context;

    let (backend, lio) = lio(2);
    let mut sleep = Box::pin(
      crate::api::sleep(Duration::from_secs(60)).with_lio(&lio).into_future(),
    );
    let mut cx = Context::from_waker(Waker::noop());
    assert!(sleep.as_mut().poll(&mut cx).is_pending());
    // Dropping the callback drops the sleep, whose cancellation retires its
    // registration while the callback's slot is still being released.
    crate::api::nop().with_lio(&lio).when_done(move |_| {
      let _ = &sleep;
    });
    backend.complete_all(0);
    lio.try_run().unwrap();
    assert!(!lio.is_full(), "both slots are free again");
  }

  #[test]
  #[cfg_attr(miri, ignore = "leaks the registration on purpose")]
  fn a_held_lease_keeps_the_store_after_the_driver_drops() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let id = backend.pushed()[0];
    {
      let mut inner = lio.inner.borrow_mut();
      Lio::retire(&mut inner, id);
      assert_eq!(inner.leaked, 1, "a held lease was not counted");
    }
    STORE_DROPPED.with(|dropped| dropped.set(false));
    drop(lio);
    assert!(
      !STORE_DROPPED.with(|dropped| dropped.get()),
      "the store was freed while a registration was leaked"
    );
  }

  #[test]
  #[cfg_attr(miri, ignore = "leaks the registration on purpose")]
  fn an_operation_never_reported_keeps_the_store_after_the_driver_drops() {
    // `Hoarding` ignores the cancel, and never reports what it began.
    let lio = Lio::new_with_backend(Hoarding::default(), 1).unwrap();
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    // The backend has to have it: one that is still queued is the table's
    // to give up.
    assert_eq!(lio.inner.borrow().leaked, 0);
    STORE_DROPPED.with(|dropped| dropped.set(false));
    drop(lio);
    assert!(
      !STORE_DROPPED.with(|dropped| dropped.get()),
      "the store was freed under an operation the backend never gave up"
    );
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_completion_never_routed_does_not_keep_the_store() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 2).unwrap();
    crate::api::nop().with_lio(&lio).when_done(|_| panic!("handler failure"));
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let run =
      std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lio.try_run()));
    assert!(run.is_err(), "the first handler panics");
    assert_eq!(lio.inner.borrow().ready_io.len(), 1, "one is left queued");
    STORE_DROPPED.with(|dropped| dropped.set(false));
    drop(lio);
    assert!(STORE_DROPPED.with(|dropped| dropped.get()));
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn queued_completions_are_preserved_when_more_arrive() {
    let (backend, lio) = lio(3);
    let seen = Rc::new(RefCell::new(Vec::new()));
    let seen_b = Rc::clone(&seen);
    let seen_c = Rc::clone(&seen);
    crate::api::nop().with_lio(&lio).when_done(|_| panic!("handler failure"));
    crate::api::nop().with_lio(&lio).when_done(move |_| {
      seen_b.borrow_mut().push(2);
    });
    crate::api::nop().with_lio(&lio).when_done(move |_| {
      seen_c.borrow_mut().push(3);
    });
    let ids = backend.pushed();
    backend.complete(ids[0], 0);
    backend.complete(ids[1], 0);
    let run =
      std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lio.try_run()));
    assert!(run.is_err(), "first handler panics");
    assert_eq!(lio.inner.borrow().ready_io.len(), 1, "second stays queued");

    // Third completes while second is still in `ready_io`: both must route
    // in order on the next run.
    backend.complete(ids[2], 0);
    assert_eq!(lio.try_run().unwrap(), 2);
    assert_eq!(*seen.borrow(), vec![2, 3]);
  }

  #[test]
  fn completing_one_op_drops_only_its_lease() {
    let (backend, lio) = lio(2);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let first = backend.in_flight()[0];
    let second = backend.in_flight()[1];
    backend.complete(first, 0);
    lio.try_run().unwrap();
    assert_eq!(lio.inner.borrow().leaked, 0);
    assert_eq!(backend.in_flight(), vec![second]);
  }

  #[test]
  fn dropping_the_driver_stops_what_nobody_cancelled() {
    let (backend, lio) = lio(2);
    // Their consumers are alive, so nothing has asked to cancel them.
    let _first = crate::api::nop().with_lio(&lio).send();
    let _second = crate::api::nop().with_lio(&lio).send();
    let ids = backend.pushed();
    assert_eq!(ids.len(), 2);
    assert!(backend.cancelled().is_empty());
    STORE_DROPPED.with(|dropped| dropped.set(false));
    drop(lio);
    assert_eq!(backend.cancelled(), ids, "each is asked once");
    assert!(backend.in_flight().is_empty());
    assert!(STORE_DROPPED.with(|dropped| dropped.get()));
  }

  #[test]
  #[cfg_attr(miri, ignore = "leaks the store on purpose")]
  fn dropping_the_driver_keeps_asking_until_its_grace_is_over() {
    let (backend, lio) = lio(1);
    let _held = crate::api::nop().with_lio(&lio).send();
    backend.set_stuck(true);
    STORE_DROPPED.with(|dropped| dropped.set(false));
    let started = Instant::now();
    drop(lio);
    assert!(started.elapsed() >= SHUTDOWN_GRACE);
    assert!(backend.cancelled().len() > 1, "asked again while it waited");
    assert_eq!(backend.in_flight().len(), 1);
    assert!(
      !STORE_DROPPED.with(|dropped| dropped.get()),
      "the store was freed under an operation the backend never reported"
    );
  }

  #[test]
  fn dropping_a_driver_with_nothing_in_flight_frees_the_store() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let id = backend.pushed()[0];
    backend.complete(id, 0);
    lio.try_run().unwrap();
    STORE_DROPPED.with(|dropped| dropped.set(false));
    drop(lio);
    assert!(STORE_DROPPED.with(|dropped| dropped.get()));
  }

  #[test]
  #[should_panic(expected = "which is not in flight")]
  fn a_second_completion_for_an_operation_panics() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    lio.try_run().unwrap();
    let id = backend.pushed()[0];
    backend.complete(id, 0);
    lio.try_run().unwrap();
    // The table reports an operation once: the second report is made up.
    lio.inner.borrow_mut().io.forge(id, 0);
    lio.try_run().unwrap();
  }

  #[test]
  fn a_timer_firing_after_its_sleep_was_cancelled_is_ignored() {
    use std::cell::RefCell;
    use std::future::{Future, IntoFuture};
    use std::rc::Rc;
    use std::task::Context;

    let (_, lio) = lio(3);
    crate::time::pause(&lio);
    let later = Rc::new(RefCell::new(Some(Box::pin(
      crate::api::sleep(Duration::from_millis(2)).with_lio(&lio).into_future(),
    ))));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
      later.borrow_mut().as_mut().unwrap().as_mut().poll(&mut cx).is_pending()
    );
    // Fires first, in the same run, and drops the later sleep.
    let first = later.clone();
    crate::api::sleep(Duration::from_millis(1))
      .with_lio(&lio)
      .when_done(move |_| drop(first.borrow_mut().take()));
    // Fires in that run too, after both.
    let fired = Rc::new(Cell::new(false));
    let set = fired.clone();
    crate::api::sleep(Duration::from_millis(3))
      .with_lio(&lio)
      .when_done(move |_| set.set(true));
    lio.advance_time_by_ticks(5);
    lio.try_run().unwrap();
    assert!(later.borrow().is_none());
    assert!(fired.get(), "only the dropped sleep's firing is forgotten");
    assert!(!lio.is_full());
  }

  /// A removed timer can leave its deadline as the earliest of the wheel
  /// slot it shared. Waking then brings nothing, and `run` waits on.
  #[test]
  #[cfg(feature = "backend_impls")]
  #[cfg_attr(miri, ignore = "needs a real backend")]
  fn a_run_waits_on_past_a_removed_timer_s_deadline() {
    let lio = Lio::new(4).unwrap();
    // Both on level 1 of the wheel, in its slot for ticks 256 to 511.
    let removed = crate::api::sleep(Duration::from_millis(300))
      .with_lio(&lio)
      .when_done(|_| panic!("a removed timer fired"));
    let fired = Rc::new(Cell::new(false));
    let set = fired.clone();
    let _kept = crate::api::sleep(Duration::from_millis(450))
      .with_lio(&lio)
      .when_done(move |_| set.set(true));
    removed.cancel();
    let started = Instant::now();
    // Bounded, so that a timer that never fires fails the test instead of
    // hanging it: each run may wait well past the kept timer's deadline.
    let deadline = started + Duration::from_secs(5);
    while !fired.get() {
      assert!(Instant::now() < deadline, "the kept timer never fired");
      let ran = lio.run_timeout(Duration::from_secs(2)).unwrap();
      assert_ne!(ran, 0, "a run came back with nothing");
    }
    assert!(started.elapsed() >= Duration::from_millis(440));
  }

  #[test]
  fn an_awaited_result_keeps_its_slot_until_the_future_takes_it() {
    use std::future::{Future, IntoFuture};
    use std::task::{Context, Poll};

    let (backend, lio) = lio(1);
    let mut nop = Box::pin(crate::api::nop().with_lio(&lio).into_future());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(nop.as_mut().poll(&mut cx).is_pending());
    backend.complete_all(0);
    assert_eq!(lio.try_run().unwrap(), 1);
    assert!(lio.is_full(), "the result waits in the slot");
    assert!(matches!(nop.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    assert!(!lio.is_full(), "taking the result gives the slot back");
  }

  #[test]
  fn dropping_a_future_gives_back_the_slot_of_a_result_it_never_took() {
    use std::future::{Future, IntoFuture};
    use std::task::Context;

    let (backend, lio) = lio(1);
    let mut nop = Box::pin(crate::api::nop().with_lio(&lio).into_future());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(nop.as_mut().poll(&mut cx).is_pending());
    backend.complete_all(0);
    assert_eq!(lio.try_run().unwrap(), 1);
    assert!(lio.is_full());
    drop(nop);
    assert!(!lio.is_full());
  }

  #[test]
  fn a_future_outlives_a_driver_that_held_its_result() {
    use std::future::{Future, IntoFuture};
    use std::task::Context;

    let (backend, lio) = lio(1);
    let mut nop = Box::pin(crate::api::nop().with_lio(&lio).into_future());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(nop.as_mut().poll(&mut cx).is_pending());
    backend.complete_all(0);
    assert_eq!(lio.try_run().unwrap(), 1);
    // The result goes with the driver.
    drop(lio);
    assert!(nop.as_mut().poll(&mut cx).is_pending());
  }

  #[test]
  fn a_waker_may_poll_its_future_as_it_is_woken() {
    use std::cell::RefCell;
    use std::future::{Future, IntoFuture};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake};

    type Nop = Pin<Box<dyn Future<Output = io::Result<()>>>>;
    thread_local! {
      static WAITING: RefCell<Option<Nop>> = const { RefCell::new(None) };
      static GOT: Cell<bool> = const { Cell::new(false) };
    }
    /// Polls the future the moment it is woken.
    struct Eager;
    impl Wake for Eager {
      fn wake(self: Arc<Self>) {
        let Some(mut nop) = WAITING.with(|waiting| waiting.borrow_mut().take())
        else {
          return;
        };
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(nop.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        GOT.with(|got| got.set(true));
      }
    }

    let (backend, lio) = lio(1);
    let mut nop: Nop = Box::pin(crate::api::nop().with_lio(&lio).into_future());
    let waker = Waker::from(Arc::new(Eager));
    let mut cx = Context::from_waker(&waker);
    assert!(nop.as_mut().poll(&mut cx).is_pending());
    WAITING.with(|waiting| *waiting.borrow_mut() = Some(nop));
    backend.complete_all(0);
    assert_eq!(lio.try_run().unwrap(), 1);
    assert!(GOT.with(Cell::get), "the waker polled the future");
    assert!(!lio.is_full(), "the slot went back once its model was done");
  }

  /// Finishes every nop as it is started.
  struct AtOnce;

  impl IoBackend for AtOnce {
    fn init(&mut self, _: usize) -> io::Result<()> {
      Ok(())
    }
    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      crate::api::resource::ResourceClose::noop()
    }
    fn start(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: &mut Arena,
      done: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key, _) = op.begin();
      // SAFETY: a nop has no addresses, and 0 is what a nop does.
      unsafe { done.complete(key, 0) };
      started
    }
    fn cancel(
      &mut self,
      _: crate::backend::OpKey,
      _: &mut crate::backend::Done<'_>,
    ) {
    }
    fn wait(
      &mut self,
      _: Option<Duration>,
      _: &mut crate::backend::Done<'_>,
    ) -> io::Result<()> {
      Ok(())
    }
  }

  #[test]
  fn a_callback_runs_at_the_submit_the_backend_finished() {
    let lio = Lio::new_with_backend(AtOnce, 1).unwrap();
    let done = Rc::new(Cell::new(false));
    let set = done.clone();
    crate::api::nop().with_lio(&lio).when_done(move |result| {
      result.unwrap();
      set.set(true);
    });
    assert!(done.get(), "no run was needed");
    assert!(!lio.is_full(), "and the slot is free again");
    assert_eq!(lio.try_run().unwrap(), 0, "nothing is left to route");
  }

  #[test]
  fn a_future_is_ready_on_the_poll_the_backend_finished_it_in() {
    use std::future::{Future, IntoFuture};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake};

    struct Flag(AtomicBool);
    impl Wake for Flag {
      fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
      }
    }

    let lio = Lio::new_with_backend(AtOnce, 1).unwrap();
    let woken = Arc::new(Flag(AtomicBool::new(false)));
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);
    let mut nop = Box::pin(crate::api::nop().with_lio(&lio).into_future());
    assert!(matches!(nop.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    assert!(!woken.0.load(Ordering::Relaxed), "it was being polled already");
    assert!(!lio.is_full());
  }

  /// Runs one nop after another: for ever, as far as a test goes.
  struct Spinner {
    nop: Nop,
    turns: Rc<Cell<u32>>,
  }

  /// Where a [`Spinner`] gives up, so that a driver that never makes it
  /// wait fails a test instead of hanging it.
  const SPINS: u32 = 10_000;

  impl OpModel for Spinner {
    type Item = ();

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<()> {
      while self.turns.get() < SPINS {
        let _ = ready!(self.nop.poll(cx));
        self.turns.set(self.turns.get() + 1);
        self.nop = Nop::new();
      }
      Step::Done(())
    }
  }

  /// Performs a nop it is offered, and holds one it is given to start
  /// until it is cancelled.
  #[derive(Default)]
  struct OnlyOffered {
    held: Vec<OpKey>,
  }

  impl IoBackend for OnlyOffered {
    fn init(&mut self, _: usize) -> io::Result<()> {
      Ok(())
    }
    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      crate::api::resource::ResourceClose::noop()
    }
    fn attempt(
      &mut self,
      op: crate::backend::Offered<'_>,
    ) -> crate::backend::Attempted {
      // SAFETY: a nop has no addresses, and 0 is what a nop does.
      unsafe { op.finish(0) }
    }
    fn start(
      &mut self,
      op: Queued<'_>,
      _: &mut Arena,
      _: &mut Done<'_>,
    ) -> Started {
      let (started, key, _) = op.begin();
      self.held.push(key);
      started
    }
    fn cancel(&mut self, key: OpKey, done: &mut Done<'_>) {
      // SAFETY: a nop has no addresses, and the result is negative.
      unsafe { done.cancelled(key, -1) };
    }
    fn wait(
      &mut self,
      _: Option<Duration>,
      _: &mut Done<'_>,
    ) -> io::Result<()> {
      Ok(())
    }
  }

  #[test]
  fn every_poll_that_is_not_nested_gets_its_own_share_of_results() {
    let lio = Lio::new_with_backend(OnlyOffered::default(), 4).unwrap();
    let done = Rc::new(Cell::new(0));
    for _ in 0..3 * STARTED_PER_POLL {
      let count = done.clone();
      crate::api::nop()
        .with_lio(&lio)
        .when_done(move |_| count.set(count.get() + 1));
    }
    // The backend performed each as it was offered: none had to be started.
    assert_eq!(done.get(), 3 * STARTED_PER_POLL);
    assert!(!lio.is_full());
  }

  #[test]
  fn what_the_backend_performs_as_offered_counts_against_the_share() {
    let lio = Lio::new_with_backend(OnlyOffered::default(), 1).unwrap();
    let turns = Rc::new(Cell::new(0));
    let model = Spinner { nop: Nop::new(), turns: turns.clone() };
    let task = crate::api::run(model).with_lio(&lio).when_done(|()| {});
    // After a poll's worth, the next is started, which this backend holds.
    assert_eq!(turns.get(), STARTED_PER_POLL);
    assert!(lio.is_full(), "the model waits in a slot");
    task.cancel();
    lio.try_run().unwrap();
    assert!(!lio.is_full());
  }

  /// Says that it was polled, then runs a nop.
  struct Seen {
    polled: Rc<Cell<bool>>,
    nop: Nop,
  }

  impl OpModel for Seen {
    type Item = ();

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<()> {
      self.polled.set(true);
      let _ = ready!(self.nop.poll(cx));
      Step::Done(())
    }
  }

  #[test]
  fn a_model_is_not_polled_while_every_slot_is_taken() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    assert!(lio.is_full());
    let polled = Rc::new(Cell::new(false));
    let model = Seen { polled: polled.clone(), nop: Nop::new() };
    crate::api::run(model).with_lio(&lio).when_done(|()| {});
    assert!(!polled.get(), "it waits for a slot first");
    backend.complete_all(0);
    lio.try_run().unwrap();
    assert!(polled.get());
    backend.complete_all(0);
    lio.try_run().unwrap();
    assert!(!lio.is_full());
  }

  /// Yields the numbers down from `left`, with a nop before each.
  struct Countdown {
    left: u32,
    nop: Nop,
  }

  impl crate::model::OpStream for Countdown {
    type Item = u32;

    fn poll_next(&mut self, cx: &mut Cx<'_>) -> crate::model::Next<u32> {
      if self.left == 0 {
        return crate::model::Next::End;
      }
      let _ = ready!(self.nop.poll(cx));
      self.nop = Nop::new();
      self.left -= 1;
      crate::model::Next::Item(self.left)
    }
  }

  #[test]
  fn a_stream_goes_on_after_an_item_it_yields_at_its_first_poll() {
    let lio = Lio::new_with_backend(AtOnce, 1).unwrap();
    let items = Rc::new(RefCell::new(Vec::new()));
    let sink = items.clone();
    let stream = Countdown { left: 3, nop: Nop::new() };
    crate::model::spawn_stream(&lio, stream, move |item| {
      sink.borrow_mut().push(item)
    });
    assert_eq!(*items.borrow(), [2, 1, 0]);
    assert!(!lio.is_full());
  }

  #[test]
  fn a_model_whose_operations_never_wait_still_returns_to_its_caller() {
    let lio = Lio::new_with_backend(AtOnce, 1).unwrap();
    let turns = Rc::new(Cell::new(0));
    let spawned =
      lio.spawn(Spinner { nop: Nop::new(), turns: turns.clone() }, |()| true);
    assert_eq!(turns.get(), STARTED_PER_POLL, "one poll's worth");
    // The next result waits for a run, like one that had to.
    assert_eq!(lio.try_run().unwrap(), 1);
    assert_eq!(turns.get(), 2 * STARTED_PER_POLL + 1);
    lio.cancel(&spawned);
    lio.try_run().unwrap();
    assert!(!lio.is_full());
  }

  #[test]
  fn a_model_done_at_its_first_poll_never_takes_a_slot() {
    let lio = Lio::new_with_backend(AtOnce, 1).unwrap();
    let seen = Rc::new(Cell::new(false));
    let (set, inside) = (seen.clone(), lio.clone());
    crate::api::nop().with_lio(&lio).when_done(move |_| {
      assert!(!inside.is_full(), "the only slot is free while it runs");
      set.set(true);
    });
    assert!(seen.get());
  }

  /// Submits a nop whose callback submits the next, `left` times.
  fn chain(lio: &Lio, left: &Rc<Cell<u32>>, depth: &Rc<Cell<(u32, u32)>>) {
    if left.get() == 0 {
      return;
    }
    left.set(left.get() - 1);
    let (lio_in, left_in, depth_in) =
      (lio.clone(), left.clone(), depth.clone());
    crate::api::nop().with_lio(lio).when_done(move |_| {
      let (now, deepest) = depth_in.get();
      depth_in.set((now + 1, deepest.max(now + 1)));
      chain(&lio_in, &left_in, &depth_in);
      let (now, deepest) = depth_in.get();
      depth_in.set((now - 1, deepest));
    });
  }

  #[test]
  fn callbacks_that_submit_from_callbacks_do_not_nest_without_end() {
    let lio = Lio::new_with_backend(AtOnce, 4).unwrap();
    let left = Rc::new(Cell::new(10_000));
    let depth = Rc::new(Cell::new((0, 0)));
    chain(&lio, &left, &depth);
    // Each run delivers at least one. A driver that stops delivering
    // fails the count below, where a loop until done would hang.
    for _ in 0..10_000 {
      lio.try_run().unwrap();
    }
    assert_eq!(left.get(), 0, "every link of the chain ran");
    let (now, deepest) = depth.get();
    assert_eq!(now, 0);
    assert!(deepest <= STARTED_PER_POLL + 1, "nested {deepest} deep");
    assert!(!lio.is_full());
  }

  /// Fills the driver from inside its own first poll, then runs a nop.
  struct Greedy {
    lio: Lio,
    grabbed: bool,
    nop: Nop,
  }

  impl OpModel for Greedy {
    type Item = ();

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<()> {
      if !self.grabbed {
        self.grabbed = true;
        crate::api::nop().with_lio(&self.lio).when_done(|_| {});
      }
      let _ = ready!(self.nop.poll(cx));
      Step::Done(())
    }
  }

  #[test]
  fn an_operation_started_with_no_slot_to_be_had_waits_for_its_model_s() {
    let (backend, lio) = lio(1);
    let done = Rc::new(Cell::new(false));
    let set = done.clone();
    let model = Greedy { lio: lio.clone(), grabbed: false, nop: Nop::new() };
    crate::api::run(model).with_lio(&lio).when_done(move |()| set.set(true));
    // The one slot holds what the model submitted on the side: its own
    // operation has not reached the backend.
    let [aside] = backend.pushed()[..] else { panic!("one op") };
    backend.complete(aside, 0);
    lio.try_run().unwrap();
    lio.try_run().unwrap();
    let [_, own] = backend.pushed()[..] else { panic!("two ops") };
    assert!(!done.get());
    backend.complete(own, 0);
    lio.try_run().unwrap();
    assert!(done.get());
    assert!(!lio.is_full());
  }

  #[test]
  fn a_future_done_as_it_was_spawned_leaves_no_waker_behind() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    /// Counts its wakes. Its reference count says who still holds it.
    struct Counted(AtomicUsize);
    impl Wake for Counted {
      fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
      }
    }

    let lio = Lio::new_with_backend(AtOnce, 1).unwrap();
    let quiet = Arc::new(Counted(AtomicUsize::new(0)));
    let waker = Waker::from(quiet.clone());
    // In a slot from the start, where the backend finishes it at once.
    let spawned = lio.spawn_awaited(Nop::new(), &waker);
    // SAFETY: spawned just above, for a model whose item is this.
    let item = unsafe { lio.take_awaited::<io::Result<()>>(&spawned, &waker) };
    assert!(matches!(item, Some(Ok(()))));
    assert!(!lio.is_full());
    drop(waker);
    drop(lio);
    assert_eq!(Arc::strong_count(&quiet), 1, "the slot kept a waker");
    assert_eq!(quiet.0.load(Ordering::Relaxed), 0, "nothing was waiting");
  }

  #[test]
  fn an_operation_leaves_its_resource_counted_as_it_found_it() {
    use crate::api::resource::Resource;

    let file = Resource::stdin();
    let before = file.count();
    let read = || crate::api::read_at(&file, Vec::<u8>::with_capacity(8), 0);

    // Performed as it is offered: the backend only looks at it.
    let offered = Lio::new_with_backend(OnlyOffered::default(), 1).unwrap();
    read().with_lio(&offered).when_done(|_| {});
    assert_eq!(file.count(), before);

    // Started, and finished there.
    let started = Lio::new_with_backend(AtOnce, 1).unwrap();
    read().with_lio(&started).when_done(|_| {});
    assert_eq!(file.count(), before);

    // Started, and kept by the backend until it is finished: the
    // operation's memory holds one handle, and the backend another.
    let (backend, held) = lio(1);
    read().with_lio(&held).when_done(|_| {});
    assert_eq!(file.count(), before + 2);
    backend.complete_all(0);
    held.try_run().unwrap();
    assert_eq!(file.count(), before);
  }

  #[test]
  fn a_run_with_nothing_to_wait_for_does_not_block() {
    let (_, lio) = lio(1);
    assert_eq!(lio.run().unwrap(), 0);
  }

  #[test]
  fn a_run_with_nothing_to_wait_for_leaves_the_backend_alone() {
    let timeouts = Rc::new(RefCell::new(Vec::new()));
    let backend =
      Recording { inner: ScriptedBackend::new(), timeouts: timeouts.clone() };
    let lio = Lio::new_with_backend(backend, 1).unwrap();
    assert_eq!(lio.run().unwrap(), 0);
    assert_eq!(lio.try_run().unwrap(), 0);
    assert!(timeouts.borrow().is_empty(), "no wait was made");
  }

  #[test]
  #[should_panic(expected = "waiting for capacity while a slot is free")]
  fn waiting_for_capacity_with_a_free_slot_panics() {
    let (_, lio) = lio(1);
    lio.wait_for_capacity(Waker::noop());
  }

  /// Records being dropped.
  struct DropFlag(Rc<Cell<bool>>);

  impl Drop for DropFlag {
    fn drop(&mut self) {
      self.0.set(true);
    }
  }

  impl crate::model::Cx<'_> {
    /// An operation that panics when the driver asks what to submit.
    fn panicking(&mut self, memory: DropFlag) -> crate::model::Ticket<()> {
      self.submit(memory, |_| panic!("no action for you"), |_, _| ())
    }
  }

  leaf!([] struct Panicking(memory: DropFlag) -> () = cx.panicking);

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_panic_while_building_the_action_does_not_keep_its_slot() {
    // Capacity 1: if the panicking op kept its slot, nothing more would run.
    let (backend, lio) = lio(1);
    let dropped = Rc::new(Cell::new(false));
    let op = Panicking::new(DropFlag(dropped.clone()));

    let submit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      crate::api::Io::from_op(op).with_lio(&lio).when_done(|_| {});
    }));
    assert!(submit.is_err(), "the panic reaches the submitter");
    assert!(dropped.get(), "the op's memory was released");
    // The model is dropped by the next run, not during the unwind.
    lio.try_run().unwrap();
    assert!(!lio.is_full(), "and its slot with it");

    let done = Rc::new(Cell::new(false));
    let set = done.clone();
    crate::api::nop().with_lio(&lio).when_done(move |_| set.set(true));
    backend.complete_all(0);
    lio.try_run().unwrap();
    assert!(done.get());
  }

  #[test]
  fn a_model_started_on_a_full_driver_waits_for_a_slot() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let ran = Rc::new(Cell::new(false));
    let set = ran.clone();
    let queued = lio.spawn(crate::api::nop(), move |_| {
      set.set(true);
      true
    });
    assert!(matches!(queued, Spawned::Queued(_)));
    assert_eq!(backend.pushed().len(), 1, "only the first has a slot");

    backend.complete_all(0);
    lio.try_run().unwrap();
    assert_eq!(backend.pushed().len(), 2, "the second took the freed slot");
    backend.complete_all(0);
    lio.try_run().unwrap();
    assert!(ran.get());
    assert!(!lio.is_full());
  }

  #[test]
  fn a_model_cancelled_while_it_waits_for_a_slot_never_starts() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let queued = lio.spawn(crate::api::nop(), |_| true);
    lio.cancel(&queued);

    backend.complete_all(0);
    lio.try_run().unwrap();
    lio.try_run().unwrap();
    assert_eq!(backend.pushed().len(), 1, "the cancelled model never ran");
    assert!(!lio.is_full());
  }

  /// Records where each operation's first lowering allocation lands.
  #[derive(Clone, Default)]
  struct Lowering {
    inner: ScriptedBackend,
    first_allocs: std::rc::Rc<std::cell::RefCell<Vec<usize>>>,
  }

  impl IoBackend for Lowering {
    fn init(&mut self, cap: usize) -> io::Result<()> {
      self.inner.init(cap)
    }
    fn start(
      &mut self,
      op: Queued<'_>,
      bump: &mut Arena,
      done: &mut Done<'_>,
    ) -> Started {
      let at = bump.alloc(0u64) as *mut u64 as usize;
      self.first_allocs.borrow_mut().push(at);
      self.inner.start(op, bump, done)
    }
    fn wait(
      &mut self,
      timeout: Option<Duration>,
      done: &mut Done<'_>,
    ) -> io::Result<()> {
      self.inner.wait(timeout, done)
    }

    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      self.inner.resource_close()
    }

    fn cancel(&mut self, key: OpKey, done: &mut Done<'_>) {
      self.inner.cancel(key, done)
    }
  }

  #[test]
  fn every_operation_lowers_into_its_slot_s_reset_arena() {
    let backend = Lowering::default();
    let lio = Lio::new_with_backend(backend.clone(), 1).unwrap();
    let kernel = backend.inner.clone();
    for _ in 0..2 {
      crate::api::nop().with_lio(&lio).when_done(|_| {});
      kernel.complete_all(0);
      lio.try_run().unwrap();
    }
    let allocs = backend.first_allocs.borrow().clone();
    assert_eq!(allocs.len(), 2);
    assert_eq!(
      allocs[0], allocs[1],
      "the second operation reused the slot's arena"
    );
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_run_routes_only_what_was_queued_when_it_started() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (backend, lio) = lio(3);
    let delivered = Rc::new(RefCell::new(Vec::new()));
    // A's handler completes B and C, then runs the driver itself; B's
    // handler panics there, leaving C queued.
    let (nested, inner_backend) = (lio.clone(), backend.clone());
    crate::api::nop().with_lio(&lio).when_done(move |_| {
      inner_backend.complete_all(0);
      let run = std::panic::AssertUnwindSafe(|| nested.try_run());
      assert!(std::panic::catch_unwind(run).is_err());
    });
    crate::api::nop().with_lio(&lio).when_done(|_| panic!("handler B"));
    let log = delivered.clone();
    crate::api::nop()
      .with_lio(&lio)
      .when_done(move |_| log.borrow_mut().push('C'));

    let a = backend.in_flight()[0];
    backend.complete(a, 0);
    assert_eq!(lio.try_run().unwrap(), 1, "only A was queued");
    assert!(delivered.borrow().is_empty(), "C waits for the next run");
    assert_eq!(lio.try_run().unwrap(), 1);
    assert_eq!(*delivered.borrow(), ['C']);
    assert!(!lio.is_full(), "B's slot was given back too");
  }

  #[test]
  #[should_panic(expected = "queued a submission while a slot is free")]
  fn queueing_with_a_free_slot_panics() {
    let (_, lio) = lio(1);
    Lio::enqueue(
      &mut lio.inner.borrow_mut(),
      |_, _| unreachable!(),
      None,
      None,
    );
  }

  #[test]
  fn pause_and_resume_stop_and_restart_the_drivers_clock() {
    let (_, lio) = lio(1);
    crate::time::pause(&lio);
    assert!(lio.inner.borrow().time.is_paused());
    crate::time::resume(&lio);
    assert!(!lio.inner.borrow().time.is_paused());
  }

  #[test]
  fn uninstalling_the_global_returns_it() {
    let (_, lio) = lio(1);
    let guard = crate::install_global(lio.clone());
    let global = crate::uninstall_global().expect("it was installed");
    assert!(std::ptr::eq(
      AllocRc::as_ptr(&global.inner),
      AllocRc::as_ptr(&lio.inner),
    ));
    assert!(crate::uninstall_global().is_none(), "and is gone");
    drop(guard);
  }

  #[test]
  fn run_reports_how_many_completions_it_routed() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 4).unwrap();
    for _ in 0..2 {
      crate::api::nop().with_lio(&lio).when_done(|_| {});
    }
    assert_eq!(lio.run().unwrap(), 2);
  }

  /// Completes every op by the next wait, and records each wait's timeout.
  struct Recording {
    inner: ScriptedBackend,
    timeouts: Rc<RefCell<Vec<Option<Duration>>>>,
  }

  impl IoBackend for Recording {
    fn init(&mut self, cap: usize) -> io::Result<()> {
      self.inner.init(cap)
    }
    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      self.inner.resource_close()
    }
    fn start(
      &mut self,
      op: Queued<'_>,
      bump: &mut Arena,
      done: &mut Done<'_>,
    ) -> Started {
      self.inner.start(op, bump, done)
    }
    fn wait(
      &mut self,
      timeout: Option<Duration>,
      done: &mut Done<'_>,
    ) -> io::Result<()> {
      self.timeouts.borrow_mut().push(timeout);
      self.inner.wait(timeout, done)
    }

    fn cancel(&mut self, key: OpKey, done: &mut Done<'_>) {
      self.inner.cancel(key, done)
    }
  }

  /// A driver over a backend that holds operations until the test
  /// completes them, and the timeouts it waited with.
  fn recording() -> (ScriptedBackend, Rc<RefCell<Vec<Option<Duration>>>>, Lio) {
    let timeouts = Rc::new(RefCell::new(Vec::new()));
    let inner = ScriptedBackend::new();
    let backend =
      Recording { inner: inner.clone(), timeouts: timeouts.clone() };
    (inner, timeouts, Lio::new_with_backend(backend, 4).unwrap())
  }

  /// A wait a timer cut short is waited again only when it brought
  /// nothing: one that brought a completion ends the run.
  #[test]
  fn a_run_a_completion_ends_waits_once() {
    let (backend, timeouts, lio) = recording();
    // Due before the run's own timeout, so it cuts the wait short.
    let _later = crate::api::sleep(Duration::from_secs(1))
      .with_lio(&lio)
      .when_done(|_| {});
    let done = Rc::new(Cell::new(false));
    let set = done.clone();
    crate::api::nop().with_lio(&lio).when_done(move |_| set.set(true));
    backend.complete_all(0);
    timeouts.borrow_mut().clear();
    // Short: a run that kept waiting would take all of it.
    assert_eq!(lio.run_timeout(Duration::from_secs(2)).unwrap(), 1);
    assert!(done.get());
    assert_eq!(timeouts.borrow().len(), 1, "waits: {:?}", timeouts.borrow());
  }

  /// As [`a_run_a_completion_ends_waits_once`], for a timer that fired.
  #[test]
  fn a_run_a_fired_timer_ends_waits_once() {
    let (_, timeouts, lio) = recording();
    crate::time::pause(&lio);
    let fired = Rc::new(Cell::new(false));
    let set = fired.clone();
    crate::api::sleep(Duration::from_millis(5))
      .with_lio(&lio)
      .when_done(move |_| set.set(true));
    lio.advance_time_by_ticks(5);
    timeouts.borrow_mut().clear();
    // Short: a run that kept waiting would take all of it.
    assert_eq!(lio.run_timeout(Duration::from_secs(2)).unwrap(), 1);
    assert!(fired.get());
    assert_eq!(timeouts.borrow().len(), 1, "waits: {:?}", timeouts.borrow());
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn queued_completions_do_not_wait_on_the_backend() {
    let timeouts = Rc::new(RefCell::new(Vec::new()));
    let backend =
      Recording { inner: ScriptedBackend::auto(0), timeouts: timeouts.clone() };
    let lio = Lio::new_with_backend(backend, 4).unwrap();
    crate::api::nop().with_lio(&lio).when_done(|_| panic!("handler failure"));
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      lio.try_run().unwrap();
    }));
    assert!(first.is_err());

    // The second completion is still queued, so even a blocking run must
    // not block on the backend to route it.
    lio.run().unwrap();
    assert_eq!(timeouts.borrow().last(), Some(&Some(Duration::ZERO)));
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_panicking_handler_still_frees_its_slot() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 1).unwrap();
    crate::api::nop().with_lio(&lio).when_done(|_| panic!("handler failure"));
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      lio.try_run().unwrap();
    }));
    assert!(run.is_err());
    lio.try_run().unwrap();
    assert!(!lio.is_full(), "the panicking op's slot is released");
  }

  /// Records whether the driver was full when its registration was dropped.
  struct NoteFull {
    lio: Lio,
    full: Rc<RefCell<Vec<bool>>>,
  }

  impl Drop for NoteFull {
    fn drop(&mut self) {
      self.full.borrow_mut().push(self.lio.is_full());
    }
  }

  /// Submits `cap` nops whose drops record `is_full`, then buries them all.
  fn full_while_burying(cap: usize) -> Vec<bool> {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), cap).unwrap();
    let full = Rc::new(RefCell::new(Vec::with_capacity(cap)));
    for _ in 0..cap {
      let note = NoteFull { lio: lio.clone(), full: Rc::clone(&full) };
      crate::api::nop().with_lio(&lio).when_done(move |_| {
        let _note = &note;
      });
    }
    lio.try_run().unwrap();
    full.take()
  }

  #[test]
  fn a_slot_goes_back_as_soon_as_its_model_is_done() {
    // What a model and its consumer hold is dropped when the model
    // finishes, with its own slot still taken.
    assert_eq!(full_while_burying(1), [true]);
    // The slots of the models that finished before it are free by then.
    let full = full_while_burying(257);
    assert_eq!(full.len(), 257);
    assert!(full[0], "nothing has finished before the first");
    assert!(full[1..].iter().all(|full| !*full));

    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 257).unwrap();
    for _ in 0..257 {
      crate::api::nop().with_lio(&lio).when_done(|_| {});
    }
    assert!(lio.is_full());
    lio.try_run().unwrap();
    assert!(!lio.is_full());
    assert_eq!(lio.inner.borrow().store.retired(), 0);
  }

  /// Panics when the consumer that captured it is dropped.
  struct Bomb;

  impl Drop for Bomb {
    fn drop(&mut self) {
      panic!("buried registration");
    }
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_panic_while_burying_a_batch_releases_the_slots_already_dropped() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 3).unwrap();
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let bomb = Bomb;
    crate::api::nop().with_lio(&lio).when_done(move |_| {
      let _bomb = &bomb;
    });
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      lio.try_run().unwrap();
    }));
    assert!(run.is_err(), "the buried registration panicked");
    // The one not yet dropped is still on `dying`; this bury drops it.
    lio.try_run().unwrap();
    assert!(!lio.is_full(), "every slot of the batch is released");
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    lio.try_run().unwrap();
    assert!(!lio.is_full(), "a later registration still accounts for its slot");
  }

  /// Nothing is waiting to be dropped, being dropped, or retired.
  fn assert_nothing_buried(lio: &Lio) {
    let inner = lio.inner.borrow();
    assert_eq!(
      (inner.dying.len(), inner.burying, inner.store.retired()),
      (0, 0, 0),
      "dying, burying, retired"
    );
  }

  /// Counts its drops.
  struct NoteDrop(Rc<Cell<usize>>);

  impl Drop for NoteDrop {
    fn drop(&mut self) {
      self.0.set(self.0.get() + 1);
    }
  }

  /// Starts a nop whose registration holds `held`, and takes the
  /// registration out of the store to wait in `dying`, as a run does with
  /// one it has to drop later. The nop stays with the backend.
  fn leave_to_bury<T: 'static>(backend: &Kernel, lio: &Lio, held: T) {
    crate::api::nop().with_lio(lio).when_done(move |_| {
      let _held = &held;
    });
    let Some(&id) = backend.pushed().last() else {
      panic!("the nop was not handed to the backend");
    };
    let mut inner = lio.inner.borrow_mut();
    let detached = inner.store.detach(id).unwrap();
    inner.dying.push(detached);
  }

  #[test]
  fn several_registrations_are_buried_together() {
    let (backend, lio) = lio(3);
    let dropped = Rc::new(Cell::new(0));
    for _ in 0..3 {
      leave_to_bury(&backend, &lio, NoteDrop(dropped.clone()));
    }
    assert!(lio.is_full(), "their slots are held until they are dropped");

    lio.bury_and_wake();
    assert_eq!(dropped.get(), 3);
    assert_nothing_buried(&lio);
    assert!(!lio.is_full());
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_panic_in_the_middle_of_a_batch_keeps_every_slot_accounted() {
    let (backend, lio) = lio(3);
    let dropped = Rc::new(Cell::new(0));
    // Buried last to first: one is dropped, the next panics, one is left.
    leave_to_bury(&backend, &lio, NoteDrop(dropped.clone()));
    leave_to_bury(&backend, &lio, Bomb);
    leave_to_bury(&backend, &lio, NoteDrop(dropped.clone()));

    let bury = std::panic::AssertUnwindSafe(|| lio.bury_and_wake());
    assert!(std::panic::catch_unwind(bury).is_err(), "the bomb went off");
    assert_eq!(dropped.get(), 1, "the one before the panic was dropped");
    {
      let inner = lio.inner.borrow();
      assert_eq!(inner.dying.len(), 1, "the one after it waits");
      assert_eq!(inner.burying, 0, "nothing is being dropped any more");
      assert_eq!(inner.store.retired(), 1, "two slots went back");
    }

    lio.bury_and_wake();
    assert_eq!(dropped.get(), 2);
    assert_nothing_buried(&lio);
    assert!(!lio.is_full());
  }

  #[test]
  fn the_retired_slot_check_adds_up_what_waits_and_what_is_being_dropped() {
    let (backend, lio) = lio(2);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let (waiting, dropping) = (backend.pushed()[0], backend.pushed()[1]);
    // One registration waits in `dying`, and one is held as if a bury were
    // dropping it right now.
    let (waiting, dropping) = {
      let mut inner = lio.inner.borrow_mut();
      let waiting = inner.store.detach(waiting).unwrap();
      let dropping = inner.store.detach(dropping).unwrap();
      inner.dying.push(waiting);
      inner.burying += 1;
      Lio::assert_retired_slots_tracked(&inner);
      (inner.dying.pop().unwrap(), dropping)
    };
    // Put back as a bury would leave it. Dropped with the driver not
    // borrowed: they hold models.
    let slots = [waiting.slot, dropping.slot];
    drop((waiting.registration, dropping.registration));
    {
      let mut inner = lio.inner.borrow_mut();
      for slot in slots {
        inner.store.release(slot);
      }
      inner.burying -= 1;
      Lio::assert_retired_slots_tracked(&inner);
    }
    assert_nothing_buried(&lio);
  }

  /// Starts a nop and hands it out before it is done.
  struct HandsOut {
    nop: Option<Nop>,
    out: Rc<RefCell<Option<Nop>>>,
  }

  impl OpModel for HandsOut {
    type Item = ();

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<()> {
      if let Some(mut nop) = self.nop.take() {
        assert!(matches!(nop.poll(cx), Step::Pending));
        *self.out.borrow_mut() = Some(nop);
      }
      Step::Done(())
    }
  }

  /// Waits for the nop it finds in `from`.
  struct PicksUp {
    from: Rc<RefCell<Option<Nop>>>,
  }

  impl OpModel for PicksUp {
    type Item = ();

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<()> {
      let mut from = self.from.borrow_mut();
      let Some(nop) = from.as_mut() else {
        panic!("no operation was handed out");
      };
      let _ = ready!(nop.poll(cx));
      Step::Done(())
    }
  }

  #[test]
  fn an_operation_is_never_taken_from_another_driver() {
    let (first_backend, first) = lio(2);
    let (second_backend, second) = lio(2);
    // An operation of the first driver, in its first slot.
    let out = Rc::new(RefCell::new(None));
    first
      .spawn(HandsOut { nop: Some(Nop::new()), out: out.clone() }, |()| true);
    assert_eq!(first_backend.pushed().len(), 1);

    // The second driver has one of its own in the same slot, with the same
    // id, and a model there is handed the first driver's.
    let own = Rc::new(Cell::new(0));
    let delivered = own.clone();
    crate::api::nop()
      .with_lio(&second)
      .when_done(move |_| delivered.set(delivered.get() + 1));
    let foreign = Rc::new(Cell::new(0));
    second.spawn(PicksUp { from: out.clone() }, counting(&foreign));

    second_backend.complete_all(0);
    second.try_run().unwrap();
    assert_eq!(own.get(), 1, "its own operation went to its own consumer");
    assert_eq!(foreign.get(), 0, "the other driver's operation is not here");

    // Dropped on the driver it belongs to, which is asked to stop it.
    drop(out.borrow_mut().take());
    assert_eq!(first_backend.cancelled().len(), 1);
  }

  #[test]
  fn completing_an_op_on_its_slot_s_last_generation_keeps_the_capacity() {
    let backend = ScriptedBackend::auto(0);
    let lio = Lio::new_with_backend(backend.clone(), 1).unwrap();
    lio.inner.borrow_mut().store.set_generation(0, u32::MAX);
    let done = Rc::new(RefCell::new(0));
    for _ in 0..2 {
      let done = done.clone();
      crate::api::nop()
        .with_lio(&lio)
        .when_done(move |_| *done.borrow_mut() += 1);
      assert_eq!(lio.try_run().unwrap(), 1);
      assert!(!lio.is_full(), "the slot, or its replacement, is free");
    }
    assert_eq!(*done.borrow(), 2);
    let [spent, fresh] = backend.pushed()[..] else { panic!("two ops") };
    assert_eq!(spent, u64::from(u32::MAX) << 32);
    assert_eq!(fresh, 1, "the replacement slot, at its first generation");
    assert!(lio.inner.borrow_mut().store.get_mut(spent).is_none());
  }

  use crate::api::ops::{Nop, Sleep};
  use crate::model::{Cx, Join, OpModel, Step};
  use crate::ready;

  /// Counts the models that finished.
  fn counting(count: &Rc<Cell<usize>>) -> impl FnMut(()) -> bool + 'static {
    let count = count.clone();
    move |()| {
      count.set(count.get() + 1);
      true
    }
  }

  /// Done as soon as it is polled.
  struct Now;

  impl OpModel for Now {
    type Item = ();

    fn poll(&mut self, _: &mut Cx<'_>) -> Step<()> {
      Step::Done(())
    }
  }

  #[test]
  fn models_that_finish_at_once_hand_their_slots_on_in_the_same_run() {
    let (backend, lio) = lio(2);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let done = Rc::new(Cell::new(0));
    for _ in 0..3 {
      let queued = lio.spawn(Now, counting(&done));
      assert!(matches!(queued, Spawned::Queued(_)));
    }

    backend.complete_all(0);
    lio.try_run().unwrap();
    // The first two take the nops' slots, and the third takes one of
    // theirs.
    assert_eq!(done.get(), 3);
    assert!(!lio.is_full());
  }

  #[test]
  fn two_sleeps_of_one_model_each_get_a_slot() {
    let (_, lio) = lio(2);
    crate::time::pause(&lio);
    let done = Rc::new(Cell::new(0));
    let count = done.clone();
    let both = Join::new((
      Sleep::new(Duration::from_millis(1)),
      Sleep::new(Duration::from_millis(2)),
    ));
    lio.spawn(both, move |(first, second)| {
      assert!(first.is_ok());
      assert!(second.is_ok());
      count.set(count.get() + 1);
      true
    });
    assert!(lio.is_full(), "nothing holds a sleep's lease, and still");

    lio.advance_time_by_ticks(5);
    lio.try_run().unwrap();
    assert_eq!(done.get(), 1);
    assert!(!lio.is_full());
  }

  /// Runs two nops, one after the other.
  struct NopTwice {
    first: Option<Nop>,
    second: Nop,
  }

  impl OpModel for NopTwice {
    type Item = ();

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<()> {
      if let Some(first) = self.first.as_mut() {
        let _ = ready!(first.poll(cx));
        self.first = None;
      }
      let _ = ready!(self.second.poll(cx));
      Step::Done(())
    }
  }

  /// Begins every operation and never reports it: its lease stays held.
  ///
  /// With the completion [`run_hoarding`] makes up for each, this is a
  /// backend that reports an operation while something still uses its
  /// memory. The table does not let a real backend do that: the driver
  /// must not reuse that memory all the same.
  #[derive(Default)]
  struct Hoarding {
    pushed: Rc<RefCell<Vec<u64>>>,
    pending: Rc<RefCell<Vec<u64>>>,
  }

  impl IoBackend for Hoarding {
    fn init(&mut self, _: usize) -> io::Result<()> {
      Ok(())
    }
    fn start(
      &mut self,
      op: Queued<'_>,
      _: &mut Arena,
      _: &mut Done<'_>,
    ) -> Started {
      let id = op.id();
      self.pending.borrow_mut().push(id);
      self.pushed.borrow_mut().push(id);
      // Begun and never reported.
      op.begin().0
    }
    fn wait(
      &mut self,
      _: Option<Duration>,
      _: &mut Done<'_>,
    ) -> io::Result<()> {
      Ok(())
    }

    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      crate::api::resource::ResourceClose::native()
    }

    // Its operations finish on their own: there is nothing to stop.
    fn cancel(&mut self, _: OpKey, _: &mut Done<'_>) {}
  }

  /// Runs the driver with a made-up completion for everything `Hoarding`
  /// was given since the last time.
  fn run_hoarding(lio: &Lio, pending: &Rc<RefCell<Vec<u64>>>) {
    // Hand over what is queued first, so that it is pending.
    for id in pending.borrow_mut().drain(..) {
      lio.inner.borrow_mut().io.forge(id, 0);
    }
    lio.try_run().unwrap();
  }

  #[test]
  #[cfg_attr(miri, ignore = "leaks the registrations on purpose")]
  fn a_slot_whose_lease_is_still_held_takes_no_further_operation() {
    let backend = Hoarding::default();
    let (pushed, pending) = (backend.pushed.clone(), backend.pending.clone());
    let lio = Lio::new_with_backend(backend, 2).unwrap();
    let done = Rc::new(Cell::new(0));
    let model = NopTwice { first: Some(Nop::new()), second: Nop::new() };
    lio.spawn(model, counting(&done));

    run_hoarding(&lio, &pending);
    run_hoarding(&lio, &pending);
    let [first, second] = pushed.borrow()[..] else { panic!("two ops") };
    assert_ne!(first, second, "the backend may still use the first's memory");
    assert_eq!(done.get(), 1);
    assert_eq!(lio.inner.borrow().leaked, 2);
  }

  /// Starts a nop, gives up on it, and runs another.
  struct Fickle {
    given_up: Option<Nop>,
    kept: Nop,
  }

  impl OpModel for Fickle {
    type Item = ();

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<()> {
      if let Some(mut nop) = self.given_up.take() {
        assert!(matches!(nop.poll(cx), Step::Pending));
      }
      let _ = ready!(self.kept.poll(cx));
      Step::Done(())
    }
  }

  #[test]
  fn a_model_outlives_an_operation_it_gave_up_on() {
    let (backend, lio) = lio(2);
    let done = Rc::new(Cell::new(0));
    let model = Fickle { given_up: Some(Nop::new()), kept: Nop::new() };
    lio.spawn(model, counting(&done));
    // The backend has the one it gave up on, and is asked to stop it.
    let [given_up, kept] = backend.pushed()[..] else { panic!("two ops") };
    assert_eq!(backend.cancelled(), [given_up]);

    // It finishes in the model's own slot, which the model still needs.
    backend.complete(given_up, -1);
    assert_eq!(lio.try_run().unwrap(), 1);
    assert_eq!(done.get(), 0);

    backend.complete(kept, 0);
    lio.try_run().unwrap();
    assert_eq!(done.get(), 1);
    assert!(!lio.is_full());
  }

  impl Cx<'_> {
    /// A nop whose result cannot be read.
    fn failing(&mut self) -> crate::model::Ticket<()> {
      self.submit(
        (),
        |_| crate::api::op::Action::nop(),
        |_, _| panic!("no result for you"),
      )
    }
  }

  leaf!([] struct Failing() -> () = cx.failing);

  /// A blocking run after one that unwound out of `Failing`'s result:
  /// the timeout it gave the backend.
  fn timeout_after_a_failed_run(queue: impl FnOnce(&Lio)) -> Option<Duration> {
    let timeouts = Rc::new(RefCell::new(Vec::new()));
    let backend =
      Recording { inner: ScriptedBackend::auto(0), timeouts: timeouts.clone() };
    let lio = Lio::new_with_backend(backend, 4).unwrap();
    crate::time::pause(&lio);
    lio.spawn(Failing::new(), |()| true);
    queue(&lio);
    lio.advance_time_by_ticks(5);
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      lio.try_run().unwrap();
    }));
    assert!(first.is_err());
    assert!(lio.inner.borrow().woken.is_empty(), "no model is left to poll");
    assert_eq!(
      lio.inner.borrow().time.wait_timeout(None),
      None,
      "no timer is due that would keep the run from blocking either"
    );

    assert_eq!(lio.run().unwrap(), 1, "what was queued is routed");
    let last = timeouts.borrow().last().copied();
    last.flatten()
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_queued_completion_alone_keeps_a_run_from_blocking() {
    let timeout = timeout_after_a_failed_run(|lio| {
      crate::api::nop().with_lio(lio).when_done(|_| {});
    });
    assert_eq!(timeout, Some(Duration::ZERO));
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_fired_timer_alone_keeps_a_run_from_blocking() {
    let timeout = timeout_after_a_failed_run(|lio| {
      crate::api::sleep(Duration::from_millis(1))
        .with_lio(lio)
        .when_done(|_| {});
    });
    assert_eq!(timeout, Some(Duration::ZERO));
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn a_slot_whose_result_could_not_be_read_goes_back_on_the_next_run() {
    let (backend, lio) = lio(2);
    // The nop takes the model's slot, and the failing one a slot of its own.
    lio.spawn(Join::new((Nop::new(), Failing::new())), |_| true);
    backend.complete_all(0);
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      lio.try_run().unwrap();
    }));
    assert!(run.is_err());
    assert_eq!(lio.inner.borrow().dying.len(), 1);
    assert!(lio.is_full());

    // Nothing else is left for this run to do.
    assert_eq!(lio.try_run().unwrap(), 0);
    assert!(lio.inner.borrow().dying.is_empty());
    assert!(!lio.is_full());
  }

  #[test]
  fn a_cancelled_model_is_dropped_by_the_run_that_reaches_it_in_the_queue() {
    let (backend, lio) = lio(1);
    crate::api::nop().with_lio(&lio).when_done(|_| {});
    let dropped = Rc::new(Cell::new(false));
    let flag = DropFlag(dropped.clone());
    let queued = lio.spawn(Nop::new(), move |_| {
      let _flag = &flag;
      true
    });
    lio.cancel(&queued);
    assert!(!dropped.get(), "it holds user values: not dropped under a borrow");

    backend.complete_all(0);
    lio.try_run().unwrap();
    assert!(dropped.get());
  }

  #[derive(Clone)]
  struct MultiState {
    direct: bool,
    chains: bool,
    multishot: bool,
    slot: Option<crate::backend::op::FixedSlot>,
    reserve: bool,
    released: Vec<crate::backend::op::FixedSlot>,
    closed: Vec<crate::backend::op::FixedSlot>,
    returned_bufs: Vec<(u16, u16)>,
    cancelled: Vec<crate::backend::OpKey>,
    in_flight: Vec<crate::backend::OpKey>,
    script: Vec<(crate::backend::OpKey, isize, bool)>,
  }

  struct MultiBackend(Rc<RefCell<MultiState>>);

  impl crate::backend::IoBackend for MultiBackend {
    fn init(&mut self, _: usize) -> io::Result<()> {
      Ok(())
    }
    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      crate::api::resource::ResourceClose::noop()
    }
    fn start(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: &mut Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key, _) = op.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
    fn cancel(
      &mut self,
      key: crate::backend::OpKey,
      _: &mut crate::backend::Done<'_>,
    ) {
      self.0.borrow_mut().cancelled.push(key);
    }
    fn wait(
      &mut self,
      _: Option<Duration>,
      done: &mut crate::backend::Done<'_>,
    ) -> io::Result<()> {
      let items = std::mem::take(&mut self.0.borrow_mut().script);
      for (key, res, more) in items {
        // SAFETY: tests submit `Op::Nop`, which borrows no caller memory.
        unsafe {
          if more {
            done.more(key, res);
          } else if res < 0 {
            done.cancelled(key, res);
          } else {
            done.complete(key, res);
          }
        }
      }
      Ok(())
    }
    fn direct_fds(
      &mut self,
    ) -> Option<&mut dyn crate::backend::DirectFdBackend> {
      let enabled = self.0.borrow().direct;
      enabled.then_some(self)
    }
    fn chains(&mut self) -> Option<&mut dyn crate::backend::ChainBackend> {
      let enabled = self.0.borrow().chains;
      enabled.then_some(self)
    }
    fn multishot(
      &mut self,
    ) -> Option<&mut dyn crate::backend::MultishotBackend> {
      let enabled = self.0.borrow().multishot;
      enabled.then_some(self)
    }
    fn buf_rings(&mut self) -> Option<&mut dyn crate::backend::BufRingBackend> {
      let enabled = self.0.borrow().multishot;
      enabled.then_some(self)
    }
  }

  impl crate::backend::DirectFdBackend for MultiBackend {
    fn alloc_slot(&mut self) -> Option<crate::backend::op::FixedSlot> {
      self.0.borrow().slot
    }
    fn release_slot(&mut self, slot: crate::backend::op::FixedSlot) {
      self.0.borrow_mut().released.push(slot);
    }
    fn schedule_close(&mut self, slot: crate::backend::op::FixedSlot) {
      self.0.borrow_mut().closed.push(slot);
    }
    fn start_create(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: crate::backend::op::FixedSlot,
      _: &mut crate::alloc::Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key, _) = op.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
    fn start_close(
      &mut self,
      pending: crate::backend::PendingOp,
      _: crate::backend::op::FixedSlot,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key) = pending.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
  }

  impl crate::backend::ChainBackend for MultiBackend {
    fn prepare_chain(&mut self, _: &[crate::backend::ChainStepDesc]) -> bool {
      self.0.borrow().reserve
    }
    fn start_chained(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: crate::backend::ChainEdge,
      _: &mut crate::alloc::Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key, _) = op.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
    fn start_link_timeout(
      &mut self,
      pending: crate::backend::PendingOp,
      _: Duration,
      _: crate::backend::LinkFlag,
      _: &mut crate::alloc::Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key) = pending.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
    fn start_close_direct(
      &mut self,
      pending: crate::backend::PendingOp,
      _: crate::backend::op::FixedSlot,
      _: crate::backend::LinkFlag,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key) = pending.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
    fn abort_chain(&mut self) {}
  }

  impl crate::backend::MultishotBackend for MultiBackend {
    fn supports_accept(&mut self, _: bool) -> bool {
      self.0.borrow().multishot
    }
    fn start_accept_multi(
      &mut self,
      pending: crate::backend::PendingOp,
      _: crate::backend::op::OpFd,
      _: bool,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key) = pending.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
  }

  impl crate::backend::BufRingBackend for MultiBackend {
    fn default_buf_group(&mut self) -> u16 {
      0
    }
    fn take_buf(
      &mut self,
      buf_group: u16,
      buf_id: u16,
      len: usize,
    ) -> Option<crate::backend::ProvidedBuf> {
      if !self.0.borrow().multishot {
        return None;
      }
      let slab = crate::backend::ProvidedSlab::new_zeroed(len.max(1));
      // SAFETY: freshly allocated zeroed slab owned exclusively by `ProvidedBuf`.
      Some(unsafe {
        crate::backend::ProvidedBuf::new(slab, 0, len, buf_group, buf_id)
      })
    }
    fn return_buf(&mut self, buf_group: u16, buf_id: u16) {
      self.0.borrow_mut().returned_bufs.push((buf_group, buf_id));
    }
    fn start_recv_multi(
      &mut self,
      pending: crate::backend::PendingOp,
      _: crate::backend::op::OpFd,
      _: u16,
      _: crate::backend::op::RecvFlags,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      let (started, key) = pending.begin();
      self.0.borrow_mut().in_flight.push(key);
      started
    }
  }

  #[test]
  fn lio_forwards_buf_ring_and_flushes_deferred_returns() {
    let state = Rc::new(RefCell::new(MultiState {
      direct: false,
      chains: false,
      multishot: true,
      slot: None,
      reserve: false,
      released: Vec::new(),
      closed: Vec::new(),
      returned_bufs: Vec::new(),
      cancelled: Vec::new(),
      in_flight: Vec::new(),
      script: Vec::new(),
    }));
    let lio = Lio::new_with_backend(MultiBackend(state.clone()), 2).unwrap();
    assert_eq!(lio.supports_multishot_recv(), Some(0));
    let taken = lio.take_provided_buf(0, 5, 3).unwrap();
    assert_eq!(taken.buf_id(), 5);
    lio.return_provided_buf(0, 5);
    {
      let _borrowed = lio.inner.borrow_mut();
      lio.return_provided_buf(0, 11);
    }
    lio.try_run().unwrap();
    {
      let _borrowed = lio.inner.borrow_mut();
      lio.return_provided_buf(0, 12);
    }
    lio.return_provided_buf(0, 13);
    assert_eq!(
      state.borrow().returned_bufs,
      vec![(0, 5), (0, 11), (0, 12), (0, 13)]
    );

    state.borrow_mut().multishot = false;
    assert_eq!(lio.supports_multishot_recv(), None);
    assert!(lio.take_provided_buf(0, 0, 3).is_none());
  }

  #[test]
  fn lio_forwards_backend_capabilities_and_checks_free_slots() {
    // SAFETY: synthetic fixed slots for testing forwarding.
    let slot7 = unsafe { crate::backend::op::FixedSlot::from_raw(7) };
    // SAFETY: synthetic fixed slots for testing forwarding.
    let slot9 = unsafe { crate::backend::op::FixedSlot::from_raw(9) };
    let state = Rc::new(RefCell::new(MultiState {
      direct: true,
      chains: true,
      multishot: true,
      slot: Some(slot7),
      reserve: true,
      released: Vec::new(),
      closed: Vec::new(),
      returned_bufs: Vec::new(),
      cancelled: Vec::new(),
      in_flight: Vec::new(),
      script: Vec::new(),
    }));
    let lio = Lio::new_with_backend(MultiBackend(state.clone()), 2).unwrap();
    assert!(lio.supports_direct_fds());
    assert!(lio.prepare_chain(&[]));
    assert!(lio.supports_multishot_accept(true));
    assert_eq!(lio.alloc_fixed_slot(), Some(slot7));
    lio.release_fixed_slot(slot7);
    lio.close_fixed_slot(slot9);
    assert_eq!(state.borrow().released, vec![slot7]);
    assert_eq!(state.borrow().closed, vec![slot9]);

    {
      let mut s = state.borrow_mut();
      s.direct = false;
      s.chains = false;
      s.multishot = false;
      s.slot = None;
      s.reserve = false;
    }
    assert!(!lio.supports_direct_fds());
    assert!(!lio.prepare_chain(&[]));
    assert!(!lio.supports_multishot_accept(true));
    assert_eq!(lio.alloc_fixed_slot(), None);

    assert!(lio.has_free_slots(2));
    assert!(!lio.has_free_slots(3));
    let _a = lio.spawn(Nop::new(), |_| true);
    let _b = lio.spawn(Nop::new(), |_| true);
    let _queued = lio.spawn(Nop::new(), |_| true);
    assert!(!lio.has_free_slots(0));
    loop {
      let keys = std::mem::take(&mut state.borrow_mut().in_flight);
      if keys.is_empty() {
        break;
      }
      for key in keys {
        state.borrow_mut().script.push((key, 0, false));
      }
      lio.try_run().unwrap();
    }
  }

  struct CancelInPlace {
    ticket: Option<crate::model::Ticket<isize>>,
  }

  impl crate::model::OpModel for CancelInPlace {
    type Item = (isize, bool);
    fn poll(
      &mut self,
      cx: &mut crate::model::Cx<'_>,
    ) -> crate::model::Step<Self::Item> {
      let ticket = self.ticket.get_or_insert_with(|| {
        let t = cx.submit((), |_| Action::nop(), |_, c| c.result());
        t.cancel_in_flight(cx);
        t
      });
      crate::model::Step::Done(crate::ready!(ticket.poll_with_cancelled(cx)))
    }
  }

  #[test]
  fn cancel_op_forwards_cancellation_and_preserves_cancelled_flag() {
    let state = Rc::new(RefCell::new(MultiState {
      direct: false,
      chains: false,
      multishot: false,
      slot: None,
      reserve: true,
      released: Vec::new(),
      closed: Vec::new(),
      returned_bufs: Vec::new(),
      cancelled: Vec::new(),
      in_flight: Vec::new(),
      script: Vec::new(),
    }));
    let lio = Lio::new_with_backend(MultiBackend(state.clone()), 2).unwrap();
    let got = Rc::new(Cell::new(None));
    let got_c = got.clone();
    let _h = lio.spawn(CancelInPlace { ticket: None }, move |item| {
      got_c.set(Some(item));
      true
    });
    assert_eq!(state.borrow().in_flight.len(), 1);
    let key = state.borrow().in_flight[0];
    assert_eq!(state.borrow().cancelled, vec![key]);

    // Completing with `done.cancelled` propagates `cancelled == true` through
    // `Lio::route` -> `Registration` -> `Ticket::poll_with_cancelled`.
    state.borrow_mut().script.push((key, -1, false));
    lio.try_run().unwrap();
    assert_eq!(got.get(), Some((-1, true)));

    // A normal completion reports `cancelled == false`.
    let got2 = Rc::new(Cell::new(None));
    let got2_c = got2.clone();
    let _h2 = lio.spawn(CancelInPlace { ticket: None }, move |item| {
      got2_c.set(Some(item));
      true
    });
    let key2 = state.borrow().in_flight[1];
    state.borrow_mut().script.push((key2, 0, false));
    lio.try_run().unwrap();
    assert_eq!(got2.get(), Some((0, false)));
  }

  struct AbandonThenQueue {
    started: bool,
    second: Nop,
  }

  impl crate::model::OpModel for AbandonThenQueue {
    type Item = io::Result<()>;
    fn poll(
      &mut self,
      cx: &mut crate::model::Cx<'_>,
    ) -> crate::model::Step<Self::Item> {
      if !self.started {
        self.started = true;
        let mut first = Nop::new();
        let _ = first.poll(cx);
        drop(first);
      }
      self.second.poll(cx)
    }
  }

  #[test]
  fn abandoned_multishot_waits_for_final_completion_before_starting_waiting_op()
  {
    let state = Rc::new(RefCell::new(MultiState {
      direct: false,
      chains: false,
      multishot: true,
      slot: None,
      reserve: true,
      released: Vec::new(),
      closed: Vec::new(),
      returned_bufs: Vec::new(),
      cancelled: Vec::new(),
      in_flight: Vec::new(),
      script: Vec::new(),
    }));
    let lio = Lio::new_with_backend(MultiBackend(state.clone()), 1).unwrap();
    let done = Rc::new(Cell::new(false));
    let done_c = done.clone();
    lio.spawn(
      AbandonThenQueue { started: false, second: Nop::new() },
      move |res| {
        res.unwrap();
        done_c.set(true);
        true
      },
    );

    assert_eq!(state.borrow().in_flight.len(), 1);
    let first_key = state.borrow().in_flight[0];

    // Intermediate multishot completion (`more = true`) on an abandoned op must
    // NOT start the waiting op at home yet.
    state.borrow_mut().script.push((first_key, 0, true));
    lio.try_run().unwrap();
    assert_eq!(state.borrow().in_flight.len(), 1);
    assert!(!done.get());

    // Terminal completion (`more = false`) frees the slot and starts the
    // waiting op at home.
    state.borrow_mut().script.push((first_key, 0, false));
    lio.try_run().unwrap();
    assert_eq!(state.borrow().in_flight.len(), 2);
    assert!(!done.get());

    let second_key = state.borrow().in_flight[1];
    state.borrow_mut().script.push((second_key, 0, false));
    lio.try_run().unwrap();
    assert!(done.get());
  }

  #[test]
  fn chain_buf_pool_reuses_and_deallocates_when_driver_is_borrowed() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 4).unwrap();
    let buf = lio.take_chain_buf(48);
    assert_eq!(lio.inner.borrow().chain_pool.len(), 0);
    lio.recycle_chain_buf(buf);
    assert_eq!(lio.inner.borrow().chain_pool.len(), 1);

    let reused = lio.take_chain_buf(48);
    assert_eq!(lio.inner.borrow().chain_pool.len(), 0);
    {
      let _borrowed = lio.inner.borrow_mut();
      lio.recycle_chain_buf(reused);
    }
    assert_eq!(lio.inner.borrow().chain_pool.len(), 0);
  }
}
