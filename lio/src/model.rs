//! Operation models: I/O work the driver runs by polling it.
//!
//! An [`OpModel`] is a state machine that describes a piece of I/O work with
//! one result. The driver asks it one question, [`poll`](OpModel::poll):
//! given what has finished so far, can you make progress? It answers with
//! a [`Step`]. An [`OpStream`] is the same for work that produces several
//! items, and answers with a [`Next`].
//!
//! - Every single operation in [`api`](crate::api) is a model (a *leaf*).
//!   Polling it submits the operation, with the buffer it owns, to the
//!   driver. The buffer comes back with the result.
//! - A *composite* ([`Join`], [`io::copy`](crate::io::copy), everything in
//!   `fs` and `net` that takes more than one step, anything you write) holds
//!   other models and polls them. It only ever sees their items, so it
//!   cannot hand one operation's result to another.
//!
//! A model you write needs no `unsafe`: the only way to start an operation
//! is to poll one of lio's leaves, and a leaf only produces the result of
//! the operation it started.
//!
//! [`api::run`](crate::api::run) runs a model of yours the way lio's own
//! are run, and [`api::run_stream`](crate::api::run_stream) does the same
//! for a stream.
//!
//! ```
//! use lio::Lio;
//! use lio::api::{self, ops, resource::Resource};
//! use lio::backend::testing::ScriptedBackend;
//! use lio::model::{Cx, OpModel, Step};
//! use lio::ready;
//!
//! /// Reads twice from the same resource, one read after the other.
//! struct ReadTwice {
//!   from: Resource,
//!   first: Option<usize>,
//!   read: api::Io<ops::Read<Vec<u8>>>,
//! }
//!
//! impl OpModel for ReadTwice {
//!   type Item = std::io::Result<usize>;
//!
//!   fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
//!     loop {
//!       let (result, buf) = ready!(self.read.poll(cx));
//!       let n = match result {
//!         Ok(n) => n,
//!         Err(err) => return Step::Done(Err(err)),
//!       };
//!       match self.first {
//!         Some(first) => return Step::Done(Ok(first + n)),
//!         None => {
//!           self.first = Some(n);
//!           self.read = api::read(&self.from, buf);
//!         }
//!       }
//!     }
//!   }
//! }
//!
//! let backend = ScriptedBackend::auto(3);
//! let lio = Lio::new_with_backend(backend, 4).unwrap();
//! let from = Resource::stdin();
//! let model = ReadTwice {
//!   read: api::read(&from, Vec::with_capacity(8)),
//!   from,
//!   first: None,
//! };
//! api::run(model)
//!   .with_lio(&lio)
//!   .when_done(|total| assert_eq!(total.unwrap(), 6));
//! while lio.try_run().unwrap() > 0 {}
//! ```
//!
//! # Where a running model lives
//!
//! Running a model moves it into one of the driver's slots, where it stays
//! until it is done. The first operation it has in flight uses that same
//! slot, so a single operation, or a model that does one thing at a time,
//! takes one slot and allocates nothing. An operation started while that
//! one is still busy takes a slot of its own.

use std::alloc::{AllocError, Allocator};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::Lio;
use crate::alloc::{AllocHandle, Arena, oom};

use crate::api::op::Action;
use crate::driver::{Attempt, OpRef, PlaceOp, Spawned, Trial, WeakLio};
use crate::registration::{
  ActionFn, ChainLendFn, ChainOpFn, CompleteFn, DirectOpFn, LendFn,
  MultishotOpFn, Regions, Registration, ReturnFn,
};

/// A piece of I/O work that produces one result, run by polling it.
///
/// It is to the driver what a future is to an executor. `poll` reports
/// with [`Step`]: still waiting, or done with the result.
pub trait OpModel {
  /// What the model produces.
  type Item;

  /// Makes as much progress as possible without waiting.
  ///
  /// The driver calls this once when the model starts, and again each time
  /// an operation the model (or a model inside it) submitted finishes. A
  /// model that holds other models polls them from here, passing `cx` on.
  ///
  /// # Panics
  ///
  /// A model may panic when polled after it returned [`Step::Done`].
  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item>;
}

/// What one [`OpModel::poll`] call reports.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a model that is pending has to be polled again"]
pub enum Step<T> {
  /// Nothing to report. The model is polled again when something it
  /// submitted finishes.
  Pending,
  /// The result. The model is dropped.
  Done(T),
}

/// A piece of I/O work that produces several items, one after another.
///
/// It is to [`OpModel`] what a stream is to a future. The two are separate
/// traits so that the compiler rejects a stream where one result is
/// expected, in a [`Join`] say, and a single result where a stream is.
///
/// ```compile_fail
/// use lio::api;
/// use lio::model::Join;
/// use std::time::Duration;
///
/// // An interval never has "a result" for the join to wait for.
/// let _ = Join::new((api::interval(Duration::from_secs(1)), api::nop()));
/// ```
///
/// Starting a stream consumes it, so a running one cannot be started again
/// or handed on as if it had not run:
///
/// ```compile_fail
/// use lio::api;
/// use std::time::Duration;
///
/// let ticks = api::interval(Duration::from_secs(1)).start();
/// let _ = ticks.send();
/// ```
pub trait OpStream {
  /// What the stream produces, each time.
  type Item;

  /// Makes as much progress as possible without waiting.
  ///
  /// After a [`Next::Item`] the stream is polled again right away. A
  /// [`Next::End`] ends it: it is dropped, and not polled again.
  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<Self::Item>;
}

/// What one [`OpStream::poll_next`] call reports.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a stream that is pending has to be polled again"]
pub enum Next<T> {
  /// Nothing to report. The stream is polled again when something it
  /// submitted finishes.
  Pending,
  /// One item, with more to come.
  Item(T),
  /// No further item. The stream is dropped.
  End,
}

/// "Still waiting", for either trait: what [`ready!`](crate::ready) returns
/// from the surrounding function, as a [`Step`] or a [`Next`].
#[doc(hidden)]
pub struct Waiting;

impl<T> From<Waiting> for Step<T> {
  fn from(_: Waiting) -> Self {
    Step::Pending
  }
}

