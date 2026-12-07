#[cfg(feature = "backend_impls")]
pub mod impls {
  #[cfg(target_os = "linux")]
  pub use lio_backends::IoUring;
  #[cfg(windows)]
  pub use lio_backends::Iocp;
  #[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
  ))]
  pub use lio_backends::Poller;
  #[cfg(target_os = "wasi")]
  pub use lio_backends::Wasi;
}

#[allow(unused_imports)]
pub(crate) mod sys {
  pub use lio_core::api::{
    CPath, DirEntryView, FileMode, FileStat, FileTime, FileTimeUpdate,
    FileType, IntoPath, LinkKind, NetAddr, OpenFlags, ReadDirBuf, ReadDirIter,
    ReadFlags, RecvFlags, SendFlags, ShutdownHow, SockDomain, SockProto,
    SockType, UnlinkKind, WriteFlags,
  };
  pub use lio_core::backend::{
    BufRings, CapFlags, Caps, Completions, Cqe, CqeFlags, DirEntryRef,
    FILE_OFFSET_MAX, Link, OpId, OpMask, OpaqueDrop,
    OpaqueDrop as OpaqueDropFn, OutMut, PathOrFd, ReadDirResult, SpawnSpec,
    Submission, SysOp, is_supported_socket, is_valid_file_offset,
    is_valid_file_time,
  };
}

pub use lio_core::backend::{
  BufRings, CapFlags, Caps, Checked, Completions, Cqe, CqeFlags, DirEntryRef,
  FILE_OFFSET_MAX, FixedSlot, IoBackend, Link, OpId, OpMask, OpTarget,
  OpaqueDrop, OutMut, PathOrFd, RawCloseFn, RawHandle, ReadDirResult,
  SpawnSpec, Submission, SysOp, is_supported_socket, is_valid_file_offset,
  is_valid_file_time, testing,
};
