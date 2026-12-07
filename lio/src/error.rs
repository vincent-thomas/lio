//! Compact 8-byte `#![no_std]` I/O [`Error`], [`ErrorKind`], and structured [`Reason`].
//!
//! [`Error`] is `Copy + Eq` and never allocates on the heap: it packs an
//! [`ErrorKind`] together with either a non-zero OS `errno`/Win32 code or a
//! static [`Reason`] tag. With the `std` feature enabled, [`Error`] converts
//! losslessly into [`std::io::Error`].

use core::fmt;
use core::num::NonZeroI32;

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ErrorKind {
  NotFound,
  PermissionDenied,
  ConnectionRefused,
  ConnectionReset,
  HostUnreachable,
  NetworkUnreachable,
  ConnectionAborted,
  NotConnected,
  AddrInUse,
  AddrNotAvailable,
  NetworkDown,
  BrokenPipe,
  AlreadyExists,
  WouldBlock,
  NotADirectory,
  IsADirectory,
  DirectoryNotEmpty,
  ReadOnlyFilesystem,
  StaleNetworkFileHandle,
  InvalidInput,
  InvalidData,
  TimedOut,
  WriteZero,
  StorageFull,
  NotSeekable,
  QuotaExceeded,
  FileTooLarge,
  ResourceBusy,
  ExecutableFileBusy,
  Deadlock,
  CrossesDevices,
  TooManyLinks,
  InvalidFilename,
  ArgumentListTooLong,
  Interrupted,
  Cancelled,
  Unsupported,
  UnexpectedEof,
  OutOfMemory,
  Other,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum Reason {
  InteriorNul = 1,
  OffsetOverflow = 2,
  InvalidTimestamp = 3,
  ForeignDriver = 4,
  CapacityFull = 5,
  NoProvidedBuf = 6,
  InvalidUtf8 = 7,
  EmptyBuffer = 8,
  UnalignedBuffer = 9,
  InvalidAddress = 10,
  Closed = 11,
}

impl Reason {
  const fn from_u8(val: u8) -> Option<Self> {
    match val {
      1 => Some(Self::InteriorNul),
      2 => Some(Self::OffsetOverflow),
      3 => Some(Self::InvalidTimestamp),
      4 => Some(Self::ForeignDriver),
      5 => Some(Self::CapacityFull),
      6 => Some(Self::NoProvidedBuf),
      7 => Some(Self::InvalidUtf8),
      8 => Some(Self::EmptyBuffer),
      9 => Some(Self::UnalignedBuffer),
      10 => Some(Self::InvalidAddress),
      11 => Some(Self::Closed),
      _ => None,
    }
  }

  pub const fn as_str(self) -> &'static str {
    match self {
      Self::InteriorNul => "path contains an interior NUL byte",
      Self::OffsetOverflow => "file offset exceeds i64::MAX",
      Self::InvalidTimestamp => "timestamp nanoseconds must be < 1_000_000_000",
      Self::ForeignDriver => "handle belongs to a different driver",
      Self::CapacityFull => "driver slot capacity reached",
      Self::NoProvidedBuf => "multishot completion lacked provided buffer id",
      Self::InvalidUtf8 => "stream did not contain valid UTF-8",
      Self::EmptyBuffer => "writable buffer has zero capacity",
      Self::UnalignedBuffer => "buffer does not meet alignment requirement",
      Self::InvalidAddress => "unsupported or malformed socket address",
      Self::Closed => "channel or handle is closed",
    }
  }
}

