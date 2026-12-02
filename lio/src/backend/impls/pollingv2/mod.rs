#![allow(clippy::undocumented_unsafe_blocks)]

//! `lio`-provided [`IoBackend`] impl for `epoll`/`kqueue` (platform-specific).

mod os;

#[cfg(target_os = "linux")]
use os::epoll as sys;

#[cfg(any(
  target_os = "macos",
  target_os = "ios",
  target_os = "tvos",
  target_os = "watchos",
  target_os = "freebsd",
  target_os = "dragonfly",
  target_os = "openbsd",
  target_os = "netbsd"
))]
use os::kqueue as sys;

#[cfg(test)]
pub(crate) mod tests;

use std::{
  collections::hash_map::Entry,
  io,
  os::fd::{AsRawFd, RawFd},
  time::Duration,
};

use crate::alloc::{AllocDeque, AllocHandle, Arena, try_vec_with_capacity_in};

use crate::api::resource::{Resource, WeakResource};
use crate::backend::op::ByteSpan;
use crate::backend::{
  Attempted, Done, IoBackend, Offered, OpKey, PerOp, Queued, Started,
  impls::pollingv2::interest::Interest,
  impls::sockaddr,
  impls::syscall::neg_errno,
  impls::unix_ops,
  impls::unix_stat::{file_stat_from_raw, file_type_from_dirent_dtype},
  op::{
    DirEntryRef, MsgRecv, MsgSend, Op, ReadDirResult, RecvFlags, SendFlags,
    WriteFlags, is_valid_file_offset, is_valid_file_time,
  },
};
mod fd_map;
mod interest;

/// Trait for OS-specific readiness polling implementations
///
/// This abstraction makes it easy to add new platforms (epoll, IOCP, etc.)
///
/// ## Design for cross-platform compatibility
///
/// - **epoll**: Registers both read/write interest on a single fd
/// - **kqueue**: Registers read and write separately as different filters
/// - This trait accommodates both by accepting Interest flags
///
/// ## Thread Safety
///
/// Implementations of this trait are intentionally `!Send` to ensure they are
/// used only from a single thread. This allows for more efficient interior
/// mutability without synchronization overhead.
pub(crate) trait ReadinessPoll {
  /// The native event type used by this implementation
  type NativeEvent;

  /// Starts watching `fd` for `interest`, edge-triggered: an event reports
  /// the descriptor, under `key`, each time it becomes ready for a direction
  /// it is watched for, or has more there, until it is deleted or closed.
  /// What is ready already is reported too. A descriptor that is watched
  /// already is refused with `EEXIST`.
  ///
  /// A poller may leave the registration for its next [`wait`](Self::wait)
  /// to make. If the OS then refuses it, that wait reports an event for the
  /// descriptor with an [`event_error`](Self::event_error).
  fn add(&self, fd: RawFd, key: u64, interest: Interest) -> io::Result<()>;

  /// Watches `fd` for `interest` in place of what it was watched for, under
  /// `key`. The OS looks at the descriptor again: what is ready now is
  /// reported, though it was before. One that is not watched is refused
  /// with `ENOENT`.
  ///
  /// It may be left for the next wait, as [`add`](Self::add) may.
  fn modify(&self, fd: RawFd, key: u64, interest: Interest) -> io::Result<()>;

  /// Remove all interest for a file descriptor
  /// This fails if 'fd' hasn't previously been added.
  fn delete(&self, fd: RawFd) -> io::Result<()>;

  /// Forgets `fd`, which was closed while it was watched, without asking
  /// the OS: closing it ended the watch, or left it reporting under its old
  /// key. The number may name another descriptor now, which is left alone.
  fn forget(&self, fd: RawFd);

  /// Wait for events, filling the provided buffer
  /// Returns the number of events received
  fn wait(
    &self,
    events: &mut [Self::NativeEvent],
    timeout: Option<Duration>,
  ) -> io::Result<usize>;

  /// Extract the key from a native event
  fn event_key(event: &Self::NativeEvent) -> u64;

  /// The errno the OS refused this event's registration with, for a poller
  /// that registers as it waits.
  fn event_error(_event: &Self::NativeEvent) -> Option<i32> {
    None
  }

  /// Interest the kernel reported for this event: which of a descriptor's
  /// waiting operations to try.
  fn event_interest(event: &Self::NativeEvent) -> Interest;

  /// How many bytes this event says can be read, when it says: what the
  /// descriptor held as the event was taken. Reading that many leaves it
  /// empty, unless more came after, which is another event.
  ///
  /// `None` for a poller that does not count, and for an event that
  /// reports an end or an error: those stay for every read to find, with
  /// no event to say so again.
  fn event_bytes(_event: &Self::NativeEvent) -> Option<usize> {
    None
  }
}

type LoweredMsg = (
  crate::backend::impls::iovec::NativeIovecs,
  libc::msghdr,
  Option<(libc::sockaddr_storage, libc::socklen_t)>,
);

/// A collection of events returned from polling
pub(crate) struct Events {
  events: Vec<<sys::OsPoller as ReadinessPoll>::NativeEvent, AllocHandle>,
}

impl Default for Events {
  fn default() -> Self {
    Self { events: Vec::new_in(AllocHandle::global()) }
  }
}

impl Events {
  fn try_with_capacity_in(
    capacity: usize,
    alloc: AllocHandle,
  ) -> io::Result<Self> {
    let events = try_vec_with_capacity_in(capacity, alloc)
      .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    Ok(Self { events })
  }

  /// Returns the vec of maybe-initialised values. Meant for OS to fill and
  /// then we set correct length.
  fn as_buf(&mut self) -> &mut [<sys::OsPoller as ReadinessPoll>::NativeEvent] {
    assert!(
      self.events.is_empty(),
      "lio logic error: Left over items during Events::as_buf call."
    );
    let spare = self.events.spare_capacity_mut();
    // SAFETY: The OS wait syscall will initialize up to `spare.len()` entries.
    // `set_len()` is called afterward with the actual initialized count.
    unsafe {
      std::slice::from_raw_parts_mut(
        spare
          .as_mut_ptr()
          .cast::<<sys::OsPoller as ReadinessPoll>::NativeEvent>(),
        spare.len(),
      )
    }
  }

  unsafe fn set_len(&mut self, len: usize) {
    assert!(len <= self.events.capacity(), "set_len: len must be <= capacity");
    // SAFETY: The caller guarantees that the first `len` elements have been initialized
    // by the OS's wait() call. We've verified len <= capacity above.
    unsafe { self.events.set_len(len) }
  }

  /// How many events the last wait took are left to handle.
  fn len(&self) -> usize {
    self.events.len()
  }

  /// Whether every event the last wait took has been handled.
  fn is_empty(&self) -> bool {
    self.events.is_empty()
  }

  /// The next event: its key, and what the kernel says is ready.
  fn pop_event(&mut self) -> Option<PoppedEvent> {
    let native_event = self.events.pop()?;
    Some(PoppedEvent {
      key: sys::OsPoller::event_key(&native_event),
      ready: sys::OsPoller::event_interest(&native_event),
      refused: sys::OsPoller::event_error(&native_event),
      bytes: sys::OsPoller::event_bytes(&native_event),
    })
  }
}

/// One event, as the poller reads it.
struct PoppedEvent {
  key: u64,
  ready: Interest,
  /// The errno the OS refused the registration with.
  refused: Option<i32>,
  /// What [`ReadinessPoll::event_bytes`] says can be read.
  bytes: Option<usize>,
}

/// What the poller knows of one descriptor: what the OS watches it for, and
/// which operations wait on it, oldest first.
///
/// The OS watches a descriptor from the first time an operation waits on it
/// until it is closed, edge-triggered, for every direction an operation has
/// waited for. Nothing is asked of the OS while operations come and go: an
/// event is a change to report, and an operation that is told of one runs
/// until it would have to wait.
///
/// For every direction it is watched for, the descriptor being ready there
/// is either on its way as an event or recorded in `unreported`. So an
/// operation waits without asking the OS anything, unless its direction is
/// unreported: if the descriptor is ready, an event is on its way, and if
/// it is not, one comes when it is. Nor does it try the descriptor first:
/// that would find it not ready, or take what the event will report.
struct Registration {
  /// The resource the OS watches the descriptor for. When an operation
  /// waits on another resource with the same number, this one was closed
  /// and the number given to it.
  owner: WeakResource,
  /// What its events are reported under: the descriptor, and which of the
  /// registrations made for that number this is. An event under another
  /// key is from a registration that outlived its resource.
  key: u64,
  /// What the OS watches the descriptor for. It only grows: a direction
  /// nobody waits for any more costs an event at most.
  watched: Interest,
  /// The directions the descriptor may be ready for with no event on its
  /// way to say so: one came while nobody waited there, or the last waiter
  /// there was served and the descriptor was still ready. The next waiter
  /// there has the OS look again. An operation that finds the descriptor
  /// not ready takes the direction out.
  unreported: Interest,
  /// Directions where a non-blocking poll recently found a parked operation
  /// ready immediately, so trying the syscall before parking is likely to
  /// succeed without paying for a poller wait. Cleared on `EAGAIN`.
  speculate: Interest,
  /// Consecutive speculative reads that returned `EAGAIN`, used to back off
  /// before probing again.
  read_misses: u8,
  /// Non-blocking ready polls left to skip before setting `speculate` again.
  read_skip: u8,
  readers: AllocDeque<OpKey>,
  writers: AllocDeque<OpKey>,
}

