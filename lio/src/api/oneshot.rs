//! A channel for one value, between two threads: how a
//! [`Receiver`](super::Receiver) gets its operation's result.
//!
//! Both ends share one allocation: the value, where it is, and the thread
//! waiting for it.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread::{self, Thread};
use std::time::Instant;

/// Nothing sent, and the receiver is not waiting.
const EMPTY: u8 = 0;
/// Nothing sent, and the receiver waits: `waiter` is its thread.
const PARKED: u8 = 1;
/// The value is in `value`.
const SENT: u8 = 2;
/// The sender is gone, with nothing sent.
const CLOSED: u8 = 3;
/// The receiver took the value.
const TAKEN: u8 = 4;

struct Shared<T> {
  state: AtomicU8,
  /// Written by the sender once, before the state is `SENT`. Read by the
  /// receiver once, after it sees `SENT`.
  value: UnsafeCell<MaybeUninit<T>>,
  /// Written by the receiver while the state is `EMPTY`, then published by
  /// making it `PARKED`. Read by the sender only when it finds `PARKED`.
  waiter: UnsafeCell<Option<Thread>>,
}

// SAFETY: the value goes from the sender's thread to the receiver's, so it
// must be `Send`. The cells are each used by one end at a time, as the state
// says, and the state is changed atomically.
unsafe impl<T: Send> Send for Shared<T> {}
// SAFETY: as above: both ends reach the cells only as the state allows.
unsafe impl<T: Send> Sync for Shared<T> {}

impl<T> Drop for Shared<T> {
  fn drop(&mut self) {
    let state = *self.state.get_mut();
    // The sender lets go of its share only after it sends or closes, and a
    // waiting receiver holds its share.
    assert_ne!(state, EMPTY, "oneshot: dropped with nothing sent or closed");
    assert_ne!(state, PARKED, "oneshot: dropped with a receiver waiting");
    if state == SENT {
      // SAFETY: `SENT` means the sender wrote the value and nobody took it.
      unsafe { self.value.get_mut().assume_init_drop() };
    }
  }
}

impl<T> Shared<T> {
  /// Wakes the receiver, which made the state `PARKED` before the sender
  /// changed it.
  fn wake(&self) {
    // SAFETY: the sender found `PARKED`, which the receiver set after it
    // wrote `waiter`, and the receiver does not write it again before the
    // state is `EMPTY` once more, which only it makes it, from `PARKED`.
    let Some(thread) = (unsafe { &*self.waiter.get() }) else {
      unreachable!("oneshot: a receiver waits with no thread to wake");
    };
    thread.unpark();
  }
}

/// The sending end. Dropping it unsent closes the channel.
pub(crate) struct Sender<T> {
  shared: Option<Arc<Shared<T>>>,
}

/// The receiving end.
pub(crate) struct Receiver<T> {
  shared: Arc<Shared<T>>,
}

/// The sender went away without sending.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Closed;

pub(crate) fn channel<T>() -> (Sender<T>, Receiver<T>) {
  let shared = Arc::new(Shared {
    state: AtomicU8::new(EMPTY),
    value: UnsafeCell::new(MaybeUninit::uninit()),
    waiter: UnsafeCell::new(None),
  });
  (Sender { shared: Some(shared.clone()) }, Receiver { shared })
}

impl<T> Sender<T> {
  pub(crate) fn send(mut self, value: T) {
    let Some(shared) = self.shared.take() else {
      unreachable!("oneshot: a sender without its channel");
    };
    // SAFETY: only the sender writes the value, and this is its only send:
    // it is consumed. The receiver reads it only once the state is `SENT`.
    unsafe { (*shared.value.get()).write(value) };
    match shared.state.swap(SENT, Ordering::AcqRel) {
      EMPTY => {}
      PARKED => shared.wake(),
      state => unreachable!("oneshot: sent in state {state}"),
    }
  }
}

impl<T> Drop for Sender<T> {
  fn drop(&mut self) {
    let Some(shared) = self.shared.take() else {
      return; // Sent.
    };
    match shared.state.swap(CLOSED, Ordering::AcqRel) {
      EMPTY => {}
      PARKED => shared.wake(),
      state => unreachable!("oneshot: closed in state {state}"),
    }
  }
}

impl<T> Receiver<T> {
  /// The value, if it was sent and not taken yet, or whether the channel
  /// is closed. `None` while neither.
  pub(crate) fn try_recv(&mut self) -> Option<Result<T, Closed>> {
    match self.shared.state.load(Ordering::Acquire) {
      SENT => {
        // SAFETY: `SENT` means the sender wrote the value, and the acquire
        // load makes that write visible. Marking it taken keeps it from
        // being read or dropped again.
        let value = unsafe { (*self.shared.value.get()).assume_init_read() };
        self.shared.state.store(TAKEN, Ordering::Relaxed);
        Some(Ok(value))
      }
      CLOSED => Some(Err(Closed)),
      TAKEN => unreachable!("oneshot: received twice"),
      _ => None,
    }
  }

