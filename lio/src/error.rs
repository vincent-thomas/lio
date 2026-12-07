#[allow(unused_imports)]
pub(crate) use lio_core::{Error, ErrorKind, Reason, Result};

#[cfg(feature = "std")]
mod std_conv {
  use lio_core::{Error, ErrorKind};
  use std::io;

  mod sealed {
    pub trait KindSealed {}
    pub trait ErrSealed {}
  }

  impl sealed::KindSealed for ErrorKind {}
  impl sealed::ErrSealed for Error {}

  pub trait ErrorKindStdExt: sealed::KindSealed + Sized {
    fn to_io_error_kind(self) -> io::ErrorKind;

    fn from_io_error_kind(kind: io::ErrorKind) -> Self;
  }

  impl ErrorKindStdExt for ErrorKind {
    fn to_io_error_kind(self) -> io::ErrorKind {
      match self {
        Self::NotFound => io::ErrorKind::NotFound,
        Self::PermissionDenied => io::ErrorKind::PermissionDenied,
        Self::ConnectionRefused => io::ErrorKind::ConnectionRefused,
        Self::ConnectionReset => io::ErrorKind::ConnectionReset,
        Self::HostUnreachable => io::ErrorKind::HostUnreachable,
        Self::NetworkUnreachable => io::ErrorKind::NetworkUnreachable,
        Self::ConnectionAborted => io::ErrorKind::ConnectionAborted,
        Self::NotConnected => io::ErrorKind::NotConnected,
        Self::AddrInUse => io::ErrorKind::AddrInUse,
        Self::AddrNotAvailable => io::ErrorKind::AddrNotAvailable,
        Self::NetworkDown => io::ErrorKind::NetworkDown,
        Self::BrokenPipe => io::ErrorKind::BrokenPipe,
        Self::AlreadyExists => io::ErrorKind::AlreadyExists,
        Self::WouldBlock => io::ErrorKind::WouldBlock,
        Self::NotADirectory => io::ErrorKind::NotADirectory,
        Self::IsADirectory => io::ErrorKind::IsADirectory,
        Self::DirectoryNotEmpty => io::ErrorKind::DirectoryNotEmpty,
        Self::ReadOnlyFilesystem => io::ErrorKind::ReadOnlyFilesystem,
        Self::StaleNetworkFileHandle => io::ErrorKind::StaleNetworkFileHandle,
        Self::InvalidInput => io::ErrorKind::InvalidInput,
        Self::InvalidData => io::ErrorKind::InvalidData,
        Self::TimedOut => io::ErrorKind::TimedOut,
        Self::WriteZero => io::ErrorKind::WriteZero,
        Self::StorageFull => io::ErrorKind::StorageFull,
        Self::NotSeekable => io::ErrorKind::NotSeekable,
        Self::QuotaExceeded => io::ErrorKind::QuotaExceeded,
        Self::FileTooLarge => io::ErrorKind::FileTooLarge,
        Self::ResourceBusy => io::ErrorKind::ResourceBusy,
        Self::ExecutableFileBusy => io::ErrorKind::ExecutableFileBusy,
        Self::Deadlock => io::ErrorKind::Deadlock,
        Self::CrossesDevices => io::ErrorKind::CrossesDevices,
        Self::TooManyLinks => io::ErrorKind::TooManyLinks,
        Self::InvalidFilename => io::ErrorKind::InvalidFilename,
        Self::ArgumentListTooLong => io::ErrorKind::ArgumentListTooLong,
        Self::Interrupted | Self::Cancelled => io::ErrorKind::Interrupted,
        Self::Unsupported => io::ErrorKind::Unsupported,
        Self::UnexpectedEof => io::ErrorKind::UnexpectedEof,
        Self::OutOfMemory => io::ErrorKind::OutOfMemory,
        Self::Other => io::ErrorKind::Other,
      }
    }

