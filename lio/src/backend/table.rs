//! The table of operations a backend has been given, and the contract a
//! backend implements against it.
//!
//! [`Tracked`] owns every operation from the moment it is pushed until it is
//! reported. A backend sees an operation once, in [`IoBackend::start`], and
//! from then on knows it by an [`OpKey`]. Reporting it is a call on [`Done`],
//! which is the table as a backend sees it.

use std::alloc::{AllocError, Allocator};
use std::cell::UnsafeCell;
use std::fmt;
use std::io;
use std::time::Duration;

use crate::alloc::{
  AllocHandle, AllocRc, Arena, try_vec_resize_with, try_vec_with_capacity_in,
};
use crate::api::resource::ResourceClose;
use crate::backend::op::{BorrowedOp, FixedSlot, Op, OpFd, OpTag, RecvFlags};

#[derive(Clone)]
pub struct ProvidedSlab {
  buf: AllocRc<Box<[UnsafeCell<u8>], AllocHandle>>,
}

impl fmt::Debug for ProvidedSlab {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("ProvidedSlab").field("byte_len", &self.buf.len()).finish()
  }
}

impl ProvidedSlab {
  pub fn new_zeroed(len: usize) -> Self {
    Self::new_zeroed_in(len, AllocHandle::global())
  }

  pub(crate) fn new_zeroed_in(len: usize, alloc: AllocHandle) -> Self {
    assert!(len > 0, "provided buffer slab must be non-empty");
    let mut vec = Vec::with_capacity_in(len, alloc.clone());
    vec.resize_with(len, || UnsafeCell::new(0));
    Self { buf: AllocRc::new_in(vec.into_boxed_slice(), alloc) }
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
  slab: ProvidedSlab,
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
    slab: ProvidedSlab,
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
    // SAFETY: bounds were asserted in `new`, the slab stays alive via
    // `ProvidedSlab`, and the creator guaranteed exclusive read access to
    // `offset..offset + len`.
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

/// One finished operation: what [`Tracked::wait`] reports.
///
/// Only the table makes one, from an operation it holds, so a backend cannot
/// report an operation it was not given, or report one twice. It carries the
/// operation's lease: the driver frees the operation's memory once it has
/// read this.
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
  alive: AllocRc<()>,
}

impl Keep {
  #[cfg(test)]
  pub(crate) fn new() -> Self {
    Self::new_in(AllocHandle::global())
  }

  pub(crate) fn try_new_in(alloc: AllocHandle) -> Result<Self, AllocError> {
    Ok(Self { alive: AllocRc::try_new_in((), alloc)? })
  }

  pub(crate) fn new_in(alloc: AllocHandle) -> Self {
    Self { alive: AllocRc::new_in((), alloc) }
  }

  /// Another owner still has a copy.
  pub(crate) fn held_elsewhere(&self) -> bool {
    AllocRc::strong_count(&self.alive) > 1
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
  ready: &'a mut Vec<OpCompleted, AllocHandle>,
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

  /// Like [`more`](Self::more), attaching a kernel-selected provided buffer id.
  ///
  /// # Safety
  ///
  /// Same as [`more`](Self::more), and `buf_id` must identify a buffer consumed
  /// from the operation's buffer group for this completion.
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

  /// Like [`complete`](Self::complete), attaching a kernel-selected provided
  /// buffer id.
  ///
  /// # Safety
  ///
  /// Same as [`complete`](Self::complete), and `buf_id` must identify a buffer
  /// consumed from the operation's buffer group for this completion.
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
  slots: Vec<Option<(OpKey, T)>, AllocHandle>,
  len: usize,
}

impl<T> Default for PerOp<T> {
  fn default() -> Self {
    Self { slots: Vec::new_in(AllocHandle::global()), len: 0 }
  }
}

impl<T> PerOp<T> {
  /// Room for the operations of a backend initialized with capacity `cap`.
  pub fn new(cap: usize) -> Self {
    Self::new_in(cap, AllocHandle::global())
  }

