//! The table of operations a backend has been given, and the contract a
//! backend implements against it.
//!
//! [`Tracked`] owns every operation from the moment it is pushed until it is
//! reported. A backend sees an operation once, in [`IoBackend::start`], and
//! from then on knows it by an [`OpKey`]. Reporting it is a call on [`Done`],
//! which is the table as a backend sees it.

use std::cell::UnsafeCell;
use std::io;
use std::rc::Rc;
use std::time::Duration;

use bumpalo::Bump;

use crate::api::resource::ResourceClose;
use crate::backend::op::{BorrowedOp, Op};

/// One finished operation: what [`Tracked::wait`] reports.
///
/// Only the table makes one, from an operation it holds, so a backend cannot
/// report an operation it was not given, or report one twice. It carries the
/// operation's lease: the driver frees the operation's memory once it has
/// read this.
#[derive(Debug)]
pub struct ProvidedSlab {
  buf: Box<[UnsafeCell<u8>]>,
}

impl ProvidedSlab {
  pub fn new_zeroed(len: usize) -> Self {
    assert!(len > 0, "provided buffer slab must be non-empty");
    let mut vec = Vec::with_capacity(len);
    vec.resize_with(len, || UnsafeCell::new(0));
    Self { buf: vec.into_boxed_slice() }
  }

  #[inline]
  pub fn as_ptr(&self) -> *mut u8 {
    UnsafeCell::raw_get(self.buf.as_ptr())
  }

  #[inline]
  pub fn byte_len(&self) -> usize {
    self.buf.len()
  }
}

#[derive(Debug)]
pub struct ProvidedBuf {
  slab: Rc<ProvidedSlab>,
  offset: usize,
  len: usize,
  buf_group: u16,
  buf_id: u16,
}

impl ProvidedBuf {
  /// # Safety
  /// The caller must guarantee that `offset..offset + len` in `slab` is
  /// initialized and will not be mutated while this `ProvidedBuf` is alive.
  pub unsafe fn new(
    slab: Rc<ProvidedSlab>,
    offset: usize,
    len: usize,
    buf_group: u16,
    buf_id: u16,
  ) -> Self {
    let Some(end) = offset.checked_add(len) else {
      panic!("provided buffer range overflow");
    };
    assert!(end <= slab.byte_len(), "provided buffer slice out of bounds");
    Self { slab, offset, len, buf_group, buf_id }
  }

  #[inline]
  pub fn as_slice(&self) -> &[u8] {
    // SAFETY: bounds were asserted in `new`, the slab stays alive via `Rc`,
    // and the creator guaranteed exclusive read access to `offset..offset+len`.
    unsafe {
      std::slice::from_raw_parts(self.slab.as_ptr().add(self.offset), self.len)
    }
  }

  #[inline]
  pub fn buf_group(&self) -> u16 {
    self.buf_group
  }

  #[inline]
  pub fn buf_id(&self) -> u16 {
    self.buf_id
  }

  #[inline]
  pub fn len(&self) -> usize {
    self.len
  }

  #[inline]
  pub fn is_empty(&self) -> bool {
    self.len == 0
  }
}

#[derive(Debug)]
pub struct OpCompleted {
  registration_id: u64,
  result: isize,
  cancelled: bool,
  more: bool,
  buf_id: Option<u16>,
  _keep: Keep,
}

impl OpCompleted {
  /// Non-negative for success, a negative errno for an error.
  #[inline]
  pub fn result(&self) -> isize {
    self.result
  }

  #[inline]
  pub fn registration_id(&self) -> u64 {
    self.registration_id
  }

  /// Whether the operation was stopped by a cancel.
  ///
  /// `false` for one that finished first, even after a cancel was asked
  /// for: it reports its own result.
  #[inline]
  pub fn is_cancelled(&self) -> bool {
    self.cancelled
  }

  /// Whether this is an intermediate completion of a multishot operation that
  /// remains in flight (e.g. `IORING_CQE_F_MORE`).
  #[inline]
  pub fn has_more(&self) -> bool {
    self.more
  }

  #[inline]
  pub fn buf_id(&self) -> Option<u16> {
    self.buf_id
  }
}

/// One share of the lifetime of an operation's memory.
///
/// The driver holds one. The table holds another while the operation is
/// with the backend, and the [`OpCompleted`] made for it holds that share
/// afterwards. The driver frees the model only when it holds the
/// last one.
///
/// Shares never leave the driver's thread: a backend that hands work to
/// another thread hands it an [`OpKey`].
#[derive(Clone, Debug)]
pub(crate) struct Keep {
  alive: std::rc::Rc<()>,
}

impl Keep {
  pub(crate) fn new() -> Self {
    Self { alive: std::rc::Rc::new(()) }
  }

  /// Another owner still has a copy.
  pub(crate) fn held_elsewhere(&self) -> bool {
    std::rc::Rc::strong_count(&self.alive) > 1
  }
}

/// The name a backend knows one started operation by.
///
/// It is plain data: it can be given to the kernel as `user_data` or sent to
/// a worker thread, and read back with [`from_u64`](Self::from_u64). Every
/// operation gets a new one, so a key that outlives its operation matches
/// nothing: reporting it is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OpKey(u64);

impl OpKey {
  #[inline]
  fn new(slot: u32, generation: u32) -> Self {
    Self((generation as u64) << 32 | slot as u64)
  }

  /// A small index no two operations in flight at once share, which is
  /// what [`PerOp`] indexes by. It is below the capacity the backend was
  /// initialized with, except for the few slots that replace one whose ids
  /// ran out.
  #[inline]
  pub fn slot(self) -> usize {
    self.0 as u32 as usize
  }

  #[inline]
  fn generation(self) -> u32 {
    (self.0 >> 32) as u32
  }

  #[inline]
  pub fn as_u64(self) -> u64 {
    self.0
  }

  /// A key read back from where [`as_u64`](Self::as_u64) was stored. Any
  /// value is accepted: one that names no operation matches nothing.
  #[inline]
  pub fn from_u64(raw: u64) -> Self {
    Self(raw)
  }
}

/// One operation the backend is being given and has not started.
///
/// [`IoBackend::start`] gets it and must turn it into a [`Started`]:
/// [`begin`](Self::begin) it, or [`refuse`](Self::refuse) it. It cannot be
/// kept for later: it borrows the operation for that call.
#[derive(Debug)]
pub struct Queued<'a> {
  key: OpKey,
  id: u64,
  /// Dropped when `start` returns, unless the backend takes it.
  op: &'a mut Op,
  /// The backend was offered it, and declined.
  attempted: bool,
}

/// One operation the backend is offered before it is started: it may
/// perform it there and then, if that takes no waiting.
///
/// [`IoBackend::attempt`] gets it and must turn it into an [`Attempted`]:
/// [`finish`](Self::finish) it, or [`decline`](Self::decline) it. There is
/// no key: an operation that is finished here was never in flight.
#[derive(Debug)]
pub struct Offered<'a> {
  op: &'a Op,
}

/// Proof that [`IoBackend::attempt`] dealt with the operation it was
/// offered. Only [`Offered::finish`] and [`Offered::decline`] make one.
#[derive(Debug)]
#[must_use]
pub struct Attempted(Option<isize>);