impl ErrorKind {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::NotFound => "entity not found",
      Self::PermissionDenied => "permission denied",
      Self::ConnectionRefused => "connection refused",
      Self::ConnectionReset => "connection reset",
      Self::HostUnreachable => "host unreachable",
      Self::NetworkUnreachable => "network unreachable",
      Self::ConnectionAborted => "connection aborted",
      Self::NotConnected => "not connected",
      Self::AddrInUse => "address in use",
      Self::AddrNotAvailable => "address not available",
      Self::NetworkDown => "network down",
      Self::BrokenPipe => "broken pipe",
      Self::AlreadyExists => "entity already exists",
      Self::WouldBlock => "operation would block",
      Self::NotADirectory => "not a directory",
      Self::IsADirectory => "is a directory",
      Self::DirectoryNotEmpty => "directory not empty",
      Self::ReadOnlyFilesystem => "read-only filesystem",
      Self::StaleNetworkFileHandle => "stale network file handle",
      Self::InvalidInput => "invalid input parameter",
      Self::InvalidData => "invalid data",
      Self::TimedOut => "timed out",
      Self::WriteZero => "write zero",
      Self::StorageFull => "storage full",
      Self::NotSeekable => "seek on unseekable file",
      Self::QuotaExceeded => "quota exceeded",
      Self::FileTooLarge => "file too large",
      Self::ResourceBusy => "resource busy",
      Self::ExecutableFileBusy => "executable file busy",
      Self::Deadlock => "deadlock",
      Self::CrossesDevices => "cross-device link or rename",
      Self::TooManyLinks => "too many links",
      Self::InvalidFilename => "invalid filename",
      Self::ArgumentListTooLong => "argument list too long",
      Self::Interrupted => "operation interrupted",
      Self::Cancelled => "operation cancelled",
      Self::Unsupported => "unsupported",
      Self::UnexpectedEof => "unexpected end of file",
      Self::OutOfMemory => "out of memory",
      Self::Other => "other error",
    }
  }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
enum SourceTag {
  None = 0,
  Os = 1,
  Reason = 2,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct Error {
  kind: ErrorKind,
  tag: SourceTag,
  reason: u8,
  os_code: i32,
}

const _: () = assert!(size_of::<Error>() == 8);

impl fmt::Debug for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut d = f.debug_struct("Error");
    d.field("kind", &self.kind);
    if let Some(code) = self.raw_os_error() {
      d.field("os_code", &code);
    }
    if let Some(reason) = self.reason() {
      d.field("reason", &reason);
    }
    d.finish()
  }
}

impl Error {
  #[inline]
  pub const fn new(kind: ErrorKind) -> Self {
    Self { kind, tag: SourceTag::None, reason: 0, os_code: 0 }
  }

  #[inline]
  pub const fn with_reason(kind: ErrorKind, reason: Reason) -> Self {
    Self { kind, tag: SourceTag::Reason, reason: reason as u8, os_code: 0 }
  }

  #[inline]
  pub const fn from_os(kind: ErrorKind, code: i32) -> Self {
    match NonZeroI32::new(code) {
      Some(nz) => {
        Self { kind, tag: SourceTag::Os, reason: 0, os_code: nz.get() }
      }
      None => Self::new(kind),
    }
  }

  #[inline]
  pub const fn cancelled() -> Self {
    Self::new(ErrorKind::Cancelled)
  }

  #[inline]
  pub const fn timed_out() -> Self {
    Self::new(ErrorKind::TimedOut)
  }

  #[inline]
  pub const fn unsupported() -> Self {
    Self::new(ErrorKind::Unsupported)
  }

  #[inline]
  pub const fn write_zero() -> Self {
    Self::new(ErrorKind::WriteZero)
  }

  #[inline]
  pub const fn unexpected_eof() -> Self {
    Self::new(ErrorKind::UnexpectedEof)
  }

  #[inline]
  pub const fn kind(self) -> ErrorKind {
    self.kind
  }

  #[inline]
  pub const fn raw_os_error(self) -> Option<i32> {
    match self.tag {
      SourceTag::Os => Some(self.os_code),
      SourceTag::None | SourceTag::Reason => None,
    }
  }

  #[inline]
  pub const fn reason(self) -> Option<Reason> {
    match self.tag {
      SourceTag::Reason => Reason::from_u8(self.reason),
      SourceTag::None | SourceTag::Os => None,
    }
  }

  #[inline]
  pub const fn message(self) -> &'static str {
    match self.reason() {
      Some(r) => r.as_str(),
      None => self.kind.as_str(),
    }
  }
}

