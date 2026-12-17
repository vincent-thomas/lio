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

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ErrorKind {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        val <= 39u8 ==> res as u8 == val,
        val > 39u8 ==> res == Self::Other,
    )
  )]
  const fn from_u8(val: u8) -> Self {
    match val {
      0 => Self::NotFound,
      1 => Self::PermissionDenied,
      2 => Self::ConnectionRefused,
      3 => Self::ConnectionReset,
      4 => Self::HostUnreachable,
      5 => Self::NetworkUnreachable,
      6 => Self::ConnectionAborted,
      7 => Self::NotConnected,
      8 => Self::AddrInUse,
      9 => Self::AddrNotAvailable,
      10 => Self::NetworkDown,
      11 => Self::BrokenPipe,
      12 => Self::AlreadyExists,
      13 => Self::WouldBlock,
      14 => Self::NotADirectory,
      15 => Self::IsADirectory,
      16 => Self::DirectoryNotEmpty,
      17 => Self::ReadOnlyFilesystem,
      18 => Self::StaleNetworkFileHandle,
      19 => Self::InvalidInput,
      20 => Self::InvalidData,
      21 => Self::TimedOut,
      22 => Self::WriteZero,
      23 => Self::StorageFull,
      24 => Self::NotSeekable,
      25 => Self::QuotaExceeded,
      26 => Self::FileTooLarge,
      27 => Self::ResourceBusy,
      28 => Self::ExecutableFileBusy,
      29 => Self::Deadlock,
      30 => Self::CrossesDevices,
      31 => Self::TooManyLinks,
      32 => Self::InvalidFilename,
      33 => Self::ArgumentListTooLong,
      34 => Self::Interrupted,
      35 => Self::Cancelled,
      36 => Self::Unsupported,
      37 => Self::UnexpectedEof,
      38 => Self::OutOfMemory,
      _ => Self::Other,
    }
  }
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
}

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

macro_rules! impl_as_str {
  ($ty:ty { $($variant:ident => $msg:literal,)+ }) => {
    #[cfg(verus_keep_ghost)]
    verus! {
      impl $ty {
        pub open spec fn as_str_spec(self) -> Seq<char> {
          match self {
            $(Self::$variant => $msg@,)+
          }
        }

        proof fn lemma_as_str_non_empty_and_distinct(self, other: Self)
          ensures
            self.as_str_spec().len() > 0,
            self != other ==> self.as_str_spec() != other.as_str_spec(),
        {
          $(reveal_strlit($msg);)+
        }
      }
    }

    #[cfg_attr(verus_keep_ghost, verus_verify)]
    impl $ty {
      #[cfg_attr(
        verus_keep_ghost,
        verus_spec(res =>
          ensures
            res@ == self.as_str_spec(),
            res@.len() > 0,
        )
      )]
      pub const fn as_str(self) -> &'static str {
        #[cfg(verus_keep_ghost)]
        proof! {
          self.lemma_as_str_non_empty_and_distinct(self);
        }
        match self {
          $(Self::$variant => $msg,)+
        }
      }
    }
  };
}

impl_as_str!(Reason {
  InteriorNul => "path contains an interior NUL byte",
  OffsetOverflow => "file offset exceeds i64::MAX",
  InvalidTimestamp => "timestamp nanoseconds must be < 1_000_000_000",
  ForeignDriver => "handle belongs to a different driver",
  CapacityFull => "driver slot capacity reached",
  NoProvidedBuf => "multishot completion lacked provided buffer id",
  InvalidUtf8 => "stream did not contain valid UTF-8",
  EmptyBuffer => "writable buffer has zero capacity",
  UnalignedBuffer => "buffer does not meet alignment requirement",
  InvalidAddress => "unsupported or malformed socket address",
  Closed => "channel or handle is closed",
});