impl Registration {
  /// A registration of `resource`, which the OS watches for nothing yet.
  fn new_in(resource: &Resource, key: u64, alloc: AllocHandle) -> Self {
    Self {
      owner: resource.downgrade(),
      key,
      watched: Interest::NONE,
      unreported: Interest::NONE,
      speculate: Interest::NONE,
      read_misses: 0,
      read_skip: 0,
      readers: AllocDeque::new_in(alloc.clone()),
      writers: AllocDeque::new_in(alloc),
    }
  }

  /// Whether this is the registration for `resource`. An operation that
  /// waits holds its resource open, so with any waiting this is for the
  /// open descriptor of that number, whichever resource it was made for.
  fn is_for(&self, resource: &Resource) -> bool {
    self.owner.is(resource)
      || !(self.readers.is_empty() && self.writers.is_empty())
  }

  /// The operations waiting for what `interest` names.
  fn queue(&mut self, interest: Interest) -> &mut AllocDeque<OpKey> {
    if interest.is_writable() { &mut self.writers } else { &mut self.readers }
  }
}

/// The key the events of registration number `generation` for `fd` are
/// reported under.
fn registration_key(fd: RawFd, generation: u32) -> u64 {
  u64::from(fd as u32) | (u64::from(generation) << 32)
}

/// The descriptor an event's key names, if it names one.
fn key_fd(key: u64) -> Option<RawFd> {
  RawFd::try_from(key as u32).ok()
}

/// What an operation tried at once found.
enum Now {
  /// It was performed, with this result.
  Done(isize),
  /// It found its descriptor not ready, and has to wait.
  NotReady,
  /// It was not tried: it has to wait to be.
  Untried,
}

/// Polling-based I/O backend for epoll (Linux) and kqueue (BSD/macOS).
#[derive(Default)]
pub struct Poller {
  sys: Option<sys::OsPoller>,
  events: Events,
  /// Operations that are waiting for their descriptor to become ready.
  ///
  /// The poller performs the I/O itself, in [`Poller::exec_op`]: no address
  /// from a parked operation is with the kernel or another thread between
  /// calls. That is what lets it report one at any time.
  parked: PerOp<Op>,
  /// The descriptors operations have waited on, by number.
  registrations: fd_map::FdMap<Registration>,
  /// How many registrations have been made: it tells apart the ones made
  /// for one number.
  generation: u32,
  /// How long a wait that may sleep first looks for events without
  /// sleeping. See [`look_then_sleep`].
  spin: Duration,
  alloc: AllocHandle,
}

/// The longest a wait looks for events before it sleeps: about the time a
/// reply takes to come back over loopback, with room to spare.
const SPIN_MAX: Duration = Duration::from_micros(50);

/// Waits for events into `events`, for at most `timeout`.
///
/// Falling asleep and being woken costs more than a reply that is about to
/// come takes to arrive. So a wait that may sleep first looks without
/// sleeping, for up to `spin`, and sleeps only if nothing came. `spin`
/// follows what the waits find: a wait that had events within [`SPIN_MAX`]
/// has the next one look for half as long again as this one took, and one
/// that did not has the next sleep at once. An idle descriptor set never
/// spins, and no wait outlasts its timeout.
fn look_then_sleep(
  sys: &sys::OsPoller,
  events: &mut Events,
  spin: &mut Duration,
  timeout: Option<Duration>,
) -> io::Result<()> {
  if timeout == Some(Duration::ZERO) {
    let count = sys.wait(events.as_buf(), timeout)?;
    // SAFETY: `wait()` initialized exactly `count` events in the buffer.
    unsafe { events.set_len(count) };
    return Ok(());
  }
  let started = std::time::Instant::now();
  let look = timeout.map_or(*spin, |timeout| timeout.min(*spin));
  let mut count = 0;
  if !look.is_zero() {
    // Time bounds it: it ends once `look`, at most the timeout, has passed.
    loop {
      count = sys.wait(events.as_buf(), Some(Duration::ZERO))?;
      if count > 0 || started.elapsed() >= look {
        break;
      }
    }
  }
  if count == 0 {
    let left = timeout.map(|timeout| timeout.saturating_sub(started.elapsed()));
    count = sys.wait(events.as_buf(), left)?;
  }
  let took = started.elapsed();
  *spin = if count > 0 && took <= SPIN_MAX {
    (took + took / 2).min(SPIN_MAX)
  } else {
    Duration::ZERO
  };
  // SAFETY: `wait()` initialized exactly `count` events in the buffer.
  unsafe { events.set_len(count) };
  Ok(())
}

/// Reports an operation. `result` is what [`Poller::exec_op`] returned for
/// it, or a negative code for an operation that was not performed.
fn report(done: &mut Done<'_>, key: OpKey, result: isize) {
  // SAFETY: nothing but this thread ever uses the operation's addresses,
  // and it is done with them: `exec_op` has returned. The result is the
  // syscall's own, or an error, which claims nothing about the operation's
  // memory.
  unsafe { done.complete(key, result) }
}

// EAGAIN and EWOULDBLOCK are the same on Linux, but may differ on other systems
const EAGAIN_NEG: isize = -(libc::EAGAIN as isize);
const EWOULDBLOCK_NEG: isize = -(libc::EWOULDBLOCK as isize);
/// Sets this thread's errno to 0.
fn clear_errno() {
  #[cfg(any(target_os = "linux", target_os = "dragonfly"))]
  // SAFETY: returns this thread's errno, which is always valid to write.
  let errno = unsafe { libc::__errno_location() };
  #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
  // SAFETY: as above.
  let errno = unsafe { libc::__error() };
  #[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
  // SAFETY: as above.
  let errno = unsafe { libc::__errno() };
  // SAFETY: `errno` points to this thread's errno.
  unsafe { *errno = 0 };
}

impl Poller {
  /// Whether `result` says the descriptor was not ready.
  fn would_block(result: isize) -> bool {
    result == EAGAIN_NEG || result == EWOULDBLOCK_NEG
  }

  /// What a nonblocking connect's own result says: `None` while the
  /// connection is being made, the result to report otherwise.
  ///
  /// Only `EINPROGRESS` says a connection is under way. `EAGAIN` says none
  /// was started: the listener's queue is full (a Unix socket on Linux), or
  /// there is no local port or route for it (TCP). The socket stays
  /// unconnected, so waiting for it to be writable either waits forever (a
  /// kqueue reports no such socket writable) or wakes at once and finds no
  /// error, as if it had connected (epoll).
  fn connect_finished(result: isize) -> Option<isize> {
    (result != -(libc::EINPROGRESS as isize)).then_some(result)
  }

  /// Has the OS watch `fd` for `interest` too, under `registration`'s key,
  /// and look at it again.
  fn watch(
    sys: &sys::OsPoller,
    fd: RawFd,
    registration: &mut Registration,
    interest: Interest,
  ) -> io::Result<()> {
    let wanted = registration.watched | interest;
    if registration.watched.is_none() {
      match sys.add(fd, registration.key, wanted) {
        // The OS watches it already: for another resource for the same
        // descriptor, or from a call that failed after it took it.
        Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {
          sys.modify(fd, registration.key, wanted)?;
        }
        result => result?,
      }
    } else {
      sys.modify(fd, registration.key, wanted)?;
    }
    registration.watched = wanted;
    Ok(())
  }

  /// Runs the operations at the front of `interest`'s queue until one would
  /// have to wait. The rest stay queued behind it, in order. When none is
  /// left to wait, the descriptor may be ready still, with no event to come,
  /// unless they read all of the `bytes` the event said were there.
  fn serve(
    registration: &mut Registration,
    interest: Interest,
    bytes: Option<usize>,
    parked: &mut PerOp<Op>,
    done: &mut Done<'_>,
  ) {
    let Registration { readers, writers, unreported, .. } = registration;
    let queue = if interest.is_writable() { writers } else { readers };
    let mut left = bytes.filter(|_| interest.is_readable());
    // The queue's length bounds it: each pass takes one operation off the
    // queue, or returns. Running one adds none.
    for _ in 0..queue.len() {
      let Some(&key) = queue.front() else {
        unreachable!("one operation is taken a pass, of as many as wait");
      };
      let Some(op) = parked.get(key) else {
        queue.pop_front();
        continue;
      };
      let result = Poller::exec_op(op);
      if Self::would_block(result) {
        *unreported = unreported.without(interest);
        return;
      }
      left = match (left, Self::consumed(op, result)) {
        (Some(left), Some(read)) => Some(left.saturating_sub(read)),
        _ => None,
      };
      queue.pop_front();
      parked.take(key);
      report(done, key, result);
    }
    assert!(queue.is_empty(), "every waiting operation was run");
    // What was there was read, and what came after is another event.
    if left != Some(0) {
      *unreported |= interest;
    }
  }

  /// How many of the bytes waiting on its descriptor `op` took out, given
  /// its `result`, when it is a read that takes them. A datagram cut short
  /// takes all of itself and counts what fit: the count errs high.
  fn consumed(op: &Op, result: isize) -> Option<usize> {
    let read = usize::try_from(result).ok()?;
    match op {
      Op::Read { offset: None, .. } => Some(read),
      Op::Recv { flags, .. } if !flags.contains(RecvFlags::PEEK) => Some(read),
      _ => None,
    }
  }

