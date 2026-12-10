//! Compact 8-byte `#![no_std]` I/O [`Error`], [`ErrorKind`], and structured [`Reason`].
//!
//! [`Error`] is `Copy + Eq` and never allocates on the heap: it packs an
//! [`ErrorKind`] together with either a non-zero OS `errno`/Win32 code or a
//! static [`Reason`] tag.

use core::fmt;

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

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Reason {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        (1u8 <= val && val <= 11u8) <==> res.is_some(),
        res matches Some(r) ==> r as u8 == val,
    )
  )]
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

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::error_source::{
  ErrorSource, SourceTag, raw_os_code, raw_reason_code, source_from_os,
  source_from_reason, source_none,
};

#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct Error {
  kind: ErrorKind,
  tag: SourceTag,
  reason: u8,
  os_code: i32,
}

const _: () = assert!(size_of::<Error>() == 8);

#[allow(clippy::missing_fields_in_debug)]
#[cfg_attr(verus_keep_ghost, verifier::external)]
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

#[cfg(verus_keep_ghost)]
verus! {
  impl Error {
    pub closed spec fn kind_spec(self) -> ErrorKind {
      self.kind
    }

    pub closed spec fn tag_spec(self) -> SourceTag {
      self.tag
    }

    pub closed spec fn reason_code_spec(self) -> u8 {
      self.reason
    }

    pub closed spec fn os_code_spec(self) -> i32 {
      self.os_code
    }

    pub open spec fn wf(self) -> bool {
      match self.tag_spec() {
        SourceTag::None => self.reason_code_spec() == 0 && self.os_code_spec() == 0,
        SourceTag::Os => self.os_code_spec() != 0 && self.reason_code_spec() == 0,
        SourceTag::Reason => 1u8 <= self.reason_code_spec()
          && self.reason_code_spec() <= 11u8
          && self.os_code_spec() == 0,
      }
    }
  }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Error {
  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == kind,
        res.tag_spec() == SourceTag::None,
        res.reason_code_spec() == 0,
        res.os_code_spec() == 0,
    )
  )]
  pub const fn new(kind: ErrorKind) -> Self {
    let s = source_none();
    Self { kind, tag: s.tag, reason: s.reason, os_code: s.os_code }
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == kind,
        res.tag_spec() == SourceTag::Reason,
        res.reason_code_spec() == reason as u8,
        res.os_code_spec() == 0,
    )
  )]
  pub const fn with_reason(kind: ErrorKind, reason: Reason) -> Self {
    let s = source_from_reason(reason as u8);
    Self { kind, tag: s.tag, reason: s.reason, os_code: s.os_code }
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == kind,
        code == 0 ==> (res.tag_spec() == SourceTag::None && res.os_code_spec() == 0),
        code != 0 ==> (res.tag_spec() == SourceTag::Os && res.os_code_spec() == code),
        res.reason_code_spec() == 0,
    )
  )]
  pub const fn from_os(kind: ErrorKind, code: i32) -> Self {
    let s = source_from_os(code);
    Self { kind, tag: s.tag, reason: s.reason, os_code: s.os_code }
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == ErrorKind::Cancelled,
        res.tag_spec() == SourceTag::None,
        res.reason_code_spec() == 0,
        res.os_code_spec() == 0,
    )
  )]
  pub const fn cancelled() -> Self {
    Self::new(ErrorKind::Cancelled)
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == ErrorKind::TimedOut,
        res.tag_spec() == SourceTag::None,
        res.reason_code_spec() == 0,
        res.os_code_spec() == 0,
    )
  )]
  pub const fn timed_out() -> Self {
    Self::new(ErrorKind::TimedOut)
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == ErrorKind::Unsupported,
        res.tag_spec() == SourceTag::None,
        res.reason_code_spec() == 0,
        res.os_code_spec() == 0,
    )
  )]
  pub const fn unsupported() -> Self {
    Self::new(ErrorKind::Unsupported)
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == ErrorKind::WriteZero,
        res.tag_spec() == SourceTag::None,
        res.reason_code_spec() == 0,
        res.os_code_spec() == 0,
    )
  )]
  pub const fn write_zero() -> Self {
    Self::new(ErrorKind::WriteZero)
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.wf(),
        res.kind_spec() == ErrorKind::UnexpectedEof,
        res.tag_spec() == SourceTag::None,
        res.reason_code_spec() == 0,
        res.os_code_spec() == 0,
    )
  )]
  pub const fn unexpected_eof() -> Self {
    Self::new(ErrorKind::UnexpectedEof)
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res == self.kind_spec(),
    )
  )]
  pub const fn kind(self) -> ErrorKind {
    self.kind
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.tag == self.tag_spec(),
        res.reason == self.reason_code_spec(),
        res.os_code == self.os_code_spec(),
    )
  )]
  const fn source(self) -> ErrorSource {
    ErrorSource { tag: self.tag, reason: self.reason, os_code: self.os_code }
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        (self.tag_spec() == SourceTag::Os) ==> res == Some(self.os_code_spec()),
        (self.tag_spec() != SourceTag::Os) ==> res.is_none(),
    )
  )]
  pub const fn raw_os_error(self) -> Option<i32> {
    raw_os_code(self.source())
  }

  #[inline]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        (self.tag_spec() == SourceTag::Reason
          && 1u8 <= self.reason_code_spec()
          && self.reason_code_spec() <= 11u8) <==> res.is_some(),
        res matches Some(r) ==> r as u8 == self.reason_code_spec(),
    )
  )]
  pub const fn reason(self) -> Option<Reason> {
    match raw_reason_code(self.source()) {
      Some(r) => Reason::from_u8(r),
      None => None,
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

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl From<ErrorKind> for Error {
  #[inline]
  fn from(kind: ErrorKind) -> Self {
    Self::new(kind)
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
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

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl core::error::Error for Error {}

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
  fn all_error_kinds_have_distinct_non_empty_strings() {
    for (i, &k) in ALL_KINDS.iter().enumerate() {
      assert!(!k.as_str().is_empty());
      for &other in &ALL_KINDS[..i] {
        assert_ne!(k.as_str(), other.as_str());
      }
    }
  }
}