impl<T> From<Waiting> for Next<T> {
  fn from(_: Waiting) -> Self {
    Next::Pending
  }
}

/// Takes the result out of a [`Step`], or returns "pending" from the
/// surrounding [`OpModel::poll`] or [`OpStream::poll_next`].
#[macro_export]
macro_rules! ready {
  ($step:expr) => {
    match $step {
      $crate::model::Step::Done(item) => item,
      $crate::model::Step::Pending => {
        return ::core::convert::From::from($crate::model::Waiting);
      }
    }
  };
}

/// What the driver is told when it polls what runs in a slot.
pub(crate) enum Turn<T> {
  /// Nothing to report.
  Pending,
  /// One item, with more to come: poll again right away.
  Yield(T),
  /// The last item.
  Done(T),
  /// No further item.
  End,
}

/// What a slot can run: an [`OpModel`], or an [`OpStream`] in a [`Many`].
pub(crate) trait Drive {
  type Item;

  fn drive(&mut self, cx: &mut Cx<'_>) -> Turn<Self::Item>;
}

impl<M: OpModel> Drive for M {
  type Item = M::Item;

  #[inline]
  fn drive(&mut self, cx: &mut Cx<'_>) -> Turn<Self::Item> {
    match self.poll(cx) {
      Step::Done(item) => Turn::Done(item),
      Step::Pending => Turn::Pending,
    }
  }
}

/// A stream, for a slot to run.
pub(crate) struct Many<S>(pub(crate) S);

impl<S: OpStream> Drive for Many<S> {
  type Item = S::Item;

  #[inline]
  fn drive(&mut self, cx: &mut Cx<'_>) -> Turn<Self::Item> {
    match self.0.poll_next(cx) {
      Next::Item(item) => Turn::Yield(item),
      Next::End => Turn::End,
      Next::Pending => Turn::Pending,
    }
  }
}

/// The driver's side of one [`OpModel::poll`] call.
///
/// Operations start through it and results come back through it. Only the
/// driver creates one, and only lio's own operation types use it: a model
/// passes it on to the models it polls.
pub struct Cx<'a> {
  lio: &'a Lio,
  /// Where the model being polled is.
  at: At,
}

/// Where the model a [`Cx`] is for is.
#[derive(Clone, Copy)]
enum At {
  /// In this slot.
  Slot(u64),
  /// Not in a slot yet: this is its first poll. The slot is the one it
  /// will be given, once an operation it started has taken one.
  Nowhere(Option<u64>),
}

impl<'a> Cx<'a> {
  pub(crate) fn new(lio: &'a Lio, task: u64) -> Self {
    Self { lio, at: At::Slot(task) }
  }

  /// For a model's first poll, made before it has a slot.
  pub(crate) fn detached(lio: &'a Lio) -> Self {
    Self { lio, at: At::Nowhere(None) }
  }