impl<'a> Offered<'a> {
  /// The operation. Its addresses are valid until `attempt` returns.
  #[inline]
  pub fn as_op(&self) -> &'a Op {
    self.op
  }

  /// Reports the operation as performed, with `result`: non-negative for
  /// success, a negative errno for an error.
  ///
  /// # Safety
  ///
  /// As for [`Done::complete`]: nothing uses an address copied from the
  /// operation any more, and `result` is what happened.
  #[inline]
  pub unsafe fn finish(self, result: isize) -> Attempted {
    Attempted(Some(result))
  }

  /// Leaves the operation to [`IoBackend::start`]: it would have to wait,
  /// or this backend performs nothing here.
  #[inline]
  pub fn decline(self) -> Attempted {
    Attempted(None)
  }
}

/// Proof that [`IoBackend::start`] dealt with the operation it was given.
/// Only [`Queued::begin`] and [`Queued::refuse`] make one.
#[derive(Debug)]
#[must_use]
pub struct Started(Outcome);

#[derive(Debug)]
enum Outcome {
  Begun,
  Refused(isize),
}

impl Started {
  /// Whether the operation was begun, and is the backend's to report.
  #[inline]
  pub fn began(&self) -> bool {
    matches!(self.0, Outcome::Begun)
  }
}

impl<'a> Queued<'a> {
  /// The id the driver knows the operation by. A backend has no use for it
  /// beyond naming the operation to a person: it reports by [`OpKey`].
  #[inline]
  pub fn id(&self) -> u64 {
    self.id
  }

  /// The operation, to look at. Its addresses are not to be used before
  /// [`begin`](Self::begin).
  #[inline]
  pub fn as_op(&self) -> &Op {
    self.op
  }

  /// Whether [`IoBackend::attempt`] was offered this operation and
  /// declined it: what it tried there need not be tried again.
  #[inline]
  pub fn was_attempted(&self) -> bool {
    self.attempted
  }

  /// Begins the operation: the [`Op`] to act on, and the key to report it
  /// by.
  ///
  /// From here until the backend reports the key through [`Done`], the
  /// memory the operation points to stays valid, and the operation is the
  /// backend's to report: exactly once, from this call or any later one.
  ///
  /// The [`Op`] is lent for the rest of the call to [`IoBackend::start`],
  /// and dropped when that returns, with the resources it holds open. A
  /// backend that finishes the operation later and needs the [`Op`] until
  /// then takes it: `std::mem::replace(op, Op::Nop)`.
  #[inline]
  pub fn begin(self) -> (Started, OpKey, &'a mut Op) {
    (Started(Outcome::Begun), self.key, self.op)
  }

  /// Reports the operation as failed before it was begun: the backend would
  /// not or could not start it. `result` is the error.
  ///
  /// # Panics
  ///
  /// If `result` is not negative: an operation that never ran has no
  /// success to report.
  #[inline]
  pub fn refuse(self, result: isize) -> Started {
    assert!(result < 0, "an operation that never ran reports an error");
    Started(Outcome::Refused(result))
  }
}

impl Entry {
  fn vacant() -> Self {
    Self { generation: 0, id: 0, keep: None }
  }
}

#[derive(Debug)]
struct Entry {
  /// Counts the operations this slot has held. Part of their keys.
  generation: u32,
  id: u64,
  /// The operation's lease, while the backend has it and has not reported
  /// it. `None` is a vacant slot.
  keep: Option<Keep>,
}

/// The table, as a backend sees it: where operations are reported.
///
/// A report names its operation by key. One for a key the table does not
/// hold as started (unknown, or reported already) is ignored.
#[derive(Debug)]
pub struct Done<'a> {
  entries: &'a mut [Entry],
  ready: &'a mut Vec<OpCompleted>,
  live: &'a mut usize,
}

impl Done<'_> {
  #[inline]
  fn report(
    &mut self,
    key: OpKey,
    result: isize,
    cancelled: bool,
    buf_id: Option<u16>,
  ) {
    let Some(entry) = self.entries.get_mut(key.slot()) else {
      return;
    };
    if entry.generation != key.generation() {
      return;
    }
    let Some(keep) = entry.keep.take() else {
      return;
    };
    // Paired with `Tracked::start`, which counted it in.
    assert!(*self.live > 0, "IoBackend: reported more operations than started");
    *self.live -= 1;
    self.ready.push(OpCompleted {
      registration_id: entry.id,
      result,
      cancelled,
      more: false,
      buf_id,
      _keep: keep,
    });
  }

  #[inline]
  fn report_more(&mut self, key: OpKey, result: isize, buf_id: Option<u16>) {
    let Some(entry) = self.entries.get_mut(key.slot()) else {
      return;
    };
    if entry.generation != key.generation() {
      return;
    }
    let Some(keep) = entry.keep.as_ref().cloned() else {
      return;
    };
    self.ready.push(OpCompleted {
      registration_id: entry.id,
      result,
      cancelled: false,
      more: true,
      buf_id,
      _keep: keep,
    });
  }

  /// Reports an intermediate completion of a multishot operation that remains
  /// in flight (`more == true`). The operation's lease stays in the table and
  /// `live` is unchanged; the backend must still report a final completion
  /// via [`complete`](Self::complete) or [`cancelled`](Self::cancelled).
  ///
  /// # Safety
  ///
  /// `result` is what happened for this intermediate event. The operation
  /// itself stays live and its buffers remain owned by the driver until the
  /// final report.
  #[inline]
  pub unsafe fn more(&mut self, key: OpKey, result: isize) {
    self.report_more(key, result, None);
  }

  /// # Safety
  /// Same contract as [`more`](Self::more), plus `buf_id` must identify a
  /// provided buffer released by this completion.
  #[inline]
  pub unsafe fn more_buf(&mut self, key: OpKey, result: isize, buf_id: u16) {
    self.report_more(key, result, Some(buf_id));
  }

  /// Reports the operation with `result`: non-negative for success, a
  /// negative errno for an error.
  ///
  /// # Safety
  ///
  /// - Nothing (this backend, the kernel, a worker thread) uses an address
  ///   copied from the operation's [`Op`] any more.
  /// - `result` is what happened. The driver reads it into the operation's
  ///   memory without checking: a non-negative result for an operation that
  ///   fills memory means that many bytes of it were written, and for one
  ///   that creates a resource it is a new descriptor or handle nothing else
  ///   owns, which [`IoBackend::resource_close`] closes.
  #[inline]
  pub unsafe fn complete(&mut self, key: OpKey, result: isize) {
    self.report(key, result, false, None);
  }

  /// # Safety
  /// Same contract as [`complete`](Self::complete), plus `buf_id` must
  /// identify a provided buffer released by this completion.
  #[inline]
  pub unsafe fn complete_buf(
    &mut self,
    key: OpKey,
    result: isize,
    buf_id: u16,
  ) {
    self.report(key, result, false, Some(buf_id));
  }

  /// Reports the operation as stopped by [`IoBackend::cancel`] before it
  /// finished. `result` is the error the platform has for that.
  ///
  /// # Safety
  ///
  /// Nothing uses an address copied from the operation's [`Op`] any more,
  /// and `result` is negative.
  #[inline]
  pub unsafe fn cancelled(&mut self, key: OpKey, result: isize) {
    assert!(result < 0, "IoBackend: a stopped operation reports an error");
    self.report(key, result, true, None);
  }

  /// How many reports wait for the driver to collect them. A backend that
  /// would block in [`IoBackend::wait`] uses this to see that it should
  /// not: something is ready already.
  #[inline]
  pub fn waiting(&self) -> usize {
    self.ready.len()
  }

  /// The reports that wait for the driver to collect them, oldest first.
  #[inline]
  pub fn reported(&self) -> &[OpCompleted] {
    self.ready
  }
}

