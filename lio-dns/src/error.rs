use std::{fmt, io};

use lio_core::ErrorKind;

use crate::proto::{ProtoError, op::ResponseCode};

/// Why a lookup has no answer.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
  /// The name is not a valid domain name.
  InvalidName(ProtoError),
  /// The query could not be encoded.
  Encode(ProtoError),
  /// The configuration lists no nameserver.
  NoNameservers,
  /// Every name tried exists without records of the asked type, or does
  /// not exist. `code` is the last answer's: `NXDomain` when the name does
  /// not exist, `NoError` when it has no such records.
  NoRecords {
    /// The name as asked for.
    name: String,
    /// The response code of the last answer.
    code: ResponseCode,
  },
  /// A nameserver answered with an error, such as `ServFail` or `Refused`,
  /// and none answered otherwise.
  Server(ResponseCode),
  /// No nameserver answered in time.
  Timeout,
  /// Talking to a nameserver failed, and none answered otherwise.
  Io(io::Error),
}

impl fmt::Display for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::InvalidName(err) => write!(f, "invalid domain name: {err}"),
      Self::Encode(err) => write!(f, "could not encode the query: {err}"),
      Self::NoNameservers => f.write_str("no nameserver is configured"),
      Self::NoRecords { name, code } => {
        write!(f, "no records found for {name} ({code})")
      }
      Self::Server(code) => write!(f, "the nameservers answered {code}"),
      Self::Timeout => f.write_str("no nameserver answered in time"),
      Self::Io(err) => write!(f, "could not reach a nameserver: {err}"),
    }
  }
}

impl std::error::Error for Error {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::InvalidName(err) | Self::Encode(err) => Some(err),
      Self::Io(err) => Some(err),
      _ => None,
    }
  }
}

impl From<Error> for io::Error {
  fn from(err: Error) -> Self {
    let kind = match &err {
      Error::InvalidName(_) => io::ErrorKind::InvalidInput,
      Error::NoRecords { .. } => io::ErrorKind::NotFound,
      Error::Timeout => io::ErrorKind::TimedOut,
      Error::Io(err) => err.kind(),
      _ => io::ErrorKind::Other,
    };
    Self::new(kind, err)
  }
}

// std::io::Error::from_raw_os_error takes usize on UEFI, i32 elsewhere.
#[allow(clippy::useless_conversion)]
pub fn into_io_error(err: lio_core::Error) -> io::Error {
  err.raw_os_error().and_then(|code| code.try_into().ok()).map_or_else(
    || io::Error::from(to_io_error_kind(err.kind())),
    io::Error::from_raw_os_error,
  )
}

fn to_io_error_kind(kind: ErrorKind) -> io::ErrorKind {
  match kind {
    ErrorKind::NotFound => io::ErrorKind::NotFound,
    ErrorKind::PermissionDenied => io::ErrorKind::PermissionDenied,
    ErrorKind::ConnectionRefused => io::ErrorKind::ConnectionRefused,
    ErrorKind::ConnectionReset => io::ErrorKind::ConnectionReset,
    ErrorKind::HostUnreachable => io::ErrorKind::HostUnreachable,
    ErrorKind::NetworkUnreachable => io::ErrorKind::NetworkUnreachable,
    ErrorKind::ConnectionAborted => io::ErrorKind::ConnectionAborted,
    ErrorKind::NotConnected => io::ErrorKind::NotConnected,
    ErrorKind::AddrInUse => io::ErrorKind::AddrInUse,
    ErrorKind::AddrNotAvailable => io::ErrorKind::AddrNotAvailable,
    ErrorKind::NetworkDown => io::ErrorKind::NetworkDown,
    ErrorKind::BrokenPipe => io::ErrorKind::BrokenPipe,
    ErrorKind::AlreadyExists => io::ErrorKind::AlreadyExists,
    ErrorKind::WouldBlock => io::ErrorKind::WouldBlock,
    ErrorKind::NotADirectory => io::ErrorKind::NotADirectory,
    ErrorKind::IsADirectory => io::ErrorKind::IsADirectory,
    ErrorKind::DirectoryNotEmpty => io::ErrorKind::DirectoryNotEmpty,
    ErrorKind::ReadOnlyFilesystem => io::ErrorKind::ReadOnlyFilesystem,
    ErrorKind::StaleNetworkFileHandle => io::ErrorKind::StaleNetworkFileHandle,
    ErrorKind::InvalidInput => io::ErrorKind::InvalidInput,
    ErrorKind::InvalidData => io::ErrorKind::InvalidData,
    ErrorKind::TimedOut => io::ErrorKind::TimedOut,
    ErrorKind::WriteZero => io::ErrorKind::WriteZero,
    ErrorKind::StorageFull => io::ErrorKind::StorageFull,
    ErrorKind::NotSeekable => io::ErrorKind::NotSeekable,
    ErrorKind::QuotaExceeded => io::ErrorKind::QuotaExceeded,
    ErrorKind::FileTooLarge => io::ErrorKind::FileTooLarge,
    ErrorKind::ResourceBusy => io::ErrorKind::ResourceBusy,
    ErrorKind::ExecutableFileBusy => io::ErrorKind::ExecutableFileBusy,
    ErrorKind::Deadlock => io::ErrorKind::Deadlock,
    ErrorKind::CrossesDevices => io::ErrorKind::CrossesDevices,
    ErrorKind::TooManyLinks => io::ErrorKind::TooManyLinks,
    ErrorKind::InvalidFilename => io::ErrorKind::InvalidFilename,
    ErrorKind::ArgumentListTooLong => io::ErrorKind::ArgumentListTooLong,
    ErrorKind::Interrupted | ErrorKind::Cancelled => io::ErrorKind::Interrupted,
    ErrorKind::Unsupported => io::ErrorKind::Unsupported,
    ErrorKind::UnexpectedEof => io::ErrorKind::UnexpectedEof,
    ErrorKind::OutOfMemory => io::ErrorKind::OutOfMemory,
    ErrorKind::Other => io::ErrorKind::Other,
  }
}