  /// Waits for the value until `deadline`, or for good without one.
  /// `None` if the deadline passed first.
  pub(crate) fn recv_until(
    &mut self,
    deadline: Option<Instant>,
  ) -> Option<Result<T, Closed>> {
    // Not bounded here: the sender and the deadline are. A pass that does
    // not return parks, or follows a state the sender changed meanwhile;
    // a park may wake early, for nothing, any number of times.
    loop {
      if let Some(received) = self.try_recv() {
        return Some(received);
      }
      match self.shared.state.load(Ordering::Relaxed) {
        EMPTY => {
          // SAFETY: while the state is `EMPTY` the sender does not read
          // `waiter`: it reads it only after finding `PARKED`, which is set
          // below, after this write.
          unsafe { *self.shared.waiter.get() = Some(thread::current()) };
          let parked = self.shared.state.compare_exchange(
            EMPTY,
            PARKED,
            Ordering::Release,
            Ordering::Relaxed,
          );
          if parked.is_err() {
            continue; // Sent or closed meanwhile.
          }
        }
        // Waiting already: the sender wakes this thread.
        PARKED => {}
        // Sent or closed since `try_recv` looked, by a sender that found
        // nobody waiting and so wakes nobody: take it, never park.
        _ => continue,
      }
      match deadline {
        None => thread::park(),
        Some(deadline) => {
          let now = Instant::now();
          if now < deadline {
            thread::park_timeout(deadline - now);
            continue;
          }
          // Stop waiting, so that a later wait, maybe on another thread,
          // is the one woken.
          let stopped = self.shared.state.compare_exchange(
            PARKED,
            EMPTY,
            Ordering::Relaxed,
            Ordering::Relaxed,
          );
          if stopped.is_ok() {
            return None;
          }
          // Sent or closed meanwhile: take it.
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  #[test]
  fn a_value_sent_first_is_received() {
    let (tx, mut rx) = channel();
    tx.send(5);
    assert_eq!(rx.recv_until(None), Some(Ok(5)));
  }

  #[test]
  #[cfg_attr(target_family = "wasm", ignore = "blocks a thread")]
  fn nothing_is_received_before_the_send() {
    let (tx, mut rx) = channel::<u8>();
    assert_eq!(rx.try_recv(), None);
    let soon = Instant::now() + Duration::from_millis(5);
    assert_eq!(rx.recv_until(Some(soon)), None);
    tx.send(1);
    assert_eq!(rx.try_recv(), Some(Ok(1)));
  }

  #[test]
  #[cfg_attr(target_family = "wasm", ignore = "blocks a thread")]
  fn a_waiting_receiver_is_woken_by_the_send() {
    let (tx, mut rx) = channel();
    let sender = thread::spawn(move || {
      thread::sleep(Duration::from_millis(20));
      tx.send(String::from("done"));
    });
    assert_eq!(rx.recv_until(None), Some(Ok(String::from("done"))));
    sender.join().unwrap();
  }

  #[test]
  #[cfg_attr(target_family = "wasm", ignore = "blocks a thread")]
  fn a_waiting_receiver_is_woken_when_the_sender_goes() {
    let (tx, mut rx) = channel::<u8>();
    let sender = thread::spawn(move || {
      thread::sleep(Duration::from_millis(20));
      drop(tx);
    });
    assert_eq!(rx.recv_until(None), Some(Err(Closed)));
    sender.join().unwrap();
  }

  /// A wait that timed out leaves no thread behind to wake: the next one,
  /// on another thread, is woken.
  #[test]
  #[cfg_attr(target_family = "wasm", ignore = "blocks a thread")]
  fn a_wait_after_a_timeout_is_woken_on_its_own_thread() {
    let (tx, mut rx) = channel();
    let soon = Instant::now() + Duration::from_millis(5);
    assert_eq!(rx.recv_until(Some(soon)), None);
    let receiver = thread::spawn(move || rx.recv_until(None));
    thread::sleep(Duration::from_millis(20));
    tx.send(7);
    assert_eq!(receiver.join().unwrap(), Some(Ok(7)));
  }

  #[test]
  fn a_value_nobody_takes_is_dropped_once() {
    let value = Arc::new(());
    let (tx, rx) = channel();
    tx.send(value.clone());
    drop(rx);
    assert_eq!(Arc::strong_count(&value), 1);

    let (tx, rx) = channel();
    drop(rx);
    tx.send(value.clone());
    assert_eq!(Arc::strong_count(&value), 1);

    let (tx, mut rx) = channel();
    tx.send(value.clone());
    let taken = rx.try_recv();
    drop(rx);
    assert_eq!(Arc::strong_count(&value), 2);
    drop(taken);
    assert_eq!(Arc::strong_count(&value), 1);
  }

  #[test]
  #[cfg_attr(target_family = "wasm", ignore = "blocks a thread")]
  fn many_sends_race_their_receivers() {
    for n in 0..if cfg!(miri) { 20 } else { 2_000 } {
      let (tx, mut rx) = channel();
      let sender = thread::spawn(move || {
        if n % 3 == 0 {
          drop(tx);
        } else {
          tx.send(n);
        }
      });
      let got = rx.recv_until(None);
      assert_eq!(got, Some(if n % 3 == 0 { Err(Closed) } else { Ok(n) }));
      sender.join().unwrap();
    }
  }
}