  /// The driver running the current poll.
  #[inline]
  pub(crate) fn lio(&self) -> &'a Lio {
    self.lio
  }

  /// The slot a model polled without one will be given, if an operation
  /// it started has taken one.
  pub(crate) fn home(&self) -> Option<u64> {
    match self.at {
      At::Slot(_) => None,
      At::Nowhere(home) => home,
    }
  }

  /// Whether the model being polled was asked to stop.
  pub(crate) fn stopped(&self) -> bool {
    match self.at {
      At::Slot(task) => self.lio.is_stopped(task),
      // Nothing can ask yet: its consumer has no handle to it.
      At::Nowhere(_) => false,
    }
  }

  /// The result of the operation `ticket` stands for, once, when it has
  /// finished. Until then, the model being polled is the one polled again
  /// when it has.
  fn take_with_cancelled<T>(
    &mut self,
    ticket: &mut Ticket<T>,
  ) -> Option<(T, bool)> {
    match &mut ticket.kind {
      TicketKind::Done => None,
      TicketKind::Chain(_) => {
        // Polled through `Ticket::poll`.
        None
      }
      TicketKind::Single { op, lio, taken, done } => {
        // The backend performed it as it was offered.
        if let Some(out) = done.take() {
          assert!(!*taken, "a ticket's result was taken twice");
          *taken = true;
          return Some(out);
        }
        // A ticket names a slot of the driver it came from.
        if *taken || !lio.is(self.lio) {
          return None;
        }
        let waiter = match self.at {
          At::Slot(task) => {
            // Started while its model had no slot, and none was free: the
            // model has one now.
            if let OpRef::Unplaced(place) = op
              && let Some(place) = place.take()
            {
              // Taken below, if the backend finished it as it started.
              (*op, _) = self.lio.submit_op(task, place, false);
              assert!(
                !matches!(op, OpRef::Unplaced(_)),
                "an operation was started for a model in a slot, and not placed"
              );
            }
            task
          }
          At::Nowhere(_) => self.waiter(op)?,
        };
        // SAFETY: only `submit` makes a ticket, from the `OpRef` of an
        // operation whose result is `T`, and it was made on this driver.
        let out = unsafe { self.lio.take_op_with_cancelled::<T>(op, waiter) }?;
        *taken = true;
        Some(out)
      }
    }
  }

  /// Moves `state`, the memory one operation uses, into the driver, and
  /// submits the operation `action` builds from it.
  ///
  /// `complete` reads the result out of that same memory. The two are
  /// written together, at one call site per operation (see
  /// [`api::ops`](crate::api::ops)), so the result a ticket yields is always
  /// the result of the operation that was submitted for it.
  #[inline]
  pub(crate) fn submit<S: 'static, Out: 'static>(
    &mut self,
    state: S,
    action: ActionFn<S>,
    complete: CompleteFn<S, Out>,
  ) -> Ticket<Out> {
    self.submit_attempted(state, action, complete, false)
  }

  /// [`submit`](Self::submit) for an operation that owns everything it
  /// names: the backend is offered it first, and one it performs there
  /// never gets a slot.
  #[inline]
  pub(crate) fn submit_owned<Out: 'static>(
    &mut self,
    op: crate::backend::op::Op,
    action: ActionFn<Option<crate::backend::op::Op>>,
    complete: CompleteFn<Option<crate::backend::op::Op>, Out>,
  ) -> Ticket<Out> {
    let attempted = match self.lio.attempt(&op) {
      Attempt::Done(completion) => {
        // The operation is over, and so is its memory.
        drop(op);
        return Ticket::done(complete(&mut None, completion));
      }
      Attempt::Declined => true,
      Attempt::NotOffered => false,
    };
    self.submit_attempted(Some(op), action, complete, attempted)
  }

  /// [`submit`](Self::submit) for an operation whose `action` builds the
  /// same operation each time it is called: the backend is offered it
  /// first, where its memory is, and one it performs there never gets a
  /// slot. `action` is called again for one that does, on the memory's
  /// place in the slot.
  #[inline]
  pub(crate) fn submit_repeatable<S: 'static, Out: 'static>(
    &mut self,
    mut state: S,
    action: ActionFn<S>,
    complete: CompleteFn<S, Out>,
  ) -> Ticket<Out> {
    let attempt = match action(&mut state) {
      Action::Io(op) => self.lio.attempt(op.as_op()),
      Action::Sleep(_) => Attempt::NotOffered,
    };
    let attempted = match attempt {
      Attempt::Done(completion) => {
        return Ticket::done(complete(&mut state, completion));
      }
      Attempt::Declined => true,
      Attempt::NotOffered => false,
    };
    self.submit_attempted(state, action, complete, attempted)
  }

  /// The backend's answer to `op`, offered before it has a slot.
  #[inline]
  pub(crate) fn offer(&mut self, op: &crate::backend::op::Op) -> Attempt {
    self.lio.attempt(op)
  }

  /// [`submit`](Self::submit) for an operation the backend has already
  /// been offered, or not.
  #[inline]
  pub(crate) fn submit_offered<S: 'static, Out: 'static>(
    &mut self,
    state: S,
    action: ActionFn<S>,
    complete: CompleteFn<S, Out>,
    attempted: bool,
  ) -> Ticket<Out> {
    self.submit_attempted(state, action, complete, attempted)
  }

  /// A ticket for an operation that is over.
  #[inline]
  pub(crate) fn finished<Out>(&mut self, out: Out) -> Ticket<Out> {
    Ticket::done(out)
  }

  #[inline]
  fn submit_attempted<S: 'static, Out: 'static>(
    &mut self,
    state: S,
    action: ActionFn<S>,
    complete: CompleteFn<S, Out>,
    attempted: bool,
  ) -> Ticket<Out> {
    self.ticket(
      move |reg: &mut Registration, arena: &mut Arena, waiter| {
        reg.start_op(arena, state, action, complete, waiter)
      },
      attempted,
    )
  }

  /// [`submit`](Self::submit) for an operation that lends a buffer.
  ///
  /// `action` describes the buffer to the backend in the regions it is
  /// given, and `complete` gets those regions back to tell how much of each
  /// was used. They are part of the operation's memory but not of `state`:
  /// they are made in the driver, where they stay.
  ///
  /// The backend is offered the operation first, where it is: one it
  /// performs there never gets a slot. `action` is called again for one
  /// that does, on the memory's place in the slot, so it must build the
  /// same operation each time.
  #[inline]
  pub(crate) fn submit_lending<S: 'static, R: 'static, Out: 'static>(
    &mut self,
    mut state: S,
    action: LendFn<S, R>,
    complete: ReturnFn<S, R, Out>,
  ) -> Ticket<Out> {
    let mut regions = Regions::<R>::empty();
    let attempt = match action(&mut state, &mut regions) {
      Action::Io(op) => self.lio.attempt(op.as_op()),
      Action::Sleep(_) => Attempt::NotOffered,
    };
    let attempted = match attempt {
      Attempt::Done(completion) => {
        return Ticket::done(complete(&mut state, &regions, completion));
      }
      Attempt::Declined => true,
      Attempt::NotOffered => false,
    };
    self.ticket(
      move |reg: &mut Registration, arena: &mut Arena, waiter| {
        reg.start_lending_op(arena, state, action, complete, waiter)
      },
      attempted,
    )
  }

  #[inline]
  pub(crate) fn submit_direct<S: 'static, Out: 'static>(
    &mut self,
    state: S,
    build: DirectOpFn<S>,
    complete: CompleteFn<S, Out>,
  ) -> Ticket<Out> {
    self.ticket(
      move |reg: &mut Registration, arena: &mut Arena, waiter| {
        reg.start_direct_op(arena, state, build, complete, waiter)
      },
      false,
    )
  }

  #[inline]
  pub(crate) fn submit_chain<S: 'static, Out: 'static>(
    &mut self,
    state: S,
    build: ChainOpFn<S>,
    complete: CompleteFn<S, Out>,
  ) -> Ticket<Out> {
    self.ticket(
      move |reg: &mut Registration, arena: &mut Arena, waiter| {
        reg.start_chain_op(arena, state, build, complete, waiter)
      },
      false,
    )
  }

  #[inline]
  pub(crate) fn submit_chain_lending<S: 'static, R: 'static, Out: 'static>(
    &mut self,
    state: S,
    build: ChainLendFn<S, R>,
    complete: ReturnFn<S, R, Out>,
  ) -> Ticket<Out> {
    self.ticket(
      move |reg: &mut Registration, arena: &mut Arena, waiter| {
        reg.start_chain_lending_op(arena, state, build, complete, waiter)
      },
      false,
    )
  }

  #[inline]
  pub(crate) fn submit_multishot<S: 'static, Out: 'static>(
    &mut self,
    state: S,
    build: MultishotOpFn<S>,
    complete: CompleteFn<S, Out>,
  ) -> Ticket<Out> {
    self.ticket(
      move |reg: &mut Registration, arena: &mut Arena, waiter| {
        reg.start_multishot_op(arena, state, build, complete, waiter)
      },
      false,
    )
  }

  /// The model to poll when `op` is over: the one being polled. One that
  /// has no slot yet gets the slot of its first operation, which for that
  /// operation is its own.
  fn waiter(&self, op: &OpRef) -> Option<u64> {
    match (self.at, op) {
      (At::Slot(task), _) => Some(task),
      (At::Nowhere(Some(home)), _) => Some(home),
      (At::Nowhere(None), OpRef::At { id, .. }) => Some(*id),
      (At::Nowhere(None), _) => None,
    }
  }

  /// A ticket for what `place` starts. A result the backend produced as it
  /// started is taken here, so the ticket of an operation that is not over
  /// has nothing to look for until its model is polled again.
  #[inline]
  fn ticket<Out>(
    &mut self,
    place: impl PlaceOp,
    attempted: bool,
  ) -> Ticket<Out> {
    let (op, delivered) = match &mut self.at {
      At::Slot(task) => self.lio.submit_op(*task, place, attempted),
      At::Nowhere(home) => self.lio.submit_detached(home, place, attempted),
    };
    if delivered {
      let Some(waiter) = self.waiter(&op) else {
        unreachable!("driver: an operation was finished in no slot");
      };
      // SAFETY: `op` was just made by a submit on this driver of what
      // `place` starts, whose result is `Out`.
      let Some((out, cancelled)) =
        (unsafe { self.lio.take_op_with_cancelled::<Out>(&op, waiter) })
      else {
        unreachable!("driver: a result delivered at its submit is not there");
      };
      return Ticket::done_with_cancelled(out, cancelled);
    }
    // Only a ticket made with its result stands for an operation that is
    // over.
    assert!(
      !matches!(op, OpRef::Finished),
      "driver: an operation not delivered at its submit is over"
    );
    Ticket {
      kind: TicketKind::Single {
        op,
        lio: self.lio.downgrade(),
        taken: false,
        done: None,
      },
      _out: PhantomData,
    }
  }
}

