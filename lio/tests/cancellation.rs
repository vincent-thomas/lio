//! Dropping a future or stream whose operation is still in the backend must
//! not free the memory that operation uses: the registration (op model,
//! buffers, arenas) lives until the backend reports the operation done.
#![cfg(feature = "backend_impls")]

use std::cell::RefCell;
use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use lio::backend::Checked;
use lio::backend::testing::{POISON, ScriptedBackend};
use lio::buf::IoBytes;
use lio::model::{Cx, Items, Next, OpStream};
use lio::{
  Error, ErrorKind, Handle, Io, IoStdExt, IoStream, IoStreamGlobalExt, Lio,
  LioOsExt, api, ready_in_stream,
};

/// A write buffer that reports being dropped. A write owns its buffer, so
/// the buffer lives exactly as long as the operation's memory does.
struct Tracked {
  bytes: Vec<u8>,
  dropped: Arc<AtomicBool>,
}

impl Tracked {
  fn new(dropped: &Arc<AtomicBool>) -> Self {
    Self { bytes: vec![7; 16], dropped: dropped.clone() }
  }
}

// SAFETY: the bytes are a `Vec`'s heap allocation, which stays in place when
// `Tracked` moves and is not freed before `Tracked` is dropped.
unsafe impl IoBytes for Tracked {
  fn as_slice(&self) -> &[u8] {
    &self.bytes
  }
}

impl Drop for Tracked {
  fn drop(&mut self) {
    self.dropped.store(true, Ordering::SeqCst);
  }
}

#[test]
fn dropped_future_keeps_its_op_alive_until_completion() {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 1).unwrap();
  let dropped = Arc::new(AtomicBool::new(false));

  let mut future = Box::pin(
    api::write(&Handle::stdout(), Tracked::new(&dropped))
      .with_lio(&lio)
      .into_future(),
  );
  let mut cx = Context::from_waker(Waker::noop());
  assert!(future.as_mut().poll(&mut cx).is_pending());
  lio.try_run().unwrap();
  let id = backend.pushed()[0];

  drop(future);
  assert_eq!(backend.cancelled(), vec![id], "the backend is asked");
  assert!(
    !dropped.load(Ordering::SeqCst),
    "the op's memory must outlive its operation in the backend"
  );
  assert!(lio.is_full(), "its slot stays taken until then");

  backend.complete_err(id, Error::new(ErrorKind::Cancelled));
  lio.try_run().unwrap();
  assert!(dropped.load(Ordering::SeqCst), "freed once the backend is done");
  assert!(!lio.is_full());
}

fn drop_driver_with_op_in_flight(backend: &ScriptedBackend) -> Arc<AtomicBool> {
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 1).unwrap();
  let dropped = Arc::new(AtomicBool::new(false));
  let mut future = Box::pin(
    api::write(&Handle::stdout(), Tracked::new(&dropped))
      .with_lio(&lio)
      .into_future(),
  );
  let mut cx = Context::from_waker(Waker::noop());
  assert!(future.as_mut().poll(&mut cx).is_pending());
  lio.try_run().unwrap();
  drop(future);
  drop(lio);
  dropped
}

#[test]
fn dropping_the_driver_frees_ops_the_backend_stopped() {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let dropped = drop_driver_with_op_in_flight(&backend);
  assert!(dropped.load(Ordering::SeqCst), "the store releases the op");
}

#[test]
#[cfg_attr(miri, ignore = "leaks on purpose, which Miri's leak check reports")]
fn dropping_the_driver_leaks_ops_the_backend_could_not_stop() {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  backend.set_stuck(true);
  let dropped = drop_driver_with_op_in_flight(&backend);
  assert!(
    !dropped.load(Ordering::SeqCst),
    "memory an operation may still write into must not be freed"
  );
}

#[test]
#[cfg_attr(miri, ignore = "needs a real backend")]
fn receiver_outliving_its_driver_never_completes() {
  let lio = Lio::new(4).unwrap();
  let mut receiver = api::sleep(Duration::from_secs(60)).with_lio(&lio).send();
  drop(lio);

  // The operation can no longer complete; that is not a lio bug.
  assert!(receiver.try_recv().is_none());
  assert!(receiver.try_recv().is_none(), "and keeps not completing");
  assert!(receiver.recv_timeout(Duration::from_millis(1)).is_none());

  let recv = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    let _ = receiver.recv();
  }));
  let message = recv.unwrap_err();
  let message = message.downcast_ref::<&str>().map_or_else(
    || message.downcast_ref::<String>().cloned().unwrap_or_default(),
    std::string::ToString::to_string,
  );
  assert!(message.contains("dropped before the operation completed"));
}

