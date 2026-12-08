#![allow(clippy::items_after_statements)]

use core::alloc::{AllocError, Allocator, GlobalAlloc, Layout};
use core::cell::{Cell, UnsafeCell};
use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use core::ptr::NonNull;
use core::time::Duration;
use lio_core::alloc::{AllocHandle, StaticAlloc};
use lio_core::api::{self, CPath, FileMode, OpenFlags};
use lio_core::backend::testing::ScriptedBackend;
use lio_core::backend::{Checked, OpTarget, RawCloseFn, RawHandle};
use lio_core::buf::{IoBuf, IoBufMut, Slice};
use lio_core::chain::chain;
use lio_core::fs;
use lio_core::io;
use lio_core::model::{Cx, OpModel, Step, Transition};
use lio_core::net::{TcpStream, UnixStream};
use lio_core::sync::{Group, batch, join, select};
use lio_core::time::{Clock, Instant};
use lio_core::{
  DirHandle, Error, ErrorKind, Handle, Io, Lio, Reason, op_states, ready,
};

std::thread_local! {
  static ARMED: Cell<bool> = const { Cell::new(false) };
}

struct TrapGlobalAlloc;

// SAFETY: forwards to `System` while disarmed (or while unwinding a test
// assertion failure) and aborts immediately if any normal execution touches
// `Global` while `ARMED` is true on this thread.
unsafe impl GlobalAlloc for TrapGlobalAlloc {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    if ARMED.with(Cell::get) && !std::thread::panicking() {
      std::process::abort();
    }
    // SAFETY: delegated to `std::alloc::System`.
    unsafe { std::alloc::System.alloc(layout) }
  }

  unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
    if ARMED.with(Cell::get) && !std::thread::panicking() {
      std::process::abort();
    }
    // SAFETY: delegated to `std::alloc::System`.
    unsafe { std::alloc::System.dealloc(ptr, layout) };
  }
}

#[global_allocator]
static TRAP: TrapGlobalAlloc = TrapGlobalAlloc;

#[repr(align(16))]
struct AlignedBytes<const N: usize>([u8; N]);

struct Arena<const N: usize> {
  mem: UnsafeCell<AlignedBytes<N>>,
  off: UnsafeCell<usize>,
}

// SAFETY: `Arena` is accessed only on the single test thread while armed.
unsafe impl<const N: usize> Sync for Arena<N> {}

impl<const N: usize> Arena<N> {
  const fn new() -> Self {
    Self { mem: UnsafeCell::new(AlignedBytes([0; N])), off: UnsafeCell::new(0) }
  }
}

// SAFETY: bump-allocates disjoint aligned slices within `mem`.
unsafe impl<const N: usize> Allocator for Arena<N> {
  fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
    // SAFETY: single-threaded test access.
    unsafe {
      let base = (*self.mem.get()).0.as_mut_ptr();
      let base_addr = base as usize;
      let cur_addr =
        base_addr.checked_add(*self.off.get()).ok_or(AllocError)?;
      let mask = layout.align() - 1;
      let aligned_addr = cur_addr.checked_add(mask).ok_or(AllocError)? & !mask;
      let aligned_off = aligned_addr - base_addr;
      let end = aligned_off.checked_add(layout.size()).ok_or(AllocError)?;
      if end > N {
        return Err(AllocError);
      }
      *self.off.get() = end;
      let slice = core::ptr::slice_from_raw_parts_mut(
        base.add(aligned_off),
        layout.size(),
      );
      Ok(NonNull::new_unchecked(slice))
    }
  }

  unsafe fn deallocate(&self, _ptr: NonNull<u8>, _layout: Layout) {}
}

static STATIC_ARENA: StaticAlloc<Arena<{ 1024 * 1024 }>> =
  StaticAlloc::new(Arena::new());

const unsafe fn noop_close(_raw: RawHandle) {}