/// Internal trait implemented by type-erased chain state machines driven by
/// [`Ticket::poll`].
pub(crate) trait ChainPoll<T> {
  fn poll_chain(&mut self, cx: &mut Cx<'_>) -> Step<T>;
}

const CHAIN_BUF_ALIGN: usize = 16;
const CHAIN_BUF_MIN_CAP: usize = 64;
const CHAIN_POOL_MAX: usize = 64;

#[inline]
fn chain_buf_layout(cap: usize) -> std::alloc::Layout {
  assert!(cap > 0);
  assert_eq!(cap % CHAIN_BUF_ALIGN, 0);
  let Ok(layout) = std::alloc::Layout::from_size_align(cap, CHAIN_BUF_ALIGN)
  else {
    unreachable!("chain buffer layout overflow");
  };
  layout
}

pub(crate) struct RawChainBuf {
  ptr: std::ptr::NonNull<u8>,
  cap: usize,
  alloc: AllocHandle,
}

impl RawChainBuf {
  fn alloc_in(min_size: usize, alloc: AllocHandle) -> Self {
    let cap = min_size.max(CHAIN_BUF_MIN_CAP).next_power_of_two();
    let layout = chain_buf_layout(cap);
    let ptr = match alloc.allocate(layout) {
      Ok(block) => block.cast::<u8>(),
      Err(AllocError) => oom(layout),
    };
    Self { ptr, cap, alloc }
  }

  pub(crate) fn dealloc(self) {
    let layout = chain_buf_layout(self.cap);
    // SAFETY: `self.ptr` was allocated with `layout` in `RawChainBuf::alloc_in`.
    unsafe { self.alloc.deallocate(self.ptr, layout) };
  }
}

pub(crate) struct ChainPool {
  bufs: Vec<RawChainBuf, AllocHandle>,
  alloc: AllocHandle,
  limit: usize,
}

impl ChainPool {
  #[cfg(test)]
  pub(crate) fn with_capacity(cap: usize) -> Self {
    Self::with_capacity_in(cap, AllocHandle::global())
  }

  pub(crate) fn with_capacity_in(cap: usize, alloc: AllocHandle) -> Self {
    Self {
      bufs: Vec::new_in(alloc.clone()),
      alloc,
      limit: cap.min(CHAIN_POOL_MAX),
    }
  }

  pub(crate) fn take(&mut self, min_size: usize) -> RawChainBuf {
    for idx in (0..self.bufs.len()).rev() {
      if self.bufs[idx].cap >= min_size {
        return self.bufs.swap_remove(idx);
      }
    }
    RawChainBuf::alloc_in(min_size, self.alloc.clone())
  }

  pub(crate) fn recycle(&mut self, buf: RawChainBuf) {
    if self.bufs.len() < self.limit {
      self.bufs.push(buf);
    } else {
      buf.dealloc();
    }
  }

  #[cfg(test)]
  pub(crate) fn len(&self) -> usize {
    self.bufs.len()
  }
}

impl Drop for ChainPool {
  fn drop(&mut self) {
    while let Some(buf) = self.bufs.pop() {
      buf.dealloc();
    }
  }
}

enum ChainBox<T> {
  Pooled {
    ptr: std::ptr::NonNull<dyn ChainPoll<T>>,
    cap: usize,
    alloc: AllocHandle,
    lio: WeakLio,
  },
  Boxed(Box<dyn ChainPoll<T>, AllocHandle>),
}

impl<T> ChainBox<T> {
  fn new_in<R: ChainPoll<T> + 'static>(lio: &Lio, runner: R) -> Self {
    let size = std::mem::size_of::<R>();
    let align = std::mem::align_of::<R>();
    if size == 0 || align > CHAIN_BUF_ALIGN {
      return Self::Boxed(Box::new_in(runner, lio.alloc_handle()));
    }
    let raw = lio.take_chain_buf(size);
    assert!(raw.cap >= size);
    let typed = raw.ptr.as_ptr().cast::<R>();
    // SAFETY: `raw.ptr` is non-null, aligned to `CHAIN_BUF_ALIGN` (>= `align`),
    // and valid for `raw.cap` (>= `size`) bytes.
    unsafe { typed.write(runner) };
    let dyn_ptr: *mut dyn ChainPoll<T> = typed;
    // SAFETY: `typed` was derived from `raw.ptr`, which is non-null.
    let ptr = unsafe { std::ptr::NonNull::new_unchecked(dyn_ptr) };
    Self::Pooled { ptr, cap: raw.cap, alloc: raw.alloc, lio: lio.downgrade() }
  }

