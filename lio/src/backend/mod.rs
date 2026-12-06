//! `#![no_std]` kernel I/O backend contract ([`IoBackend`]), verifier ([`Checked`]), and implementations.
//!
//! [`IoBackend`] has zero OS types in its signature: [`Lio`](crate::Lio) lowers
//! pinned slot state into [`Submission`] batches (`SysOp<'a>`), reaps [`Cqe`]s
//! during [`submit`](IoBackend::submit), [`wait`](IoBackend::wait), and
//! [`cancel`](IoBackend::cancel), and guarantees that any memory borrowed by an
//! uncompleted [`OpId`] stays pinned in place until its terminal [`Cqe`] arrives.

mod checked;
#[cfg(feature = "backend_impls")]
pub mod impls;
pub(crate) mod sys;
#[doc(hidden)]
pub mod testing;

use alloc_crate::boxed::Box;
use core::time::Duration;

use crate::alloc::AllocHandle;
use crate::error::Result;
pub use crate::handle::{FixedSlot, OpTarget, RawCloseFn, RawHandle};
use crate::time::Instant;

pub use checked::Checked;
pub use sys::{
  BufRings, CapFlags, Caps, Completions, Cqe, CqeFlags, FILE_OFFSET_MAX, Link,
  OpId, OpMask, OutMut, PathOrFd, ReadDirResult, SpawnSpec, Submission, SysOp,
};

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
  use crate::backend::sys::{ReadFlags, WriteFlags};
  use crate::backend::testing::{POISON, ScriptedBackend};
  use crate::buf::{InlineScratch, IoBuf, IoBufMut};
  use crate::error::ErrorKind;
  use crate::handle::{OpTarget, RawHandle};
  use alloc_crate::vec;
  use alloc_crate::vec::Vec;

  #[test]
  fn checked_and_scripted_backend_verify_lifecycle_multishot_and_buf_rings() {
    let caps = Caps {
      flags: CapFlags::RECV_MULTI | CapFlags::ACCEPT_MULTI,
      ..Caps::NONE
    };
    let scripted = ScriptedBackend::new().with_caps(caps);
    let mut io = Checked::new(scripted.clone());
    io.init(8, AllocHandle::global()).unwrap();

    let mut out_vec = Vec::new_in(AllocHandle::global());
    let mut read_buf: Vec<u8> = Vec::with_capacity(4);
    let mut r_scr = InlineScratch::<1>::default();
    let write_buf = [1u8, 2, 3];
    let mut w_scr = InlineScratch::<1>::default();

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
            flags: crate::backend::sys::RecvFlags::empty(),
          },
        ),
      ];
      let mut done = Completions::new(&mut out_vec);
      io.submit(&batch, &mut done).unwrap();
    }

    let mut ring_mem = vec![0u8; 32];
    // SAFETY: `ring_mem` provides 2 * 16 writable bytes for group 7.
    unsafe {
      io.buf_rings()
        .unwrap()
        .register_buf_ring(7, ring_mem.as_mut_ptr(), 16, 2)
        .unwrap();
    }

    scripted.complete_ok(OpId(0), 3);
    io.cancel(OpId(1), &mut Completions::new(&mut out_vec));
    scripted.complete_provided_buf(OpId(2), 7, b"hi", true);
    scripted.complete_provided_buf(OpId(2), 7, b"bye", false);

    assert_completions_and_cancel(&mut io, &mut out_vec, &mut read_buf);
  }

  fn assert_completions_and_cancel(
    io: &mut Checked<ScriptedBackend>,
    out_vec: &mut Vec<crate::backend::sys::Cqe, AllocHandle>,
    read_buf: &mut Vec<u8>,
  ) {
    io.wait(Some(Duration::from_millis(5)), &mut Completions::new(out_vec))
      .unwrap();
    assert_eq!(out_vec.len(), 3);
    assert_eq!(out_vec[0].result, Ok(3));
    // SAFETY: `Checked` poison-filled 3 bytes on `OpId(0)` completion.
    unsafe { IoBufMut::set_init(read_buf, 3) };
    assert_eq!(*read_buf, [POISON, POISON, POISON]);
    assert!(out_vec[1].has_more());
    assert_eq!(out_vec[1].buf_id(), Some(0));
    assert!(!out_vec[2].has_more());
    assert_eq!(out_vec[2].buf_id(), Some(1));
    out_vec.clear();
    io.wait(Some(Duration::from_millis(5)), &mut Completions::new(out_vec))
      .unwrap();
    assert_eq!(out_vec.len(), 1);
    assert_eq!(out_vec[0].result.unwrap_err().kind(), ErrorKind::Cancelled);
  }
}