impl From<ErrorKind> for Error {
  #[inline]
  fn from(kind: ErrorKind) -> Self {
    Self::new(kind)
  }
}

impl fmt::Display for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self.tag {
      SourceTag::None => f.write_str(self.kind.as_str()),
      SourceTag::Reason => match self.reason() {
        Some(reason) => {
          write!(f, "{}: {}", self.kind.as_str(), reason.as_str())
        }
        None => f.write_str(self.kind.as_str()),
      },
      SourceTag::Os => {
        write!(f, "{} (os error {})", self.kind.as_str(), self.os_code)
      }
    }
  }
}

impl core::error::Error for Error {}

#[cfg(feature = "std")]
mod std_conv {
  use super::{Error, ErrorKind};
  use std::io;

  impl ErrorKind {
    pub const fn to_std(self) -> io::ErrorKind {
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

    pub fn from_std(kind: io::ErrorKind) -> Self {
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

  impl PartialEq<io::ErrorKind> for ErrorKind {
    #[inline]
    fn eq(&self, other: &io::ErrorKind) -> bool {
      self.to_std() == *other
    }
  }

  impl PartialEq<ErrorKind> for io::ErrorKind {
    #[inline]
    fn eq(&self, other: &ErrorKind) -> bool {
      *self == other.to_std()
    }
  }

  impl PartialEq<io::ErrorKind> for Error {
    #[inline]
    fn eq(&self, other: &io::ErrorKind) -> bool {
      self.kind == *other
    }
  }

  impl PartialEq<Error> for io::ErrorKind {
    #[inline]
    fn eq(&self, other: &Error) -> bool {
      *self == other.kind
    }
  }

  impl From<Error> for io::Error {
    #[inline]
    fn from(err: Error) -> Self {
      match err.raw_os_error() {
        Some(raw) => io::Error::from_raw_os_error(raw),
        None => io::Error::from(err.kind.to_std()),
      }
    }
  }

  impl From<io::Error> for Error {
    #[inline]
    fn from(err: io::Error) -> Self {
      let kind = ErrorKind::from_std(err.kind());
      match err.raw_os_error() {
        Some(raw) => Error::from_os(kind, raw),
        None => Error::new(kind),
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use alloc_crate::format;

  const ALL_KINDS: [ErrorKind; 40] = [
    ErrorKind::NotFound,
    ErrorKind::PermissionDenied,
    ErrorKind::ConnectionRefused,
    ErrorKind::ConnectionReset,
    ErrorKind::HostUnreachable,
    ErrorKind::NetworkUnreachable,
    ErrorKind::ConnectionAborted,
    ErrorKind::NotConnected,
    ErrorKind::AddrInUse,
    ErrorKind::AddrNotAvailable,
    ErrorKind::NetworkDown,
    ErrorKind::BrokenPipe,
    ErrorKind::AlreadyExists,
    ErrorKind::WouldBlock,
    ErrorKind::NotADirectory,
    ErrorKind::IsADirectory,
    ErrorKind::DirectoryNotEmpty,
    ErrorKind::ReadOnlyFilesystem,
    ErrorKind::StaleNetworkFileHandle,
    ErrorKind::InvalidInput,
    ErrorKind::InvalidData,
    ErrorKind::TimedOut,
    ErrorKind::WriteZero,
    ErrorKind::StorageFull,
    ErrorKind::NotSeekable,
    ErrorKind::QuotaExceeded,
    ErrorKind::FileTooLarge,
    ErrorKind::ResourceBusy,
    ErrorKind::ExecutableFileBusy,
    ErrorKind::Deadlock,
    ErrorKind::CrossesDevices,
    ErrorKind::TooManyLinks,
    ErrorKind::InvalidFilename,
    ErrorKind::ArgumentListTooLong,
    ErrorKind::Interrupted,
    ErrorKind::Cancelled,
    ErrorKind::Unsupported,
    ErrorKind::UnexpectedEof,
    ErrorKind::OutOfMemory,
    ErrorKind::Other,
  ];

  const ALL_REASONS: [Reason; 11] = [
    Reason::InteriorNul,
    Reason::OffsetOverflow,
    Reason::InvalidTimestamp,
    Reason::ForeignDriver,
    Reason::CapacityFull,
    Reason::NoProvidedBuf,
    Reason::InvalidUtf8,
    Reason::EmptyBuffer,
    Reason::UnalignedBuffer,
    Reason::InvalidAddress,
    Reason::Closed,
  ];

  #[test]
  fn error_layout_reason_os_and_display() {
    let plain = Error::from(ErrorKind::NotFound);
    assert_eq!(plain.kind(), ErrorKind::NotFound);
    assert_eq!(plain.raw_os_error(), None);
    assert_eq!(plain.reason(), None);
    assert_eq!(plain.message(), "entity not found");
    assert_eq!(format!("{plain}"), "entity not found");
    assert!(format!("{plain:?}").contains("NotFound"));

    assert_eq!(Error::cancelled().kind(), ErrorKind::Cancelled);
    assert_eq!(Error::timed_out().kind(), ErrorKind::TimedOut);
    assert_eq!(Error::unsupported().kind(), ErrorKind::Unsupported);
    assert_eq!(Error::write_zero().kind(), ErrorKind::WriteZero);
    assert_eq!(Error::unexpected_eof().kind(), ErrorKind::UnexpectedEof);
    assert_eq!(Error::from_os(ErrorKind::Other, 0).raw_os_error(), None);

    let os = Error::from_os(ErrorKind::AddrInUse, 48);
    assert_eq!(os.raw_os_error(), Some(48));
    assert_eq!(os.reason(), None);
    assert_eq!(format!("{os}"), "address in use (os error 48)");
    assert!(format!("{os:?}").contains("48"));

    assert_eq!(Reason::from_u8(0), None);
    assert_eq!(Reason::from_u8(12), None);
    for (i, &r) in ALL_REASONS.iter().enumerate() {
      let e = Error::with_reason(ErrorKind::InvalidInput, r);
      assert_eq!(e.reason(), Some(r));
      assert_eq!(e.raw_os_error(), None);
      assert_eq!(e.message(), r.as_str());
      assert!(!r.as_str().is_empty());
      assert!(format!("{e}").contains(r.as_str()));
      assert!(format!("{e:?}").contains("reason"));
      for &other in &ALL_REASONS[..i] {
        assert_ne!(r.as_str(), other.as_str());
      }
    }
  }

  #[test]
  fn all_error_kinds_strings_and_std_conversions() {
    for (i, &k) in ALL_KINDS.iter().enumerate() {
      assert!(!k.as_str().is_empty());
      for &other in &ALL_KINDS[..i] {
        assert_ne!(k.as_str(), other.as_str());
      }
      #[cfg(feature = "std")]
      {
        let sk = k.to_std();
        assert_eq!(k, sk);
        assert_eq!(sk, k);
        let err = Error::new(k);
        assert_eq!(err, sk);
        assert_eq!(sk, err);
        let expected =
          if k == ErrorKind::Cancelled { ErrorKind::Interrupted } else { k };
        assert_eq!(ErrorKind::from_std(sk), expected);
      }
    }
    #[cfg(feature = "std")]
    {
      assert_ne!(ErrorKind::NotFound, std::io::ErrorKind::TimedOut);
      assert_ne!(std::io::ErrorKind::TimedOut, ErrorKind::NotFound);
      assert_ne!(Error::new(ErrorKind::NotFound), std::io::ErrorKind::TimedOut);
      assert_ne!(std::io::ErrorKind::TimedOut, Error::new(ErrorKind::NotFound));
      let std_plain: std::io::Error = Error::timed_out().into();
      assert_eq!(std_plain.raw_os_error(), None);
      assert_eq!(Error::from(std_plain).kind(), ErrorKind::TimedOut);
      let std_os: std::io::Error =
        Error::from_os(ErrorKind::NotFound, 2).into();
      assert_eq!(std_os.raw_os_error(), Some(2));
      assert_eq!(Error::from(std_os).raw_os_error(), Some(2));
    }
  }
}