/// State a backend keeps for each operation it has started, indexed by
/// [`OpKey::slot`].
///
/// Looking up a key that is not the one stored in its slot finds nothing, so
/// a stale key never reaches another operation's state.
#[derive(Debug)]
pub struct PerOp<T> {
  slots: Vec<Option<(OpKey, T)>>,
  len: usize,
}

impl<T> Default for PerOp<T> {
  fn default() -> Self {
    Self { slots: Vec::new(), len: 0 }
  }
}

impl<T> PerOp<T> {
  /// Room for the operations of a backend initialized with capacity `cap`.
  pub fn new(cap: usize) -> Self {
    let mut slots = Vec::new();
    slots.resize_with(cap, || None);
    Self { slots, len: 0 }
  }

  /// Stores `value` for `key`, and returns what the slot held: the state of
  /// an operation the backend reported without taking its state out.
  #[inline]
  pub fn insert(&mut self, key: OpKey, value: T) -> Option<T> {
    if key.slot() >= self.slots.len() {
      self.grow(key.slot());
    }
    let slot = &mut self.slots[key.slot()];
    let old = slot.replace((key, value));
    if old.is_none() {
      self.len += 1;
    }
    assert!(self.len <= self.slots.len(), "PerOp: counted more than it holds");
    old.map(|(_, value)| value)
  }

  /// Makes room for `slot`: one past the capacity this was made with.
  #[cold]
  #[inline(never)]
  fn grow(&mut self, slot: usize) {
    assert!(slot >= self.slots.len(), "PerOp: grown for a slot it has");
    self.slots.resize_with(slot + 1, || None);
  }

  #[inline]
  pub fn get(&self, key: OpKey) -> Option<&T> {
    match self.slots.get(key.slot()) {
      Some(Some((stored, value))) if *stored == key => Some(value),
      _ => None,
    }
  }

  #[inline]
  pub fn get_mut(&mut self, key: OpKey) -> Option<&mut T> {
    match self.slots.get_mut(key.slot()) {
      Some(Some((stored, value))) if *stored == key => Some(value),
      _ => None,
    }
  }

  #[inline]
  pub fn contains(&self, key: OpKey) -> bool {
    self.get(key).is_some()
  }

  /// Takes the state stored for `key` out.
  #[inline]
  pub fn take(&mut self, key: OpKey) -> Option<T> {
    let slot = self.slots.get_mut(key.slot())?;
    if !matches!(slot, Some((stored, _)) if *stored == key) {
      return None;
    }
    // Paired with `insert`, which counted the slot's state in.
    assert!(self.len > 0, "PerOp: holds state it did not count");
    self.len -= 1;
    slot.take().map(|(_, value)| value)
  }

  /// How many operations have state stored.
  #[inline]
  pub fn len(&self) -> usize {
    self.len
  }

  #[inline]
  pub fn is_empty(&self) -> bool {
    self.len == 0
  }

  /// The keys that have state stored, in slot order.
  pub fn keys(&self) -> impl Iterator<Item = OpKey> + '_ {
    self.slots.iter().flatten().map(|(key, _)| *key)
  }
}

/// How an operation links to the immediately following submission in a chain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkFlag {
  /// Independent submission (or tail of a chain).
  #[default]
  None,
  /// Soft link: next operation waits for this one and is cancelled if this one
  /// fails.
  Soft,
  /// Hard link: next operation waits for this one and still runs even if this
  /// one fails.
  Hard,
}

/// Broad operation category queried via [`IoBackend::can_link_op`] when
/// deciding whether a chain can run natively on a backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainOpKind {
  /// Standard file, socket, or descriptor-creating operation.
  Io,
  /// Path-based filesystem mutation (`unlinkat`, `mkdirat`, `renameat`).
  FsPath,
  /// Metadata query (`fstat`, `statat`).
  Stat,
}

/// Optional backend-level submission hints for direct descriptors and operation
/// chaining. Backends that do not support them ignore the hints and run via
/// [`IoBackend::start`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubmitHints {
  /// If `Some(slot)`, the operation's primary descriptor refers to direct
  /// table slot `slot`.
  pub fixed_fd: Option<u32>,
  /// If `Some(slot)`, the operation installs into or closes direct table slot
  /// `slot`.
  pub target_slot: Option<u32>,
  /// Link edge to the immediately following submission.
  pub link: LinkFlag,
  /// Whether this submission belongs to an ordered chain and must not execute
  /// out-of-order via a synchronous immediate fast path.
  pub chained: bool,
}

impl SubmitHints {
  /// Whether no hint is set that prevents using the plain `start` path.
  #[inline]
  pub const fn is_plain(self) -> bool {
    self.fixed_fd.is_none()
      && self.target_slot.is_none()
      && matches!(self.link, LinkFlag::None)
      && !self.chained
  }
}

/// Unified I/O backend trait: executes the operations the driver submits.
///
/// Designed for single-thread ownership (`&mut self`), dyn-compatible for
/// runtime backend selection via `Box<dyn IoBackend>`.
///
/// A backend is driven through a [`Tracked`], which owns the table of its
/// operations. [`Lio`](crate::Lio) holds one.
///
/// Contract:
/// - `init()` is called before anything else
/// - `start()` is called once per operation, as it is pushed. It may perform
///   the operation at once
/// - `wait()` hands whatever was started to the kernel, and reports what
///   has finished
///
/// # What an implementor promises
///
/// The trait is safe to implement. The driver frees an operation's buffers
/// once the operation is reported, and the two things it cannot check are
/// claimed where they are made, by calling an `unsafe` method of [`Done`]:
///
/// - reporting an operation says nothing (the backend, the kernel, a worker
///   thread) uses an address copied from its [`Op`] any more;
/// - [`Done::complete`] says the result is what happened.
///
/// An address copied from an [`Op`] may be used only between
/// [`Queued::begin`] and the report of the key that returned. That is the
/// rule the `unsafe` blocks of a backend answer to.
///
/// A backend never holds the right to report an operation, only its key.
/// The table ignores a key it does not hold as started, so a second report
/// does nothing. An operation that is never reported keeps its memory:
/// forgetting one is a leak, never a use after free.
///
/// # Shutdown
///
/// There is no method for it. When the driver is dropped it
/// [`cancel`](IoBackend::cancel)s everything it has not seen a completion
/// for and [`wait`](IoBackend::wait)s, for a bounded time, for those
/// completions. It then drops the backend if every operation was reported,
/// and leaks it, with the operations' memory, if one was not. A backend
/// whose `cancel` and `wait` keep their contracts shuts down correctly.
pub trait IoBackend {
  /// Initialize backend with capacity for `cap` concurrent operations.
  ///
  /// Pre-allocates all resources for zero-allocation runtime.
  /// Must be called once before any other methods.
  fn init(&mut self, cap: usize) -> io::Result<()>;