  /// Whether `op`, a read, would find its descriptor not ready, or an event
  /// is on its way to say it is: trying it first would only cost a system
  /// call. Anything else is tried.
  ///
  /// Also returns whether a speculative `Op::Recv` currently has non-zero miss
  /// backoff that should be cleared if it succeeds.
  fn check_event_due(&self, op: &Op) -> (bool, bool) {
    // An offset is for a file, which never waits: it is tried, and fails
    // there on anything else.
    if matches!(
      op,
      Op::Read { offset: Some(_), .. } | Op::Write { offset: Some(_), .. }
    ) {
      return (false, false);
    }
    let Some((resource, interest)) = Self::waits_on(op) else {
      return (false, false);
    };
    // A read is what finds an empty descriptor: a send almost always has
    // room, and looking its descriptor up would cost every send.
    if !interest.is_readable() {
      return (false, false);
    }
    let may_speculate = matches!(op, Op::Recv { .. });
    match self.registrations.get(&resource.as_raw_fd()) {
      Some(registration)
        if registration.is_for(resource)
          && registration.watched.contains(interest)
          && !registration.unreported.contains(interest) =>
      {
        if may_speculate && registration.speculate.contains(interest) {
          (false, registration.read_misses > 0)
        } else {
          (true, false)
        }
      }
      _ => (false, false),
    }
  }

  fn event_due(&self, op: &Op) -> bool {
    self.check_event_due(op).0
  }

  /// Records that `op` found its descriptor not ready: if it becomes ready,
  /// an event will say so.
  fn found_not_ready(&mut self, op: &Op) {
    let Some((resource, interest)) = Self::waits_on(op) else {
      return;
    };
    if let Some(registration) =
      self.registrations.get_mut(&resource.as_raw_fd())
      && registration.is_for(resource)
    {
      registration.unreported = registration.unreported.without(interest);
      if interest.is_readable() && registration.speculate.contains(interest) {
        registration.speculate = registration.speculate.without(interest);
        registration.read_misses = (registration.read_misses + 1).min(6);
        registration.read_skip = (1u8 << registration.read_misses) - 1;
      }
    }
  }

  /// Resets speculative read backoff once a probe succeeds.
  fn reset_read_backoff(&mut self, op: &Op) {
    if let Op::Recv { fd, .. } = op
      && let Some(registration) = self.registrations.get_mut(&fd.as_raw_fd())
      && registration.is_for(fd)
    {
      registration.read_misses = 0;
    }
  }

  /// Queues the operation behind those already waiting on its descriptor.
  /// The OS is asked to watch for it only when it does not already, or when
  /// the descriptor may be ready with no event to come.
  fn park(&mut self, key: OpKey, op: Op, done: &mut Done<'_>) {
    self.parked.insert(key, op);
    let Some(op) = self.parked.get(key) else {
      unreachable!("the operation was parked just now");
    };
    let Some((resource, interest)) = Self::waits_on(op) else {
      unreachable!("only an operation that waits on a descriptor is parked");
    };
    let fd = resource.as_raw_fd();
    let Some(sys) = self.sys.as_ref() else {
      panic!("Poller not initialized: the driver calls init first");
    };
    let registration = match self.registrations.entry(fd) {
      Entry::Occupied(entry) if entry.get().is_for(resource) => {
        entry.into_mut()
      }
      entry => {
        // The number has no registration, or one for a resource that has
        // been closed: what the OS watched for it is gone.
        self.generation = self.generation.wrapping_add(1);
        let fresh = Registration::new_in(
          resource,
          registration_key(fd, self.generation),
          self.alloc.clone(),
        );
        match entry {
          Entry::Occupied(mut entry) => {
            sys.forget(fd);
            entry.insert(fresh);
            entry.into_mut()
          }
          Entry::Vacant(entry) => entry.insert(fresh),
        }
      }
    };

    let unwatched = !registration.watched.contains(interest);
    let unreported = registration.unreported.contains(interest);
    registration.queue(interest).push_back(key);
    if !unwatched && !unreported {
      return; // An event says when the descriptor is ready.
    }
    registration.unreported = registration.unreported.without(interest);
    let Err(err) = Self::watch(sys, fd, registration, interest) else {
      return;
    };
    // The OS will not watch this descriptor for that. Such a descriptor
    // never makes an operation wait, so the operation runs now. Registering
    // is the operation's own business: its failure is the operation's
    // result, not the backend's. Whoever waits for the other direction goes
    // on waiting: what the OS watched for them, it still does.
    registration.queue(interest).pop_back();
    let forgotten = registration.watched.is_none()
      && registration.readers.is_empty()
      && registration.writers.is_empty();
    if forgotten {
      self.registrations.remove(&fd);
    }
    if let Some(op) = self.parked.take(key) {
      let mut result = Self::exec_op(&op);
      if Self::would_block(result) {
        result = neg_errno(&err);
      }
      report(done, key, result);
    }
  }

  /// Hands one event from a wait to the operations waiting on its
  /// descriptor: each direction it names runs that direction's queue.
  /// `nonblocking` says the wait did not block, which lets a reader found
  /// ready at once turn on speculative receives.
  #[inline]
  fn wait_event(
    &mut self,
    event: PoppedEvent,
    nonblocking: bool,
    done: &mut Done<'_>,
  ) {
    let PoppedEvent { key, ready, refused, bytes } = event;
    let Some(fd) = key_fd(key) else {
      return; // Not a descriptor's key.
    };
    let Some(registration) = self.registrations.get_mut(&fd) else {
      return;
    };
    if registration.key != key {
      return; // From a registration for a descriptor closed since.
    }
    if let Some(errno) = refused {
      self.wait_refused(fd, errno, done);
      return;
    }
    // An event that names a direction nobody waits for (a hang-up, say)
    // still has to reach whoever is waiting.
    let readers = ready.is_readable()
      || (registration.writers.is_empty() && !registration.readers.is_empty());
    let writers = ready.is_writable()
      || (registration.readers.is_empty() && !registration.writers.is_empty());
    // A count is of what this event reports as readable.
    let bytes = bytes.filter(|_| ready.is_readable());
    if readers {
      let had_readers = !registration.readers.is_empty();
      Self::serve(registration, Interest::READ, bytes, &mut self.parked, done);
      // A non-blocking poll found a parked reader ready right away: data was
      // already waiting, so let subsequent receives try once before parking,
      // subject to backoff if recent probes hit `EAGAIN`.
      if nonblocking && had_readers && registration.readers.is_empty() {
        if registration.read_skip > 0 {
          registration.read_skip -= 1;
        } else {
          registration.speculate |= Interest::READ;
        }
      }
    }
    if writers {
      Self::serve(registration, Interest::WRITE, None, &mut self.parked, done);
    }
  }

  /// Runs every operation waiting on `fd` now: the OS will not watch it,
  /// and said so with `errno` in a wait, as `park` finds out at once from a
  /// poller that registers at once. Such a descriptor never makes an
  /// operation wait. One that would is reported with `errno`.
  fn wait_refused(&mut self, fd: RawFd, errno: i32, done: &mut Done<'_>) {
    let Some(mut registration) = self.registrations.remove(&fd) else {
      unreachable!("the event's registration was found just now");
    };
    let Some(sys) = self.sys.as_ref() else {
      unreachable!("a wait has checked the poller was initialized");
    };
    let _ = sys.delete(fd);
    for queue in [&mut registration.readers, &mut registration.writers] {
      while let Some(key) = queue.pop_front() {
        if let Some(op) = self.parked.take(key) {
          let mut result = Self::exec_op(&op);
          if Self::would_block(result) {
            result = -(errno as isize);
          }
          report(done, key, result);
        }
      }
    }
  }