fn recv_bounded<T>(lio: &Lio, rx: &lio_core::LocalReceiver<T>) -> T {
  for _ in 0..16 {
    if let Some(val) = rx.try_recv() {
      return val;
    }
    lio.try_run().unwrap();
  }
  panic!("exceeded 16 turns");
}

fn exercise_foundation_and_sync(alloc: AllocHandle) {
  let mut clock = Clock::with_capacity_in(16, alloc.clone()).unwrap();
  clock.schedule(1, Duration::from_millis(5));
  clock.advance_to(5);
  assert_eq!(clock.poll_expired().next(), Some(1));
  assert_eq!(
    (Instant::from_nanos(10) + Duration::from_nanos(5)).as_nanos(),
    15
  );
  assert_eq!(
    Error::with_reason(ErrorKind::InvalidInput, Reason::Closed).reason(),
    Some(Reason::Closed)
  );

  let mut buf = Vec::<u8, AllocHandle>::with_capacity_in(8, alloc.clone());
  assert_eq!(IoBufMut::total_capacity(&buf), 8);
  // SAFETY: write 2 bytes within reserved capacity 8.
  unsafe {
    buf.as_mut_ptr().write(b'O');
    buf.as_mut_ptr().add(1).write(b'K');
    IoBufMut::set_init(&mut buf, 2);
  }
  let sub = Slice::from_offset(buf, 1);
  assert_eq!(IoBuf::total_len(&sub), 1);
  let _buf = sub.into_inner();

  // SAFETY: `noop_close` is safe for synthetic test handles.
  let close = unsafe { RawCloseFn::new(noop_close) };
  // SAFETY: `RawHandle(11)` is synthetic and paired with `close`.
  let h = unsafe { Handle::from_raw_in(RawHandle(11), close, alloc.clone()) };
  assert_eq!(h.target(), OpTarget::Os(RawHandle(11)));
  assert_eq!(DirHandle::try_from_handle(&h).unwrap().raw(), RawHandle(11));
  let _local = h.into_send().unwrap().into_local_in(alloc.clone());

  struct ConstOp(u32);
  impl OpModel for ConstOp {
    type Item = u32;
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, u32> {
      Step::Done(self.0, cx)
    }
  }

  op_states! {
    struct TwoStep(TwoStepState) -> u32 {
      fields { bonus: u32 }
      states(this, cx) {
        First(op: ConstOp) => {
          let a = ready!(cx, *op);
          Transition::Next(TwoStepState::Second(ConstOp(a + this.bonus)))
        }
        Second(op: ConstOp) => {
          let b = ready!(cx, *op);
          Transition::Done(b * 2)
        }
      }
    }
  }

  struct RunSync;
  impl OpModel for RunSync {
    type Item = u32;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, u32> {
      let (a, b) = ready!(
        cx,
        join((
          TwoStep::from_parts(TwoStepState::First(ConstOp(3)), 2),
          ConstOp(7),
        ))
      );
      let mut left = Some(ConstOp(a));
      let mut right: Option<ConstOp> = None;
      let _ = ready!(cx, select((&mut left, &mut right)));
      let mut group = Group::new();
      group.try_push(&mut cx, ConstOp(b)).unwrap();
      let got = lio_core::ready_next!(cx, group).unwrap();
      Step::Done(a + got, cx)
    }
  }

  let backend = Checked::new(ScriptedBackend::auto_in(Ok(0), alloc.clone()));
  let lio = Lio::new_with_allocator(backend, 8, alloc).unwrap();
  let sync_rx = Io::new(RunSync).with_lio(&lio).send_local();
  assert_eq!(recv_bounded(&lio, &sync_rx), 17);
}