  #[inline]
  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<T> {
    match self {
      // SAFETY: `ptr` points to a live, uniquely owned `ChainPoll<T>` until drop.
      Self::Pooled { ptr, .. } => unsafe { ptr.as_mut().poll_chain(cx) },
      Self::Boxed(boxed) => boxed.poll_chain(cx),
    }
  }
}

impl<T> Drop for ChainBox<T> {
  fn drop(&mut self) {
    let Self::Pooled { ptr, cap, alloc, lio } = self else {
      return;
    };
    struct FreeOnUnwind(Option<RawChainBuf>);
    impl Drop for FreeOnUnwind {
      fn drop(&mut self) {
        if let Some(buf) = self.0.take() {
          buf.dealloc();
        }
      }
    }
    let ptr = *ptr;
    let cap = *cap;
    let alloc = std::mem::take(alloc);
    let raw_ptr = ptr.cast::<u8>();
    let mut unwind_guard =
      FreeOnUnwind(Some(RawChainBuf { ptr: raw_ptr, cap, alloc }));
    // SAFETY: `ptr` points to an initialized `ChainPoll<T>` inside `raw_ptr`
    // and is dropped once here.
    unsafe { std::ptr::drop_in_place(ptr.as_ptr()) };
    let Some(buf) = unwind_guard.0.take() else {
      unreachable!("unwind guard always holds the buffer");
    };
    if let Some(lio) = lio.upgrade() {
      lio.recycle_chain_buf(buf);
    } else {
      buf.dealloc();
    }
  }
}

enum TicketKind<T> {
  Single {
    op: OpRef,
    lio: WeakLio,
    taken: bool,
    /// The result of an operation the backend performed as it was offered,
    /// paired with whether the completion was marked cancelled.
    done: Option<(T, bool)>,
  },
  Chain(ChainBox<T>),
  Done,
}

/// A receipt for a submitted operation or linked chain.
///
/// Its type parameter `T` is the result the operation or chain produces.
/// Poll it inside an [`OpModel::poll`] via [`Ticket::poll`] (typically with
/// [`ready!`](crate::ready)). Dropping a ticket before its result is taken
/// cancels any in-flight work; the driver keeps operation memory pinned until
/// the backend finishes with it.
#[must_use = "a ticket does nothing until polled; dropping it cancels the work"]
pub struct Ticket<T> {
  kind: TicketKind<T>,
  _out: PhantomData<fn() -> T>,
}

impl<T> Ticket<T> {
  /// A ticket for an operation that is over, with its result.
  #[inline]
  pub(crate) fn done(out: T) -> Self {
    Self::done_with_cancelled(out, false)
  }

  /// A ticket for an operation that is over, preserving whether it was
  /// cancelled.
  #[inline]
  pub(crate) fn done_with_cancelled(out: T, cancelled: bool) -> Self {
    Ticket {
      kind: TicketKind::Single {
        op: OpRef::Finished,
        lio: WeakLio::none(),
        taken: false,
        done: Some((out, cancelled)),
      },
      _out: PhantomData,
    }
  }

  #[inline]
  pub(crate) fn from_chain<R: ChainPoll<T> + 'static>(
    lio: &Lio,
    runner: R,
  ) -> Self {
    Ticket {
      kind: TicketKind::Chain(ChainBox::new_in(lio, runner)),
      _out: PhantomData,
    }
  }

  /// Takes an already-completed immediate result, if any.
  #[inline]
  pub(crate) fn take_done(&mut self) -> Option<T> {
    match &mut self.kind {
      TicketKind::Single { done, taken, .. } => {
        let (out, _) = done.take()?;
        *taken = true;
        Some(out)
      }
      _ => None,
    }
  }

  /// Requests early cancellation of an in-flight single operation without
  /// dropping the ticket (so the caller can still poll it to recover buffers).
  #[inline]
  pub(crate) fn cancel_in_flight(&self, cx: &Cx<'_>) {
    if let TicketKind::Single { op, lio, taken: false, done: None } = &self.kind
      && lio.is(cx.lio)
    {
      cx.lio.cancel_op(op);
    }
  }

  /// Polls this ticket for completion.
  ///
  /// # Panics
  ///
  /// Panics if polled after returning [`Step::Done`].
  pub fn poll(&mut self, cx: &mut Cx<'_>) -> Step<T> {
    match self.poll_with_cancelled(cx) {
      Step::Done((out, _)) => Step::Done(out),
      Step::Pending => Step::Pending,
    }
  }

  /// Like [`poll`](Self::poll), also returning whether the backend reported
  /// the completion as cancelled.
  pub(crate) fn poll_with_cancelled(
    &mut self,
    cx: &mut Cx<'_>,
  ) -> Step<(T, bool)> {
    match &mut self.kind {
      TicketKind::Single { .. } => match cx.take_with_cancelled(self) {
        Some(out) => {
          self.kind = TicketKind::Done;
          Step::Done(out)
        }
        None => Step::Pending,
      },
      TicketKind::Chain(chain) => match chain.poll(cx) {
        Step::Done(out) => {
          self.kind = TicketKind::Done;
          Step::Done((out, false))
        }
        Step::Pending => Step::Pending,
      },
      TicketKind::Done => panic!("ticket polled after completion"),
    }
  }
}

impl<T> OpModel for Ticket<T> {
  type Item = T;

  #[inline]
  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    Ticket::poll(self, cx)
  }
}

impl<T> Drop for Ticket<T> {
  fn drop(&mut self) {
    if let TicketKind::Single { op, lio, taken, .. } = &mut self.kind {
      if *taken {
        return;
      }
      // Without a driver there is nothing left to cancel.
      if let Some(lio) = lio.upgrade() {
        lio.drop_op(op);
      }
    }
  }
}

// ============================================================================
// Running a model
// ============================================================================

/// A running model.
///
/// Dropping the handle leaves the model running. [`cancel`](Self::cancel)
/// stops it.
pub struct Task {
  lio: WeakLio,
  spawned: Spawned,
}

