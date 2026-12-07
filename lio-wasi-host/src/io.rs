//! lio operations as futures wasmtime accepts, and errno translation.

use std::future::{Future, IntoFuture};
use std::io;
use std::os::fd::BorrowedFd;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::local::Local;
use lio::model::OpModel;
use lio::{ErrorStdExt, Handle, HandleOsExt, Io, IoGlobalExt, Lio};

use crate::bindings::wasi::filesystem::types::ErrorCode as FsError;
use crate::bindings::wasi::sockets::types::ErrorCode as SocketError;

/// A lio operation in flight.
///
/// lio's futures belong to the driver's thread, and wasmtime wants `Send`
/// ones. The whole host runs on that one thread ([`crate::block_on`]), so
/// the wrapper never has to refuse: it panics if the future is touched
/// from any other thread.
pub(crate) struct Op<M: OpModel + Unpin + 'static> {
  run: Local<<Io<M, Lio> as IntoFuture>::IntoFuture>,
  /// Expected to finish as soon as it is submitted.
  likely: bool,
  /// The driver was already given its one chance to finish this at once.
  driven: bool,
  /// Whether `exec::drive` ran on the first poll.
  tried: bool,
}

/// Starts `io`, which usually finishes at once, on the driver installed for
/// the thread.
pub(crate) fn op<M: OpModel + Unpin + 'static>(io: Io<M>) -> Op<M> {
  Op {
    run: Local::new(io.on_global().into_future()),
    likely: true,
    driven: false,
    tried: false,
  }
}

/// Starts `io`, which usually has to wait (for a peer, or for time to
/// pass): its submission is left to share a kernel entry.
pub(crate) fn op_waits<M: OpModel + Unpin + 'static>(io: Io<M>) -> Op<M> {
  Op {
    run: Local::new(io.on_global().into_future()),
    likely: false,
    driven: false,
    tried: false,
  }
}

impl<M: OpModel + Unpin + 'static> Op<M> {
  /// Says whether this one is expected to finish at once.
  pub(crate) fn likely(mut self, likely: bool) -> Self {
    self.likely = likely;
    self
  }

  /// Polls this operation and, on its first poll, updates `guess` when the
  /// operation finished immediately or was driven immediately.
  pub(crate) fn poll_with_guess(
    &mut self,
    cx: &mut Context<'_>,
    guess: &mut Guess,
  ) -> Poll<M::Item> {
    let first = !self.driven;
    let polled = Pin::new(&mut *self).poll(cx);
    if first {
      if polled.is_ready() {
        guess.record(true);
      } else if self.tried {
        guess.record(false);
      }
    }
    polled
  }
}

impl<M: OpModel + Unpin + 'static> Future for Op<M> {
  type Output = M::Item;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let me = self.get_mut();
    if let Poll::Ready(item) = Pin::new(&mut me.run).poll(cx) {
      return Poll::Ready(item);
    }
    if me.driven {
      return Poll::Pending;
    }
    me.driven = true;
    me.tried = crate::exec::drive(me.likely);
    if !me.tried {
      return Poll::Pending;
    }
    Pin::new(&mut me.run).poll(cx)
  }
}

/// Whether a stream's next operation is worth submitting at once.
///
/// It is while they keep finishing at once. After one that had to wait, the
/// next few are left to share a kernel entry, and then one is tried again:
/// twice as many are left each time, up to 63.
#[derive(Default)]
pub(crate) struct Guess {
  /// Operations in a row that had to wait when submitted at once.
  misses: u8,
  /// Operations left before the next is submitted at once.
  skip: u8,
}

impl Guess {
  /// A stream whose first operation is expected to wait.
  pub(crate) fn waits() -> Self {
    Self { misses: 1, skip: 1 }
  }

  /// Whether to submit the operation starting now at once.
  pub(crate) fn likely(&mut self) -> bool {
    if self.skip > 0 {
      self.skip -= 1;
      return false;
    }
    true
  }

