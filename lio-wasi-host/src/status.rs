//! How a stream ended, for the `future` WASI pairs with it.
//!
//! One value goes from the stream to that future, on the host's thread.
//! What carries it is used again by the next stream, so a stream costs no
//! allocation for it.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::mem::ManuallyDrop;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use crate::local::Local;

/// What the two ends share.
pub(crate) struct Shared<E> {
  how: Cell<Option<Result<(), E>>>,
  /// Wakes the future when the stream has ended.
  waker: Cell<Option<Waker>>,
  /// The stream is gone. Without a status, nothing will ever arrive.
  closed: Cell<bool>,
}

/// An error type streams end with: where the cells its streams have used
/// wait for the next ones.
pub(crate) trait Ends: Sized + 'static {
  fn spare<R>(with: impl FnOnce(&RefCell<Vec<Rc<Shared<Self>>>>) -> R) -> R;
}

/// Keeps `$error`'s spare cells on the host's thread.
macro_rules! ends {
  ($error:ty) => {
    impl $crate::status::Ends for $error {
      fn spare<R>(
        with: impl FnOnce(
          &std::cell::RefCell<Vec<std::rc::Rc<$crate::status::Shared<Self>>>>,
        ) -> R,
      ) -> R {
        thread_local! {
          static SPARE: std::cell::RefCell<
            Vec<std::rc::Rc<$crate::status::Shared<$error>>>,
          > = const { std::cell::RefCell::new(Vec::new()) };
        }
        SPARE.with(with)
      }
    }
  };
}

/// How many cells wait for a next stream.
const SPARE: usize = 64;

/// One end. The last to go leaves the cell for the next stream.
struct End<E: Ends>(ManuallyDrop<Local<Rc<Shared<E>>>>);

impl<E: Ends> End<E> {
  fn shared(&self) -> &Shared<E> {
    &self.0
  }
}

impl<E: Ends> Drop for End<E> {
  fn drop(&mut self) {
    // SAFETY: taken once, here, and not used again.
    let shared = unsafe { ManuallyDrop::take(&mut self.0) }.into_inner();
    if Rc::strong_count(&shared) > 1 {
      return;
    }
    // What is left in it is dropped here, not by whoever uses it next.
    drop(shared.how.take());
    drop(shared.waker.take());
    shared.closed.set(false);
    E::spare(|spare| {
      let mut spare = spare.borrow_mut();
      if spare.len() < SPARE {
        spare.push(shared);
      }
    });
  }
}

/// The stream's end: says once how it ended.
pub(crate) struct Sender<E: Ends>(End<E>);

/// The future's end.
pub(crate) struct Status<E: Ends>(End<E>);

/// A status and what reports it.
pub(crate) fn channel<E: Ends>() -> (Sender<E>, Status<E>) {
  let shared =
    E::spare(|spare| spare.borrow_mut().pop()).unwrap_or_else(|| {
      Rc::new(Shared {
        how: Cell::new(None),
        waker: Cell::new(None),
        closed: Cell::new(false),
      })
    });
  let other = Rc::clone(&shared);
  (
    Sender(End(ManuallyDrop::new(Local::new(shared)))),
    Status(End(ManuallyDrop::new(Local::new(other)))),
  )
}

impl<E: Ends> Sender<E> {
  /// Says how the stream ended.
  pub(crate) fn send(self, how: Result<(), E>) {
    self.0.shared().how.set(Some(how));
    // Dropping this end wakes the future.
  }
}

impl<E: Ends> Drop for Sender<E> {
  fn drop(&mut self) {
    let shared = self.0.shared();
    shared.closed.set(true);
    if let Some(waker) = shared.waker.take() {
      waker.wake();
    }
  }
}

impl<E: Ends> Status<E> {
  /// A status that is already known.
  pub(crate) fn ready(how: Result<(), E>) -> Self {
    let (sender, status) = channel();
    sender.send(how);
    status
  }
}

impl<E: Ends> Future for Status<E> {
  type Output = wasmtime::Result<Result<(), E>>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let shared = self.0.shared();
    if let Some(how) = shared.how.take() {
      return Poll::Ready(Ok(how));
    }
    if shared.closed.get() {
      return Poll::Ready(Err(wasmtime::Error::msg(
        "a stream went away without saying how it ended",
      )));
    }
    let prev = shared.waker.take();
    let keep = prev.as_ref().is_some_and(|w| w.will_wake(cx.waker()));
    shared.waker.set(if keep { prev } else { Some(cx.waker().clone()) });
    Poll::Pending
  }
}