impl Task {
  /// Drops the model. Operations it has in flight are cancelled, and no
  /// further item is delivered.
  pub fn cancel(self) {
    self.stop();
  }

  /// [`cancel`](Self::cancel) for a handle that cannot be consumed.
  pub(crate) fn stop(&self) {
    if let Some(lio) = self.lio.upgrade() {
      lio.cancel(&self.spawned);
    }
  }
}

/// Runs `model` on `lio`, calling `on_done` with its result.
///
/// The model moves into the driver, which polls it for the first time here
/// and then whenever one of its operations finishes, while `lio` runs.
/// Over the driver's capacity it starts once a slot is free.
pub(crate) fn spawn<M>(
  lio: &Lio,
  model: M,
  mut on_done: impl FnMut(M::Item) + 'static,
) -> Task
where
  M: OpModel + 'static,
{
  spawn_while(lio, model, move |item| {
    on_done(item);
    true
  })
}

/// Runs `stream` on `lio`, calling `on_item` with every item it produces.
///
/// As [`spawn`], for work that produces several items. It runs until it
/// ends or the handle cancels it.
pub(crate) fn spawn_stream<S>(
  lio: &Lio,
  stream: S,
  mut on_item: impl FnMut(S::Item) + 'static,
) -> Task
where
  S: OpStream + 'static,
{
  spawn_while(lio, Many(stream), move |item| {
    on_item(item);
    true
  })
}

/// Runs what a slot can run, until it is done or `on_item` returns `false`.
pub(crate) fn spawn_while<M>(
  lio: &Lio,
  model: M,
  on_item: impl FnMut(M::Item) -> bool + 'static,
) -> Task
where
  M: Drive + 'static,
{
  let mut on_item = on_item;
  // Polled here first: a model that is done once the backend has performed
  // what it started never needs a slot.
  match lio.trial(model, &mut on_item) {
    Trial::Finished => Task { lio: WeakLio::none(), spawned: Spawned::Done },
    Trial::Waiting(model, Some(home)) => Task {
      lio: lio.downgrade(),
      spawned: Lio::adopt(
        home,
        move |arena| Registration::running_task(arena, model, on_item),
        None,
      ),
    },
    Trial::Waiting(model, None) | Trial::Skipped(model) => {
      Task { lio: lio.downgrade(), spawned: lio.spawn(model, on_item) }
    }
  }
}

/// The future of a model: what an [`Io`](crate::api::Io) turns into. It
/// resolves to the model's first item.
///
/// The model starts on the first poll, or once the driver has a free slot.
/// Dropping the future cancels it.
pub struct Run<M: OpModel> {
  state: RunState<M>,
}

impl<M: OpModel> Run<M> {
  pub(crate) fn new(lio: Lio, model: M) -> Self {
    Self { state: RunState::Idle(lio, model) }
  }
}

enum RunState<M: OpModel> {
  Idle(Lio, M),
  /// In a driver slot, where its item waits for this future.
  Running(Task),
  /// Its model ended with no item: nothing will ever arrive.
  Empty,
  Done,
}

impl<M> Run<M>
where
  M: OpModel + Unpin + 'static,
{
  /// Starts the model of an idle future, which the driver has a slot for:
  /// polls it here first, and moves it into a slot if it has to wait.
  /// Returns what [`poll`](Future::poll) returns when that settles it.
  fn poll_idle(&mut self, cx: &mut Context<'_>) -> Option<Poll<M::Item>> {
    let RunState::Idle(lio, model) =
      std::mem::replace(&mut self.state, RunState::Done)
    else {
      unreachable!("a future that was idle is not");
    };
    // Polled here first: a model that is done once the backend has
    // performed what it started never needs a slot.
    let mut item = None;
    let skipped = match lio.trial(model, &mut |got| {
      item = Some(got);
      // One item is all a future takes.
      false
    }) {
      Trial::Finished => {
        return Some(match item {
          Some(item) => Poll::Ready(item),
          // A model that ended with no item leaves its future waiting.
          None => {
            self.state = RunState::Empty;
            Poll::Pending
          }
        });
      }
      Trial::Waiting(model, Some(home)) => {
        let spawned = Lio::adopt(
          home,
          move |arena| Registration::awaited_task(arena, model),
          Some(cx.waker()),
        );
        self.state = RunState::Running(Task { lio: lio.downgrade(), spawned });
        // The waker is in the slot.
        return Some(Poll::Pending);
      }
      Trial::Skipped(model) => Some(model),
      Trial::Waiting(model, None) => {
        let spawned = lio.spawn_awaited(model, cx.waker());
        self.state = RunState::Running(Task { lio: lio.downgrade(), spawned });
        None
      }
    };
    if let Some(model) = skipped {
      // Wait for a slot; the driver wakes us when one frees up.
      lio.wait_for_capacity(cx.waker());
      self.state = RunState::Idle(lio, model);
      return Some(Poll::Pending);
    }
    None
  }
}

impl<M> Future for Run<M>
where
  M: OpModel + Unpin + 'static,
{
  type Output = M::Item;

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<M::Item> {
    let this = &mut *self;
    if let RunState::Idle(..) = &this.state
      && let Some(settled) = this.poll_idle(cx)
    {
      return settled;
    }
    match &this.state {
      RunState::Running(task) => {
        // Without a driver nothing will ever arrive.
        let Some(lio) = task.lio.upgrade() else {
          return Poll::Pending;
        };
        // SAFETY: `task` was started by `spawn_awaited` on this driver for
        // `M`, and is dropped only by this future's `Drop`.
        let item =
          unsafe { lio.take_awaited::<M::Item>(&task.spawned, cx.waker()) };
        match item {
          Some(item) => {
            this.state = RunState::Done;
            Poll::Ready(item)
          }
          None => Poll::Pending,
        }
      }
      RunState::Empty => Poll::Pending,
      RunState::Idle(..) => unreachable!("an idle future was just started"),
      RunState::Done => panic!("model future polled after completion"),
    }
  }
}