  /// Records how an operation that was submitted at once went.
  pub(crate) fn record(&mut self, finished_at_once: bool) {
    if finished_at_once {
      self.misses = 0;
      self.skip = 0;
    } else {
      self.misses = (self.misses + 1).min(6);
      self.skip = (1u8 << self.misses) - 1;
    }
  }
}

#[inline]
pub(crate) fn borrowed_fd(handle: &Handle) -> BorrowedFd<'_> {
  let Ok(raw) = handle.try_as_raw_fd() else {
    panic!("expected OS file descriptor");
  };
  // SAFETY: `raw` remains open for the borrow lifetime of `handle`.
  unsafe { BorrowedFd::borrow_raw(raw) }
}

#[inline]
pub(crate) fn lio_fs_error(error: lio::Error) -> FsError {
  fs_error(&error.into_io_error())
}

#[inline]
pub(crate) fn lio_socket_error(error: lio::Error) -> SocketError {
  socket_error(&error.into_io_error())
}

/// The WASI filesystem error closest to an OS error.
pub(crate) fn fs_error(error: &io::Error) -> FsError {
  let Some(errno) = error.raw_os_error() else {
    return match error.kind() {
      io::ErrorKind::NotFound => FsError::NoEntry,
      io::ErrorKind::PermissionDenied => FsError::NotPermitted,
      io::ErrorKind::AlreadyExists => FsError::Exist,
      io::ErrorKind::InvalidInput => FsError::Invalid,
      _ => FsError::Io,
    };
  };
  match errno {
    libc::EACCES => FsError::Access,
    libc::EALREADY => FsError::Already,
    libc::EBADF => FsError::BadDescriptor,
    libc::EBUSY => FsError::Busy,
    libc::EDEADLK => FsError::Deadlock,
    libc::EDQUOT => FsError::Quota,
    libc::EEXIST => FsError::Exist,
    libc::EFBIG => FsError::FileTooLarge,
    libc::EILSEQ => FsError::IllegalByteSequence,
    libc::EINPROGRESS => FsError::InProgress,
    libc::EINTR => FsError::Interrupted,
    libc::EINVAL => FsError::Invalid,
    libc::EIO => FsError::Io,
    libc::EISDIR => FsError::IsDirectory,
    libc::ELOOP => FsError::Loop,
    libc::EMLINK => FsError::TooManyLinks,
    libc::EMSGSIZE => FsError::MessageSize,
    libc::ENAMETOOLONG => FsError::NameTooLong,
    libc::ENODEV => FsError::NoDevice,
    libc::ENOENT => FsError::NoEntry,
    libc::ENOLCK => FsError::NoLock,
    libc::ENOMEM => FsError::InsufficientMemory,
    libc::ENOSPC => FsError::InsufficientSpace,
    libc::ENOTDIR => FsError::NotDirectory,
    libc::ENOTEMPTY => FsError::NotEmpty,
    libc::ENOTRECOVERABLE => FsError::NotRecoverable,
    libc::ENOTSUP => FsError::Unsupported,
    libc::ENOTTY => FsError::NoTty,
    libc::ENXIO => FsError::NoSuchDevice,
    libc::EOVERFLOW => FsError::Overflow,
    libc::EPERM => FsError::NotPermitted,
    libc::EPIPE => FsError::Pipe,
    libc::EROFS => FsError::ReadOnly,
    libc::ESPIPE => FsError::InvalidSeek,
    libc::ETXTBSY => FsError::TextFileBusy,
    libc::EXDEV => FsError::CrossDevice,
    _ => FsError::Io,
  }
}