  /// How resources produced by this backend's completions are closed.
  ///
  /// [`ResourceClose::native`] closes them as OS descriptors or handles. A
  /// backend whose completions do not carry real OS resources (such as a
  /// simulation) must not return that, or dropping those resources would
  /// close unrelated descriptors of the process.
  fn resource_close(&self) -> ResourceClose;

  /// Performs an operation there and then, if that takes no waiting:
  /// [`finish`](Offered::finish) it, or [`decline`](Offered::decline) it.
  ///
  /// The driver offers an operation here before it gives it a place in
  /// the table. One that is finished costs none of that bookkeeping. One
  /// that is declined comes to [`start`](Self::start) next, where
  /// [`Queued::was_attempted`] says so.
  ///
  /// The operation's addresses are valid only until this returns, and it
  /// has no arena: what the backend needs to perform it lives on the stack.
  /// The default declines everything.
  #[inline]
  fn attempt(&mut self, op: Offered<'_>) -> Attempted {
    op.decline()
  }

  /// Takes one operation: [`begin`](Queued::begin) it, or
  /// [`refuse`](Queued::refuse) it.
  ///
  /// A begun operation may be performed here and reported through `done`
  /// right away, or handed to the kernel or a worker and reported from a
  /// later call. `step_bump` is the operation's own arena: what is
  /// allocated there stays in place until the operation is reported.
  ///
  /// Never more than the initialized capacity are begun and unreported at
  /// once.
  fn start(
    &mut self,
    op: Queued<'_>,
    step_bump: &mut Bump,
    done: &mut Done<'_>,
  ) -> Started;

  /// Asks the backend to finish a started operation early: its consumer is
  /// gone, or the driver is shutting down.
  ///
  /// The operation must still be reported exactly once, from this call or a
  /// later one: with [`Done::cancelled`], or with its own result if it
  /// finished first. Until then the memory its [`Op`] points to stays valid.
  ///
  /// `key` is always one the backend began and the table has not seen
  /// reported. The driver may ask again for an operation it already asked
  /// about.
  ///
  /// A backend may do nothing here only if every operation it accepts
  /// finishes on its own. One that may never complete (an accept, a read
  /// from an idle socket) would otherwise keep its slot forever, and its
  /// memory after the driver is gone.
  fn cancel(&mut self, key: OpKey, done: &mut Done<'_>);

  /// Wait for completions with optional timeout, and report them through
  /// `done`.
  ///
  /// - `None` = block until at least one operation is reported
  /// - `Some(ZERO)` = non-blocking poll
  /// - `Some(duration)` = wait up to duration
  ///
  /// [`Done::waiting`] counts reports the driver has not collected yet,
  /// from `start`, `cancel` or this call. A backend must not block while
  /// there are any.
  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Done<'_>,
  ) -> io::Result<()>;

  /// Whether this backend supports ring-local fixed file descriptors.
  #[inline]
  fn supports_direct_fds(&self) -> bool {
    false
  }

  /// Whether this backend supports native linked operation chains.
  #[inline]
  fn supports_chains(&self) -> bool {
    false
  }

  /// Whether this backend can natively link an operation of `kind` with the
  /// given outgoing `link` edge, `has_next` successor, and direct-descriptor
  /// usage while preserving portable cancel-on-error semantics.
  #[inline]
  fn can_link_op(
    &self,
    _kind: ChainOpKind,
    _link: LinkFlag,
    _has_next: bool,
    _uses_direct: bool,
  ) -> bool {
    self.supports_chains()
  }

  /// Whether this backend supports native multishot direct accept.
  #[inline]
  fn supports_multishot_accept(&self) -> bool {
    false
  }

  #[inline]
  fn supports_multishot_recv(&self) -> bool {
    false
  }

  #[inline]
  fn take_provided_buf(
    &mut self,
    _buf_group: u16,
    _buf_id: u16,
    _len: usize,
  ) -> Option<ProvidedBuf> {
    None
  }

  #[inline]
  fn return_provided_buf(&mut self, _buf_group: u16, _buf_id: u16) {}

  /// Allocates a free caller-managed direct descriptor slot, if available.
  #[inline]
  fn alloc_fixed_slot(&mut self) -> Option<u32> {
    None
  }

  /// Returns an unused (never opened or already closed) direct descriptor slot
  /// to the caller-managed pool.
  #[inline]
  fn release_fixed_slot(&mut self, _slot: u32) {}

  /// Schedules an asynchronous fire-and-forget direct close of `slot`,
  /// returning it to the pool once closed (if caller-managed).
  #[inline]
  fn close_fixed_slot(&mut self, _slot: u32) {}

  /// Ensures at least `len` contiguous chain submissions can be enqueued
  /// without flushing mid-chain. Returns `false` if the backend cannot
  /// accommodate `len` submissions in one chain.
  #[inline]
  fn reserve_chain(&mut self, _len: usize) -> bool {
    true
  }

  /// Like [`start`](Self::start), with optional [`SubmitHints`] for direct
  /// descriptors and operation chaining.
  #[inline]
  fn start_hinted(
    &mut self,
    op: Queued<'_>,
    hints: SubmitHints,
    step_bump: &mut Bump,
    done: &mut Done<'_>,
  ) -> Started {
    let _ = hints;
    self.start(op, step_bump, done)
  }
}

impl<B: IoBackend + ?Sized> IoBackend for Box<B> {
  #[inline]
  fn init(&mut self, cap: usize) -> io::Result<()> {
    (**self).init(cap)
  }

  #[inline]
  fn resource_close(&self) -> ResourceClose {
    (**self).resource_close()
  }

  #[inline]
  fn attempt(&mut self, op: Offered<'_>) -> Attempted {
    (**self).attempt(op)
  }

  #[inline]
  fn start(
    &mut self,
    op: Queued<'_>,
    step_bump: &mut Bump,
    done: &mut Done<'_>,
  ) -> Started {
    (**self).start(op, step_bump, done)
  }

  #[inline]
  fn cancel(&mut self, key: OpKey, done: &mut Done<'_>) {
    (**self).cancel(key, done)
  }

  #[inline]
  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Done<'_>,
  ) -> io::Result<()> {
    (**self).wait(timeout, done)
  }

  #[inline]
  fn supports_direct_fds(&self) -> bool {
    (**self).supports_direct_fds()
  }

  #[inline]
  fn supports_chains(&self) -> bool {
    (**self).supports_chains()
  }

  #[inline]
  fn can_link_op(
    &self,
    kind: ChainOpKind,
    link: LinkFlag,
    has_next: bool,
    uses_direct: bool,
  ) -> bool {
    (**self).can_link_op(kind, link, has_next, uses_direct)
  }

  #[inline]
  fn supports_multishot_accept(&self) -> bool {
    (**self).supports_multishot_accept()
  }

  #[inline]
  fn supports_multishot_recv(&self) -> bool {
    (**self).supports_multishot_recv()
  }

  #[inline]
  fn take_provided_buf(
    &mut self,
    buf_group: u16,
    buf_id: u16,
    len: usize,
  ) -> Option<ProvidedBuf> {
    (**self).take_provided_buf(buf_group, buf_id, len)
  }

  #[inline]
  fn return_provided_buf(&mut self, buf_group: u16, buf_id: u16) {
    (**self).return_provided_buf(buf_group, buf_id)
  }

  #[inline]
  fn alloc_fixed_slot(&mut self) -> Option<u32> {
    (**self).alloc_fixed_slot()
  }

  #[inline]
  fn release_fixed_slot(&mut self, slot: u32) {
    (**self).release_fixed_slot(slot)
  }

  #[inline]
  fn close_fixed_slot(&mut self, slot: u32) {
    (**self).close_fixed_slot(slot)
  }

  #[inline]
  fn reserve_chain(&mut self, len: usize) -> bool {
    (**self).reserve_chain(len)
  }

  #[inline]
  fn start_hinted(
    &mut self,
    op: Queued<'_>,
    hints: SubmitHints,
    step_bump: &mut Bump,
    done: &mut Done<'_>,
  ) -> Started {
    (**self).start_hinted(op, hints, step_bump, done)
  }
}