fn exercise_api_io_fs_net_chain_batch(alloc: AllocHandle) {
  let scripted = ScriptedBackend::new_in(alloc.clone());
  let lio =
    Lio::new_with_allocator(Checked::new(scripted.clone()), 16, alloc.clone())
      .unwrap();

  let write_rx = fs::write_sync("cfg.txt", b"hi").with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 21);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 2);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  recv_bounded(&lio, &write_rx).unwrap();

  let str_rx = fs::read_to_string("cfg.txt").with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 22);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 2);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  assert_eq!(
    recv_bounded(&lio, &str_rx).unwrap_err().reason(),
    Some(Reason::InvalidUtf8)
  );

  let bytes_rx = fs::read("cfg.bin").with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 25);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 2);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  let bytes = recv_bounded(&lio, &bytes_rx).unwrap();
  assert_eq!(bytes.as_slice(), &[0xA5, 0xA5]);

  let s = fs::AllocString::from_str_in("ok", alloc.clone());
  assert_eq!(s, "ok");

  let link_rx =
    fs::read_link(CPath::from_static(c"sym")).with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 6);
  let target = recv_bounded(&lio, &link_rx).unwrap();
  assert_eq!(target.as_bytes(), &[0xA5; 6]);

  let rd_rx = fs::read_dir("dir").with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 23);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  let mut rd = recv_bounded(&lio, &rd_rx).unwrap();
  assert!(rd.next().is_none());

  let rm_rx = fs::remove_dir_all("dir").with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 24);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  recv_bounded(&lio, &rm_rx).unwrap();

  let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
  let tcp_rx = TcpStream::connect(addr).with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 30);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  let stream = recv_bounded(&lio, &tcp_rx).unwrap();

  let local_rx = stream.local_addr().with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  assert_eq!(
    recv_bounded(&lio, &local_rx).unwrap(),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
  );

  let unix_rx =
    UnixStream::connect("/tmp/s.sock").unwrap().with_lio(&lio).send_local();
  scripted.complete_ok(scripted.in_flight()[0], 31);
  lio.try_run().unwrap();
  scripted.complete_ok(scripted.in_flight()[0], 0);
  let _ustream = recv_bounded(&lio, &unix_rx).unwrap();

  let mut ops = Vec::with_capacity_in(2, alloc.clone());
  ops.push(api::nop());
  ops.push(api::nop());
  let auto_lio = Lio::new_with_allocator(
    Checked::new(ScriptedBackend::auto_in(Ok(0), alloc.clone())),
    8,
    alloc.clone(),
  )
  .unwrap();
  let batch_rx = batch(ops).with_lio(&auto_lio).send_local();
  let batch_out = recv_bounded(&auto_lio, &batch_rx);
  assert_eq!(batch_out.len(), 2);

  let rbuf = Vec::<u8, AllocHandle>::with_capacity_in(4, alloc.clone());
  let ch = chain().with_handle_in(
    alloc,
    api::openat(&DirHandle::cwd(), "a.bin", OpenFlags::READ, FileMode::empty()),
    |f, c| c.push(api::read_at(&f, rbuf, 0)).push(api::close(f)).build(),
  );
  let ch_rx = ch.with_lio(&auto_lio).send_local();
  let (o, (r, _), cl) = recv_bounded(&auto_lio, &ch_rx);
  o.unwrap();
  assert_eq!(r.unwrap(), 0);
  cl.unwrap();
  let cp_rx = io::copy_n(&Handle::stdin(), &Handle::stdout(), 4)
    .with_lio(&auto_lio)
    .send_local();
  assert_eq!(recv_bounded(&auto_lio, &cp_rx).unwrap(), 0);
}

#[test]
fn lio_core_runs_end_to_end_with_zero_global_allocations() {
  let prev_hook = std::panic::take_hook();
  std::panic::set_hook(Box::new(move |info| {
    ARMED.with(|c| c.set(false));
    prev_hook(info);
  }));
  ARMED.with(|c| c.set(true));

  let alloc: AllocHandle = STATIC_ARENA.handle();
  exercise_foundation_and_sync(alloc.clone());
  exercise_api_io_fs_net_chain_batch(alloc);

  ARMED.with(|c| c.set(false));
}
