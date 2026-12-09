//! Platform [`IoBackend`](lio_core::backend::IoBackend) implementations (`IoUring`, `Poller`, `Iocp`, `Wasi`) for [`lio_core`].

#![cfg_attr(kani, feature(allocator_api))]
#![allow(clippy::redundant_pub_crate)]
#![forbid(clippy::unwrap_used, clippy::expect_used)]
#![deny(
  clippy::unnecessary_safety_comment,
  clippy::unsafe_removed_from_name,
  clippy::unnecessary_safety_doc,
  clippy::not_unsafe_ptr_arg_deref,
  clippy::undocumented_unsafe_blocks,
  clippy::too_many_lines
)]
#![cfg_attr(docsrs, feature(doc_cfg))]

extern crate alloc as alloc_crate;

#[allow(unused_imports)]
pub(crate) use lio_core::{Lio, LioConfig, Result, alloc, buf, time};

pub(crate) mod error {
  #[allow(unused_imports)]
  pub use lio_core::{Error, ErrorKind, Reason, Result};
}

pub(crate) mod handle {
  #[allow(unused_imports)]
  pub use lio_core::Handle;
  #[allow(unused_imports)]
  pub use lio_core::backend::{FixedSlot, OpTarget, RawCloseFn, RawHandle};
}

pub(crate) mod backend {
  #[allow(unused_imports)]
  pub use lio_core::backend::{Checked, IoBackend};

  #[allow(unused_imports)]
  pub mod sys {
    pub use lio_core::api::{
      CPath, DirEntryView, FileMode, FileStat, FileTime, FileTimeUpdate,
      FileType, IntoPath, LinkKind, NetAddr, OpenFlags, ReadDirBuf,
      ReadDirIter, ReadFlags, RecvFlags, SendFlags, ShutdownHow, SockDomain,
      SockProto, SockType, UnlinkKind, WriteFlags,
    };
    pub use lio_core::backend::{
      BufRings, CapFlags, Caps, Completions, Cqe, CqeFlags, DirEntryRef,
      FILE_OFFSET_MAX, Link, OpId, OpMask, OpaqueDrop,
      OpaqueDrop as OpaqueDropFn, OutMut, PathOrFd, ReadDirResult, SpawnSpec,
      Submission, SysOp, is_supported_socket, is_valid_file_offset,
      is_valid_file_time,
    };
  }
}

pub(crate) mod errno;
mod errno_decode;
pub(crate) mod native;

#[cfg(unix)]
#[macro_use]
pub(crate) mod syscall;

#[cfg(any(unix, windows))]
pub(crate) mod sockaddr;

#[cfg(unix)]
pub(crate) mod unix_ops;
#[cfg(unix)]
pub(crate) mod unix_stat;

#[cfg(target_os = "linux")]
mod io_uring;
#[cfg(target_os = "linux")]
pub use io_uring::IoUring;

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
pub(crate) mod pollingv2;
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
pub use pollingv2::Poller;

#[cfg(windows)]
mod iocp;
#[cfg(windows)]
pub use iocp::Iocp;

#[cfg(target_os = "wasi")]
pub(crate) mod wasi;
#[cfg(target_os = "wasi")]
pub use wasi::Wasi;

pub mod raw {
  pub use crate::native::os_raw_close;
  #[cfg(any(unix, target_os = "wasi"))]
  pub use crate::native::{from_raw_fd, to_raw_fd};
  #[cfg(windows)]
  pub use crate::native::{from_raw_std_handle, to_raw_std_handle};
}

pub fn new_default_driver<A: core::alloc::Allocator + Clone + 'static>(
  config: LioConfig,
  alloc: A,
) -> Result<Lio> {
  #[cfg(target_os = "linux")]
  {
    Lio::new_with_config(IoUring::new(), config, alloc.clone())
      .or_else(|_| Lio::new_with_config(Poller::new(), config, alloc))
  }
  #[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
  ))]
  {
    Lio::new_with_config(Poller::new(), config, alloc)
  }
  #[cfg(windows)]
  {
    Lio::new_with_config(Iocp::new(), config, alloc)
  }
  #[cfg(target_os = "wasi")]
  {
    Lio::new_with_config(Wasi::new(), config, alloc)
  }
}

#[cfg(test)]
pub(crate) fn test_alloc() -> alloc::AllocHandle {
  static GLOBAL: alloc::StaticAlloc<alloc_crate::alloc::Global> =
    alloc::StaticAlloc::new(alloc_crate::alloc::Global);
  GLOBAL.handle()
}
