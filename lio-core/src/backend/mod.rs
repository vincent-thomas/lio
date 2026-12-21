//! `#![no_std]` kernel I/O backend contract ([`IoBackend`]), verifier ([`Checked`]), and implementations.
//!
//! [`IoBackend`] has zero OS types in its signature: [`Lio`](crate::Lio) lowers
//! pinned slot state into [`Submission`] batches (`SysOp<'a>`), reaps [`Cqe`]s
//! during [`submit`](IoBackend::submit), [`wait`](IoBackend::wait), and
//! [`cancel`](IoBackend::cancel), and guarantees that any memory borrowed by an
//! uncompleted [`OpId`] stays pinned in place until its terminal [`Cqe`] arrives.

mod checked;
pub(crate) mod sys;
pub(crate) mod sys_valid;
#[doc(hidden)]
#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod testing;

#[cfg(feature = "alloc")]
use alloc_crate::boxed::Box;
use core::time::Duration;

use crate::alloc::AllocHandle;
use crate::error::Result;
pub use crate::handle::{FixedSlot, OpTarget, RawCloseFn, RawHandle};
use crate::time::Instant;

pub use checked::Checked;
#[cfg(feature = "alloc")]
pub use sys::SpawnSpec;
pub use sys::{
  BufRings, CapFlags, Caps, Completions, Cqe, CqeFlags, DirEntryRef,
  FILE_OFFSET_MAX, Link, OpId, OpMask, OpaqueDrop, OutMut, PathOrFd,
  ReadDirResult, Submission, SysOp, is_supported_socket, is_valid_file_offset,
  is_valid_file_time,
};

#[cfg_attr(verus_keep_ghost, verifier::external)]
pub trait IoBackend {
  fn init(&mut self, cap: usize, alloc: AllocHandle) -> Result<()>;

  fn now(&self) -> Instant;

  fn raw_close(&self) -> RawCloseFn;

  fn capabilities(&self) -> Caps {
    Caps::NONE
  }

  fn buf_rings(&mut self) -> Option<&mut dyn BufRings> {
    None
  }

  /// Submits `batch` all-or-nothing. Returning `Err` guarantees zero entries
  /// in `batch` were accepted by the OS/kernel (the driver will release their
  /// op slots and pinned DMA buffers); per-op errors after partial acceptance
  /// must be reported as error CQEs via `done` with `Ok(())`.
  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()>;

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()>;

  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>);
}

