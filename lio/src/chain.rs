pub use lio_core::chain::{Chain, ChainBuilder, ChainWithHandle, chain};

pub trait ChainGlobalExt {
  fn with_handle<C, R>(
    self,
    creator: C,
    f: impl FnOnce(lio_core::Handle, <Self as ChainWithHandle<C>>::Next) -> R,
  ) -> R
  where
    Self: ChainWithHandle<C>;
}

impl<B> ChainGlobalExt for B {
  #[inline]
  fn with_handle<C, R>(
    self,
    creator: C,
    f: impl FnOnce(lio_core::Handle, <Self as ChainWithHandle<C>>::Next) -> R,
  ) -> R
  where
    Self: ChainWithHandle<C>,
  {
    self.with_handle_alloc(crate::alloc::global(), creator, f)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::LioOsExt;
  use crate::api::{self, FileMode, OpenFlags};
  use crate::backend::Checked;
  use crate::backend::testing::ScriptedBackend;
  use lio_core::{DirHandle, Lio};

  #[test]
  fn chain_global_ext_with_handle_runs_chain() {
    let backend =
      Checked::new(ScriptedBackend::auto_in(Ok(0), crate::alloc::global()));
    let lio = Lio::new_with_backend(backend, 8).unwrap();
    let op = chain().with_handle(
      api::openat(
        &DirHandle::cwd(),
        "f.bin",
        OpenFlags::READ,
        FileMode::empty(),
      ),
      |h, c| c.push(api::close(h)).build(),
    );
    let rx = op.with_lio(&lio).send_local();
    for _ in 0..8 {
      lio.try_run().unwrap();
    }
    let (o, cl) = rx.try_recv().unwrap();
    o.unwrap();
    cl.unwrap();
  }
}