  fn set_fd_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = syscall!(fcntl(fd, libc::F_GETFD))?;
    syscall!(fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC))?;
    Ok(())
  }

  fn set_fd_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = syscall!(fcntl(fd, libc::F_GETFL))?;
    syscall!(fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    Ok(())
  }

  fn configure_socket_fd(fd: RawFd) -> io::Result<()> {
    Self::set_fd_cloexec(fd)?;
    Self::set_fd_nonblocking(fd)?;
    Ok(())
  }

  #[inline]
  fn dirent_ino(entry: *const libc::dirent) -> u64 {
    #[cfg(any(
      target_os = "linux",
      target_os = "macos",
      target_os = "ios",
      target_os = "tvos",
      target_os = "watchos"
    ))]
    // SAFETY: `entry` is a live `libc::dirent` pointer returned by `readdir`
    // for the duration of the current iteration.
    unsafe {
      (*entry).d_ino
    }

    #[cfg(any(
      target_os = "freebsd",
      target_os = "dragonfly",
      target_os = "openbsd",
      target_os = "netbsd"
    ))]
    // SAFETY: `entry` is a live `libc::dirent` pointer returned by `readdir`
    // for the duration of the current iteration.
    unsafe {
      (*entry).d_fileno
    }
  }

  unsafe fn drop_readdir_state(state: *mut ()) {
    if !state.is_null() {
      // SAFETY: `state` was created by `fdopendir` and is owned by the
      // backend continuation state for this directory stream.
      unsafe {
        libc::closedir(state.cast());
      }
    }
  }

  fn read_dir_entries_readdir(
    fd: RawFd,
    opaque: &mut *mut (),
    opaque_drop: &mut Option<crate::backend::op::OpaqueDropFn>,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    let dir = if opaque.is_null() {
      let dir = Self::read_dir_open(fd)?;
      *opaque = dir.cast();
      // SAFETY: `drop_readdir_state` frees the state this backend allocated.
      *opaque_drop = Some(unsafe {
        crate::backend::op::OpaqueDrop::new(Self::drop_readdir_state)
      });
      dir
    } else {
      opaque.cast()
    };

    let result = Self::read_dir_batch(dir, raw, out);
    match result {
      Ok(entries) => {
        if entries.eof {
          let close_result = syscall!(closedir(dir));
          *opaque = std::ptr::null_mut();
          *opaque_drop = None;

          let _ = close_result?;
          Ok(entries)
        } else {
          Ok(entries)
        }
      }
      Err(err) => {
        // `dir` is open either way: just opened, or carried over.
        let _ = syscall!(raw closedir(dir));
        *opaque = std::ptr::null_mut();
        *opaque_drop = None;
        Err(err)
      }
    }
  }

  /// Opens a directory stream on a duplicate of `fd`, so that closing the
  /// stream leaves `fd` open. The caller owns the stream.
  fn read_dir_open(fd: RawFd) -> io::Result<*mut libc::DIR> {
    let dup_fd = syscall!(dup(fd))?;
    // SAFETY: `dup_fd` is a valid duplicated directory descriptor.
    let dir = unsafe { libc::fdopendir(dup_fd) };
    if dir.is_null() {
      let err = io::Error::last_os_error();
      let _ = syscall!(close(dup_fd));
      return Err(err);
    }
    Ok(dir)
  }

  /// Reads the entries `dir` has next into `out`, their names into `raw`,
  /// until either is full or the stream ends. It leaves the stream where
  /// the next call carries on.
  fn read_dir_batch(
    dir: *mut libc::DIR,
    raw: &mut [u8],
    out: &mut [DirEntryRef],
  ) -> io::Result<ReadDirResult> {
    let mut written = 0usize;
    let mut raw_written = 0usize;
    // A full batch ends here, before the stream moves: the next call
    // carries on from this entry, and reports the end if there is none.
    // Each pass writes an entry, skips `.` or `..`, or ends: `out` and the
    // length of the stream bound it.
    while written < out.len() {
      // An entry that does not fit is handed back by seeking to where it
      // started. `telldir` records every position it returns for the life
      // of the stream, and on some systems searches them all on each
      // call, so it is asked only once a name could overflow what is left
      // of `raw`. No name is longer than a `dirent`.
      let tight = raw.len() - raw_written < std::mem::size_of::<libc::dirent>();
      let position = if tight { Some(Self::read_dir_tell(dir)?) } else { None };
      let Some(entry) = Self::read_dir_next(dir)? else {
        return Ok(ReadDirResult { entries: written, raw_written, eof: true });
      };
      // SAFETY: `readdir` returned a valid directory entry whose `d_name`
      // is NUL-terminated for the lifetime of this iteration.
      let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }
        .to_bytes();
      if name == b"." || name == b".." {
        continue;
      }
      if raw_written + name.len() > raw.len() {
        let Some(position) = position else {
          unreachable!("a name longer than a directory entry")
        };
        // SAFETY: `position` came from `telldir(dir)` on the same stream.
        unsafe { libc::seekdir(dir, position) };
        break;
      }
      raw[raw_written..raw_written + name.len()].copy_from_slice(name);
      out[written] = DirEntryRef {
        name_offset: raw_written as u32,
        name_len: name.len() as u16,
        // SAFETY: `entry` is valid for this iteration.
        file_type: file_type_from_dirent_dtype(unsafe { (*entry).d_type }),
        ino: Some(Self::dirent_ino(entry)),
      };
      raw_written += name.len();
      written += 1;
    }
    Ok(ReadDirResult { entries: written, raw_written, eof: false })
  }

  /// Where `dir` stands, for `seekdir` to hand an entry back to it.
  fn read_dir_tell(dir: *mut libc::DIR) -> io::Result<libc::c_long> {
    // SAFETY: `dir` is a valid `DIR*` stream owned by the caller.
    let position = unsafe { libc::telldir(dir) };
    if position < 0 {
      return Err(io::Error::last_os_error());
    }
    Ok(position)
  }

  /// The entry `dir` has next, or `None` at its end. `readdir` reports an
  /// error only through errno, which is cleared first to tell the two apart.
  fn read_dir_next(
    dir: *mut libc::DIR,
  ) -> io::Result<Option<*const libc::dirent>> {
    clear_errno();
    // SAFETY: `dir` is a valid `DIR*` stream owned by the caller.
    let entry = unsafe { libc::readdir(dir) };
    if !entry.is_null() {
      return Ok(Some(entry.cast_const()));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error().unwrap_or(0) == 0 {
      return Ok(None);
    }
    Err(err)
  }

  fn lower_recv_msg(msg: &MsgRecv) -> Option<LoweredMsg> {
    // SAFETY: `msg.bufs` points at `buf_count` live `MsgBufMut` entries.
    let iovecs = unsafe {
      crate::backend::impls::iovec::fill_iovecs(msg.bufs, msg.buf_count.get())
    }?;

    let addr = if msg.from.is_some() {
      Some((
        // SAFETY: `sockaddr_storage` is POD and may be zero-initialized.
        unsafe { std::mem::zeroed::<libc::sockaddr_storage>() },
        std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
      ))
    } else {
      None
    };

    let hdr = libc::msghdr {
      msg_name: std::ptr::null_mut(),
      msg_namelen: 0,
      msg_iov: std::ptr::null_mut(),
      msg_iovlen: 0,
      msg_control: std::ptr::null_mut(),
      msg_controllen: 0,
      msg_flags: 0,
    };
    Some((iovecs, hdr, addr))
  }

  fn lower_send_msg(msg: &MsgSend) -> Option<LoweredMsg> {
    // SAFETY: `msg.bufs` points at `buf_count` live `MsgBuf` entries.
    let iovecs = unsafe {
      crate::backend::impls::iovec::fill_iovecs(msg.bufs, msg.buf_count.get())
    }?;

    let addr = msg.to.map(sockaddr::socket_addr_to_storage);
    let hdr = libc::msghdr {
      msg_name: std::ptr::null_mut(),
      msg_namelen: 0,
      msg_iov: std::ptr::null_mut(),
      msg_iovlen: 0,
      msg_control: std::ptr::null_mut(),
      msg_controllen: 0,
      msg_flags: 0,
    };
    Some((iovecs, hdr, addr))
  }

  pub fn new() -> Self {
    Self::default()
  }

  /// Perform vectored read, choosing the appropriate syscall based on offset
  ///
  /// [`ReadFlags`](crate::backend::op::ReadFlags) has no flags yet, so there
  /// are none to apply.
  #[inline]
  fn do_readv(
    fd: RawFd,
    iovecs: *const libc::iovec,
    iov_count: usize,
    offset: Option<u64>,
  ) -> isize {
    let Ok(offset) = offset.map(libc::off_t::try_from).transpose() else {
      return -(libc::EINVAL as isize);
    };
    if iovecs.is_null() {
      return -(libc::EINVAL as isize);
    }

    let result = match offset {
      None => syscall!(raw readv(fd, iovecs, iov_count as i32)?),
      Some(offset) => {
        syscall!(raw preadv(fd, iovecs, iov_count as i32, offset)?)
      }
    };

    assert!(result >= 0, "error did not return");
    result
  }

  /// Reads into one region: `read`, or `pread` at an offset.
  #[inline]
  fn do_read(
    fd: RawFd,
    buf: *mut libc::c_void,
    len: usize,
    offset: Option<u64>,
  ) -> isize {
    let Ok(offset) = offset.map(libc::off_t::try_from).transpose() else {
      return -(libc::EINVAL as isize);
    };
    let result = match offset {
      None => syscall!(raw read(fd, buf, len)?),
      Some(offset) => syscall!(raw pread(fd, buf, len, offset)?),
    };
    assert!(result >= 0, "error did not return");
    result
  }

  /// Perform vectored write, choosing the appropriate syscall based on offset and flags
  #[inline]
  fn do_writev(
    fd: RawFd,
    iovecs: *const libc::iovec,
    iov_count: usize,
    offset: Option<u64>,
    flags: WriteFlags,
  ) -> isize {
    let Ok(offset) = offset.map(libc::off_t::try_from).transpose() else {
      return -(libc::EINVAL as isize);
    };
    if iovecs.is_null() {
      return -(libc::EINVAL as isize);
    }

    // Linux: native pwritev2 support
    #[cfg(target_os = "linux")]
    return syscall!(raw pwritev2(
      fd,
      iovecs,
      iov_count as i32,
      offset.unwrap_or(-1),
      crate::backend::native::write_flags(flags)
    ));

    #[cfg(not(target_os = "linux"))]
    {
      // Emulate APPEND: write at end of file
      let write_offset = if flags.contains(WriteFlags::APPEND) {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let result = syscall!(raw fstat(fd, stat.as_mut_ptr())?);
        assert_eq!(result, 0);
        // SAFETY: successful `fstat` initialized `stat`.
        Some(unsafe { stat.assume_init() }.st_size)
      } else {
        offset
      };

      let result = match (write_offset, iov_count) {
        // One region is a plain write: a cheaper call than the vectored
        // one.
        (None, 1) => {
          // SAFETY: the caller's array has one live entry.
          let one = unsafe { &*iovecs };
          syscall!(raw write(fd, one.iov_base, one.iov_len)?)
        }
        (Some(offset), 1) => {
          // SAFETY: as above.
          let one = unsafe { &*iovecs };
          syscall!(raw pwrite(fd, one.iov_base, one.iov_len, offset)?)
        }
        (None, _) => syscall!(raw writev(fd, iovecs, iov_count as i32)?),
        (Some(offset), _) => {
          syscall!(raw pwritev(fd, iovecs, iov_count as i32, offset)?)
        }
      };

      assert!(result >= 0, "error did not return");

      // SYNC takes precedence over DSYNC
      if flags.contains(WriteFlags::SYNC) {
        let _ = syscall!(raw fsync(fd)?);
      } else if flags.contains(WriteFlags::DSYNC) {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let _ = syscall!(raw fcntl(fd, libc::F_FULLFSYNC)?);
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let _ = syscall!(raw fdatasync(fd)?);
      }
      result
    }
  }

  /// The descriptor `op` waits on, and for what, if it is one that waits.
  fn waits_on(op: &Op) -> Option<(&Resource, Interest)> {
    match op {
      Op::Read { fd, .. } => Some((fd, Interest::READ)),
      Op::Write { fd, .. } => Some((fd, Interest::WRITE)),
      Op::Recv { fd, .. } => Some((fd, Interest::READ)),
      Op::Send { fd, .. } => Some((fd, Interest::WRITE)),
      Op::Accept { fd, .. } => Some((fd, Interest::READ)),
      Op::Connect { fd, .. } => Some((fd, Interest::WRITE)),
      Op::Socket { .. } => None,
      Op::Bind { .. } => None,
      Op::Listen { .. } => None,
      Op::Shutdown { .. } => None,
      Op::Fsync { .. } => None,
      Op::Ftruncate { .. } => None,
      Op::SetTimes { .. } => None,
      Op::OpenAt { .. } => None,
      Op::Stat { .. } => None,
      Op::ReadDir { .. } => None,
      Op::UnlinkAt { .. } => None,
      Op::RenameAt { .. } => None,
      Op::MkdirAt { .. } => None,
      Op::LinkAt { .. } => None,
      Op::ReadlinkAt { .. } => None,
      Op::GetCwd { .. } => None,
      #[cfg(unix)]
      Op::Spawn { .. } => None,
      Op::CloseDirect { .. }
      | Op::LinkTimeout { .. }
      | Op::AcceptMulti { .. }
      | Op::Nop => None,
    }
  }

  fn should_complete_immediately(op: &crate::backend::op::Op) -> bool {
    let fd = match op {
      // Only a file that can be sought takes an offset: a pipe or a
      // socket fails with `ESPIPE`, without waiting. That saves asking
      // what the descriptor is.
      Op::Read { offset: Some(_), .. } | Op::Write { offset: Some(_), .. } => {
        return true;
      }
      Op::Read { fd, .. } | Op::Write { fd, .. } => fd.as_raw_fd(),
      Op::Socket { .. } => return true,
      Op::Bind { .. } => return true,
      Op::Listen { .. } => return true,
      Op::Shutdown { .. } => return true,
      Op::Fsync { .. } => return true,
      Op::Ftruncate { .. } => return true,
      Op::SetTimes { .. } => return true,
      Op::OpenAt { .. } => return true,
      Op::Stat { .. } => return true,
      Op::ReadDir { .. } => return true,
      Op::UnlinkAt { .. } => return true,
      Op::RenameAt { .. } => return true,
      Op::MkdirAt { .. } => return true,
      Op::LinkAt { .. } => return true,
      Op::ReadlinkAt { .. } => return true,
      Op::GetCwd { .. } => return true,
      #[cfg(unix)]
      Op::Spawn { .. } => return true,
      Op::CloseDirect { .. }
      | Op::LinkTimeout { .. }
      | Op::AcceptMulti { .. } => return true,
      _ => return false,
    };

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if syscall!(raw fstat(fd, stat.as_mut_ptr())) < 0 {
      return false;
    }
    // SAFETY: successful `fstat` initialized `stat`.
    let stat = unsafe { stat.assume_init() };

    let kind = stat.st_mode & libc::S_IFMT;
    kind == libc::S_IFREG
      || (kind == libc::S_IFIFO
        && matches!(op, Op::Read { .. })
        && Self::fifo_end_unseen(fd))
  }

  /// Whether `fd` is a FIFO whose end the poller never reports, in blocking
  /// mode: one to read at once, as a regular file is, waiting on this thread
  /// as its open did.
  ///
  /// On Apple's systems kqueue watches a FIFO opened from a path through its
  /// vnode. The kernel posts to the vnode when bytes are written or read,
  /// not when the last writer closes, and the read filter fires only while
  /// there are bytes, so a read parked at the end would wait forever. A pipe
  /// from `pipe(2)` is a FIFO too, but kqueue reports its end: it has no
  /// path, which `F_GETPATH` finds.
  #[cfg(target_vendor = "apple")]
  fn fifo_end_unseen(fd: RawFd) -> bool {
    let mut path = [0 as libc::c_char; libc::PATH_MAX as usize];
    if syscall!(raw fcntl(fd, libc::F_GETPATH, path.as_mut_ptr())) < 0 {
      return false;
    }
    let flags = syscall!(raw fcntl(fd, libc::F_GETFL));
    flags >= 0 && flags & libc::O_NONBLOCK as isize == 0
  }

  /// Everywhere else the poller reports a FIFO's end.
  #[cfg(not(target_vendor = "apple"))]
  fn fifo_end_unseen(_fd: RawFd) -> bool {
    false
  }

  /// Validate malformed ops that should fail immediately without readiness registration.
  fn validate_op(op: &crate::backend::op::Op) -> Option<isize> {
    match op {
      Op::Read { offset, .. } | Op::Write { offset, .. }
        if !is_valid_file_offset(*offset) =>
      {
        Some(-(libc::EINVAL as isize))
      }
      Op::Ftruncate { len, .. } if !is_valid_file_offset(Some(*len)) => {
        Some(-(libc::EINVAL as isize))
      }
      Op::SetTimes { accessed, modified, .. }
        if !is_valid_file_time(*accessed) || !is_valid_file_time(*modified) =>
      {
        Some(-(libc::EINVAL as isize))
      }
      _ => None,
    }
  }

  /// Try to execute an operation (non-blocking syscall)
  /// Returns positive on success (bytes transferred), negative on error (-errno)
  fn exec_op(op: &crate::backend::op::Op) -> isize {
    Self::exec_op_with_socket_flags(op, 0)
  }

  /// A read or write of one region at a valid offset, with no write
  /// flags: the most common operation, performed with one question asked
  /// of it. Only a file that can be sought takes an offset, and one never
  /// waits. `None` for any other operation, which [`perform_now`] and
  /// [`exec_op_with_socket_flags`] take.
  ///
  /// [`perform_now`]: Self::perform_now
  /// [`exec_op_with_socket_flags`]: Self::exec_op_with_socket_flags
  #[inline]
  fn at_offset_now(op: &Op) -> Option<isize> {
    match op {
      Op::Read { fd, iovecs, iov_count: 1, offset: Some(offset), flags: _ } => {
        let offset = Self::seek_offset(*offset)?;
        // SAFETY: the op's one region stays live until this call returns.
        let region = unsafe { iovecs.as_ref() };
        Some(syscall!(raw pread(
          fd.as_raw_fd(),
          region.bytes_ptr().cast(),
          region.bytes_len(),
          offset
        )))
      }
      Op::Write { fd, iovecs, iov_count: 1, offset: Some(offset), flags }
        if flags.is_empty() =>
      {
        let offset = Self::seek_offset(*offset)?;
        // SAFETY: as above.
        let region = unsafe { iovecs.as_ref() };
        Some(syscall!(raw pwrite(
          fd.as_raw_fd(),
          region.bytes_ptr().cast(),
          region.bytes_len(),
          offset
        )))
      }
      _ => None,
    }
  }

  /// `offset` as the system's, when it is a valid one. An offset past
  /// [`FILE_OFFSET_MAX`](crate::backend::op::FILE_OFFSET_MAX) is not: it
  /// is left for [`validate_op`](Self::validate_op) to refuse.
  #[inline]
  fn seek_offset(offset: u64) -> Option<libc::off_t> {
    if !is_valid_file_offset(Some(offset)) {
      return None;
    }
    libc::off_t::try_from(offset).ok()
  }

  /// Performs `op` on this thread if that takes no waiting: one that never
  /// waits on a descriptor, or a socket operation with data or room there
  /// already. Otherwise it has to wait, and says whether it found that out.
  fn perform_now(op: &Op) -> Now {
    if let Some(result) = Self::at_offset_now(op) {
      return Now::Done(result);
    }
    if matches!(op, Op::Nop) {
      return Now::Done(0);
    }
    if Self::should_complete_immediately(op) {
      return Now::Done(Self::exec_op(op));
    }
    Self::try_socket_immediately(op)
  }

  /// Try nonblocking sockets before paying for readiness registration. Preserve
  /// the existing behavior for externally supplied blocking descriptors.
  fn try_socket_immediately(op: &Op) -> Now {
    match op {
      // A receive that does not wait takes what is there, whichever mode
      // the socket is in: there is nothing to ask the descriptor.
      Op::Recv { .. } => {}
      // One buffer, the common case: sent without asking the descriptor
      // anything first.
      Op::Send { fd, msg, flags } if Self::send_is_plain(msg) => {
        // SAFETY: the message's one buffer stays live until this call
        // returns.
        let buf = unsafe { msg.bufs.as_ref() };
        let os_flags = crate::backend::native::send_flags(*flags);
        let result = match msg.to {
          None => {
            Self::send_one(fd.as_raw_fd(), buf.ptr.as_ptr(), buf.len, os_flags)
          }
          Some(to) => Self::sendto_one(
            fd.as_raw_fd(),
            buf.ptr.as_ptr(),
            buf.len,
            os_flags,
            to,
          ),
        };
        return match result {
          Some(result) => Now::Done(result),
          None => Now::NotReady,
        };
      }
      // A send that does not wait may stop short where a blocking socket
      // would go on, so a blocking one is left to wait for room.
      Op::Send { fd, .. } => {
        let flags = syscall!(raw fcntl(fd.as_raw_fd(), libc::F_GETFL));
        if flags < 0 || flags & libc::O_NONBLOCK as isize == 0 {
          return Now::Untried;
        }
      }
      _ => return Now::Untried,
    }
    // Also set the per-call flag so a concurrent change to O_NONBLOCK cannot
    // turn this speculative attempt into a blocking call.
    let result = Self::exec_op_with_socket_flags(op, libc::MSG_DONTWAIT);
    if Self::would_block(result) { Now::NotReady } else { Now::Done(result) }
  }

  /// Sends one buffer without waiting. `None` when there is no room at
  /// all: the send then waits for some.
  ///
  /// Only a send that stops short has to know whether its socket blocks.
  /// One that blocks would have gone on until everything was sent, so the
  /// rest is sent that way. Any other is reported as it is.
  ///
  /// Sending the rest blocks this thread until the peer has taken it. So
  /// did the send this replaces: it waited for room, then sent everything
  /// with a call that blocks. A socket that must never hold the driver up
  /// is one that does not block.
  fn send_one(
    fd: RawFd,
    bytes: *const u8,
    len: usize,
    flags: i32,
  ) -> Option<isize> {
    let sent =
      syscall!(raw send(fd, bytes.cast(), len, flags | libc::MSG_DONTWAIT));
    if Self::would_block(sent) {
      return None;
    }
    if sent < 0 || sent as usize >= len {
      return Some(sent);
    }
    let mode = syscall!(raw fcntl(fd, libc::F_GETFL));
    if mode < 0 || mode & libc::O_NONBLOCK as isize != 0 {
      return Some(sent);
    }
    let mut done = sent as usize;
    // `len` bounds it: each pass sends at least one more byte, or ends.
    while done < len {
      // SAFETY: `done` is within the buffer, which stays live for the
      // call.
      let rest = unsafe { bytes.add(done) };
      let more = syscall!(raw send(fd, rest.cast(), len - done, flags));
      if more <= 0 {
        // What was sent is what is reported, as a blocking send that is
        // cut short reports it.
        break;
      }
      done += more as usize;
    }
    Some(done as isize)
  }

  /// Sends one buffer to `to` without waiting, like [`send_one`](Self::send_one).
  fn sendto_one(
    fd: RawFd,
    bytes: *const u8,
    len: usize,
    flags: i32,
    to: std::net::SocketAddr,
  ) -> Option<isize> {
    let (storage, addrlen) =
      crate::backend::impls::sockaddr::socket_addr_to_storage(to);
    let addr = (&storage as *const libc::sockaddr_storage).cast();
    let sent = syscall!(raw sendto(
      fd,
      bytes.cast(),
      len,
      flags | libc::MSG_DONTWAIT,
      addr,
      addrlen
    ));
    if sent == EAGAIN_NEG || sent == EWOULDBLOCK_NEG {
      return None;
    }
    if sent < 0 || sent as usize >= len {
      return Some(sent);
    }
    let mode = syscall!(raw fcntl(fd, libc::F_GETFL));
    if mode < 0 || mode & libc::O_NONBLOCK as isize != 0 {
      return Some(sent);
    }
    let mut done = sent as usize;
    // `len` bounds it: each pass sends at least one more byte, or ends.
    while done < len {
      // SAFETY: `done` is within the buffer, which stays live for the call.
      let rest = unsafe { bytes.add(done) };
      let more =
        syscall!(raw sendto(fd, rest.cast(), len - done, flags, addr, addrlen));
      if more <= 0 {
        break;
      }
      done += more as usize;
    }
    Some(done as isize)
  }

  /// Performs synchronous Unix filesystem/process ops on this thread.
  fn exec_fs_op(op: &Op) -> Option<isize> {
    Some(match op {
      Op::ReadDir { .. } => {
        unix_ops::read_dir(op, Self::read_dir_entries_readdir)
      }
      Op::UnlinkAt { dir_fd, path, kind } => {
        unix_ops::unlinkat(dir_fd, path, *kind)
      }
      Op::RenameAt { old_dir_fd, old_path, new_dir_fd, new_path } => {
        unix_ops::renameat(old_dir_fd, old_path, new_dir_fd, new_path)
      }
      Op::MkdirAt { dir_fd, path, mode } => {
        unix_ops::mkdirat(dir_fd, path, *mode)
      }
      Op::LinkAt { kind, source_dir_fd, source_path, new_dir_fd, new_path } => {
        unix_ops::linkat(
          *kind,
          source_dir_fd,
          source_path,
          new_dir_fd,
          new_path,
        )
      }
      Op::ReadlinkAt { dir_fd, path, buf, buf_len } => {
        unix_ops::readlinkat(dir_fd, path, *buf, *buf_len)
      }
      Op::GetCwd { out } => unix_ops::getcwd(*out),
      Op::Spawn { spec } => unix_ops::spawn(spec),
      Op::Ftruncate { fd, len } => unix_ops::ftruncate(fd, *len),
      Op::SetTimes { target, accessed, modified } => {
        unix_ops::set_times(target, *accessed, *modified)
      }
      _ => return None,
    })
  }

  /// Performs `op` on this thread, with `socket_flags` added to a receive's
  /// or a send's own flags. Returns what [`exec_op`](Self::exec_op) does.
  fn exec_op_with_socket_flags(op: &Op, socket_flags: i32) -> isize {
    if let Some(res) = Self::exec_fs_op(op) {
      return res;
    }
    match op {
      // One region, the common case, is a plain read: no array of regions
      // to build, and a cheaper call than the vectored one.
      Op::Read { fd, iovecs, iov_count: 1, offset, flags: _ } => {
        Self::exec_read_one(fd.as_raw_fd(), *iovecs, *offset)
      }
      Op::Read { fd, iovecs, iov_count, offset, flags: _ } => {
        Self::exec_read_vectored(fd.as_raw_fd(), *iovecs, *iov_count, *offset)
      }
      Op::Write { fd, iovecs, iov_count: 1, offset, flags } => {
        Self::exec_write_one(fd.as_raw_fd(), *iovecs, *offset, *flags)
      }
      Op::Write { fd, iovecs, iov_count, offset, flags } => {
        let fd = fd.as_raw_fd();
        Self::exec_write_vectored(fd, *iovecs, *iov_count, *offset, *flags)
      }
      // One buffer and no address to report, the common case, is a plain
      // receive: no message header to build, and a cheaper call.
      Op::Recv { fd, msg, flags } if Self::recv_is_plain(msg) => {
        Self::exec_recv_one(fd.as_raw_fd(), msg, *flags, socket_flags)
      }
      Op::Recv { fd, msg, flags } => {
        Self::exec_recv_msg(fd.as_raw_fd(), msg, *flags, socket_flags)
      }
      Op::Send { fd, msg, flags } if Self::send_is_plain(msg) => {
        Self::exec_send_one(fd.as_raw_fd(), msg, *flags, socket_flags)
      }
      Op::Send { fd, msg, flags } => {
        Self::exec_send_msg(fd.as_raw_fd(), msg, *flags, socket_flags)
      }
      Op::Accept { fd, addr } => Self::exec_accept(fd.as_raw_fd(), *addr),
      Op::Connect { fd, .. } => Self::exec_connect(fd.as_raw_fd()),
      Op::OpenAt { dir_fd, path, flags, mode } => {
        Self::exec_open_at(dir_fd.as_raw_fd(), path, *flags, *mode)
      }
      Op::Stat { target, out } => Self::exec_stat(target, *out),
      Op::Socket { domain, ty, proto } => {
        Self::exec_socket(*domain, *ty, *proto)
      }
      Op::Bind { fd, addr } => Self::exec_bind(fd.as_raw_fd(), addr),
      Op::Listen { fd, backlog } => {
        syscall!(raw listen(fd.as_raw_fd(), *backlog))
      }
      Op::Shutdown { fd, how } => Self::exec_shutdown(fd.as_raw_fd(), *how),
      Op::Fsync { fd, data_only } => {
        Self::exec_fsync(fd.as_raw_fd(), *data_only)
      }
      Op::CloseDirect { .. }
      | Op::LinkTimeout { .. }
      | Op::AcceptMulti { .. } => -(libc::ENOTSUP as isize),
      Op::Nop => 0,
      _ => unreachable!("filesystem op handled by exec_fs_op"),
    }
  }

  /// Reads into an operation's one region at `iovecs`: no array of regions
  /// to build.
  #[inline]
  fn exec_read_one(
    fd: RawFd,
    iovecs: std::ptr::NonNull<crate::backend::op::RawBufMut<'static>>,
    offset: Option<u64>,
  ) -> isize {
    // SAFETY: the op's one region stays live until this call returns.
    let region = unsafe { iovecs.as_ref() };
    Self::do_read(fd, region.bytes_ptr().cast(), region.bytes_len(), offset)
  }

  /// Reads into an operation's `iov_count` regions at `iovecs`, lowered to
  /// the system's array of them. Too many regions is `EINVAL`.
  #[inline]
  fn exec_read_vectored(
    fd: RawFd,
    iovecs: std::ptr::NonNull<crate::backend::op::RawBufMut<'static>>,
    iov_count: usize,
    offset: Option<u64>,
  ) -> isize {
    // SAFETY: the op's descriptor array stays live until this syscall returns.
    let Some(native_iovecs) =
      (unsafe { crate::backend::impls::iovec::fill_iovecs(iovecs, iov_count) })
    else {
      return -(libc::EINVAL as isize);
    };
    Self::do_readv(fd, native_iovecs.as_ptr(), iov_count, offset)
  }

  /// Writes an operation's one region at `iovecs`, as a one-entry array
  /// on the stack.
  #[inline]
  fn exec_write_one(
    fd: RawFd,
    iovecs: std::ptr::NonNull<crate::backend::op::RawBuf<'static>>,
    offset: Option<u64>,
    flags: WriteFlags,
  ) -> isize {
    // SAFETY: the op's one region stays live until this call returns.
    let region = unsafe { iovecs.as_ref() };
    let one = libc::iovec {
      iov_base: region.bytes_ptr().cast(),
      iov_len: region.bytes_len(),
    };
    Self::do_writev(fd, &raw const one, 1, offset, flags)
  }

  /// Writes an operation's `iov_count` regions at `iovecs`, lowered to the
  /// system's array of them. Too many regions is `EINVAL`.
  #[inline]
  fn exec_write_vectored(
    fd: RawFd,
    iovecs: std::ptr::NonNull<crate::backend::op::RawBuf<'static>>,
    iov_count: usize,
    offset: Option<u64>,
    flags: WriteFlags,
  ) -> isize {
    // SAFETY: the op's descriptor array stays live until this syscall returns.
    let Some(native_iovecs) =
      (unsafe { crate::backend::impls::iovec::fill_iovecs(iovecs, iov_count) })
    else {
      return -(libc::EINVAL as isize);
    };
    Self::do_writev(fd, native_iovecs.as_ptr(), iov_count, offset, flags)
  }

  /// Whether `msg` is one buffer: the common case, which a plain `recv` or
  /// `recvfrom` takes, with no message header or iovec array to build.
  #[inline]
  fn recv_is_plain(msg: &MsgRecv) -> bool {
    msg.buf_count.get() == 1
  }

  /// Whether `msg` is one buffer: the common case, which a plain `send` or
  /// `sendto` takes, with no message header or iovec array to build.
  #[inline]
  fn send_is_plain(msg: &MsgSend) -> bool {
    msg.buf_count.get() == 1
  }

  /// Receives into `msg`'s one buffer with a plain `recv`, or `recvfrom`
  /// when `msg` asks for the sender's address: no message header to build.
  /// `socket_flags` are added to the system's `flags`.
  #[inline]
  fn exec_recv_one(
    fd: RawFd,
    msg: &MsgRecv,
    flags: RecvFlags,
    socket_flags: i32,
  ) -> isize {
    assert_eq!(msg.buf_count.get(), 1, "a plain receive has one buffer");
    let flags = crate::backend::native::recv_flags(flags) | socket_flags;
    // SAFETY: the message's one buffer stays live until this call returns.
    let buf = unsafe { msg.bufs.as_ref() };
    let Some(out) = msg.from else {
      return syscall!(raw recv(fd, buf.ptr.as_ptr().cast(), buf.len, flags));
    };
    // SAFETY: `sockaddr_storage` is POD and may be zero-initialized.
    let mut storage = unsafe { std::mem::zeroed::<libc::sockaddr_storage>() };
    let mut len =
      std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let result = syscall!(raw recvfrom(
      fd,
      buf.ptr.as_ptr().cast(),
      buf.len,
      flags,
      (&mut storage as *mut libc::sockaddr_storage).cast(),
      &mut len
    ));
    if result >= 0
      && let Ok(addr) = sockaddr::socket_addr_buf_from_storage(&storage, len)
    {
      // SAFETY: `out` points to operation-owned output storage.
      unsafe {
        *out.as_ptr() = addr;
      }
    }
    result
  }

  /// Receives into `msg` with `recvmsg`, and stores the sender's address
  /// where `msg` asks for it. `socket_flags` are added to the system's
  /// `flags`.
  #[inline]
  fn exec_recv_msg(
    fd: RawFd,
    msg: &MsgRecv,
    flags: RecvFlags,
    socket_flags: i32,
  ) -> isize {
    let flags = crate::backend::native::recv_flags(flags) | socket_flags;
    let Some((mut iovecs, mut hdr, mut addr)) = Self::lower_recv_msg(msg)
    else {
      return -(libc::EINVAL as isize);
    };
    hdr.msg_iov = iovecs.as_mut_ptr();
    hdr.msg_iovlen = msg.buf_count.get() as _;
    if let Some((storage, len)) = addr.as_mut() {
      hdr.msg_name = (storage as *mut libc::sockaddr_storage).cast();
      hdr.msg_namelen = *len;
    }
    let result = syscall!(raw recvmsg(fd, &mut hdr, flags));
    if result >= 0
      && let (Some(out), Some((storage, len))) = (msg.from, addr.as_ref())
      && let Ok(addr) = sockaddr::socket_addr_buf_from_storage(storage, *len)
    {
      // SAFETY: `out` points to caller-provided writable address storage.
      unsafe {
        *out.as_ptr() = addr;
      }
    }
    result
  }

  /// Sends `msg`'s one buffer with a plain `send`, or `sendto` when `msg`
  /// names an address: no message header to build. `socket_flags` are added
  /// to the system's `flags`.
  #[inline]
  fn exec_send_one(
    fd: RawFd,
    msg: &MsgSend,
    flags: SendFlags,
    socket_flags: i32,
  ) -> isize {
    assert_eq!(msg.buf_count.get(), 1, "a plain send has one buffer");
    let flags = crate::backend::native::send_flags(flags) | socket_flags;
    // SAFETY: the message's one buffer stays live until this call returns.
    let buf = unsafe { msg.bufs.as_ref() };
    let Some(to) = msg.to else {
      return syscall!(raw send(fd, buf.ptr.as_ptr().cast(), buf.len, flags));
    };
    let (storage, addrlen) =
      crate::backend::impls::sockaddr::socket_addr_to_storage(to);
    syscall!(raw sendto(
      fd,
      buf.ptr.as_ptr().cast(),
      buf.len,
      flags,
      (&storage as *const libc::sockaddr_storage).cast(),
      addrlen
    ))
  }

  /// Sends `msg` with `sendmsg`, to the address it names if it names one.
  /// `socket_flags` are added to the system's `flags`.
  #[inline]
  fn exec_send_msg(
    fd: RawFd,
    msg: &MsgSend,
    flags: SendFlags,
    socket_flags: i32,
  ) -> isize {
    let flags = crate::backend::native::send_flags(flags) | socket_flags;
    let Some((mut iovecs, mut hdr, mut addr)) = Self::lower_send_msg(msg)
    else {
      return -(libc::EINVAL as isize);
    };
    hdr.msg_iov = iovecs.as_mut_ptr();
    hdr.msg_iovlen = msg.buf_count.get() as _;
    if let Some((storage, len)) = addr.as_mut() {
      hdr.msg_name = (storage as *mut libc::sockaddr_storage).cast();
      hdr.msg_namelen = *len;
    }
    syscall!(raw sendmsg(fd, &mut hdr, flags))
  }

  /// Accepts a connection on `fd`, made close-on-exec and nonblocking, and
  /// stores the peer's address at `addr`. The new descriptor is closed
  /// again if either fails.
  fn exec_accept(
    fd: RawFd,
    addr: std::ptr::NonNull<crate::backend::op::SocketAddrBuf>,
  ) -> isize {
    // SAFETY: `sockaddr_storage` is POD and may be zero-initialized.
    let mut storage = unsafe { std::mem::zeroed::<libc::sockaddr_storage>() };
    let mut len =
      std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let result = syscall!(raw accept(fd, (&mut storage as *mut libc::sockaddr_storage).cast(), &mut len));
    if result < 0 {
      return result;
    }
    let accepted_fd = result as RawFd;
    if let Err(err) = Self::configure_socket_fd(accepted_fd) {
      let _ = syscall!(raw close(accepted_fd));
      return neg_errno(&err);
    }
    match sockaddr::socket_addr_buf_from_storage(&storage, len) {
      Ok(peer) => {
        // SAFETY: `addr` points to caller-provided writable peer storage.
        unsafe { *addr.as_ptr() = peer }
      }
      Err(err) => {
        let _ = syscall!(raw close(accepted_fd));
        return neg_errno(&err);
      }
    }
    result
  }

  /// How the connect under way on `fd` ended: its socket's pending error,
  /// which the poller waited for it to be writable to read.
  fn exec_connect(fd: RawFd) -> isize {
    let mut err: i32 = 0;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    let ret = syscall!(raw getsockopt(
      fd,
      libc::SOL_SOCKET,
      libc::SO_ERROR,
      (&mut err as *mut i32).cast(),
      &mut len,
    ));
    if ret < 0 {
      ret
    } else if err == 0 {
      0
    } else {
      -(err as isize)
    }
  }

  /// Opens `path` relative to `dir_fd`. Flags the system has no word for
  /// are refused with the errno [`open_flags`] gives.
  ///
  /// [`open_flags`]: crate::backend::native::open_flags
  fn exec_open_at(
    dir_fd: RawFd,
    path: &std::ffi::CStr,
    flags: crate::backend::op::OpenFlags,
    mode: crate::backend::op::FileMode,
  ) -> isize {
    match crate::backend::native::open_flags(flags) {
      Ok(flags) => syscall!(raw openat(
        dir_fd,
        path.as_ptr(),
        flags,
        libc::c_uint::from(crate::backend::native::file_mode(mode)),
      )),
      Err(errno) => -(errno as isize),
    }
  }

  /// Stats what `target` names and, when that succeeds, stores the result
  /// at `out`.
  fn exec_stat(
    target: &crate::backend::op::StatTarget,
    out: std::ptr::NonNull<crate::backend::op::FileStat>,
  ) -> isize {
    use crate::backend::op::StatTarget;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let result = match target {
      StatTarget::Path { dir_fd, path, follow_symlinks } => {
        let flags =
          if *follow_symlinks { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        syscall!(raw fstatat(
          dir_fd.as_raw_fd(),
          path.as_ptr(),
          stat.as_mut_ptr(),
          flags,
        ))
      }
      StatTarget::Fd { fd } => {
        syscall!(raw fstat(fd.as_raw_fd(), stat.as_mut_ptr()))
      }
    };
    if result >= 0 {
      // SAFETY: successful `fstatat`/`fstat` initialized `stat`.
      let stat = unsafe { stat.assume_init() };
      // SAFETY: `out` points to caller-provided writable result storage.
      unsafe {
        *out.as_ptr() = file_stat_from_raw(&stat);
      }
    }
    result
  }

  /// Makes a socket, close-on-exec and nonblocking. It is closed again if
  /// either fails.
  fn exec_socket(
    domain: crate::backend::op::SockDomain,
    ty: crate::backend::op::SockType,
    proto: crate::backend::op::SockProto,
  ) -> isize {
    let (domain, ty, proto) = match sockaddr::socket_to_raw(domain, ty, proto) {
      Ok(raw) => raw,
      Err(errno) => return -(errno as isize),
    };
    let result = syscall!(raw socket(domain, ty, proto));
    if result < 0 {
      return result;
    }
    let fd = result as RawFd;
    if let Err(err) = Self::configure_socket_fd(fd) {
      let _ = syscall!(raw close(fd));
      return neg_errno(&err);
    }
    result
  }

  /// Binds `fd` to `addr`, lowered to the system's address.
  fn exec_bind(fd: RawFd, addr: &crate::backend::op::SocketAddrBuf) -> isize {
    match sockaddr::socket_addr_buf_to_storage(addr) {
      Ok((storage, len)) => syscall!(raw bind(
        fd,
        (&storage as *const libc::sockaddr_storage).cast(),
        len
      )),
      Err(err) => neg_errno(&err),
    }
  }

  /// Shuts down `how` much of the connection on `fd`.
  fn exec_shutdown(fd: RawFd, how: crate::backend::op::ShutdownHow) -> isize {
    use crate::backend::op::ShutdownHow;
    let how = match how {
      ShutdownHow::Read => libc::SHUT_RD,
      ShutdownHow::Write => libc::SHUT_WR,
      ShutdownHow::Both => libc::SHUT_RDWR,
    };
    syscall!(raw shutdown(fd, how))
  }

  fn exec_fsync(fd: RawFd, data_only: bool) -> isize {
    if data_only {
      #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
      ))]
      {
        syscall!(raw fdatasync(fd))
      }
      #[cfg(not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
      )))]
      {
        syscall!(raw fsync(fd))
      }
    } else {
      syscall!(raw fsync(fd))
    }
  }
}