    fn from_io_error_kind(kind: io::ErrorKind) -> Self {
      match kind {
        io::ErrorKind::NotFound => Self::NotFound,
        io::ErrorKind::PermissionDenied => Self::PermissionDenied,
        io::ErrorKind::ConnectionRefused => Self::ConnectionRefused,
        io::ErrorKind::ConnectionReset => Self::ConnectionReset,
        io::ErrorKind::HostUnreachable => Self::HostUnreachable,
        io::ErrorKind::NetworkUnreachable => Self::NetworkUnreachable,
        io::ErrorKind::ConnectionAborted => Self::ConnectionAborted,
        io::ErrorKind::NotConnected => Self::NotConnected,
        io::ErrorKind::AddrInUse => Self::AddrInUse,
        io::ErrorKind::AddrNotAvailable => Self::AddrNotAvailable,
        io::ErrorKind::NetworkDown => Self::NetworkDown,
        io::ErrorKind::BrokenPipe => Self::BrokenPipe,
        io::ErrorKind::AlreadyExists => Self::AlreadyExists,
        io::ErrorKind::WouldBlock => Self::WouldBlock,
        io::ErrorKind::NotADirectory => Self::NotADirectory,
        io::ErrorKind::IsADirectory => Self::IsADirectory,
        io::ErrorKind::DirectoryNotEmpty => Self::DirectoryNotEmpty,
        io::ErrorKind::ReadOnlyFilesystem => Self::ReadOnlyFilesystem,
        io::ErrorKind::StaleNetworkFileHandle => Self::StaleNetworkFileHandle,
        io::ErrorKind::InvalidInput => Self::InvalidInput,
        io::ErrorKind::InvalidData => Self::InvalidData,
        io::ErrorKind::TimedOut => Self::TimedOut,
        io::ErrorKind::WriteZero => Self::WriteZero,
        io::ErrorKind::StorageFull => Self::StorageFull,
        io::ErrorKind::NotSeekable => Self::NotSeekable,
        io::ErrorKind::QuotaExceeded => Self::QuotaExceeded,
        io::ErrorKind::FileTooLarge => Self::FileTooLarge,
        io::ErrorKind::ResourceBusy => Self::ResourceBusy,
        io::ErrorKind::ExecutableFileBusy => Self::ExecutableFileBusy,
        io::ErrorKind::Deadlock => Self::Deadlock,
        io::ErrorKind::CrossesDevices => Self::CrossesDevices,
        io::ErrorKind::TooManyLinks => Self::TooManyLinks,
        io::ErrorKind::InvalidFilename => Self::InvalidFilename,
        io::ErrorKind::ArgumentListTooLong => Self::ArgumentListTooLong,
        io::ErrorKind::Interrupted => Self::Interrupted,
        io::ErrorKind::Unsupported => Self::Unsupported,
        io::ErrorKind::UnexpectedEof => Self::UnexpectedEof,
        io::ErrorKind::OutOfMemory => Self::OutOfMemory,
        _ => Self::Other,
      }
    }
  }

  pub trait ErrorStdExt: sealed::ErrSealed + Sized {
    fn to_io_error_kind(self) -> io::ErrorKind;

    fn into_io_error(self) -> io::Error;

    fn from_io_error(err: io::Error) -> Self;

    fn from_io_error_kind(kind: io::ErrorKind) -> Self;
  }

  impl ErrorStdExt for Error {
    #[inline]
    fn to_io_error_kind(self) -> io::ErrorKind {
      self.kind().to_io_error_kind()
    }

    #[inline]
    fn into_io_error(self) -> io::Error {
      match self.raw_os_error() {
        Some(raw) => io::Error::from_raw_os_error(raw),
        None => io::Error::from(self.kind().to_io_error_kind()),
      }
    }

    #[inline]
    fn from_io_error(err: io::Error) -> Self {
      let kind = ErrorKind::from_io_error_kind(err.kind());
      match err.raw_os_error() {
        Some(raw) => Error::from_os(kind, raw),
        None => Error::new(kind),
      }
    }

    #[inline]
    fn from_io_error_kind(kind: io::ErrorKind) -> Self {
      Error::new(ErrorKind::from_io_error_kind(kind))
    }
  }
}

#[cfg(feature = "std")]
pub use std_conv::{ErrorKindStdExt, ErrorStdExt};