/// A backend, and the table of the operations it has been given.
///
/// This is how a backend is driven: by [`Lio`](crate::Lio), and by anything
/// that uses one without it (contract tests, benchmarks).
///
/// An operation is named by the id it was pushed with. The low 32 bits of
/// that id are its slot, which must not be in use by another operation that
/// has not been reported, and should be small: the table is indexed by it.
/// The ids `Lio` uses are made that way, and small numbers are too.
///
/// - [`push`](Self::push) gives the backend an operation, which may finish
///   it there and then.
/// - [`cancel`](Self::cancel) asks the backend to finish one early.
/// - [`wait`](Self::wait) collects what was reported.
pub struct Tracked<B> {
  // Before the table: a backend that stops its work when dropped may still
  // touch what it allocated in the arenas.
  backend: B,
  entries: Vec<Entry>,
  /// One per slot: the step arena of the operation there.
  arenas: Vec<Bump>,
  cap: usize,
  /// Operations started, and not reported.
  live: usize,
  /// Reported, and not collected by `wait` yet.
  ready: Vec<OpCompleted>,
}

impl<B: IoBackend> Tracked<B> {
  /// Wraps `backend`. [`init`](Self::init) comes next.
  pub fn new(backend: B) -> Self {
    Self {
      backend,
      entries: Vec::new(),
      arenas: Vec::new(),
      cap: 0,
      live: 0,
      ready: Vec::new(),
    }
  }

  /// Initializes the backend and the table for `cap` operations at once.
  ///
  /// # Panics
  ///
  /// If an operation is in flight: its lease is in the table, and the
  /// backend may be using its memory.
  pub fn init(&mut self, cap: usize) -> io::Result<()> {
    assert!(
      self.live == 0,
      "IoBackend: initialized with {} operations in flight",
      self.live
    );
    self.backend.init(cap)?;
    self.entries.clear();
    self.entries.resize_with(cap, Entry::vacant);
    self.arenas.clear();
    self.arenas.resize_with(cap, Bump::new);
    self.cap = cap;
    self.live = 0;
    self.ready = Vec::with_capacity(cap);
    Ok(())
  }

  /// Takes the table apart: the backend, and the step arenas.
  ///
  /// The driver puts operations' memory in the arenas, so it drops them
  /// after its registrations, and the backend before both.
  pub(crate) fn into_parts(self) -> (B, Vec<Bump>) {
    (self.backend, self.arenas)
  }

  /// The backend.
  #[inline]
  pub fn backend(&self) -> &B {
    &self.backend
  }

  /// The backend, to reach what it offers beyond [`IoBackend`]. Its
  /// operations are driven through this table only.
  #[inline]
  pub fn backend_mut(&mut self) -> &mut B {
    &mut self.backend
  }

  /// How many operations are started, and not reported.
  #[inline]
  pub fn in_flight(&self) -> usize {
    self.live
  }

  /// Whether nothing is started and no report waits to be collected: a
  /// wait would have nothing to bring.
  #[inline]
  pub(crate) fn is_idle(&self) -> bool {
    self.live == 0 && self.ready.is_empty()
  }

  /// The slot of `id`, with room made for it in the table.
  #[inline]
  fn slot_of(&mut self, id: u64) -> usize {
    let slot = id as u32 as usize;
    if slot >= self.entries.len() {
      self.grow(slot);
    }
    // Every slot has its entry and its arena.
    assert_eq!(self.entries.len(), self.arenas.len());
    slot
  }

  /// Makes room for `slot`: one past the capacity, which the driver uses in
  /// place of a slot whose ids ran out.
  #[cold]
  #[inline(never)]
  fn grow(&mut self, slot: usize) {
    assert!(slot >= self.entries.len(), "IoBackend: grown for a slot it has");
    self.entries.resize_with(slot + 1, Entry::vacant);
    self.arenas.resize_with(slot + 1, Bump::new);
  }

  /// The step arena of the slot of `id`.
  ///
  /// The driver puts an operation's memory there before it pushes it, and
  /// resets it before the next operation in that slot.
  #[inline]
  pub(crate) fn arena(&mut self, id: u64) -> &mut Bump {
    let slot = self.slot_of(id);
    &mut self.arenas[slot]
  }

  /// Gives the backend an operation borrowed from a model the driver has
  /// pinned. The backend may report it before this returns: see
  /// [`take_started`](Self::take_started).
  ///
  /// The driver calls this while it borrows the operation's memory to build
  /// the action, and does not move or drop that memory while `keep` is held
  /// elsewhere. That is what lets the borrow end here.
  #[inline]
  pub(crate) fn push_model(
    &mut self,
    id: u64,
    op: BorrowedOp<'_>,
    keep: Keep,
    attempted: bool,
  ) {
    let slot = self.claim(id);
    self.start_with_hints(slot, op, SubmitHints::default(), keep, attempted);
  }

  #[inline]
  pub(crate) fn push_model_hinted(
    &mut self,
    id: u64,
    op: BorrowedOp<'_>,
    hints: SubmitHints,
    keep: Keep,
    attempted: bool,
  ) {
    let slot = self.claim(id);
    self.start_with_hints(slot, op, hints, keep, attempted);
  }

  /// Offers the backend an operation before it has a place here. Returns
  /// its result if the backend performed it.
  ///
  /// `op` borrows the operation's memory for this call only.
  #[inline]
  pub(crate) fn attempt(&mut self, op: &Op) -> Option<isize> {
    self.backend.attempt(Offered { op }).0
  }

  /// Checks that operation `id` may start, and returns its slot.
  #[inline]
  fn claim(&mut self, id: u64) -> usize {
    // One the backend finished still counts until its report is collected.
    let final_ready = self.ready.iter().filter(|c| !c.more).count();
    assert!(
      self.live + final_ready < self.cap,
      "IoBackend capacity exceeded: attempted to start more than {} operations",
      self.cap
    );
    let slot = self.slot_of(id);
    let entry = &mut self.entries[slot];
    assert!(
      entry.keep.is_none(),
      "IoBackend: pushed operation {id} while operation {} is still in flight \
       in its slot",
      entry.id
    );
    entry.id = id;
    slot
  }