impl IoBackend for Poller {
  fn init(&mut self, cap: usize) -> io::Result<()> {
    self.init_in(cap, AllocHandle::global())
  }

  fn init_in(&mut self, cap: usize, alloc: AllocHandle) -> io::Result<()> {
    let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
    let sys = sys::OsPoller::new_in(alloc.clone())?;
    let events = Events::try_with_capacity_in(cap.min(4096), alloc.clone())?;
    let parked = PerOp::try_new_in(cap, alloc.clone()).map_err(oom)?;
    self.sys = Some(sys);
    self.events = events;
    self.parked = parked;
    self.registrations.clear();
    self.alloc = alloc;
    Ok(())
  }

  fn attempt(&mut self, offered: Offered<'_>) -> Attempted {
    let op = offered.as_op();
    // The common case first: it is valid, and done.
    if let Some(result) = Self::at_offset_now(op) {
      // SAFETY: the call was made on this thread and has returned, so
      // nothing uses the operation's addresses any more, and the result is
      // the system call's own.
      return unsafe { offered.finish(result) };
    }
    // One that is not valid is left for `start` to refuse.
    if Self::validate_op(op).is_some() {
      return offered.decline();
    }
    let (due, has_backoff) = self.check_event_due(op);
    if due {
      return offered.decline();
    }
    match Self::perform_now(op) {
      // SAFETY: the call was made on this thread and has returned, so
      // nothing uses the operation's addresses any more, and the result is
      // the system call's own.
      Now::Done(result) => {
        if has_backoff {
          self.reset_read_backoff(op);
        }
        unsafe { offered.finish(result) }
      }
      Now::NotReady => {
        self.found_not_ready(op);
        offered.decline()
      }
      Now::Untried => offered.decline(),
    }
  }