#[cfg(all(test, feature = "std"))]
mod tests {
  use super::*;
  use lio_core::{Error, ErrorKind};

  #[test]
  fn error_std_ext_round_trips_kinds_and_raw_os_codes() {
    use std::io::ErrorKind as IoKind;

    let pairs = [
      (ErrorKind::NotFound, IoKind::NotFound),
      (ErrorKind::PermissionDenied, IoKind::PermissionDenied),
      (ErrorKind::ConnectionRefused, IoKind::ConnectionRefused),
      (ErrorKind::ConnectionReset, IoKind::ConnectionReset),
      (ErrorKind::HostUnreachable, IoKind::HostUnreachable),
      (ErrorKind::NetworkUnreachable, IoKind::NetworkUnreachable),
      (ErrorKind::ConnectionAborted, IoKind::ConnectionAborted),
      (ErrorKind::NotConnected, IoKind::NotConnected),
      (ErrorKind::AddrInUse, IoKind::AddrInUse),
      (ErrorKind::AddrNotAvailable, IoKind::AddrNotAvailable),
      (ErrorKind::NetworkDown, IoKind::NetworkDown),
      (ErrorKind::BrokenPipe, IoKind::BrokenPipe),
      (ErrorKind::AlreadyExists, IoKind::AlreadyExists),
      (ErrorKind::WouldBlock, IoKind::WouldBlock),
      (ErrorKind::NotADirectory, IoKind::NotADirectory),
      (ErrorKind::IsADirectory, IoKind::IsADirectory),
      (ErrorKind::DirectoryNotEmpty, IoKind::DirectoryNotEmpty),
      (ErrorKind::ReadOnlyFilesystem, IoKind::ReadOnlyFilesystem),
      (ErrorKind::StaleNetworkFileHandle, IoKind::StaleNetworkFileHandle),
      (ErrorKind::InvalidInput, IoKind::InvalidInput),
      (ErrorKind::InvalidData, IoKind::InvalidData),
      (ErrorKind::TimedOut, IoKind::TimedOut),
      (ErrorKind::WriteZero, IoKind::WriteZero),
      (ErrorKind::StorageFull, IoKind::StorageFull),
      (ErrorKind::NotSeekable, IoKind::NotSeekable),
      (ErrorKind::QuotaExceeded, IoKind::QuotaExceeded),
      (ErrorKind::FileTooLarge, IoKind::FileTooLarge),
      (ErrorKind::ResourceBusy, IoKind::ResourceBusy),
      (ErrorKind::ExecutableFileBusy, IoKind::ExecutableFileBusy),
      (ErrorKind::Deadlock, IoKind::Deadlock),
      (ErrorKind::CrossesDevices, IoKind::CrossesDevices),
      (ErrorKind::TooManyLinks, IoKind::TooManyLinks),
      (ErrorKind::InvalidFilename, IoKind::InvalidFilename),
      (ErrorKind::ArgumentListTooLong, IoKind::ArgumentListTooLong),
      (ErrorKind::Interrupted, IoKind::Interrupted),
      (ErrorKind::Unsupported, IoKind::Unsupported),
      (ErrorKind::UnexpectedEof, IoKind::UnexpectedEof),
      (ErrorKind::OutOfMemory, IoKind::OutOfMemory),
      (ErrorKind::Other, IoKind::Other),
    ];

    for (lio_kind, io_kind) in pairs {
      assert_eq!(lio_kind.to_io_error_kind(), io_kind);
      assert_eq!(ErrorKind::from_io_error_kind(io_kind), lio_kind);
    }

    let e = Error::from_os(ErrorKind::NotFound, 2);
    let io_err = e.into_io_error();
    assert_eq!(io_err.raw_os_error(), Some(2));
    let back = Error::from_io_error(io_err);
    assert_eq!(back.raw_os_error(), Some(2));

    let cancelled = Error::cancelled();
    assert_eq!(cancelled.to_io_error_kind(), IoKind::Interrupted);
    let plain = Error::from_io_error_kind(IoKind::TimedOut);
    assert_eq!(plain.kind(), ErrorKind::TimedOut);
  }
}