#[test]
fn dropped_sleep_is_removed_at_once() {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 1).unwrap();

  let mut future =
    Box::pin(api::sleep(Duration::from_secs(60)).with_lio(&lio).into_future());
  let mut cx = Context::from_waker(Waker::noop());
  assert!(future.as_mut().poll(&mut cx).is_pending());
  drop(future);

  // Timers live in the driver, not the backend.
  assert_eq!(backend.cancelled(), [] as [lio::backend::OpId; 0]);
  assert!(!lio.is_full());
}

struct Endless(Io<api::ops::Nop>);

impl Endless {
  fn new() -> Self {
    Self(api::nop())
  }
}

impl OpStream for Endless {
  type Item = ();

  fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, ()> {
    let _ = ready_in_stream!(cx, self.0);
    self.0 = api::nop();
    Next::Item((), cx)
  }
}

/// Drops the stream it holds when woken.
struct DropOnWake(RefCell<Option<Items<Endless>>>);

// SAFETY: the test drives everything on one thread.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for DropOnWake {}
// SAFETY: as above.
unsafe impl Sync for DropOnWake {}

impl Wake for DropOnWake {
  fn wake(self: Arc<Self>) {
    drop(self.0.borrow_mut().take());
  }
}

#[test]
fn stream_dropped_by_its_wake_up_is_not_resubmitted() {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 1).unwrap();

  let holder = Arc::new(DropOnWake(RefCell::new(None)));
  let waker = Waker::from(holder.clone());
  let mut cx = Context::from_waker(&waker);
  let mut stream = IoStream::new(Endless::new()).with_lio(&lio).start();
  {
    let mut next = Box::pin(stream.next());
    assert!(next.as_mut().poll(&mut cx).is_pending());
  }
  *holder.0.borrow_mut() = Some(stream);
  lio.try_run().unwrap();
  let id = backend.pushed()[0];

  backend.complete_ok(id, 0);
  lio.try_run().unwrap();
  assert!(holder.0.borrow().is_none(), "the wake-up dropped the stream");
  assert_eq!(backend.pushed(), vec![id], "no next step is pushed");
  assert!(!lio.is_full(), "its slot is free");
}

#[test]
#[cfg_attr(miri, ignore = "needs a real backend")]
fn stream_on_the_global_lio_cancels_on_the_driver_it_ran_on() {
  let first = Lio::new(1).unwrap();
  let guard = lio::install_global(first.clone());
  let mut stream = api::interval(Duration::from_secs(3600)).on_global().start();
  let mut next = Box::pin(stream.next());
  let mut cx = Context::from_waker(Waker::noop());
  assert!(next.as_mut().poll(&mut cx).is_pending());
  drop(next);
  assert!(first.is_full());

  drop(guard);
  let second = Lio::new(1).unwrap();
  let _guard = lio::install_global(second.clone());
  let mut sleep = Box::pin(
    api::sleep(Duration::from_secs(60)).with_lio(&second).into_future(),
  );
  assert!(sleep.as_mut().poll(&mut cx).is_pending());

  drop(stream);
  assert!(!first.is_full(), "the stream's own operation was cancelled");
  assert!(second.is_full(), "the other driver's operation was left alone");
}

#[test]
fn read_buffer_receives_the_backends_bytes() {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 1).unwrap();
  let stdin = Handle::stdin();

  let mut read =
    Box::pin(api::read(&stdin, vec![0u8; 16]).with_lio(&lio).into_future());
  let mut cx = Context::from_waker(Waker::noop());
  assert!(read.as_mut().poll(&mut cx).is_pending());
  lio.try_run().unwrap();

  backend.complete_ok(backend.pushed()[0], 4);
  lio.try_run().unwrap();
  let Poll::Ready((result, buf)) = read.as_mut().poll(&mut cx) else {
    panic!("the read completed");
  };
  assert_eq!(result.unwrap(), 4);
  assert_eq!(&buf[..4], &[POISON; 4]);
}

#[test]
fn dropped_read_keeps_its_buffer_until_the_backend_writes_it() {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 1).unwrap();
  let stdin = Handle::stdin();

  let mut read =
    Box::pin(api::read(&stdin, vec![0u8; 4096]).with_lio(&lio).into_future());
  let mut cx = Context::from_waker(Waker::noop());
  assert!(read.as_mut().poll(&mut cx).is_pending());
  lio.try_run().unwrap();
  drop(read);

  backend.complete_ok(backend.pushed()[0], 4096);
  lio.try_run().unwrap();
  assert!(!lio.is_full());
}