/// The WASI socket error closest to an OS error.
pub(crate) fn socket_error(error: &io::Error) -> SocketError {
  let Some(errno) = error.raw_os_error() else {
    return match error.kind() {
      io::ErrorKind::InvalidInput => SocketError::InvalidArgument,
      io::ErrorKind::TimedOut => SocketError::Timeout,
      _ => SocketError::Other(Some(error.to_string())),
    };
  };
  match errno {
    libc::EACCES | libc::EPERM => SocketError::AccessDenied,
    libc::EOPNOTSUPP | libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT => {
      SocketError::NotSupported
    }
    libc::EINVAL | libc::EDESTADDRREQ => SocketError::InvalidArgument,
    libc::ENOMEM | libc::ENOBUFS => SocketError::OutOfMemory,
    libc::ETIMEDOUT => SocketError::Timeout,
    libc::EISCONN | libc::ENOTCONN | libc::EALREADY => {
      SocketError::InvalidState
    }
    libc::EADDRNOTAVAIL => SocketError::AddressNotBindable,
    libc::EADDRINUSE => SocketError::AddressInUse,
    libc::EHOSTUNREACH
    | libc::ENETUNREACH
    | libc::ENETDOWN
    | libc::EHOSTDOWN => SocketError::RemoteUnreachable,
    libc::ECONNREFUSED => SocketError::ConnectionRefused,
    libc::EPIPE => SocketError::ConnectionBroken,
    libc::ECONNRESET => SocketError::ConnectionReset,
    libc::ECONNABORTED => SocketError::ConnectionAborted,
    libc::EMSGSIZE => SocketError::DatagramTooLarge,
    _ => SocketError::Other(Some(error.to_string())),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn guess_default_waits_backoff_cap_and_reset() {
    let mut g = Guess::default();
    assert!(g.likely());
    assert!(g.likely());

    // Exponential backoff: 1, 3, 7, 15, 31, 63, then capped at 63.
    for expected_skips in [1usize, 3, 7, 15, 31, 63, 63, 63] {
      g.record(false);
      for i in 0..expected_skips {
        assert!(
          !g.likely(),
          "expected skip {i}/{expected_skips} to return false"
        );
      }
      assert!(
        g.likely(),
        "expected call after {expected_skips} skips to return true"
      );
    }

    // Recording a hit resets misses and skip back to 0.
    g.record(false);
    g.record(true);
    assert!(g.likely());
    assert!(g.likely());

    // `Guess::waits()` starts with misses=1, skip=1.
    let mut w = Guess::waits();
    assert!(!w.likely());
    assert!(w.likely());
    w.record(false);
    for _ in 0..3 {
      assert!(!w.likely());
    }
    assert!(w.likely());
  }

  #[test]
  fn fs_error_maps_errnos_and_kinds() {
    let errno_cases = [
      (libc::EACCES, FsError::Access),
      (libc::EALREADY, FsError::Already),
      (libc::EBADF, FsError::BadDescriptor),
      (libc::EBUSY, FsError::Busy),
      (libc::EDEADLK, FsError::Deadlock),
      (libc::EDQUOT, FsError::Quota),
      (libc::EEXIST, FsError::Exist),
      (libc::EFBIG, FsError::FileTooLarge),
      (libc::EILSEQ, FsError::IllegalByteSequence),
      (libc::EINPROGRESS, FsError::InProgress),
      (libc::EINTR, FsError::Interrupted),
      (libc::EINVAL, FsError::Invalid),
      (libc::EIO, FsError::Io),
      (libc::EISDIR, FsError::IsDirectory),
      (libc::ELOOP, FsError::Loop),
      (libc::EMLINK, FsError::TooManyLinks),
      (libc::EMSGSIZE, FsError::MessageSize),
      (libc::ENAMETOOLONG, FsError::NameTooLong),
      (libc::ENODEV, FsError::NoDevice),
      (libc::ENOENT, FsError::NoEntry),
      (libc::ENOLCK, FsError::NoLock),
      (libc::ENOMEM, FsError::InsufficientMemory),
      (libc::ENOSPC, FsError::InsufficientSpace),
      (libc::ENOTDIR, FsError::NotDirectory),
      (libc::ENOTEMPTY, FsError::NotEmpty),
      (libc::ENOTRECOVERABLE, FsError::NotRecoverable),
      (libc::ENOTSUP, FsError::Unsupported),
      (libc::ENOTTY, FsError::NoTty),
      (libc::ENXIO, FsError::NoSuchDevice),
      (libc::EOVERFLOW, FsError::Overflow),
      (libc::EPERM, FsError::NotPermitted),
      (libc::EPIPE, FsError::Pipe),
      (libc::EROFS, FsError::ReadOnly),
      (libc::ESPIPE, FsError::InvalidSeek),
      (libc::ETXTBSY, FsError::TextFileBusy),
      (libc::EXDEV, FsError::CrossDevice),
      (9999, FsError::Io),
    ];
    for (code, expected) in errno_cases {
      let actual = fs_error(&io::Error::from_raw_os_error(code));
      assert_eq!(
        std::mem::discriminant(&actual),
        std::mem::discriminant(&expected),
        "errno {code}: got {actual:?}, expected {expected:?}"
      );
    }

    let kind_cases = [
      (io::ErrorKind::NotFound, FsError::NoEntry),
      (io::ErrorKind::PermissionDenied, FsError::NotPermitted),
      (io::ErrorKind::AlreadyExists, FsError::Exist),
      (io::ErrorKind::InvalidInput, FsError::Invalid),
      (io::ErrorKind::Other, FsError::Io),
    ];
    for (kind, expected) in kind_cases {
      let actual = fs_error(&io::Error::from(kind));
      assert_eq!(
        std::mem::discriminant(&actual),
        std::mem::discriminant(&expected),
        "kind {kind:?}: got {actual:?}, expected {expected:?}"
      );
    }
  }

  #[test]
  fn socket_error_maps_errnos_and_kinds() {
    let errno_cases = [
      (libc::EACCES, SocketError::AccessDenied),
      (libc::EPERM, SocketError::AccessDenied),
      (libc::EOPNOTSUPP, SocketError::NotSupported),
      (libc::EAFNOSUPPORT, SocketError::NotSupported),
      (libc::EPROTONOSUPPORT, SocketError::NotSupported),
      (libc::EINVAL, SocketError::InvalidArgument),
      (libc::EDESTADDRREQ, SocketError::InvalidArgument),
      (libc::ENOMEM, SocketError::OutOfMemory),
      (libc::ENOBUFS, SocketError::OutOfMemory),
      (libc::ETIMEDOUT, SocketError::Timeout),
      (libc::EISCONN, SocketError::InvalidState),
      (libc::ENOTCONN, SocketError::InvalidState),
      (libc::EALREADY, SocketError::InvalidState),
      (libc::EADDRNOTAVAIL, SocketError::AddressNotBindable),
      (libc::EADDRINUSE, SocketError::AddressInUse),
      (libc::EHOSTUNREACH, SocketError::RemoteUnreachable),
      (libc::ENETUNREACH, SocketError::RemoteUnreachable),
      (libc::ENETDOWN, SocketError::RemoteUnreachable),
      (libc::EHOSTDOWN, SocketError::RemoteUnreachable),
      (libc::ECONNREFUSED, SocketError::ConnectionRefused),
      (libc::EPIPE, SocketError::ConnectionBroken),
      (libc::ECONNRESET, SocketError::ConnectionReset),
      (libc::ECONNABORTED, SocketError::ConnectionAborted),
      (libc::EMSGSIZE, SocketError::DatagramTooLarge),
    ];
    for (code, expected) in errno_cases {
      let actual = socket_error(&io::Error::from_raw_os_error(code));
      assert_eq!(
        std::mem::discriminant(&actual),
        std::mem::discriminant(&expected),
        "errno {code}: got {actual:?}, expected {expected:?}"
      );
    }
    assert!(matches!(
      socket_error(&io::Error::from_raw_os_error(9999)),
      SocketError::Other(Some(_))
    ));

    assert!(matches!(
      socket_error(&io::Error::from(io::ErrorKind::InvalidInput)),
      SocketError::InvalidArgument
    ));
    assert!(matches!(
      socket_error(&io::Error::from(io::ErrorKind::TimedOut)),
      SocketError::Timeout
    ));
    assert!(matches!(
      socket_error(&io::Error::other("custom")),
      SocketError::Other(Some(msg)) if msg.contains("custom")
    ));
  }
}
