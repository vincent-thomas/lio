//! Small writes to a file, gathered into one system call.
//!
//! A guest that writes a file a few KiB at a time would make a system call
//! for every write. A file stream's writes smaller than [`GATHER`] are
//! copied into its [`Gathered`] buffer instead, and the guest's write is
//! over at once. The buffer goes to the kernel as one write when it holds
//! [`FLUSH`] bytes, when a larger write comes, and when the stream ends.
//!
//! The guest never sees a file without its own writes: every filesystem
//! call it makes, and every read from a file stream, first waits until
//! every buffer on this thread has been written ([`settled`]). Two things
//! do change, as with any buffered writer:
//!
//! - Another process sees the bytes only once they are flushed.
//! - A write that fails is reported on the stream's next write, or in its
//!   status, not on the guest write whose bytes it carried.

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::io;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

use lio::api;
use lio::api::resource::Resource;

use crate::lend::{Stat, bump};
use crate::local::Local;

/// Writes smaller than this are gathered. A larger one goes to the kernel
/// straight from the guest, after what was gathered.
pub(crate) const GATHER: usize = 128 * 1024;

/// A buffer this full is flushed. One system call per MiB costs less than
/// copying it: 64 KiB writes gathered this way beat sending each from guest
/// memory (`bench-guest write`, 31 against 45 ms for 256 MiB).
const FLUSH: usize = 1024 * 1024;

/// How many buffers wait across streams on this thread.
const SPARE_BUFS: usize = 8;