impl<M: OpModel> Drop for Run<M> {
  fn drop(&mut self) {
    if let RunState::Running(task) = &self.state
      && let Some(lio) = task.lio.upgrade()
    {
      // SAFETY: as in `poll`. The state is `Running` only until the item
      // was taken, and this runs once.
      unsafe { lio.drop_awaited::<M::Item>(&task.spawned) };
    }
  }
}

// ============================================================================
// Leaves
// ============================================================================

/// One operation: not started, in flight, or finished.
///
/// Every operation type in [`api::ops`](crate::api::ops) is one of these
/// around what the operation was asked to do.
pub(crate) enum Leaf<Req, Out> {
  Idle(Req),
  InFlight(Ticket<Out>),
  Done,
}

impl<Req, Out> Leaf<Req, Out> {
  /// Starts the operation with `submit` on the first poll, then waits for
  /// its result.
  pub(crate) fn poll(
    &mut self,
    cx: &mut Cx<'_>,
    submit: impl FnOnce(&mut Cx<'_>, Req) -> Ticket<Out>,
  ) -> Step<Out> {
    let mut ticket = match std::mem::replace(self, Leaf::Done) {
      // A result the backend produced as it was submitted comes with the
      // ticket. Otherwise it is in flight, and this is polled again when it
      // is not.
      Leaf::Idle(request) => {
        let mut ticket = submit(cx, request);
        return match ticket.take_done() {
          Some(out) => Step::Done(out),
          None => {
            *self = Leaf::InFlight(ticket);
            Step::Pending
          }
        };
      }
      Leaf::InFlight(ticket) => ticket,
      Leaf::Done => panic!("operation polled after it was done"),
    };
    match cx.take_with_cancelled(&mut ticket) {
      Some((out, _)) => Step::Done(out),
      None => {
        *self = Leaf::InFlight(ticket);
        Step::Pending
      }
    }
  }
}

// ============================================================================
// Composites
// ============================================================================

/// Runs models at the same time and produces all their items, in order.
///
/// `T` is a tuple of 2 to 12 [`OpModel`]s. They are all polled in the same
/// call, so their operations are in flight together, and each is dropped
/// as soon as it is done. [`join!`](crate::join!) makes one ready to run.
///
/// ```
/// use lio::api;
/// use lio::model::Join;
///
/// let _: Join<(_, _, _)> = Join::new((api::nop(), api::nop(), api::nop()));
/// ```
#[must_use = "an operation does nothing until it is run or polled"]
pub struct Join<T: JoinModels> {
  state: T::State,
}

/// The models a [`Join`] runs: a tuple of 2 to 12 [`OpModel`]s.
///
/// Implemented for those tuples only.
pub trait JoinModels: JoinState {
  /// One item per model, in the same order.
  type Items;
}

/// What a [`Join`] keeps of its models while they run. Private, so only
/// the tuples here are [`JoinModels`].
trait JoinState {
  /// Each model while it runs, and its item once it is done.
  type State;

  fn start(self) -> Self::State;
}

impl<T: JoinModels> Join<T> {
  pub fn new(models: T) -> Self {
    Self { state: models.start() }
  }
}

/// Polls `model` if it is still running, and keeps its item once it is
/// done, dropping the model.
fn poll_side<M: OpModel>(
  (model, item): &mut (Option<M>, Option<M::Item>),
  cx: &mut Cx<'_>,
) {
  if let Some(running) = model
    && let Step::Done(done) = running.poll(cx)
  {
    *item = Some(done);
    *model = None;
  }
}

macro_rules! join_models {
  ($($model:ident $item:ident $i:tt),+) => {
    impl<$($model: OpModel),+> JoinState for ($($model,)+) {
      type State = ($((Option<$model>, Option<$model::Item>),)+);

      fn start(self) -> Self::State {
        ($((Some(self.$i), None),)+)
      }
    }

    impl<$($model: OpModel),+> JoinModels for ($($model,)+) {
      type Items = ($($model::Item,)+);
    }

    impl<$($model: OpModel),+> OpModel for Join<($($model,)+)> {
      type Item = ($($model::Item,)+);

      fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
        $(poll_side(&mut self.state.$i, cx);)+
        if !($(self.state.$i.1.is_some())&&+) {
          return Step::Pending;
        }
        let ($(Some($item),)+) = ($(self.state.$i.1.take(),)+) else {
          unreachable!("every model was done above");
        };
        Step::Done(($($item,)+))
      }
    }
  };
}

join_models!(A a 0, B b 1);
join_models!(A a 0, B b 1, C c 2);
join_models!(A a 0, B b 1, C c 2, D d 3);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4, F f 5);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4, F f 5, G g 6);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4, F f 5, G g 6, H h 7);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4, F f 5, G g 6, H h 7, I i 8);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4, F f 5, G g 6, H h 7, I i 8, J j 9);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4, F f 5, G g 6, H h 7, I i 8, J j 9, K k 10);
join_models!(A a 0, B b 1, C c 2, D d 3, E e 4, F f 5, G g 6, H h 7, I i 8, J j 9, K k 10, L l 11);

/// Runs models at the same time and produces all their items, in order,
/// as an [`Io`](crate::api::Io) of a [`Join`].
///
/// Takes 2 to 12 [`OpModel`]s: lio's operations, or models of your own.
///
/// ```
/// use lio::api;
///
/// # let lio = lio::Lio::new_with_backend(lio::backend::testing::ScriptedBackend::auto(0), 4).unwrap();
/// lio::join!(api::nop(), api::nop(), api::nop())
///   .with_lio(&lio)
///   .when_done(|(a, b, c)| {
///     a.unwrap();
///     b.unwrap();
///     c.unwrap();
///   });
/// while lio.try_run().unwrap() > 0 {}
/// ```
#[macro_export]
macro_rules! join {
  ($first:expr, $($rest:expr),+ $(,)?) => {
    $crate::api::run($crate::model::Join::new(($first, $($rest,)+)))
  };
}

#[cfg(test)]
mod chain_box_tests {
  use std::cell::Cell;
  use std::rc::Rc;

  use crate::Lio;
  use crate::backend::testing::ScriptedBackend;
  use crate::model::{
    CHAIN_BUF_MIN_CAP, ChainBox, ChainPoll, ChainPool, Cx, Step,
  };