  /// Hands the backend the operation of a slot that was just claimed.
  #[inline]
  fn start_with_hints(
    &mut self,
    slot: usize,
    op: BorrowedOp<'_>,
    hints: SubmitHints,
    keep: Keep,
    attempted: bool,
  ) {
    let Self { backend, entries, arenas, ready, live, cap } = self;
    let entry = &mut entries[slot];
    // Paired with `claim`: the slot holds no operation in flight.
    assert!(entry.keep.is_none());
    *live += 1;
    assert!(*live <= *cap, "IoBackend: more operations in flight than room");
    entry.generation = entry.generation.wrapping_add(1);
    // From here on it is the backend's, unless the backend refuses it. One
    // the backend panics on stays that way: its memory is kept.
    entry.keep = Some(keep);
    let key = OpKey::new(slot as u32, entry.generation);
    let id = entry.id;
    // Moved, not cloned: the operation was built for this push. What the
    // backend does not take goes when this returns, with the resources it
    // holds.
    let mut op = op.into_op();
    let queued = Queued { key, id, op: &mut op, attempted };
    let mut done = Done { entries: &mut entries[..], ready, live };
    let started = if hints.is_plain() {
      backend.start(queued, &mut arenas[slot], &mut done)
    } else {
      backend.start_hinted(queued, hints, &mut arenas[slot], &mut done)
    };
    if let Outcome::Refused(result) = started.0 {
      // The backend never had the key, so it cannot have reported it.
      done.report(key, result, false, None);
      // So this report is the one `take_started` finds.
      assert!(entries[slot].keep.is_none());
      assert_eq!(ready.last().map(OpCompleted::registration_id), Some(id));
    }
  }

  /// The report of operation `id`, if the backend finished it as it was
  /// pushed: the driver hands that result on at once, without a wait.
  ///
  /// Only the last report is looked at, so this is for the caller of the
  /// push that just returned.
  #[inline]
  pub(crate) fn take_started(&mut self, id: u64) -> Option<OpCompleted> {
    if self.ready.last()?.registration_id != id {
      return None;
    }
    self.ready.pop()
  }

  /// Gives the backend an operation whose buffers the caller keeps alive
  /// itself. The backend may report it before this returns.
  ///
  /// Contract tests use this. [`Lio`](crate::Lio) does not: it submits the
  /// model it owns.
  ///
  /// # Safety
  ///
  /// The addresses in `op` stay allocated and unmoved, and nothing but the
  /// backend mutates them, until the [`OpCompleted`] for `id` was dropped.
  /// Dropping this `Tracked` first ends that only as far as the backend's
  /// own `Drop` stops its work, which the backends in
  /// [`impls`](crate::backend::impls) do.
  ///
  /// # Panics
  ///
  /// If as many operations as the capacity are in flight already, or the
  /// slot of `id` holds one of them.
  pub unsafe fn push(&mut self, id: u64, op: BorrowedOp<'_>) {
    // Checked first: the arena of a slot that is in use holds what the
    // backend lowered for the operation there.
    let slot = self.claim(id);
    self.arenas[slot].reset();
    self.start_with_hints(slot, op, SubmitHints::default(), Keep::new(), false);
  }

  /// Asks for operation `id` to finish early.
  ///
  /// It is the backend's to stop: see [`IoBackend::cancel`]. Anything else
  /// (unknown, or reported already) is left alone.
  pub fn cancel(&mut self, id: u64) {
    let slot = id as u32 as usize;
    let Some(entry) = self.entries.get_mut(slot) else {
      return;
    };
    if entry.id != id || entry.keep.is_none() {
      return;
    }
    let key = OpKey::new(slot as u32, entry.generation);
    let mut done = Done {
      entries: &mut self.entries,
      ready: &mut self.ready,
      live: &mut self.live,
    };
    self.backend.cancel(key, &mut done);
  }

  /// Waits for the backend, then moves everything reported so far into
  /// `completed`, which is cleared first.
  ///
  /// What was reported is moved even when the backend fails, so those
  /// operations are not lost.
  pub fn wait(
    &mut self,
    timeout: Option<Duration>,
    completed: &mut Vec<OpCompleted>,
  ) -> io::Result<()> {
    completed.clear();
    // What was reported since the last wait is in `ready`: the backend
    // reports the rest straight into `completed`.
    std::mem::swap(completed, &mut self.ready);
    assert!(self.ready.is_empty(), "collected reports are not kept twice");
    let mut done = Done {
      entries: &mut self.entries,
      ready: completed,
      live: &mut self.live,
    };
    self.backend.wait(timeout, &mut done)
  }

  /// Queues a completion for an operation the table does not hold, to test
  /// what the driver does with one.
  #[cfg(test)]
  pub(crate) fn forge(&mut self, id: u64, result: isize) {
    self.ready.push(OpCompleted {
      registration_id: id,
      result,
      cancelled: false,
      more: false,
      buf_id: None,
      _keep: Keep::new(),
    });
  }
}