ends!(crate::bindings::wasi::filesystem::types::ErrorCode);
ends!(crate::bindings::wasi::sockets::types::ErrorCode);
ends!(crate::bindings::wasi::cli::types::ErrorCode);

#[cfg(test)]
mod tests {
  use super::*;
  use crate::bindings::wasi::filesystem::types::ErrorCode as FsError;
  use crate::test_util::counting_waker;
  use std::sync::atomic::Ordering;

  #[test]
  fn send_before_poll() {
    let (waker, _) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    let (tx, mut status) = channel::<FsError>();
    tx.send(Ok(()));
    assert!(matches!(
      Pin::new(&mut status).poll(&mut cx),
      Poll::Ready(Ok(Ok(())))
    ));

    let (tx, mut status) = channel::<FsError>();
    tx.send(Err(FsError::NoEntry));
    assert!(matches!(
      Pin::new(&mut status).poll(&mut cx),
      Poll::Ready(Ok(Err(FsError::NoEntry)))
    ));
  }

  #[test]
  fn send_after_poll_wakes() {
    let (waker1, wakes1) = counting_waker();
    let mut cx1 = Context::from_waker(&waker1);
    let (waker2, wakes2) = counting_waker();
    let mut cx2 = Context::from_waker(&waker2);

    let (tx, mut status) = channel::<FsError>();
    assert!(Pin::new(&mut status).poll(&mut cx1).is_pending());
    // Polling again with the same waker keeps it; polling with a different
    // waker replaces it.
    assert!(Pin::new(&mut status).poll(&mut cx1).is_pending());
    assert!(Pin::new(&mut status).poll(&mut cx2).is_pending());

    tx.send(Ok(()));
    assert_eq!(wakes1.load(Ordering::Acquire), 0);
    assert_eq!(wakes2.load(Ordering::Acquire), 1);
    assert!(matches!(
      Pin::new(&mut status).poll(&mut cx2),
      Poll::Ready(Ok(Ok(())))
    ));

    let (waker, wakes) = counting_waker();
    let mut cx = Context::from_waker(&waker);
    let (tx, mut status) = channel::<FsError>();
    assert!(Pin::new(&mut status).poll(&mut cx).is_pending());
    tx.send(Err(FsError::Io));
    assert_eq!(wakes.load(Ordering::Acquire), 1);
    assert!(matches!(
      Pin::new(&mut status).poll(&mut cx),
      Poll::Ready(Ok(Err(FsError::Io)))
    ));
  }

  #[test]
  fn dropped_sender_reports_error() {
    let (waker, wakes) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    // Dropped before poll.
    let (tx, mut status) = channel::<FsError>();
    drop(tx);
    assert!(matches!(Pin::new(&mut status).poll(&mut cx), Poll::Ready(Err(_))));

    // Dropped after poll wakes the future.
    let (tx, mut status) = channel::<FsError>();
    assert!(Pin::new(&mut status).poll(&mut cx).is_pending());
    drop(tx);
    assert_eq!(wakes.load(Ordering::Acquire), 1);
    assert!(matches!(Pin::new(&mut status).poll(&mut cx), Poll::Ready(Err(_))));
  }

  #[test]
  fn status_ready_returns_immediately() {
    let (waker, _) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    let mut ok = Status::<FsError>::ready(Ok(()));
    assert!(matches!(Pin::new(&mut ok).poll(&mut cx), Poll::Ready(Ok(Ok(())))));

    let mut err = Status::<FsError>::ready(Err(FsError::Access));
    assert!(matches!(
      Pin::new(&mut err).poll(&mut cx),
      Poll::Ready(Ok(Err(FsError::Access)))
    ));
  }

  #[test]
  fn spare_pool_caps_at_limit_and_reuses_cells() {
    // Hold more than `SPARE` channels live at once so fresh cells are
    // allocated, then drop them all to fill the spare pool to its cap.
    let channels: Vec<_> =
      (0..SPARE + 16).map(|_| channel::<FsError>()).collect();
    drop(channels);

    let cached = FsError::spare(|spare| spare.borrow().len());
    assert_eq!(cached, SPARE);

    // Creating a channel pops a cell from the spare pool.
    let (tx, status) = channel::<FsError>();
    assert_eq!(FsError::spare(|spare| spare.borrow().len()), SPARE - 1);
    drop(tx);
    drop(status);
    assert_eq!(FsError::spare(|spare| spare.borrow().len()), SPARE);
  }
}
