//! Values that belong to the thread the host runs on.

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::task::{Context, Poll};

thread_local! {
  /// Its address names the thread.
  static HERE: u8 = const { 0 };
}

/// The thread this is called on, as a number no other live thread has.
#[inline]
fn here() -> usize {
  HERE.with(|here| std::ptr::from_ref(here) as usize)
}

/// A value that is only ever touched on the thread that made it.
///
/// lio's futures and the host's own bookkeeping belong to the driver's
/// thread, and wasmtime wants `Send` values. The whole host runs on that one
/// thread ([`crate::block_on`]), so this never has to refuse: it panics if
/// the value is reached, or dropped, from any other thread.
pub(crate) struct Local<T> {
  value: T,
  home: usize,
}

// SAFETY: the value is reached only through `check`, which panics on any
// thread but the one that made it, and that includes its drop.
unsafe impl<T> Send for Local<T> {}
// SAFETY: as above: a shared reference on another thread reaches nothing.
unsafe impl<T> Sync for Local<T> {}

impl<T> Local<T> {
  #[inline]
  pub(crate) fn new(value: T) -> Self {
    Self { value, home: here() }
  }

  #[inline]
  fn check(&self) {
    assert!(self.home == here(), "a value of the host's thread left it");
  }

  /// Takes the inner value out, checking the thread once instead of on both
  /// access and drop.
  #[inline]
  pub(crate) fn into_inner(self) -> T {
    self.check();
    let this = std::mem::ManuallyDrop::new(self);
    // SAFETY: `this` will not be dropped, so `value` is moved out once.
    unsafe { std::ptr::read(&this.value) }
  }
}

impl<T> Deref for Local<T> {
  type Target = T;

  #[inline]
  fn deref(&self) -> &T {
    self.check();
    &self.value
  }
}

impl<T> DerefMut for Local<T> {
  #[inline]
  fn deref_mut(&mut self) -> &mut T {
    self.check();
    &mut self.value
  }
}

impl<T: Clone> Clone for Local<T> {
  #[inline]
  fn clone(&self) -> Self {
    self.check();
    Self { value: self.value.clone(), home: self.home }
  }
}

impl<T> Drop for Local<T> {
  #[inline]
  fn drop(&mut self) {
    // Dropping is a use like any other. Elsewhere, the value could not be
    // dropped safely, and unwinding out of a drop aborts anyway.
    if self.home != here() {
      std::process::abort();
    }
  }
}

impl<F: Future + Unpin> Future for Local<F> {
  type Output = F::Output;

  #[inline]
  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
    Pin::new(&mut **self.get_mut()).poll(cx)
  }
}

pub(crate) type IoHandle = Local<lio::Handle>;

impl<T: lio::AsHandle> lio::AsHandle for Local<T> {
  #[inline]
  fn as_handle(&self) -> &lio::Handle {
    (**self).as_handle()
  }
}

impl<T: lio::AsDirHandle> lio::AsDirHandle for Local<T> {
  #[inline]
  fn to_dir_handle(&self) -> lio::Result<lio::DirHandle> {
    (**self).to_dir_handle()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_util::counting_waker;
  use std::future::ready;
  use std::panic::{AssertUnwindSafe, catch_unwind};

  #[test]
  fn same_thread_operations() {
    let mut local = Local::new(String::from("hello"));
    assert_eq!(&*local, "hello");
    local.push_str(" world");
    assert_eq!(&*local, "hello world");

    let cloned = local.clone();
    assert_eq!(&*cloned, "hello world");
    assert_eq!(cloned.into_inner(), "hello world");
    assert_eq!(local.into_inner(), "hello world");

    let mut fut = Local::new(ready(7u32));
    let (waker, _) = counting_waker();
    let mut cx = Context::from_waker(&waker);
    assert_eq!(Pin::new(&mut fut).poll(&mut cx), Poll::Ready(7));
  }

  #[test]
  fn cross_thread_access_panics() {
    let local = Local::new(42u32);
    let fut = Local::new(ready(99u32));
    // Return both `Local` values to the home thread so they are never dropped
    // on the foreign thread (which would abort).
    let (local, fut, deref, deref_mut, clone, poll) =
      std::thread::spawn(move || {
        let mut local = local;
        let mut fut = fut;
        let deref = catch_unwind(AssertUnwindSafe(|| {
          let _ = *local;
        }))
        .is_err();
        let deref_mut = catch_unwind(AssertUnwindSafe(|| {
          *local = 100;
        }))
        .is_err();
        let clone = catch_unwind(AssertUnwindSafe(|| {
          let _ = local.clone();
        }))
        .is_err();
        let poll = catch_unwind(AssertUnwindSafe(|| {
          let (waker, _) = counting_waker();
          let mut cx = Context::from_waker(&waker);
          let _ = Pin::new(&mut fut).poll(&mut cx);
        }))
        .is_err();
        (local, fut, deref, deref_mut, clone, poll)
      })
      .join()
      .unwrap();

    assert!(deref, "Deref on foreign thread must panic");
    assert!(deref_mut, "DerefMut on foreign thread must panic");
    assert!(clone, "Clone on foreign thread must panic");
    assert!(poll, "Future::poll on foreign thread must panic");
    assert_eq!(*local, 42);
    drop(fut);
  }
}