impl<B> std::fmt::Debug for Tracked<B> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Tracked")
      .field("capacity", &self.entries.len())
      .field("ready", &self.ready.len())
      .finish_non_exhaustive()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Begins every operation, and panics on the one named.
  #[derive(Default)]
  struct Fussy {
    panic_on: Option<u64>,
    begun: Vec<(u64, OpKey)>,
  }

  impl IoBackend for Fussy {
    fn init(&mut self, _: usize) -> io::Result<()> {
      Ok(())
    }
    fn resource_close(&self) -> ResourceClose {
      ResourceClose::noop()
    }
    fn start(
      &mut self,
      op: Queued<'_>,
      _: &mut Bump,
      _: &mut Done<'_>,
    ) -> Started {
      let id = op.id();
      assert!(self.panic_on != Some(id), "fussy about {id}");
      let (started, key, _) = op.begin();
      self.begun.push((id, key));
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

  fn tracked(cap: usize) -> Tracked<Fussy> {
    let mut io = Tracked::new(Fussy::default());
    assert!(io.init(cap).is_ok());
    io
  }

  fn push(io: &mut Tracked<Fussy>, id: u64) {
    // SAFETY: a nop has no addresses.
    unsafe { io.push(id, BorrowedOp::nop()) };
  }

  fn collect(io: &mut Tracked<Fussy>) -> Vec<(u64, isize, bool)> {
    let mut completed = Vec::new();
    assert!(io.wait(Some(Duration::ZERO), &mut completed).is_ok());
    completed
      .iter()
      .map(|done| (done.registration_id(), done.result(), done.is_cancelled()))
      .collect()
  }

  #[test]
  fn a_key_packs_its_slot_and_survives_the_kernel() {
    let key = OpKey::new(7, 3);
    assert_eq!((key.slot(), key.generation()), (7, 3));
    assert_eq!(OpKey::from_u64(key.as_u64()), key);
    assert_ne!(OpKey::new(7, 4), key, "the slot's next operation");
  }

  #[test]
  fn operations_are_started_in_push_order_and_counted() {
    let mut io = tracked(4);
    for id in [2, 0, 3] {
      push(&mut io, id);
    }
    assert_eq!(io.in_flight(), 3);
    let ids: Vec<u64> = io.backend().begun.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [2, 0, 3]);
    assert_eq!(io.backend().begun.len(), 3, "each is started once");
  }

  #[test]
  fn a_cancel_goes_to_the_backend_for_an_operation_it_has() {
    let mut io = tracked(4);
    push(&mut io, 1);
    push(&mut io, 2);
    io.cancel(1);
    io.cancel(2);
    io.cancel(3); // Unknown.
    assert_eq!(collect(&mut io), [(1, -1, true), (2, -1, true)]);
    assert_eq!(io.in_flight(), 0);
    io.cancel(1);
    assert!(collect(&mut io).is_empty(), "a reported operation is left alone");
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn pushing_an_id_in_flight_leaves_its_arena_alone() {
    let mut io = tracked(2);
    push(&mut io, 1);
    let at = |io: &mut Tracked<Fussy>| io.arena(1).alloc(7u64) as *mut u64;
    let first = at(&mut io);
    let again = std::panic::AssertUnwindSafe(|| push(&mut io, 1));
    assert!(std::panic::catch_unwind(again).is_err());
    assert_ne!(at(&mut io), first, "what was allocated there is still there");
    assert_eq!(io.in_flight(), 1);

    // A vacant slot's arena is reset for the operation pushed into it.
    io.cancel(1);
    assert_eq!(collect(&mut io).len(), 1);
    push(&mut io, 1);
    assert_eq!(at(&mut io), first);
  }

  #[test]
  fn a_stale_key_does_not_report_the_slot_s_next_operation() {
    let mut io = tracked(2);
    push(&mut io, 1);
    let (_, stale) = io.backend().begun[0];
    io.cancel(1);
    assert_eq!(collect(&mut io), [(1, -1, true)]);

    // The slot's next operation is with the backend when the old key is
    // reported again.
    push(&mut io, 1);
    let mut completed = Vec::new();
    let mut done = Done {
      entries: &mut io.entries,
      ready: &mut completed,
      live: &mut io.live,
    };
    // SAFETY: a nop has no addresses, and 0 is what a nop does.
    unsafe { done.complete(stale, 0) };
    assert!(completed.is_empty(), "the stale key names nothing");
    assert_eq!(io.in_flight(), 1);

    let (_, current) = io.backend().begun[1];
    assert_ne!(current, stale);
    io.cancel(1);
    assert_eq!(collect(&mut io), [(1, -1, true)]);
  }

  #[test]
  fn the_table_prints_what_it_holds() {
    let mut io = tracked(4);
    push(&mut io, 1);
    push(&mut io, 2);
    push(&mut io, 3);
    io.cancel(1);
    let printed = format!("{io:?}");
    assert!(printed.contains("capacity: 4"), "{printed}");
    assert!(printed.contains("ready: 1"), "{printed}");
  }

  #[test]
  fn a_cancel_names_the_operation_by_its_whole_id() {
    let mut io = tracked(4);
    push(&mut io, 1);
    // Same slot, another generation of the driver's id.
    io.cancel(1 | 1 << 32);
    assert!(collect(&mut io).is_empty());
    assert_eq!(io.in_flight(), 1);
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn an_operation_the_backend_panicked_on_keeps_its_memory() {
    let mut io = tracked(4);
    io.backend_mut().panic_on = Some(2);
    push(&mut io, 1);
    let panics = std::panic::AssertUnwindSafe(|| push(&mut io, 2));
    assert!(std::panic::catch_unwind(panics).is_err());
    push(&mut io, 3);
    let ids: Vec<u64> = io.backend().begun.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [1, 3], "the one it panicked on is not offered again");
    assert_eq!(io.in_flight(), 3, "and stays unreported: its memory is kept");
  }

  #[test]
  fn the_table_makes_room_for_a_slot_past_its_capacity() {
    let mut io = tracked(1);
    push(&mut io, 5);
    let (_, key) = io.backend().begun[0];
    assert_eq!(key.slot(), 5);
    io.cancel(5);
    assert_eq!(collect(&mut io), [(5, -1, true)]);
  }

  #[test]
  fn per_op_state_is_found_only_by_the_key_it_was_stored_for() {
    let mut state = PerOp::new(2);
    let (first, next) = (OpKey::new(1, 1), OpKey::new(1, 2));
    assert!(state.is_empty());
    assert_eq!(state.insert(first, 'a'), None);
    assert_eq!((state.len(), state.contains(first)), (1, true));
    assert!(!state.is_empty());
    assert!(!state.contains(next));
    assert_eq!(state.get(next), None, "a stale key finds nothing");
    assert_eq!(state.get_mut(next), None);
    assert_eq!(state.take(next), None);
    assert_eq!(state.get(first), Some(&'a'));
    if let Some(value) = state.get_mut(first) {
      *value = 'b';
    }

    // The slot's next operation replaces what was left there.
    assert_eq!(state.insert(next, 'c'), Some('b'));
    assert_eq!(state.len(), 1);
    assert_eq!(state.take(first), None);
    assert_eq!(state.take(next), Some('c'));
    assert!(state.is_empty());
    assert_eq!(state.take(OpKey::new(9, 1)), None, "past the capacity");
  }

  #[test]
  fn per_op_state_grows_and_lists_its_keys_in_slot_order() {
    let mut state = PerOp::default();
    let keys = [OpKey::new(4, 1), OpKey::new(0, 1), OpKey::new(2, 7)];
    for (value, key) in keys.into_iter().enumerate() {
      state.insert(key, value);
    }
    assert_eq!(state.len(), 3);
    assert_eq!(state.keys().collect::<Vec<_>>(), [keys[1], keys[2], keys[0]]);
    assert_eq!(state.take(keys[0]), Some(0));
    assert_eq!(state.keys().collect::<Vec<_>>(), [keys[1], keys[2]]);
  }

  #[test]
  fn submit_hints_is_plain_checks_every_field() {
    assert!(SubmitHints::default().is_plain());
    assert!(
      !SubmitHints { fixed_fd: Some(0), ..Default::default() }.is_plain()
    );
    assert!(
      !SubmitHints { target_slot: Some(0), ..Default::default() }.is_plain()
    );
    assert!(
      !SubmitHints { link: LinkFlag::Soft, ..Default::default() }.is_plain()
    );
    assert!(
      !SubmitHints { link: LinkFlag::Hard, ..Default::default() }.is_plain()
    );
    assert!(!SubmitHints { chained: true, ..Default::default() }.is_plain());
  }

  #[derive(Default)]
  struct CapsLog {
    released: Vec<u32>,
    closed: Vec<u32>,
    returned: Vec<(u16, u16)>,
  }

  struct Caps {
    direct: bool,
    chains: bool,
    multishot: bool,
    multishot_recv: bool,
    slot: Option<u32>,
    reserve: bool,
    slab: Rc<ProvidedSlab>,
    log: std::rc::Rc<std::cell::RefCell<CapsLog>>,
  }

  impl IoBackend for Caps {
    fn init(&mut self, _: usize) -> io::Result<()> {
      Ok(())
    }
    fn resource_close(&self) -> ResourceClose {
      ResourceClose::noop()
    }
    fn start(
      &mut self,
      op: Queued<'_>,
      _: &mut Bump,
      _: &mut Done<'_>,
    ) -> Started {
      op.begin().0
    }
    fn cancel(&mut self, _: OpKey, _: &mut Done<'_>) {}
    fn wait(
      &mut self,
      _: Option<Duration>,
      _: &mut Done<'_>,
    ) -> io::Result<()> {
      Ok(())
    }
    fn supports_direct_fds(&self) -> bool {
      self.direct
    }
    fn supports_chains(&self) -> bool {
      self.chains
    }
    fn supports_multishot_accept(&self) -> bool {
      self.multishot
    }
    fn supports_multishot_recv(&self) -> bool {
      self.multishot_recv
    }
    fn take_provided_buf(
      &mut self,
      buf_group: u16,
      buf_id: u16,
      len: usize,
    ) -> Option<ProvidedBuf> {
      if !self.multishot_recv {
        return None;
      }
      // SAFETY: test slab is zero-initialized and never mutated concurrently.
      Some(unsafe {
        ProvidedBuf::new(Rc::clone(&self.slab), 0, len, buf_group, buf_id)
      })
    }
    fn return_provided_buf(&mut self, buf_group: u16, buf_id: u16) {
      self.log.borrow_mut().returned.push((buf_group, buf_id));
    }
    fn alloc_fixed_slot(&mut self) -> Option<u32> {
      self.slot
    }
    fn release_fixed_slot(&mut self, slot: u32) {
      self.log.borrow_mut().released.push(slot);
    }
    fn close_fixed_slot(&mut self, slot: u32) {
      self.log.borrow_mut().closed.push(slot);
    }
    fn reserve_chain(&mut self, _: usize) -> bool {
      self.reserve
    }
  }

  #[test]
  fn default_and_boxed_backend_capabilities_forward_accurately() {
    let mut default_backend = Fussy::default();
    assert!(!default_backend.supports_direct_fds());
    assert!(!default_backend.supports_chains());
    assert!(!default_backend.can_link_op(
      ChainOpKind::Io,
      LinkFlag::Soft,
      true,
      false
    ));
    assert!(!default_backend.supports_multishot_accept());
    assert!(!default_backend.supports_multishot_recv());
    assert!(default_backend.take_provided_buf(0, 0, 4).is_none());
    default_backend.return_provided_buf(0, 0);
    assert_eq!(default_backend.alloc_fixed_slot(), None);
    assert!(default_backend.reserve_chain(4));

    let log = std::rc::Rc::new(std::cell::RefCell::new(CapsLog::default()));
    let slab = Rc::new(ProvidedSlab::new_zeroed(16));
    let mut boxed_on: Box<dyn IoBackend> = Box::new(Caps {
      direct: true,
      chains: true,
      multishot: true,
      multishot_recv: true,
      slot: Some(7),
      reserve: true,
      slab: Rc::clone(&slab),
      log: log.clone(),
    });
    assert!(boxed_on.supports_direct_fds());
    assert!(boxed_on.supports_chains());
    assert!(boxed_on.can_link_op(ChainOpKind::Io, LinkFlag::Soft, true, false));
    assert!(boxed_on.supports_multishot_accept());
    assert!(boxed_on.supports_multishot_recv());
    let taken = boxed_on.take_provided_buf(0, 3, 4).unwrap();
    assert_eq!((taken.buf_group(), taken.buf_id(), taken.len()), (0, 3, 4));
    boxed_on.return_provided_buf(0, 3);
    assert_eq!(boxed_on.alloc_fixed_slot(), Some(7));
    assert!(boxed_on.reserve_chain(3));
    boxed_on.release_fixed_slot(7);
    boxed_on.close_fixed_slot(9);
    assert_eq!(log.borrow().released, vec![7]);
    assert_eq!(log.borrow().closed, vec![9]);
    assert_eq!(log.borrow().returned, vec![(0, 3)]);

    let mut boxed_off: Box<dyn IoBackend> = Box::new(Caps {
      direct: false,
      chains: false,
      multishot: false,
      multishot_recv: false,
      slot: None,
      reserve: false,
      slab,
      log,
    });
    assert!(!boxed_off.supports_direct_fds());
    assert!(!boxed_off.supports_chains());
    assert!(!boxed_off.can_link_op(
      ChainOpKind::Io,
      LinkFlag::Soft,
      true,
      false
    ));
    assert!(!boxed_off.supports_multishot_accept());
    assert!(!boxed_off.supports_multishot_recv());
    assert!(boxed_off.take_provided_buf(0, 0, 4).is_none());
    assert_eq!(boxed_off.alloc_fixed_slot(), None);
    assert!(!boxed_off.reserve_chain(3));
  }

  #[test]
  fn done_buf_id_propagates_on_more_and_complete() {
    let mut io = tracked(2);
    push(&mut io, 1);
    let (_, key1) = io.backend().begun[0];
    let mut done = Done {
      entries: &mut io.entries,
      ready: &mut io.ready,
      live: &mut io.live,
    };
    // SAFETY: a nop has no addresses.
    unsafe {
      done.more_buf(key1, 5, 7);
      done.complete_buf(key1, 3, 8);
    }
    let mut out = Vec::new();
    io.wait(Some(Duration::ZERO), &mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert!(out[0].has_more());
    assert_eq!(out[0].result(), 5);
    assert_eq!(out[0].buf_id(), Some(7));
    assert!(!out[1].has_more());
    assert_eq!(out[1].result(), 3);
    assert_eq!(out[1].buf_id(), Some(8));
  }

  #[test]
  fn multishot_ready_completion_reports_has_more_and_does_not_double_count_cap()
  {
    let mut io = tracked(2);
    push(&mut io, 1);
    let (_, key1) = io.backend().begun[0];
    let mut done = Done {
      entries: &mut io.entries,
      ready: &mut io.ready,
      live: &mut io.live,
    };
    // SAFETY: a nop has no addresses, and 42 is an arbitrary multishot result.
    unsafe { done.more(key1, 42) };
    // `key1` is still live and has one non-final completion queued in `ready`;
    // pushing a second op must still fit within capacity 2.
    push(&mut io, 2);

    let mut out = Vec::new();
    io.wait(Some(Duration::ZERO), &mut out).unwrap();
    assert_eq!(out.len(), 1);
    assert!(out[0].has_more());
    assert_eq!(out[0].result(), 42);
    assert_eq!(io.in_flight(), 2);

    io.cancel(1);
    io.cancel(2);
    out.clear();
    io.wait(Some(Duration::ZERO), &mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert!(!out[0].has_more());
    assert!(!out[1].has_more());
  }

  #[test]
  fn provided_buf_empty_and_non_empty_report_length() {
    let slab = Rc::new(ProvidedSlab::new_zeroed(16));
    assert_eq!(slab.byte_len(), 16);
    // SAFETY: freshly allocated zeroed slab has no concurrent writers.
    let empty = unsafe { ProvidedBuf::new(Rc::clone(&slab), 0, 0, 1, 2) };
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!((empty.buf_group(), empty.buf_id()), (1, 2));
    assert!(empty.as_slice().is_empty());

    // SAFETY: freshly allocated zeroed slab has no concurrent writers.
    let nonempty = unsafe { ProvidedBuf::new(slab, 4, 4, 2, 3) };
    assert!(!nonempty.is_empty());
    assert_eq!(nonempty.len(), 4);
    assert_eq!((nonempty.buf_group(), nonempty.buf_id()), (2, 3));
    assert_eq!(nonempty.as_slice(), &[0, 0, 0, 0]);
  }

  #[test]
  #[should_panic(expected = "provided buffer slab must be non-empty")]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn provided_slab_rejects_zero_length() {
    let _ = ProvidedSlab::new_zeroed(0);
  }
}