#[cfg(feature = "alloc")]
#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<B: IoBackend + ?Sized> IoBackend for Box<B, AllocHandle> {
  #[inline]
  fn init(&mut self, cap: usize, alloc: AllocHandle) -> Result<()> {
    (**self).init(cap, alloc)
  }

  #[inline]
  fn now(&self) -> Instant {
    (**self).now()
  }

  #[inline]
  fn raw_close(&self) -> RawCloseFn {
    (**self).raw_close()
  }

  #[inline]
  fn capabilities(&self) -> Caps {
    (**self).capabilities()
  }

  #[inline]
  fn buf_rings(&mut self) -> Option<&mut dyn BufRings> {
    (**self).buf_rings()
  }

  #[inline]
  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    (**self).submit(batch, done)
  }

  #[inline]
  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    (**self).wait(timeout, done)
  }

  #[inline]
  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
    (**self).cancel(id, done);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::backend::sys::{
    CqeFlags, FileMode, FileStat, FileTimeUpdate, LinkKind, NetAddr, OpenFlags,
    OutMut, PathOrFd, ReadDirBuf, ReadFlags, RecvFlags, SendFlags, UnlinkKind,
    WriteFlags,
  };
  use crate::backend::testing::{POISON, ScriptedBackend};
  use crate::buf::{BufSlice, BufSliceMut, InlineScratch, IoBuf, IoBufMut};
  use crate::error::{Error, ErrorKind, Reason};
  use crate::handle::{OpTarget, RawHandle};
  use alloc_crate::vec;
  use alloc_crate::vec::Vec;

  #[test]
  fn checked_and_scripted_backend_verify_lifecycle_multishot_and_buf_rings() {
    let alloc = crate::alloc::test_alloc();
    let caps = Caps {
      flags: CapFlags::RECV_MULTI | CapFlags::ACCEPT_MULTI,
      ..Caps::NONE
    };
    let scripted = ScriptedBackend::new_in(alloc.clone()).with_caps(caps);
    assert_eq!(scripted.capacity(), None);
    let mut io = Checked::new(scripted.clone());
    io.init(8, alloc.clone()).unwrap();
    assert_eq!(scripted.capacity(), Some(8));

    let mut out_vec = Vec::new_in(alloc);
    let mut read_buf: Vec<u8> = Vec::with_capacity(4);
    let mut r_scr = InlineScratch::<1>::new();
    let write_buf = [1u8, 2, 3];
    let mut w_scr = InlineScratch::<1>::new();

    {
      let r_slices = read_buf.fill_slices_mut(&mut r_scr);
      let w_slices = write_buf.fill_slices(&mut w_scr);
      let batch = [
        Submission::new(
          OpId(0),
          SysOp::Read {
            fd: OpTarget::Os(RawHandle(3)),
            bufs: r_slices,
            offset: Some(0),
            flags: ReadFlags::empty(),
          },
        ),
        Submission::new(
          OpId(1),
          SysOp::Write {
            fd: OpTarget::Os(RawHandle(3)),
            bufs: w_slices,
            offset: None,
            flags: WriteFlags::empty(),
          },
        ),
        Submission::new(
          OpId(2),
          SysOp::RecvMulti {
            fd: OpTarget::Os(RawHandle(4)),
            buf_group: 7,
            flags: RecvFlags::empty(),
          },
        ),
      ];
      let mut done = Completions::new(&mut out_vec);
      io.submit(&batch, &mut done).unwrap();
    }
    assert_eq!(scripted.bytes_read(), 3);

    let mut ring_mem = vec![0u8; 32];
    let mut ring_mem9 = vec![0u8; 16];
    // SAFETY: `ring_mem` and `ring_mem9` stay live until unregistered.
    unsafe {
      let rings = io.buf_rings().unwrap();
      rings.register_buf_ring(7, ring_mem.as_mut_ptr(), 16, 2).unwrap();
      rings.register_buf_ring(9, ring_mem9.as_mut_ptr(), 16, 1).unwrap();
    }

    io.cancel(OpId(7), &mut Completions::new(&mut out_vec));
    assert!(scripted.cancelled().is_empty());
    scripted.complete_ok(OpId(0), 3);
    io.cancel(OpId(1), &mut Completions::new(&mut out_vec));
    scripted.complete_provided_buf(OpId(2), 7, b"hi", true);
    scripted.complete_provided_buf(OpId(2), 7, b"bye", true);
    assert_eq!(&ring_mem[0..2], b"hi");
    assert_eq!(&ring_mem[16..19], b"bye");
    scripted.complete_provided_buf(OpId(2), 7, b"none", false);

    assert_completions_and_cancel(&mut io, &mut out_vec, &mut read_buf);
    verify_unregister_buf_rings(&mut io, &scripted);
  }

  fn verify_unregister_buf_rings(
    io: &mut Checked<ScriptedBackend>,
    scripted: &ScriptedBackend,
  ) {
    io.buf_rings().unwrap().unregister_buf_ring(7).unwrap();
    assert!(scripted.available_bufs(7).is_empty());
    assert_eq!(scripted.available_bufs(9), [0]);
    assert!(io.buf_rings().unwrap().unregister_buf_ring(7).is_err());
    io.buf_rings().unwrap().unregister_buf_ring(9).unwrap();
  }

  fn assert_completions_and_cancel(
    io: &mut Checked<ScriptedBackend>,
    out_vec: &mut Vec<crate::backend::sys::Cqe, AllocHandle>,
    read_buf: &mut Vec<u8>,
  ) {
    io.wait(Some(Duration::from_millis(5)), &mut Completions::new(out_vec))
      .unwrap();
    assert_eq!(out_vec.len(), 4);
    assert_eq!(out_vec[0].result, Ok(3));
    // SAFETY: `Checked` poison-filled 3 bytes on `OpId(0)` completion.
    unsafe { IoBufMut::set_init(read_buf, 3) };
    assert_eq!(*read_buf, [POISON, POISON, POISON]);
    assert!(out_vec[1].has_more());
    assert_eq!(out_vec[1].buf_id(), Some(0));
    assert!(out_vec[2].has_more());
    assert_eq!(out_vec[2].buf_id(), Some(1));
    assert_eq!(
      out_vec[3].result.unwrap_err().reason(),
      Some(Reason::NoProvidedBuf)
    );
    out_vec.clear();
    io.wait(Some(Duration::from_millis(5)), &mut Completions::new(out_vec))
      .unwrap();
    assert_eq!(out_vec.len(), 1);
    assert_eq!(out_vec[0].result.unwrap_err().kind(), ErrorKind::Cancelled);
  }

  #[test]
  #[should_panic(expected = "Checked: backend dropped with 1 operations")]
  fn checked_panics_when_dropped_with_in_flight_op() {
    let alloc = crate::alloc::test_alloc();
    let mut io = Checked::new(ScriptedBackend::new_in(alloc.clone()));
    io.init(4, alloc.clone()).unwrap();
    let mut out_vec = Vec::new_in(alloc);
    io.submit(
      &[Submission::new(OpId(0), SysOp::Nop)],
      &mut Completions::new(&mut out_vec),
    )
    .unwrap();
  }

  struct FailSubmit;
  impl IoBackend for FailSubmit {
    fn init(&mut self, _: usize, _: AllocHandle) -> Result<()> {
      Ok(())
    }
    fn now(&self) -> Instant {
      Instant::ZERO
    }
    fn raw_close(&self) -> RawCloseFn {
      RawCloseFn::noop()
    }
    fn capabilities(&self) -> Caps {
      Caps::NONE
    }
    fn submit(
      &mut self,
      _: &[Submission<'_>],
      _: &mut Completions<'_>,
    ) -> Result<()> {
      Err(Error::new(ErrorKind::InvalidInput))
    }
    fn wait(
      &mut self,
      _: Option<Duration>,
      _: &mut Completions<'_>,
    ) -> Result<()> {
      Ok(())
    }
    fn cancel(&mut self, _: OpId, _: &mut Completions<'_>) {}
  }

  #[test]
  fn checked_rolls_back_on_submit_error_and_scripted_honors_without_poison() {
    let alloc = crate::alloc::test_alloc();
    let mut failing = Checked::new(FailSubmit);
    failing.init(4, alloc.clone()).unwrap();
    let mut out = Vec::new_in(alloc.clone());
    let batch = [
      Submission::new(OpId(0), SysOp::Nop),
      Submission::new(OpId(1), SysOp::Nop),
    ];
    assert!(failing.submit(&batch, &mut Completions::new(&mut out)).is_err());
    drop(failing);

    // SAFETY: buffers below are already initialized and never read as uninit.
    let no_poison =
      unsafe { ScriptedBackend::new_in(alloc.clone()).without_poison() };
    let mut io = Checked::new(no_poison.clone());
    io.init(4, alloc).unwrap();
    let mut r0 = [7u8; 4];
    let mut r1 = [8u8; 4];
    let mut s0 = [BufSliceMut::from_slice(&mut r0)];
    let mut s1 = [BufSliceMut::from_slice(&mut r1)];
    io.submit(
      &[
        Submission::new(
          OpId(0),
          SysOp::Read {
            fd: OpTarget::Os(RawHandle(3)),
            bufs: &mut s0,
            offset: None,
            flags: ReadFlags::empty(),
          },
        ),
        Submission::new(
          OpId(1),
          SysOp::Read {
            fd: OpTarget::Os(RawHandle(3)),
            bufs: &mut s1,
            offset: None,
            flags: ReadFlags::empty(),
          },
        ),
      ],
      &mut Completions::new(&mut out),
    )
    .unwrap();
    assert_eq!(r0, [7u8; 4]);
    no_poison.complete_with_flags(OpId(0), Ok(2), CqeFlags::MORE, 0);
    no_poison.complete_ok(OpId(0), 2);
    io.cancel(OpId(1), &mut Completions::new(&mut out));
    io.wait(Some(Duration::from_millis(1)), &mut Completions::new(&mut out))
      .unwrap();
    out.clear();
    io.wait(Some(Duration::from_millis(1)), &mut Completions::new(&mut out))
      .unwrap();
    assert_eq!(r0, [7u8; 4]);
    assert_eq!(r1, [8u8; 4]);
  }

  #[test]
  fn scripted_touches_dma_regions_for_all_sys_op_families() {
    let alloc = crate::alloc::test_alloc();
    let backend = ScriptedBackend::new_in(alloc.clone());
    let mut io = Checked::new(backend.clone());
    io.init(16, alloc.clone()).unwrap();
    let mut out = Vec::new_in(alloc.clone());
    let fd = OpTarget::Os(RawHandle(3));
    let send_data = [BufSlice::new(b"abcd")];
    let mut recv_mem = [0u8; 3];
    let mut recv_bufs = [BufSliceMut::from_slice(&mut recv_mem)];
    let mut recv_peer: Option<NetAddr> = None;
    let mut acc_peer: Option<NetAddr> = None;
    let mut stat_out = FileStat::zeroed();
    stat_out.size = 999;
    let mut cwd_mem = [0u8; 5];
    let mut rd_buf = ReadDirBuf::with_capacity_in(8, 2, alloc);

    let batch = [
      Submission::new(
        OpId(0),
        SysOp::Send {
          fd,
          bufs: &send_data,
          to: None,
          flags: SendFlags::empty(),
        },
      ),
      Submission::new(
        OpId(1),
        SysOp::Recv {
          fd,
          bufs: &mut recv_bufs,
          from: Some(OutMut::new(&mut recv_peer)),
          flags: RecvFlags::empty(),
        },
      ),
      Submission::new(
        OpId(2),
        SysOp::Accept { fd, peer: Some(OutMut::new(&mut acc_peer)) },
      ),
      Submission::new(
        OpId(3),
        SysOp::Stat {
          target: PathOrFd::Path {
            dir: RawHandle::CWD,
            path: c"st",
            follow_symlinks: true,
          },
          out: OutMut::new(&mut stat_out),
        },
      ),
      Submission::new(
        OpId(4),
        SysOp::GetCwd { buf: BufSliceMut::from_slice(&mut cwd_mem) },
      ),
      Submission::new(
        OpId(5),
        SysOp::ReadDir { fd, buf: OutMut::new(&mut rd_buf) },
      ),
    ];
    io.submit(&batch, &mut Completions::new(&mut out)).unwrap();
    backend.complete_all(Ok(1));
    io.wait(Some(Duration::ZERO), &mut Completions::new(&mut out)).unwrap();
    assert_eq!(recv_mem, [POISON; 3]);
    assert!(recv_peer.is_some());
    assert!(acc_peer.is_some());
    assert_eq!(stat_out.size, 0);
    assert_eq!(cwd_mem, [POISON; 5]);
    assert!(rd_buf.result.eof);
    assert_eq!(rd_buf.raw[0], POISON);
    assert_eq!(backend.bytes_read(), 14);
    verify_fs_and_spawn_dma_reads(&mut io, &backend, &mut out);
  }

  fn verify_sockname_dma(
    io: &mut Checked<ScriptedBackend>,
    backend: &ScriptedBackend,
    out: &mut Vec<crate::backend::sys::Cqe, AllocHandle>,
  ) {
    let mut sock_name: Option<NetAddr> = None;
    let batch = [Submission::new(
      OpId(0),
      SysOp::SockName {
        fd: OpTarget::Os(RawHandle(3)),
        peer: false,
        out: OutMut::new(&mut sock_name),
      },
    )];
    io.submit(&batch, &mut Completions::new(out)).unwrap();
    backend.complete_all(Ok(0));
    io.wait(Some(Duration::ZERO), &mut Completions::new(out)).unwrap();
    assert!(sock_name.is_some());
  }

  fn verify_fs_and_spawn_dma_reads(
    io: &mut Checked<ScriptedBackend>,
    backend: &ScriptedBackend,
    out: &mut Vec<crate::backend::sys::Cqe, AllocHandle>,
  ) {
    let args = [c"a1"];
    let env = [c"K=V"];
    let before = backend.bytes_read();
    let batch = [
      Submission::new(
        OpId(0),
        SysOp::OpenAt {
          dir: RawHandle::CWD,
          path: c"op",
          flags: OpenFlags::READ,
          mode: FileMode::empty(),
        },
      ),
      Submission::new(
        OpId(1),
        SysOp::MkdirAt {
          dir: RawHandle::CWD,
          path: c"mk",
          mode: FileMode::empty(),
        },
      ),
      Submission::new(
        OpId(2),
        SysOp::UnlinkAt {
          dir: RawHandle::CWD,
          path: c"rm",
          kind: UnlinkKind::File,
        },
      ),
      Submission::new(
        OpId(3),
        SysOp::RenameAt {
          old_dir: RawHandle::CWD,
          old_path: c"o1",
          new_dir: RawHandle::CWD,
          new_path: c"n1",
        },
      ),
      Submission::new(
        OpId(4),
        SysOp::LinkAt {
          kind: LinkKind::Hard,
          source_dir: RawHandle::CWD,
          source_path: c"s1",
          new_dir: RawHandle::CWD,
          new_path: c"d1",
        },
      ),
      Submission::new(
        OpId(5),
        SysOp::SetTimes {
          target: PathOrFd::Path {
            dir: RawHandle::CWD,
            path: c"tm",
            follow_symlinks: true,
          },
          accessed: FileTimeUpdate::Omit,
          modified: FileTimeUpdate::Omit,
        },
      ),
      Submission::new(
        OpId(6),
        SysOp::Spawn { program: c"bin", args: &args, env: Some(&env) },
      ),
    ];
    io.submit(&batch, &mut Completions::new(out)).unwrap();
    assert_eq!(backend.bytes_read() - before, 3 + 3 + 3 + 6 + 6 + 3 + 11);
    backend.complete_all(Ok(0));
    io.wait(Some(Duration::ZERO), &mut Completions::new(out)).unwrap();
    verify_sockname_dma(io, backend, out);
  }
}