thread_local! {
  /// Every buffer on this thread, for [`settled`] to flush.
  static ALL: RefCell<Vec<Weak<Gathered>>> = const { RefCell::new(Vec::new()) };
  /// How many of them are alive: with none, there is nothing to settle,
  /// and a filesystem call asks no more than this.
  static LIVE: Cell<usize> = const { Cell::new(0) };
  /// Buffers left behind by ended file streams, for the next ones.
  static BUFS: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

fn take_buf() -> Vec<u8> {
  BUFS.with(|bufs| bufs.borrow_mut().pop()).unwrap_or_default()
}

fn return_buf(mut buf: Vec<u8>) {
  if buf.capacity() == 0 || buf.capacity() > 2 * FLUSH {
    return;
  }
  buf.clear();
  BUFS.with(|bufs| {
    let mut bufs = bufs.borrow_mut();
    if bufs.len() < SPARE_BUFS {
      bufs.push(buf);
    }
  });
}

/// Whether any buffer is alive on this thread.
#[inline]
pub(crate) fn any() -> bool {
  LIVE.with(Cell::get) > 0
}

impl Drop for Gathered {
  fn drop(&mut self) {
    LIVE.with(|live| live.set(live.get() - 1));
    return_buf(std::mem::take(self.spare.get_mut()));
    let buf = std::mem::take(self.buf.get_mut());
    if buf.is_empty() {
      return_buf(buf);
    }
  }
}

/// What [`Gathered::end`] runs once every write has come back: with the
/// first error, if one failed.
type Ended = Box<dyn FnOnce(Option<io::Error>)>;

/// One file stream's gathered writes.
pub(crate) struct Gathered {
  file: Resource,
  /// Bytes the guest wrote and the kernel has not been given, which go at
  /// `offset`.
  buf: RefCell<Vec<u8>>,
  offset: Cell<u64>,
  /// A buffer back from the kernel, for the next flush.
  spare: RefCell<Vec<u8>>,
  /// Writes given to the kernel that have not come back.
  in_flight: Cell<usize>,
  /// The first write that failed, until the stream reports it.
  error: Cell<Option<io::Error>>,
  /// Woken when the last write in flight comes back.
  waiting: RefCell<Vec<Waker>>,
  /// Set once the stream has ended.
  ended: Cell<Option<Ended>>,
}

/// A stream's [`Gathered`], where a `Send` value has to hold it.
pub(crate) type GatheredRef = Local<Rc<Gathered>>;

impl Gathered {
  /// A buffer for writes to `file`, the first of them at `offset`.
  pub(crate) fn new(file: Resource, offset: u64) -> GatheredRef {
    let gathered = Rc::new(Self {
      file,
      buf: RefCell::new(Vec::new()),
      offset: Cell::new(offset),
      spare: RefCell::new(Vec::new()),
      in_flight: Cell::new(0),
      error: Cell::new(None),
      waiting: RefCell::new(Vec::new()),
      ended: Cell::new(None),
    });
    LIVE.with(|live| live.set(live.get() + 1));
    ALL.with(|all| {
      let mut all = all.borrow_mut();
      all.retain(|weak| weak.strong_count() > 0);
      all.push(Rc::downgrade(&gathered));
    });
    Local::new(gathered)
  }

  /// Takes the first write that failed, to report it.
  pub(crate) fn take_error(&self) -> Option<io::Error> {
    self.error.take()
  }

  /// Whether a flush is still in flight with the buffer full again: the
  /// next write waits until it comes back.
  pub(crate) fn is_full(&self, cx: &mut Context<'_>) -> bool {
    let full = self.in_flight.get() > 0 && self.buf.borrow().len() >= FLUSH;
    if full {
      self.waiting.borrow_mut().push(cx.waker().clone());
    }
    full
  }

  /// Copies `data` in. It goes at `at`, where the stream is: the buffer
  /// starts there if it is empty. Flushes once the buffer holds
  /// [`FLUSH`] bytes, unless a flush is still in flight: the full buffer
  /// then waits for it ([`is_full`](Self::is_full) holds the next write
  /// back), so a stream holds at most two buffers.
  pub(crate) fn push(self: &Rc<Self>, at: u64, data: &[u8]) {
    bump(Stat::WritesGathered);
    let full = {
      let mut buf = self.buf.borrow_mut();
      if buf.is_empty() {
        self.offset.set(at);
        if buf.capacity() == 0 {
          let spare = std::mem::take(&mut *self.spare.borrow_mut());
          *buf = if spare.capacity() > 0 { spare } else { take_buf() };
        }
      }
      buf.extend_from_slice(data);
      buf.len() >= FLUSH
    };
    if full && self.in_flight.get() == 0 {
      self.flush();
    }
  }

  /// Gives the kernel what the buffer holds.
  pub(crate) fn flush(self: &Rc<Self>) {
    let buf = {
      let mut slot = self.buf.borrow_mut();
      if slot.is_empty() {
        return;
      }
      std::mem::take(&mut *slot)
    };
    let at = self.offset.get();
    self.offset.set(at + buf.len() as u64);
    self.in_flight.set(self.in_flight.get() + 1);
    self.write(at, buf);
  }

  /// Writes `buf` at `at`, and all of it: what a short write leaves is
  /// written again.
  fn write(self: &Rc<Self>, at: u64, buf: Vec<u8>) {
    bump(Stat::Flushes);
    let me = Rc::clone(self);
    // The task runs whether or not its handle is kept.
    let _task = api::write_at(&self.file, buf, at).when_done(
      move |(written, mut buf): (io::Result<usize>, Vec<u8>)| {
        match written {
          Ok(n) if n > 0 && n < buf.len() => {
            buf.drain(..n);
            me.write(at + n as u64, buf);
            return;
          }
          Ok(n) if n == buf.len() => {}
          Ok(_) => me.failed(io::Error::from(io::ErrorKind::WriteZero)),
          Err(error) => me.failed(error),
        }
        me.returned(buf);
      },
    );
  }

  fn failed(&self, error: io::Error) {
    let first = self.error.take().unwrap_or(error);
    self.error.set(Some(first));
  }

  /// One write in flight came back. Its buffer is kept for the next. A
  /// full buffer that waited for it goes now, before the writes held back
  /// are woken.
  fn returned(self: &Rc<Self>, mut buf: Vec<u8>) {
    if buf.capacity() <= 2 * FLUSH {
      buf.clear();
      *self.spare.borrow_mut() = buf;
    }
    self.in_flight.set(self.in_flight.get() - 1);
    if self.in_flight.get() > 0 {
      return;
    }
    if self.buf.borrow().len() >= FLUSH {
      self.flush();
    }
    let waiting = std::mem::take(&mut *self.waiting.borrow_mut());
    for waker in waiting {
      waker.wake();
    }
    if let Some(ended) = self.ended.take() {
      ended(self.error.take());
    }
  }

  /// The stream has ended: flushes, and runs `ended` once every write has
  /// come back.
  pub(crate) fn end(
    self: &Rc<Self>,
    ended: impl FnOnce(Option<io::Error>) + 'static,
  ) {
    self.flush();
    if self.in_flight.get() == 0 {
      ended(self.error.take());
    } else {
      self.ended.set(Some(Box::new(ended)));
    }
  }

  fn is_settled(&self) -> bool {
    self.in_flight.get() == 0 && self.buf.borrow().is_empty()
  }
}

/// Flushes every buffer on this thread, and is ready once every write has
/// come back.
pub(crate) fn poll_settled(cx: &mut Context<'_>) -> Poll<()> {
  if !any() {
    return Poll::Ready(());
  }
  let live: Vec<Rc<Gathered>> = ALL.with(|all| {
    let mut all = all.borrow_mut();
    all.retain(|weak| weak.strong_count() > 0);
    all.iter().filter_map(Weak::upgrade).filter(|g| !g.is_settled()).collect()
  });
  let mut busy = false;
  for gathered in &live {
    gathered.flush();
    if gathered.in_flight.get() > 0 {
      gathered.waiting.borrow_mut().push(cx.waker().clone());
      busy = true;
    }
  }
  if busy { Poll::Pending } else { Poll::Ready(()) }
}

/// [`poll_settled`] as a future: what each filesystem call awaits first.
pub(crate) async fn settled() {
  poll_fn(poll_settled).await;
}

/// Whether a write to the kernel is in flight anywhere on this thread: one
/// a stream started as it ended may still be. Only those: bytes another
/// stream has gathered and not flushed are that stream's to write, and
/// waiting for them would wait for nothing.
pub(crate) fn is_writing() -> bool {
  if !any() {
    return false;
  }
  ALL.with(|all| {
    all.borrow().iter().filter_map(Weak::upgrade).any(|g| g.in_flight.get() > 0)
  })
}