impl_as_str!(ErrorKind {
  NotFound => "entity not found",
  PermissionDenied => "permission denied",
  ConnectionRefused => "connection refused",
  ConnectionReset => "connection reset",
  HostUnreachable => "host unreachable",
  NetworkUnreachable => "network unreachable",
  ConnectionAborted => "connection aborted",
  NotConnected => "not connected",
  AddrInUse => "address in use",
  AddrNotAvailable => "address not available",
  NetworkDown => "network down",
  BrokenPipe => "broken pipe",
  AlreadyExists => "entity already exists",
  WouldBlock => "operation would block",
  NotADirectory => "not a directory",
  IsADirectory => "is a directory",
  DirectoryNotEmpty => "directory not empty",
  ReadOnlyFilesystem => "read-only filesystem",
  StaleNetworkFileHandle => "stale network file handle",
  InvalidInput => "invalid input parameter",
  InvalidData => "invalid data",
  TimedOut => "timed out",
  WriteZero => "write zero",
  StorageFull => "storage full",
  NotSeekable => "seek on unseekable file",
  QuotaExceeded => "quota exceeded",
  FileTooLarge => "file too large",
  ResourceBusy => "resource busy",
  ExecutableFileBusy => "executable file busy",
  Deadlock => "deadlock",
  CrossesDevices => "cross-device link or rename",
  TooManyLinks => "too many links",
  InvalidFilename => "invalid filename",
  ArgumentListTooLong => "argument list too long",
  Interrupted => "operation interrupted",
  Cancelled => "operation cancelled",
  Unsupported => "unsupported",
  UnexpectedEof => "unexpected end of file",
  OutOfMemory => "out of memory",
  Other => "other error",
});

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SourceTag {
  None = 0,
  Os = 1,
  Reason = 2,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl SourceTag {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        val <= 2u8 ==> res as u8 == val,
        val > 2u8 ==> res == Self::None,
    )
  )]
  const fn from_u8(val: u8) -> Self {
    match val {
      1 => Self::Os,
      2 => Self::Reason,
      _ => Self::None,
    }
  }
}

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

    pub uninterp spec fn to_u64_spec(self) -> u64;

    pub uninterp spec fn from_u64_spec(raw: u64) -> Self;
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
    Self { kind, tag: SourceTag::None, reason: 0, os_code: 0 }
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
    Self { kind, tag: SourceTag::Reason, reason: reason as u8, os_code: 0 }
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
    if code != 0 {
      Self { kind, tag: SourceTag::Os, reason: 0, os_code: code }
    } else {
      Self::new(kind)
    }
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
        (self.tag_spec() == SourceTag::Os) ==> res == Some(self.os_code_spec()),
        (self.tag_spec() != SourceTag::Os) ==> res.is_none(),
    )
  )]
  pub const fn raw_os_error(self) -> Option<i32> {
    if matches!(self.tag, SourceTag::Os) { Some(self.os_code) } else { None }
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
    if matches!(self.tag, SourceTag::Reason) {
      Reason::from_u8(self.reason)
    } else {
      None
    }
  }

  #[inline]
  pub const fn message(self) -> &'static str {
    match self.reason() {
      Some(r) => r.as_str(),
      None => self.kind.as_str(),
    }
  }

  #[inline]
  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res == self.to_u64_spec(),
        Self::from_u64_spec(res) == self,
    )
  )]
  pub(crate) const fn to_u64(self) -> u64 {
    (self.kind as u8 as u64)
      | ((self.tag as u8 as u64) << 8)
      | ((self.reason as u64) << 16)
      | ((self.os_code as u32 as u64) << 32)
  }

  #[inline]
  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res == Self::from_u64_spec(raw),
    )
  )]
  pub(crate) const fn from_u64(raw: u64) -> Self {
    Self {
      kind: ErrorKind::from_u8(raw as u8),
      tag: SourceTag::from_u8((raw >> 8) as u8),
      reason: (raw >> 16) as u8,
      os_code: (raw >> 32) as u32 as i32,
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
  fn error_display_and_debug_formatting() {
    let plain = Error::from(ErrorKind::NotFound);
    assert_eq!(plain.message(), "entity not found");
    assert_eq!(format!("{plain}"), "entity not found");
    assert!(format!("{plain:?}").contains("NotFound"));

    let os = Error::from_os(ErrorKind::AddrInUse, 48);
    assert_eq!(format!("{os}"), "address in use (os error 48)");
    assert!(format!("{os:?}").contains("48"));

    for r in ALL_REASONS {
      let e = Error::with_reason(ErrorKind::InvalidInput, r);
      assert_eq!(e.message(), r.as_str());
      assert!(format!("{e}").contains(r.as_str()));
      assert!(format!("{e:?}").contains("reason"));
    }
  }
}
