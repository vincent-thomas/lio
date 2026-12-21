use core::time::Duration;
use lio_core::alloc::StaticAlloc;
use lio_core::api::{self, FileMode, OpenFlags, ReadDirBuf};
use lio_core::backend::Checked;
use lio_core::backend::testing::ScriptedBackend;
use lio_core::buf::{IoBuf, IoBufMut, Slice};
use lio_core::chain::chain;
use lio_core::model::{Cx, OpModel, Step};
use lio_core::sync::{Group, batch, join, select};
use lio_core::{DirHandle, Handle, Io, Lio, LioConfig, ready_next};

static SYS_ALLOC: StaticAlloc<std::alloc::System> =
  StaticAlloc::new(std::alloc::System);

struct RunGroup {
  pushed: bool,
  group: Group<Io<api::ops::Nop>>,
}

impl OpModel for RunGroup {
  type Item = usize;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    if !self.pushed {
      self.group.try_push(&mut cx, api::nop()).unwrap();
      self.pushed = true;
    }
    let res = ready_next!(cx, self.group).unwrap();
    res.unwrap();
    Step::Done(1, cx)
  }
}

#[test]
fn lio_core_runs_without_alloc_feature() {
  let alloc = SYS_ALLOC.handle();
  let backend = ScriptedBackend::auto_in(Ok(2), alloc.clone());
  let lio = Lio::new_with_config(
    Checked::new(backend),
    LioConfig::with_capacity(16),
    alloc.clone(),
  )
  .unwrap();

  let mut arr = [0u8; 4];
  assert_eq!(IoBufMut::total_capacity(&arr), 4);
  // SAFETY: `[u8; 4]` is initialized over its full length.
  unsafe { IoBufMut::set_init(&mut arr, 2) };
  let sliced = Slice::from_offset(arr, 1);
  assert_eq!(IoBuf::total_len(&sliced), 3);

  let (res, _buf) =
    lio.block_on(api::read_at(&Handle::stdin(), [0u8; 8], 0)).unwrap();
  assert_eq!(res.unwrap(), 2);

  let (res, _buf) = lio.block_on(api::write(&Handle::stdout(), b"hi")).unwrap();
  assert_eq!(res.unwrap(), 2);

  let rd = ReadDirBuf::with_capacity_in(64, 4, alloc.clone());
  let rd = lio.block_on(api::readdir(&DirHandle::cwd(), rd)).unwrap().unwrap();
  assert_eq!(rd.raw().len(), 64);
  assert_eq!(rd.entries().len(), 4);

  let (a, b) = lio.block_on(batch((api::nop(), api::nop()))).unwrap();
  a.unwrap();
  b.unwrap();

  let (j1, j2) = lio.block_on(join((api::nop(), api::nop()))).unwrap();
  j1.unwrap();
  j2.unwrap();

  let mut left = Some(api::nop());
  let mut right = Some(api::sleep(Duration::from_secs(10)));
  let sel = lio.block_on(select((&mut left, &mut right))).unwrap();
  assert!(matches!(sel, lio_core::sync::Either::Left(Ok(()))));

  assert_eq!(
    lio
      .block_on(Io::new(RunGroup { pushed: false, group: Group::new() }))
      .unwrap(),
    1
  );

  let (open_res, (read_res, _), close_res) = lio
    .block_on(chain().with_handle_in(
      alloc,
      api::openat(
        &DirHandle::cwd(),
        "long-path-that-exceeds-inline-cpath-capacity-of-30-bytes.txt",
        OpenFlags::READ,
        FileMode::empty(),
      ),
      |f, c| c.push(api::read_at(&f, [0u8; 4], 0)).push(api::close(f)).build(),
    ))
    .unwrap();
  open_res.unwrap();
  assert_eq!(read_res.unwrap(), 2);
  close_res.unwrap();
}