  /// Room for `cap` operations backed by `alloc`.
  pub fn new_in(cap: usize, alloc: AllocHandle) -> Self {
    let mut slots = Vec::new_in(alloc);
    slots.resize_with(cap, || None);
    Self { slots, len: 0 }
  }

  /// Fallibly allocates room for `cap` operations backed by `alloc`.
  pub fn try_new_in(
    cap: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    let mut slots = Vec::new_in(alloc);
    try_vec_resize_with(&mut slots, cap, || Ok(None))?;
    Ok(Self { slots, len: 0 })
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

#[derive(Debug)]
pub struct PendingOp {
  key: OpKey,
  id: u64,
}

impl PendingOp {
  #[inline]
  pub fn id(&self) -> u64 {
    self.id
  }

  #[inline]
  pub fn begin(self) -> (Started, OpKey) {
    (Started(Outcome::Begun), self.key)
  }

  #[inline]
  pub fn refuse(self, result: isize) -> Started {
    assert!(result < 0, "an operation that never ran reports an error");
    Started(Outcome::Refused(result))
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainStepDesc {
  pub op: OpTag,
  pub link: LinkFlag,
  pub uses_direct: bool,
  pub creates_direct: bool,
  pub has_timeout: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChainEdge {
  pub link: LinkFlag,
  pub target_slot: Option<FixedSlot>,
}

pub trait DirectFdBackend {
  fn alloc_slot(&mut self) -> Option<FixedSlot>;

  fn release_slot(&mut self, slot: FixedSlot);

  fn schedule_close(&mut self, slot: FixedSlot);

  fn start_create(
    &mut self,
    op: Queued<'_>,
    target_slot: FixedSlot,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started;

  fn start_close(
    &mut self,
    pending: PendingOp,
    slot: FixedSlot,
    done: &mut Done<'_>,
  ) -> Started;
}

pub trait ChainBackend {
  fn prepare_chain(&mut self, steps: &[ChainStepDesc]) -> bool;

  fn start_chained(
    &mut self,
    op: Queued<'_>,
    edge: ChainEdge,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started;

  fn start_link_timeout(
    &mut self,
    pending: PendingOp,
    duration: Duration,
    link: LinkFlag,
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started;

  fn start_close_direct(
    &mut self,
    pending: PendingOp,
    slot: FixedSlot,
    link: LinkFlag,
    done: &mut Done<'_>,
  ) -> Started;

  fn abort_chain(&mut self);
}

pub trait MultishotBackend {
  fn supports_accept(&mut self, direct: bool) -> bool;

  fn start_accept_multi(
    &mut self,
    pending: PendingOp,
    fd: OpFd,
    direct: bool,
    done: &mut Done<'_>,
  ) -> Started;
}

pub trait BufRingBackend {
  fn default_buf_group(&mut self) -> u16;

  fn take_buf(
    &mut self,
    buf_group: u16,
    buf_id: u16,
    len: usize,
  ) -> Option<ProvidedBuf>;

  fn return_buf(&mut self, buf_group: u16, buf_id: u16);

  fn start_recv_multi(
    &mut self,
    pending: PendingOp,
    fd: OpFd,
    buf_group: u16,
    flags: RecvFlags,
    done: &mut Done<'_>,
  ) -> Started;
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

  /// Like [`init`](Self::init), passing the driver's [`AllocHandle`] so the
  /// backend can route its own allocations through the caller's allocator.
  #[inline]
  fn init_in(&mut self, cap: usize, alloc: AllocHandle) -> io::Result<()> {
    let _ = alloc;
    self.init(cap)
  }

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
  /// later call. `step_arena` is the operation's own arena: what is
  /// allocated there stays in place until the operation is reported.
  ///
  /// Never more than the initialized capacity are begun and unreported at
  /// once.
  fn start(
    &mut self,
    op: Queued<'_>,
    step_arena: &mut Arena,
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

  #[inline]
  fn direct_fds(&mut self) -> Option<&mut dyn DirectFdBackend> {
    None
  }

  #[inline]
  fn chains(&mut self) -> Option<&mut dyn ChainBackend> {
    None
  }

  #[inline]
  fn multishot(&mut self) -> Option<&mut dyn MultishotBackend> {
    None
  }

  #[inline]
  fn buf_rings(&mut self) -> Option<&mut dyn BufRingBackend> {
    None
  }
}

impl<B: IoBackend + ?Sized, A: Allocator> IoBackend for Box<B, A> {
  #[inline]
  fn init(&mut self, cap: usize) -> io::Result<()> {
    (**self).init(cap)
  }

  #[inline]
  fn init_in(&mut self, cap: usize, alloc: AllocHandle) -> io::Result<()> {
    (**self).init_in(cap, alloc)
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
    step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    (**self).start(op, step_arena, done)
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
  fn direct_fds(&mut self) -> Option<&mut dyn DirectFdBackend> {
    (**self).direct_fds()
  }

  #[inline]
  fn chains(&mut self) -> Option<&mut dyn ChainBackend> {
    (**self).chains()
  }

  #[inline]
  fn multishot(&mut self) -> Option<&mut dyn MultishotBackend> {
    (**self).multishot()
  }

  #[inline]
  fn buf_rings(&mut self) -> Option<&mut dyn BufRingBackend> {
    (**self).buf_rings()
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
  entries: Vec<Entry, AllocHandle>,
  /// One per slot: the step arena of the operation there.
  arenas: Vec<Arena, AllocHandle>,
  cap: usize,
  /// Operations started, and not reported.
  live: usize,
  /// Reported, and not collected by `wait` yet.
  ready: Vec<OpCompleted, AllocHandle>,
  alloc: AllocHandle,
}

impl<B: IoBackend> Tracked<B> {
  /// Wraps `backend`. [`init`](Self::init) comes next.
  pub fn new(backend: B) -> Self {
    Self::new_in(backend, AllocHandle::global())
  }

  /// Wraps `backend`, backing the table's internal storage with `alloc`.
  pub(crate) fn new_in(backend: B, alloc: AllocHandle) -> Self {
    Self {
      backend,
      entries: Vec::new_in(alloc.clone()),
      arenas: Vec::new_in(alloc.clone()),
      cap: 0,
      live: 0,
      ready: Vec::new_in(alloc.clone()),
      alloc,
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
    self.backend.init_in(cap, self.alloc.clone())?;
    let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
    let mut entries = Vec::new_in(self.alloc.clone());
    try_vec_resize_with(&mut entries, cap, || Ok(Entry::vacant()))
      .map_err(oom)?;
    let mut arenas = Vec::new_in(self.alloc.clone());
    let alloc = &self.alloc;
    try_vec_resize_with(&mut arenas, cap, || {
      Ok(Arena::with_handle(alloc.clone()))
    })
    .map_err(oom)?;
    let ready_cap = cap.checked_next_power_of_two().unwrap_or(cap);
    let ready =
      try_vec_with_capacity_in(ready_cap, self.alloc.clone()).map_err(oom)?;
    self.entries = entries;
    self.arenas = arenas;
    self.ready = ready;
    self.cap = cap;
    self.live = 0;
    Ok(())
  }

  /// Takes the table apart: the backend, and the step arenas.
  ///
  /// The driver puts operations' memory in the arenas, so it drops them
  /// after its registrations, and the backend before both.
  pub(crate) fn into_parts(self) -> (B, Vec<Arena, AllocHandle>) {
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
    let alloc = &self.alloc;
    self.arenas.resize_with(slot + 1, || Arena::with_handle(alloc.clone()));
  }

  /// The step arena of the slot of `id`.
  ///
  /// The driver puts an operation's memory there before it pushes it, and
  /// resets it before the next operation in that slot.
  #[inline]
  pub(crate) fn arena(&mut self, id: u64) -> &mut Arena {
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
    let mut op = op.into_op();
    self.start_with(id, keep, |backend, key, id, arena, done| {
      let queued = Queued { key, id, op: &mut op, attempted };
      backend.start(queued, arena, done)
    });
  }

  #[inline]
  pub(crate) fn push_create_direct(
    &mut self,
    id: u64,
    op: BorrowedOp<'_>,
    target_slot: FixedSlot,
    keep: Keep,
  ) {
    let mut op = op.into_op();
    self.start_with(id, keep, |backend, key, id, arena, done| {
      let Some(direct) = backend.direct_fds() else {
        unreachable!("DirectFdBackend unavailable for create_direct");
      };
      let queued = Queued { key, id, op: &mut op, attempted: false };
      direct.start_create(queued, target_slot, arena, done)
    });
  }

  #[inline]
  pub(crate) fn push_close_direct(
    &mut self,
    id: u64,
    slot: FixedSlot,
    keep: Keep,
  ) {
    self.start_with(id, keep, |backend, key, id, _arena, done| {
      let Some(direct) = backend.direct_fds() else {
        unreachable!("DirectFdBackend unavailable for close_direct");
      };
      direct.start_close(PendingOp { key, id }, slot, done)
    });
  }

  #[inline]
  pub(crate) fn push_chained(
    &mut self,
    id: u64,
    op: BorrowedOp<'_>,
    edge: ChainEdge,
    keep: Keep,
  ) {
    let mut op = op.into_op();
    self.start_with(id, keep, |backend, key, id, arena, done| {
      let Some(chains) = backend.chains() else {
        unreachable!("ChainBackend unavailable for start_chained");
      };
      let queued = Queued { key, id, op: &mut op, attempted: false };
      chains.start_chained(queued, edge, arena, done)
    });
  }

  #[inline]
  pub(crate) fn push_link_timeout(
    &mut self,
    id: u64,
    duration: Duration,
    link: LinkFlag,
    keep: Keep,
  ) {
    self.start_with(id, keep, |backend, key, id, arena, done| {
      let Some(chains) = backend.chains() else {
        unreachable!("ChainBackend unavailable for start_link_timeout");
      };
      chains.start_link_timeout(
        PendingOp { key, id },
        duration,
        link,
        arena,
        done,
      )
    });
  }

  #[inline]
  pub(crate) fn push_chain_close_direct(
    &mut self,
    id: u64,
    slot: FixedSlot,
    link: LinkFlag,
    keep: Keep,
  ) {
    self.start_with(id, keep, |backend, key, id, _arena, done| {
      let Some(chains) = backend.chains() else {
        unreachable!("ChainBackend unavailable for start_close_direct");
      };
      chains.start_close_direct(PendingOp { key, id }, slot, link, done)
    });
  }

  #[inline]
  pub(crate) fn push_accept_multi(
    &mut self,
    id: u64,
    fd: OpFd,
    direct: bool,
    keep: Keep,
  ) {
    self.start_with(id, keep, |backend, key, id, _arena, done| {
      let Some(multishot) = backend.multishot() else {
        unreachable!("MultishotBackend unavailable for accept_multi");
      };
      multishot.start_accept_multi(PendingOp { key, id }, fd, direct, done)
    });
  }

  #[inline]
  pub(crate) fn push_recv_multi(
    &mut self,
    id: u64,
    fd: OpFd,
    buf_group: u16,
    flags: RecvFlags,
    keep: Keep,
  ) {
    self.start_with(id, keep, |backend, key, id, _arena, done| {
      let Some(rings) = backend.buf_rings() else {
        unreachable!("BufRingBackend unavailable for recv_multi");
      };
      rings.start_recv_multi(PendingOp { key, id }, fd, buf_group, flags, done)
    });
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

  #[inline]
  fn start_with<F>(&mut self, id: u64, keep: Keep, f: F)
  where
    F: FnOnce(&mut B, OpKey, u64, &mut Arena, &mut Done<'_>) -> Started,
  {
    let slot = self.claim(id);
    let Self { backend, entries, arenas, ready, live, cap, alloc: _ } = self;
    let entry = &mut entries[slot];
    assert!(entry.keep.is_none());
    *live += 1;
    assert!(*live <= *cap, "IoBackend: more operations in flight than room");
    entry.generation = entry.generation.wrapping_add(1);
    entry.keep = Some(keep);
    let key = OpKey::new(slot as u32, entry.generation);
    let mut done = Done { entries: &mut entries[..], ready, live };
    let started = f(backend, key, id, &mut arenas[slot], &mut done);
    if let Outcome::Refused(result) = started.0 {
      done.report(key, result, false, None);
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
    let slot = self.slot_of(id);
    assert!(
      self.entries[slot].keep.is_none(),
      "IoBackend: pushed operation {id} while operation {} is still in flight \
       in its slot",
      self.entries[slot].id
    );
    self.arenas[slot].reset();
    let keep = Keep::new_in(self.alloc.clone());
    self.push_model(id, op, keep, false);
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
    let mut done = Done {
      entries: &mut self.entries,
      ready: &mut self.ready,
      live: &mut self.live,
    };
    let waited = self.backend.wait(timeout, &mut done);
    let count = self.ready.len();
    if count != 0 {
      completed.reserve(count);
      // SAFETY: `completed` was cleared above (`len == 0`) and now has
      // capacity for at least `count` elements; `self.ready` is a distinct
      // allocation with `count` initialized elements. Setting `self.ready`'s
      // length to 0 moves ownership into `completed` without dropping elements
      // while preserving `self.ready`'s preallocated capacity.
      unsafe {
        std::ptr::copy_nonoverlapping(
          self.ready.as_ptr(),
          completed.as_mut_ptr(),
          count,
        );
        completed.set_len(count);
        self.ready.set_len(0);
      }
    }
    waited
  }

  /// Waits for the backend, swapping reported completions straight into
  /// `completed` without copying.
  pub(crate) fn wait_into(
    &mut self,
    timeout: Option<Duration>,
    completed: &mut Vec<OpCompleted, AllocHandle>,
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
    let keep = Keep::new_in(self.alloc.clone());
    self.ready.push(OpCompleted {
      registration_id: id,
      result,
      cancelled: false,
      more: false,
      buf_id: None,
      _keep: keep,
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
      _: &mut Arena,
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
    let mut completed = Vec::new_in(AllocHandle::global());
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

  struct Caps {
    direct: bool,
    chains: bool,
    multishot: bool,
    slot: Option<FixedSlot>,
    reserve: bool,
    log: std::rc::Rc<std::cell::RefCell<(Vec<FixedSlot>, Vec<FixedSlot>)>>,
  }

  impl DirectFdBackend for Caps {
    fn alloc_slot(&mut self) -> Option<FixedSlot> {
      self.slot
    }
    fn release_slot(&mut self, slot: FixedSlot) {
      self.log.borrow_mut().0.push(slot);
    }
    fn schedule_close(&mut self, slot: FixedSlot) {
      self.log.borrow_mut().1.push(slot);
    }
    fn start_create(
      &mut self,
      op: Queued<'_>,
      _: FixedSlot,
      _: &mut Arena,
      _: &mut Done<'_>,
    ) -> Started {
      op.begin().0
    }
    fn start_close(
      &mut self,
      pending: PendingOp,
      _: FixedSlot,
      _: &mut Done<'_>,
    ) -> Started {
      pending.begin().0
    }
  }

  impl ChainBackend for Caps {
    fn prepare_chain(&mut self, _: &[ChainStepDesc]) -> bool {
      self.reserve
    }
    fn start_chained(
      &mut self,
      op: Queued<'_>,
      _: ChainEdge,
      _: &mut Arena,
      _: &mut Done<'_>,
    ) -> Started {
      op.begin().0
    }
    fn start_link_timeout(
      &mut self,
      pending: PendingOp,
      _: Duration,
      _: LinkFlag,
      _: &mut Arena,
      _: &mut Done<'_>,
    ) -> Started {
      pending.begin().0
    }
    fn start_close_direct(
      &mut self,
      pending: PendingOp,
      _: FixedSlot,
      _: LinkFlag,
      _: &mut Done<'_>,
    ) -> Started {
      pending.begin().0
    }
    fn abort_chain(&mut self) {}
  }

  impl MultishotBackend for Caps {
    fn supports_accept(&mut self, _: bool) -> bool {
      self.multishot
    }
    fn start_accept_multi(
      &mut self,
      pending: PendingOp,
      _: OpFd,
      _: bool,
      _: &mut Done<'_>,
    ) -> Started {
      pending.begin().0
    }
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
      _: &mut Arena,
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
    fn direct_fds(&mut self) -> Option<&mut dyn DirectFdBackend> {
      self.direct.then_some(self)
    }
    fn chains(&mut self) -> Option<&mut dyn ChainBackend> {
      self.chains.then_some(self)
    }
    fn multishot(&mut self) -> Option<&mut dyn MultishotBackend> {
      self.multishot.then_some(self)
    }
  }

  #[test]
  fn default_and_boxed_backend_capabilities_forward_accurately() {
    let mut default_backend = Fussy::default();
    assert!(default_backend.direct_fds().is_none());
    assert!(default_backend.chains().is_none());
    assert!(default_backend.multishot().is_none());

    // SAFETY: test slot index for capability forwarding check.
    let slot7 = unsafe { FixedSlot::from_raw(7) };
    // SAFETY: test slot index for capability forwarding check.
    let slot9 = unsafe { FixedSlot::from_raw(9) };
    let log =
      std::rc::Rc::new(std::cell::RefCell::new((Vec::new(), Vec::new())));
    let mut boxed_on: Box<dyn IoBackend> = Box::new(Caps {
      direct: true,
      chains: true,
      multishot: true,
      slot: Some(slot7),
      reserve: true,
      log: log.clone(),
    });
    {
      let direct = boxed_on.direct_fds().unwrap();
      assert_eq!(direct.alloc_slot(), Some(slot7));
      direct.release_slot(slot7);
      direct.schedule_close(slot9);
    }
    assert!(boxed_on.chains().unwrap().prepare_chain(&[]));
    assert!(boxed_on.multishot().unwrap().supports_accept(true));
    assert_eq!(log.borrow().0, vec![slot7]);
    assert_eq!(log.borrow().1, vec![slot9]);

    let mut boxed_off: Box<dyn IoBackend> = Box::new(Caps {
      direct: false,
      chains: false,
      multishot: false,
      slot: None,
      reserve: false,
      log,
    });
    assert!(boxed_off.direct_fds().is_none());
    assert!(boxed_off.chains().is_none());
    assert!(boxed_off.multishot().is_none());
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
  fn wait_preserves_ready_capacity() {
    let mut io = tracked(4);
    let initial_cap = io.ready.capacity();
    assert!(initial_cap >= 4);

    let mut completed = Vec::new();
    io.wait(Some(Duration::ZERO), &mut completed).unwrap();
    assert!(completed.is_empty());
    assert_eq!(io.ready.capacity(), initial_cap);

    push(&mut io, 1);
    io.cancel(1);
    io.wait(Some(Duration::ZERO), &mut completed).unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].registration_id(), 1);
    assert!(io.ready.is_empty());
    assert_eq!(io.ready.capacity(), initial_cap);
  }
}