  struct DummyRunner {
    value: u64,
    dropped: Rc<Cell<usize>>,
  }

  impl ChainPoll<u64> for DummyRunner {
    fn poll_chain(&mut self, _cx: &mut Cx<'_>) -> Step<u64> {
      Step::Done(self.value)
    }
  }

  impl Drop for DummyRunner {
    fn drop(&mut self) {
      self.dropped.set(self.dropped.get() + 1);
    }
  }

  struct ZstRunner;

  impl ChainPoll<u32> for ZstRunner {
    fn poll_chain(&mut self, _cx: &mut Cx<'_>) -> Step<u32> {
      Step::Done(7)
    }
  }

  #[repr(align(32))]
  struct OverAlignedRunner([u8; 32]);

  impl ChainPoll<u8> for OverAlignedRunner {
    fn poll_chain(&mut self, _cx: &mut Cx<'_>) -> Step<u8> {
      Step::Done(self.0[0])
    }
  }

  struct PanicOnDrop(u64);

  impl ChainPoll<()> for PanicOnDrop {
    fn poll_chain(&mut self, _cx: &mut Cx<'_>) -> Step<()> {
      let _ = self.0;
      Step::Pending
    }
  }

  impl Drop for PanicOnDrop {
    fn drop(&mut self) {
      panic!("boom on drop");
    }
  }

  #[test]
  fn chain_pool_reuses_and_bounds_buffers() {
    let mut pool = ChainPool::with_capacity(2);
    let a = pool.take(16);
    assert_eq!(a.cap, CHAIN_BUF_MIN_CAP);
    let addr = a.ptr.as_ptr() as usize;
    pool.recycle(a);

    let reused = pool.take(32);
    assert_eq!(reused.ptr.as_ptr() as usize, addr);

    let b = pool.take(256);
    let c = pool.take(128);
    pool.recycle(reused);
    pool.recycle(b);
    pool.recycle(c);
    assert_eq!(pool.bufs.len(), 2);
  }

  #[test]
  fn chain_box_recycles_on_drop_and_handles_dropped_driver() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 4).unwrap();
    let dropped = Rc::new(Cell::new(0));

    let first = ChainBox::new_in(
      &lio,
      DummyRunner { value: 42, dropped: dropped.clone() },
    );
    let first_addr = match &first {
      ChainBox::Pooled { ptr, .. } => ptr.as_ptr() as *const () as usize,
      ChainBox::Boxed(_) => panic!("expected pooled chain box"),
    };
    drop(first);
    assert_eq!(dropped.get(), 1);

    let second = ChainBox::new_in(
      &lio,
      DummyRunner { value: 99, dropped: dropped.clone() },
    );
    let second_addr = match &second {
      ChainBox::Pooled { ptr, .. } => ptr.as_ptr() as *const () as usize,
      ChainBox::Boxed(_) => panic!("expected pooled chain box"),
    };
    assert_eq!(second_addr, first_addr);

    drop(lio);
    drop(second);
    assert_eq!(dropped.get(), 2);
  }

  #[test]
  fn chain_box_falls_back_to_boxed_for_zst_and_over_aligned() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 4).unwrap();
    let zst = ChainBox::new_in(&lio, ZstRunner);
    assert!(matches!(zst, ChainBox::Boxed(_)));
    let aligned = ChainBox::new_in(&lio, OverAlignedRunner([5; 32]));
    assert!(matches!(aligned, ChainBox::Boxed(_)));
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn chain_box_frees_buffer_when_runner_drop_panics() {
    let lio = Lio::new_with_backend(ScriptedBackend::auto(0), 4).unwrap();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let boxed = ChainBox::new_in(&lio, PanicOnDrop(1));
      assert!(matches!(boxed, ChainBox::Pooled { .. }));
      drop(boxed);
    }));
    assert!(res.is_err());
  }

  struct AttemptNop {
    attempted: Rc<Cell<usize>>,
    started: Rc<Cell<usize>>,
  }

  impl crate::backend::IoBackend for AttemptNop {
    fn init(&mut self, _: usize) -> std::io::Result<()> {
      Ok(())
    }
    fn resource_close(&self) -> crate::api::resource::ResourceClose {
      crate::api::resource::ResourceClose::noop()
    }
    fn attempt(
      &mut self,
      op: crate::backend::Offered<'_>,
    ) -> crate::backend::Attempted {
      self.attempted.set(self.attempted.get() + 1);
      // SAFETY: `Op::Nop` borrows no memory.
      unsafe { op.finish(7) }
    }
    fn start(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: &mut crate::alloc::Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      self.started.set(self.started.get() + 1);
      op.refuse(-1)
    }
    fn cancel(
      &mut self,
      _: crate::backend::OpKey,
      _: &mut crate::backend::Done<'_>,
    ) {
    }
    fn wait(
      &mut self,
      _: Option<std::time::Duration>,
      _: &mut crate::backend::Done<'_>,
    ) -> std::io::Result<()> {
      Ok(())
    }
  }

  struct RepeatableNop;
  impl super::OpModel for RepeatableNop {
    type Item = isize;
    fn poll(&mut self, cx: &mut super::Cx<'_>) -> super::Step<Self::Item> {
      let mut ticket = cx.submit_repeatable(
        (),
        |_| crate::api::op::Action::nop(),
        |_, done| done.result(),
      );
      ticket.poll(cx)
    }
  }

  #[test]
  fn submit_repeatable_uses_attempt_fast_path_for_action_io() {
    let attempted = Rc::new(Cell::new(0));
    let started = Rc::new(Cell::new(0));
    let lio = Lio::new_with_backend(
      AttemptNop { attempted: attempted.clone(), started: started.clone() },
      2,
    )
    .unwrap();
    let got = Rc::new(Cell::new(0));
    let got_c = got.clone();
    let _task = super::spawn(&lio, RepeatableNop, move |v| got_c.set(v));
    assert_eq!(got.get(), 7);
    assert_eq!(attempted.get(), 1);
    assert_eq!(started.get(), 0);
  }
}