  fn start(
    &mut self,
    queued: Queued<'_>,
    _step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    if let Some(result) = Self::validate_op(queued.as_op()) {
      return queued.refuse(result);
    }
    // What was tried when it was offered need not be tried again: it was
    // declined because it has to wait.
    let attempted = queued.was_attempted();
    let (started, key, op) = queued.begin();
    if !attempted && !self.event_due(op) {
      match Self::perform_now(op) {
        Now::Done(result) => {
          report(done, key, result);
          return started;
        }
        Now::NotReady => self.found_not_ready(op),
        Now::Untried => {}
      }
    }

    if let Op::Connect { fd, addr } = &*op {
      let Ok((storage, len)) = sockaddr::socket_addr_buf_to_storage(addr)
      else {
        report(done, key, -(libc::EINVAL as isize));
        return started;
      };
      let result = syscall!(raw connect(
        fd.as_raw_fd(),
        (&storage as *const libc::sockaddr_storage).cast(),
        len,
      ));

      if let Some(result) = Self::connect_finished(result) {
        report(done, key, result);
        return started;
      }
    }

    // It waits for its descriptor: the poller keeps it until then.
    self.park(key, std::mem::replace(op, Op::Nop), done);
    started
  }

  fn cancel(&mut self, key: OpKey, done: &mut Done<'_>) {
    // This backend performs the I/O itself once the descriptor is ready, so
    // nothing outside it uses the op's memory: it can be dropped right away.
    let Some(op) = self.parked.take(key) else {
      return;
    };
    // SAFETY: the operation was parked, so no call is using its addresses,
    // and none will: it is out of `parked`. The result is negative.
    unsafe { done.cancelled(key, -(libc::ECANCELED as isize)) };
    // The others waiting on its descriptor go on waiting, and the OS goes
    // on watching it: an event that comes with nobody waiting is recorded.
    let Some((resource, interest)) = Self::waits_on(&op) else {
      return;
    };
    if let Some(registration) =
      self.registrations.get_mut(&resource.as_raw_fd())
    {
      registration.queue(interest).retain(|waiting| *waiting != key);
    }
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Done<'_>,
  ) -> io::Result<()> {
    let reported = done.waiting() > 0;
    if reported && self.parked.is_empty() {
      return Ok(());
    }

    let nonblocking = timeout == Some(Duration::ZERO);
    // Immediate socket completions must not starve previously registered I/O.
    // Poll pending readiness too, without blocking delivery of ready results.
    let timeout = if reported { Some(Duration::ZERO) } else { timeout };

    let Some(sys) = self.sys.as_ref() else {
      panic!("Poller not initialized: the driver calls init first");
    };
    look_then_sleep(sys, &mut self.events, &mut self.spin, timeout)?;

    // The events the wait took bound it: one is handled each pass.
    for _ in 0..self.events.len() {
      let Some(event) = self.events.pop_event() else {
        unreachable!("one event is taken a pass, of as many as there are");
      };
      self.wait_event(event, nonblocking, done);
    }
    assert!(self.events.is_empty(), "every event was handled");
    Ok(())
  }

  fn resource_close(&self) -> crate::api::resource::ResourceClose {
    crate::api::resource::ResourceClose::native()
  }
}
