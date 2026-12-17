use super::*;
use crate::backend::Checked;
use crate::backend::sys::{
  CapFlags, Caps, OpId, OpMask, ReadFlags, SockDomain, SockProto, SockType,
  SysOp,
};
use crate::backend::testing::ScriptedBackend;
use crate::buf::{BufResult, InlineScratch, IoBufMut};
use crate::chain::{ChainOp, chain};
use crate::driver::Lio;
use crate::error::{Error, ErrorKind, Result};
use crate::handle::Handle;
use crate::model::{BuildCtx, FinishCtx, HandleMode};
use alloc_crate::vec;
use alloc_crate::vec::Vec;
use core::time::Duration;

type VecReadLeaf =
  Leaf<(Handle, Vec<u8>, InlineScratch<1>), BufResult<usize, Vec<u8>>>;

struct MockRead(VecReadLeaf);

impl MockRead {
  fn new(fd: &Handle, cap: usize) -> Self {
    Self(Leaf::new(
      (fd.clone(), Vec::with_capacity(cap), InlineScratch::new()),
      |(h, b, scr), bctx: &BuildCtx<'_>| {
        let target = bctx.check_target(h)?;
        let bufs = b.fill_slices_mut(scr);
        Ok(SysOp::Read {
          fd: target,
          bufs,
          offset: None,
          flags: ReadFlags::empty(),
        })
      },
      |cqe, (_, mut b, _), _, _: &FinishCtx<'_>| {
        // SAFETY: the mock backend initialized `n` bytes in `b`.
        let res = cqe.result().inspect(|&n| unsafe { b.set_init(n) });
        (res, b)
      },
      HandleMode::None,
    ))
  }
}

impl OpModel for MockRead {
  type Item = BufResult<usize, Vec<u8>>;
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.0.poll(cx)
  }
}

impl IntoLeaf for MockRead {
  type State = (Handle, Vec<u8>, InlineScratch<1>);
  type Out = BufResult<usize, Vec<u8>>;
  fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
    self.0
  }
}

impl ChainOp for MockRead {
  const MASK: OpMask = OpMask::READ;
}

struct MockSocket(Leaf<(), Result<Handle>>);

impl MockSocket {
  fn new() -> Self {
    Self(Leaf::new(
      (),
      |(), _| {
        Ok(SysOp::Socket {
          domain: SockDomain::IPV4,
          ty: SockType::STREAM,
          proto: SockProto::TCP,
        })
      },
      |cqe, (), fixed, fctx| {
        let raw = cqe.result()?;
        Ok(match fixed {
          Some(h) => h,
          None => fctx.adopt_raw_handle(raw),
        })
      },
      HandleMode::CreateAutoFixed,
    ))
  }
}

impl IntoLeaf for MockSocket {
  type State = ();
  type Out = Result<Handle>;
  fn into_leaf(self) -> Leaf<(), Result<Handle>> {
    self.0
  }
}

impl ChainOp for MockSocket {
  const MASK: OpMask = OpMask::SOCKET;
}

#[test]
fn join_and_non_destructive_select() {
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
  let fd = Handle::stdin();

  let rx = join((MockRead::new(&fd, 4), MockRead::new(&fd, 4)))
    .with_lio(&lio)
    .send_local();
  assert_eq!(backend.in_flight(), [OpId(0), OpId(1)]);
  backend.complete_err(OpId(0), Error::new(ErrorKind::BrokenPipe));
  lio.try_run().unwrap();
  assert!(rx.try_recv().is_none());
  backend.complete_ok(OpId(1), 3);
  let ((r0, b0), (r1, b1)) = rx.recv().unwrap();
  assert_eq!(r0.unwrap_err().kind(), ErrorKind::BrokenPipe);
  assert_eq!(b0.capacity(), 4);
  assert_eq!(r1.unwrap(), 3);
  assert_eq!(b1.len(), 3);

  struct Duplex(Option<MockRead>, Option<MockRead>);
  impl OpModel for Duplex {
    type Item = (usize, bool);
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      match crate::ready!(cx, select((&mut self.0, &mut self.1))) {
        Either::Left((r, _)) => Step::Done((r.unwrap(), self.1.is_some()), cx),
        Either::Right((r, _)) => Step::Done((r.unwrap(), self.0.is_some()), cx),
      }
    }
  }
  let d_rx = Io::on(
    Duplex(Some(MockRead::new(&fd, 4)), Some(MockRead::new(&fd, 4))),
    lio.clone(),
  )
  .send_local();
  let ids = backend.in_flight();
  assert_eq!(ids.len(), 2);
  backend.complete_ok(ids[1], 2);
  let (n, sibling_preserved) = d_rx.recv().unwrap();
  assert_eq!(n, 2);
  assert!(sibling_preserved);
  lio.run_timeout(Duration::from_millis(1)).unwrap();
}

#[test]
fn group_intrusive_wakeups_and_structured_drop_cancel() {
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 16).unwrap();

  struct Supervisor {
    group: Group<MockRead>,
    seeded: bool,
    collected: Vec<usize>,
  }
  impl OpModel for Supervisor {
    type Item = Vec<usize>;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Vec<usize>> {
      if !self.seeded {
        self.seeded = true;
        let fd = Handle::stdin();
        self.group.push(&mut cx, MockRead::new(&fd, 4));
        self.group.push(&mut cx, MockRead::new(&fd, 4));
        let k3 = self.group.push(&mut cx, MockRead::new(&fd, 4));
        let _ = self.group.poll_next(cx.reborrow());
        assert!(self.group.cancel(k3));
      }
      while let Some((res, _)) = crate::ready_next!(cx, self.group) {
        self.collected.push(res.unwrap());
        if self.collected.len() == 1 {
          return Step::Done(core::mem::take(&mut self.collected), cx);
        }
      }
      Step::Done(core::mem::take(&mut self.collected), cx)
    }
  }

  let rx = Io::on(
    Supervisor { group: Group::new(), seeded: false, collected: vec![] },
    lio.clone(),
  )
  .send_local();
  lio.try_run().unwrap();
  let active = backend.in_flight();
  assert_eq!(active.len(), 2);
  backend.complete_ok(active[1], 3);
  let out = rx.recv().unwrap();
  assert_eq!(out, [3]);
  assert_eq!(backend.cancelled().len(), 1);
  lio.run_timeout(Duration::from_millis(1)).unwrap();
}

#[test]
fn batch_wakes_once_and_chain_native_and_fallback_match() {
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
  let fd = Handle::stdin();

  let b_rx = batch((MockRead::new(&fd, 4), MockRead::new(&fd, 4)))
    .with_lio(&lio)
    .send_local();
  assert_eq!(backend.in_flight(), [OpId(0), OpId(1)]);
  backend.complete_ok(OpId(0), 1);
  lio.try_run().unwrap();
  assert!(b_rx.try_recv().is_none());
  backend.complete_ok(OpId(1), 2);
  let ((r0, _), (r1, _)) = b_rx.recv().unwrap();
  assert_eq!((r0.unwrap(), r1.unwrap()), (1, 2));

  let caps = Caps {
    flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
    max_chain_len: 4,
    chain_ops: OpMask::SOCKET | OpMask::READ | OpMask::LINK_TIMEOUT,
    fixed_files: 2,
    ..Caps::NONE
  };
  let b_native = ScriptedBackend::auto(Ok(2)).with_caps(caps);
  let lio_n = Lio::new_with_backend(Checked::new(b_native), 8).unwrap();
  let c_op =
    chain().with_handle_in(lio_n.alloc(), MockSocket::new(), |sock, c| {
      c.push(MockRead::new(&sock, 4))
        .step_timeout(Duration::from_millis(20))
        .build()
    });
  let (s_res, (r_res, r_buf)) = lio_n.block_on(c_op).unwrap();
  let sock_h = s_res.unwrap();
  assert!(sock_h.is_fixed());
  assert_eq!(r_res.unwrap(), 2);
  assert_eq!(r_buf.len(), 2);
  drop(sock_h);
  lio_n.try_run().unwrap();

  let b_seq = ScriptedBackend::auto(Ok(3));
  let lio_s = Lio::new_with_backend(Checked::new(b_seq), 8).unwrap();
  let c_seq =
    chain().with_handle_in(lio_s.alloc(), MockSocket::new(), |sock, c| {
      c.push(MockRead::new(&sock, 4)).build()
    });
  let (s_res2, (r_res2, _)) = lio_s.block_on(c_seq).unwrap();
  assert!(!s_res2.unwrap().is_fixed());
  assert_eq!(r_res2.unwrap(), 3);
}

struct MockAccept(Leaf<(), Result<(Handle, u32)>>);

impl MockAccept {
  fn new() -> Self {
    Self(Leaf::new(
      (),
      |(), _| {
        Ok(SysOp::Accept {
          fd: crate::handle::OpTarget::Os(crate::handle::RawHandle(3)),
          peer: None,
        })
      },
      |cqe, (), fixed, fctx| {
        let raw = cqe.result()?;
        let h = fixed.unwrap_or_else(|| fctx.adopt_raw_handle(raw));
        Ok((h, 99))
      },
      HandleMode::CreateAutoFixed,
    ))
  }
}

impl IntoLeaf for MockAccept {
  type State = ();
  type Out = Result<(Handle, u32)>;
  fn into_leaf(self) -> Leaf<(), Self::Out> {
    self.0
  }
}

impl ChainOp for MockAccept {
  const MASK: OpMask = OpMask::ACCEPT;
}

struct MockRecvFrom(Leaf<(), (Result<usize>, [u8; 2], u16)>);

impl MockRecvFrom {
  fn new() -> Self {
    Self(Leaf::new(
      (),
      |(), _| Ok(SysOp::Nop),
      |cqe, (), _, _| (cqe.result(), [1, 2], 7),
      HandleMode::None,
    ))
  }
}

impl IntoLeaf for MockRecvFrom {
  type State = ();
  type Out = (Result<usize>, [u8; 2], u16);
  fn into_leaf(self) -> Leaf<(), Self::Out> {
    self.0
  }
}

impl ChainOp for MockRecvFrom {
  const MASK: OpMask = OpMask::NOP;
}

#[test]
fn batch_vec_and_chain_sequential_abort_and_hard_links() {
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
  let fd = Handle::stdin();

  let empty_out = lio.block_on(batch(Vec::<MockRead>::new())).unwrap();
  assert!(empty_out.is_empty());

  let bv_rx = join((
    batch(vec![MockRead::new(&fd, 4), MockRead::new(&fd, 4)]),
    MockRead::new(&fd, 4),
  ))
  .with_lio(&lio)
  .send_local();
  assert_eq!(backend.in_flight(), [OpId(0), OpId(1), OpId(2)]);
  backend.complete_ok(OpId(0), 2);
  backend.complete_ok(OpId(2), 1);
  lio.try_run().unwrap();
  assert!(bv_rx.try_recv().is_none());
  backend.complete_ok(OpId(1), 3);
  let (bv_out, (side_res, _)) = bv_rx.recv().unwrap();
  assert_eq!(side_res.unwrap(), 1);
  assert_eq!(bv_out[0].0.unwrap(), 2);
  assert_eq!(bv_out[1].0.unwrap(), 3);

  let seq_chain = chain()
    .with_handle_in(lio.alloc(), Io::new(MockAccept::new()), |accepted, c| {
      c.push(Io::new(MockRead::new(&accepted, 4)))
        .push(MockRecvFrom::new())
        .hard()
        .push(MockSocket::new())
        .build()
    })
    .with_lio(&lio)
    .send_local();
  backend.complete_ok(backend.in_flight()[0], 10);
  lio.try_run().unwrap();
  backend
    .complete_err(backend.in_flight()[0], Error::new(ErrorKind::BrokenPipe));
  lio.try_run().unwrap();
  backend.complete_ok(backend.in_flight()[0], 11);
  let (acc_r, (rd_r, _), (rf_r, _, tag), sock_r) = seq_chain.recv().unwrap();
  assert_eq!(acc_r.unwrap().1, 99);
  assert_eq!(rd_r.unwrap_err().kind(), ErrorKind::BrokenPipe);
  assert_eq!(rf_r.unwrap_err().kind(), ErrorKind::Cancelled);
  assert_eq!(tag, 7);
  assert!(sock_r.is_ok());
}

#[test]
fn chain_sequential_outcomes_abort_soft_and_continue_hard() {
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
  let fd = Handle::stdin();

  let ok_seq = chain()
    .push(MockRecvFrom::new())
    .push(MockRead::new(&fd, 2))
    .push(MockSocket::new())
    .build()
    .with_lio(&lio)
    .send_local();
  for _ in 0..3 {
    backend.complete_ok(backend.in_flight()[0], 1);
    lio.try_run().unwrap();
  }
  let ((r_a, _, _), (r_b, _), r_c) = ok_seq.recv().unwrap();
  assert!(r_a.is_ok());
  assert!(r_b.is_ok());
  assert!(r_c.is_ok());

  let fail_res_and_3tuple = chain()
    .push(MockSocket::new())
    .push(MockRead::new(&fd, 2))
    .hard()
    .push(MockRecvFrom::new())
    .push(MockSocket::new())
    .build()
    .with_lio(&lio)
    .send_local();
  backend.complete_err(backend.in_flight()[0], Error::new(ErrorKind::NotFound));
  lio.try_run().unwrap();
  backend
    .complete_err(backend.in_flight()[0], Error::new(ErrorKind::BrokenPipe));
  let (s_err, (rd_aborted, _), (rf_err, _, _), s2_aborted) =
    fail_res_and_3tuple.recv().unwrap();
  assert_eq!(s_err.unwrap_err().kind(), ErrorKind::NotFound);
  assert_eq!(rd_aborted.unwrap_err().kind(), ErrorKind::Cancelled);
  assert_eq!(rf_err.unwrap_err().kind(), ErrorKind::BrokenPipe);
  assert_eq!(s2_aborted.unwrap_err().kind(), ErrorKind::Cancelled);
}

#[test]
fn chain_native_capability_gates_and_timeout_resolution() {
  let check_links =
    |caps: Caps, op_cap: usize| -> Vec<crate::backend::sys::Link> {
      let b = ScriptedBackend::new().with_caps(caps);
      let lio = Lio::new_with_backend(Checked::new(b.clone()), op_cap).unwrap();
      let a = lio.alloc();
      let _t = chain()
        .with_handle_in(a.clone(), MockSocket::new(), |s1, c| {
          c.hard().with_handle_in(a, MockSocket::new(), |s2, c2| {
            c2.hard()
              .push(MockRead::new(&s1, 2))
              .step_timeout(Duration::from_millis(10))
              .push(MockRead::new(&s2, 2))
              .build()
          })
        })
        .with_lio(&lio)
        .when_done(|_| {});
      b.in_flight().into_iter().map(|id| b.op_meta(id).unwrap().link).collect()
    };

  let full_caps = Caps {
    flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
    max_chain_len: 5,
    chain_ops: OpMask::SOCKET | OpMask::READ | OpMask::LINK_TIMEOUT,
    hard_only_chain_ops: OpMask::SOCKET,
    fixed_files: 2,
    ..Caps::NONE
  };
  assert_eq!(
    check_links(full_caps, 8),
    [
      crate::backend::sys::Link::Hard,
      crate::backend::sys::Link::Hard,
      crate::backend::sys::Link::Soft,
      crate::backend::sys::Link::Soft,
      crate::backend::sys::Link::None,
    ]
  );
  assert_eq!(
    check_links(Caps { flags: CapFlags::FIXED_FILES, ..full_caps }, 8).len(),
    1
  );
  assert_eq!(
    check_links(
      Caps { chain_ops: OpMask::SOCKET | OpMask::READ, ..full_caps },
      8
    )
    .len(),
    1
  );
  assert_eq!(
    check_links(
      Caps { hard_only_chain_ops: OpMask::SOCKET | OpMask::READ, ..full_caps },
      8
    )
    .len(),
    1
  );
  assert_eq!(check_links(Caps { max_chain_len: 4, ..full_caps }, 8).len(), 1);
  assert_eq!(check_links(full_caps, 4).len(), 1);
  assert_eq!(check_links(Caps { fixed_files: 1, ..full_caps }, 8).len(), 1);
  assert_eq!(
    check_links(Caps { flags: CapFlags::LINKED_SQES, ..full_caps }, 8).len(),
    1
  );
}

#[test]
fn chain_native_link_timeout_maps_cancelled_op_to_timed_out() {
  let fd = Handle::stdin();
  let full_caps = Caps {
    flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
    max_chain_len: 5,
    chain_ops: OpMask::SOCKET | OpMask::READ | OpMask::LINK_TIMEOUT,
    hard_only_chain_ops: OpMask::SOCKET,
    fixed_files: 2,
    ..Caps::NONE
  };
  let b_ht = ScriptedBackend::new().with_caps(full_caps);
  let lio_ht = Lio::new_with_backend(Checked::new(b_ht.clone()), 8).unwrap();
  let _t_ht = chain()
    .push(MockSocket::new())
    .hard()
    .step_timeout(Duration::from_millis(10))
    .push(MockRead::new(&fd, 2))
    .build()
    .with_lio(&lio_ht)
    .when_done(|_| {});
  assert_eq!(b_ht.in_flight().len(), 2);

  let b_last = ScriptedBackend::new().with_caps(full_caps);
  let lio_last =
    Lio::new_with_backend(Checked::new(b_last.clone()), 8).unwrap();
  let _t_last = chain()
    .push(MockRead::new(&fd, 2))
    .push(MockSocket::new())
    .build()
    .with_lio(&lio_last)
    .when_done(|_| {});
  assert_eq!(b_last.in_flight().len(), 2);

  let b = ScriptedBackend::new().with_caps(full_caps);
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
  let rx = chain()
    .push(MockRead::new(&fd, 4))
    .hard()
    .push(MockRead::new(&fd, 4))
    .step_timeout(Duration::from_millis(10))
    .build()
    .with_lio(&lio)
    .send_local();
  assert_eq!(b.in_flight(), [OpId(0), OpId(1), OpId(2)]);
  b.complete_ok(OpId(0), 2);
  lio.try_run().unwrap();
  b.complete_err(OpId(1), Error::cancelled());
  b.complete_err(OpId(2), Error::timed_out());
  let ((r0, _), (r1, _)) = rx.recv().unwrap();
  assert_eq!(r0.unwrap(), 2);
  assert_eq!(r1.unwrap_err().kind(), ErrorKind::TimedOut);
}

#[test]
fn group_len_capacity_cancel_middle_and_two_groups_in_one_task() {
  let cfg = crate::driver::LioConfig {
    op_capacity: 8,
    task_capacity: 2,
    growable_tasks: false,
  };
  let b_cap = ScriptedBackend::new();
  let lio_cap =
    Lio::new_with_config(Checked::new(b_cap), cfg, alloc_crate::alloc::Global)
      .unwrap();

  struct CapProbe;
  impl OpModel for CapProbe {
    type Item = (bool, usize, alloc_crate::string::String);
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      let mut g = Group::default();
      assert!(g.is_empty());
      assert_eq!(g.len(), 0);
      let fd = Handle::stdin();
      let _ = g.try_push(&mut cx, MockRead::new(&fd, 2)).unwrap();
      assert!(!g.is_empty());
      assert_eq!(g.len(), 1);
      let full = g.try_push(&mut cx, MockRead::new(&fd, 2)).is_err();
      let dbg = alloc_crate::format!("{g:?}");
      Step::Done((full, g.len(), dbg), cx)
    }
  }
  let (was_full, len1, dbg) = lio_cap.block_on(CapProbe).unwrap();
  assert!(was_full);
  assert_eq!(len1, 1);
  assert!(dbg.contains("Group"));
}

#[test]
fn group_cancel_middle_and_two_groups_in_one_task() {
  let b = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 16).unwrap();
  struct DualGroups {
    ga: Group<MockRead>,
    gb: Group<MockRead>,
    init: bool,
    sum: usize,
  }
  impl OpModel for DualGroups {
    type Item = usize;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, usize> {
      if !self.init {
        self.init = true;
        let fd = Handle::stdin();
        let c0 = self.ga.push(&mut cx, MockRead::new(&fd, 4));
        let c1 = self.ga.push(&mut cx, MockRead::new(&fd, 4));
        let c2 = self.ga.push(&mut cx, MockRead::new(&fd, 4));
        let _ = (c0, c2);
        assert!(self.ga.cancel(c1));
        assert_eq!(self.ga.len(), 2);
        self.gb.push(&mut cx, MockRead::new(&fd, 4));
        self.gb.push(&mut cx, MockRead::new(&fd, 4));
        let _ = self.ga.poll_next(cx.reborrow());
        let _ = self.gb.poll_next(cx.reborrow());
      }
      while !self.ga.is_empty() || !self.gb.is_empty() {
        match crate::ready!(cx, select((&mut self.ga, &mut self.gb))) {
          Either::Left((r, _)) | Either::Right((r, _)) => {
            self.sum += r.unwrap();
          }
        }
      }
      assert_eq!(self.ga.len(), 0);
      assert_eq!(self.gb.len(), 0);
      Step::Done(self.sum, cx)
    }
  }
  let rx = Io::on(
    DualGroups { ga: Group::new(), gb: Group::new(), init: false, sum: 0 },
    lio,
  )
  .send_local();
  let ids = b.in_flight();
  assert_eq!(ids.len(), 4);
  b.complete_ok(ids[2], 1);
  b.complete_ok(ids[3], 2);
  b.complete_ok(ids[0], 3);
  b.complete_ok(ids[1], 4);
  assert_eq!(rx.recv().unwrap(), 10);
}

#[test]
fn group_tail_cancel_updates_tail_before_reuse() {
  let b = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 16).unwrap();

  struct TailDropCheck(Group<MockRead>, Group<MockRead>, bool);
  impl OpModel for TailDropCheck {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if !self.2 {
        self.2 = true;
        let fd = Handle::stdin();
        let _c0 = self.0.push(&mut cx, MockRead::new(&fd, 4));
        let tail = self.0.push(&mut cx, MockRead::new(&fd, 4));
        assert!(self.0.cancel(tail));
        let _steal_slot = self.1.push(&mut cx, MockRead::new(&fd, 4));
        let _c_after = self.0.push(&mut cx, MockRead::new(&fd, 4));
        let _ = self.0.poll_next(cx.reborrow());
      }
      Step::Pending(cx.park())
    }
  }
  let t_drop =
    Io::on(TailDropCheck(Group::new(), Group::new(), false), lio.clone())
      .when_done(|()| {});
  assert_eq!(b.in_flight().len(), 2);
  assert!(t_drop.cancel());
  assert_eq!(b.cancelled().len(), 2);
  b.complete_all(Err(Error::cancelled()));
  lio.try_run().unwrap();
}

#[test]
fn group_parent_dirty_cancel_preserves_remaining_dirty_list() {
  let b = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 16).unwrap();

  struct ParentDirtyCancel {
    ga: Group<MockRead>,
    gb: Group<MockRead>,
    seeded: bool,
    target: Option<ChildId>,
    sum: usize,
  }
  impl OpModel for ParentDirtyCancel {
    type Item = usize;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, usize> {
      let fd = Handle::stdin();
      if !self.seeded {
        self.seeded = true;
        let t = self.ga.push(&mut cx, MockRead::new(&fd, 4));
        let _keep = self.ga.push(&mut cx, MockRead::new(&fd, 4));
        self.target = Some(t);
        let _ = self.ga.poll_next(cx.reborrow());
        return Step::Pending(cx.park());
      }
      if let Some(t) = self.target.take() {
        assert!(self.ga.cancel(t));
        self.gb.push(&mut cx, MockRead::new(&fd, 4));
        let _ = self.gb.poll_next(cx.reborrow());
      }
      while !self.ga.is_empty() || !self.gb.is_empty() {
        match crate::ready!(cx, select((&mut self.ga, &mut self.gb))) {
          Either::Left((r, _)) | Either::Right((r, _)) => {
            self.sum += r.unwrap();
          }
        }
      }
      Step::Done(self.sum, cx)
    }
  }
  let rx = Io::on(
    ParentDirtyCancel {
      ga: Group::new(),
      gb: Group::new(),
      seeded: false,
      target: None,
      sum: 0,
    },
    lio.clone(),
  )
  .send_local();
  let ids = b.in_flight();
  assert_eq!(ids.len(), 2);
  b.complete_ok(ids[0], 2);
  b.complete_ok(ids[1], 3);
  lio.try_run().unwrap();
  let rem = b.in_flight();
  assert_eq!(rem.len(), 1);
  b.complete_ok(rem[0], 4);
  assert_eq!(rx.recv().unwrap(), 7);
}

#[test]
fn chain_native_first_step_early_err_honors_soft_links_and_frees_fixed_slot() {
  use crate::api;
  use crate::api::{FileMode, OpenFlags};
  use crate::handle::DirHandle;

  let full_caps = Caps {
    flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
    max_chain_len: 4,
    chain_ops: OpMask::OPEN_AT | OpMask::READ | OpMask::LINK_TIMEOUT,
    fixed_files: 1,
    ..Caps::NONE
  };
  let b = ScriptedBackend::new().with_caps(full_caps);
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
  let a = lio.alloc();
  let cwd = DirHandle::cwd();
  let mode = FileMode::from_octal(0o644).unwrap();

  let rx0 = chain()
    .with_handle_in(
      a.clone(),
      api::openat(&cwd, "bad\0path", OpenFlags::READ, mode),
      |h, c| c.push(api::read(&h, [0u8; 4])).build(),
    )
    .with_lio(&lio)
    .send_local();
  assert!(b.in_flight().is_empty());
  let (r_open0, (r_read0, _)) = rx0.try_recv().unwrap();
  assert_eq!(r_open0.unwrap_err().kind(), ErrorKind::InvalidInput);
  assert_eq!(r_read0.unwrap_err().kind(), ErrorKind::Cancelled);

  let _t = chain()
    .with_handle_in(
      a,
      api::openat(&cwd, "still_native", OpenFlags::READ, mode),
      |h, c| c.push(api::read(&h, [0u8; 4])).build(),
    )
    .with_lio(&lio)
    .when_done(|_| {});
  assert_eq!(b.in_flight().len(), 2);
}

#[test]
fn chain_native_later_step_early_err_rolls_back_to_sequential() {
  use crate::api;
  use crate::api::{FileMode, OpenFlags};
  use crate::handle::DirHandle;

  let full_caps = Caps {
    flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
    max_chain_len: 4,
    chain_ops: OpMask::OPEN_AT | OpMask::READ | OpMask::LINK_TIMEOUT,
    fixed_files: 1,
    ..Caps::NONE
  };
  let b = ScriptedBackend::new().with_caps(full_caps);
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
  let a = lio.alloc();
  let cwd = DirHandle::cwd();
  let mode = FileMode::from_octal(0o644).unwrap();

  let rx1 = chain()
    .with_handle_in(
      a.clone(),
      api::openat(&cwd, "ok", OpenFlags::READ, mode),
      |_h, c| {
        c.step_timeout(Duration::from_millis(10))
          .push(api::openat(&cwd, "bad\0step", OpenFlags::READ, mode))
          .build()
      },
    )
    .with_lio(&lio)
    .send_local();
  let ids = b.in_flight();
  assert_eq!(ids.len(), 2);
  assert_eq!(b.op_meta(ids[0]).unwrap().link, crate::backend::sys::Link::Soft);
  assert_eq!(b.op_meta(ids[1]).unwrap().link, crate::backend::sys::Link::None);
  b.complete_err(ids[0], Error::new(ErrorKind::NotFound));
  b.complete_err(ids[1], Error::cancelled());
  lio.try_run().unwrap();
  let (r_open1, r_open2) = rx1.try_recv().unwrap();
  assert_eq!(r_open1.unwrap_err().kind(), ErrorKind::NotFound);
  assert_eq!(r_open2.unwrap_err().kind(), ErrorKind::Cancelled);

  let rx1b = chain()
    .with_handle_in(
      a,
      api::openat(&cwd, "ok2", OpenFlags::READ, mode),
      |_h, c| {
        c.push(api::openat(&cwd, "bad\0step2", OpenFlags::READ, mode)).build()
      },
    )
    .with_lio(&lio)
    .send_local();
  let ids1b = b.in_flight();
  assert_eq!(ids1b.len(), 1);
  assert_eq!(
    b.op_meta(ids1b[0]).unwrap().link,
    crate::backend::sys::Link::None
  );
  b.complete_ok(ids1b[0], 7);
  lio.try_run().unwrap();
  let (r_ok2, r_bad2) = rx1b.try_recv().unwrap();
  assert!(r_ok2.is_ok());
  assert_eq!(r_bad2.unwrap_err().kind(), ErrorKind::InvalidInput);
}

#[test]
fn chain_resolved_open_at_runs_in_chain() {
  use crate::api;
  use crate::api::{CPath, FileMode, OpenFlags};
  use crate::handle::DirHandle;

  let b = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
  let open = api::ops::OpenAt::new(
    Ok(DirHandle::cwd()),
    Ok(CPath::from_static(c"dir")),
    Ok(OpenFlags::READ | OpenFlags::DIRECTORY),
    FileMode::empty(),
  );
  let rx =
    chain().push(open).push(api::nop()).build().with_lio(&lio).send_local();
  let ids = b.in_flight();
  assert_eq!(ids.len(), 1);
  b.complete_ok(ids[0], 9);
  lio.try_run().unwrap();
  let ids2 = b.in_flight();
  assert_eq!(ids2.len(), 1);
  b.complete_ok(ids2[0], 0);
  lio.try_run().unwrap();
  let (r_open, r_nop) = rx.try_recv().unwrap();
  assert!(r_open.is_ok());
  assert!(r_nop.is_ok());
}

#[test]
fn chain_native_drains_deferred_fixed_closes_before_prechecking_capacity() {
  use crate::api;
  use crate::api::{FileMode, OpenFlags};
  use crate::handle::{DirHandle, Handle};
  use crate::model::{Cx, Io, OpModel, Step};

  struct DropThenChain<C> {
    open: Option<Io<api::ops::OpenAt<&'static str>>>,
    chain: C,
    started_chain: bool,
  }

  impl<C: OpModel<Item = (crate::Result<()>, crate::Result<()>)>> OpModel
    for DropThenChain<C>
  {
    type Item = (crate::Result<()>, crate::Result<()>);

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      if !self.started_chain {
        let open = self.open.as_mut().unwrap();
        let h: Handle = match open.poll(cx.reborrow()) {
          Step::Pending(_) => return Step::Pending(cx.park()),
          Step::Done(res, _) => res.unwrap(),
        };
        self.open = None;
        drop(h);
        self.started_chain = true;
      }
      self.chain.poll(cx)
    }
  }

  let caps = Caps {
    flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
    max_chain_len: 4,
    chain_ops: OpMask::NOP,
    fixed_files: 1,
    ..Caps::NONE
  };
  let b = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 2).unwrap();
  let mode = FileMode::from_octal(0o644).unwrap();
  let model = DropThenChain {
    open: Some(api::openat(&DirHandle::cwd(), "f", OpenFlags::READ, mode)),
    chain: chain().push(api::nop()).push(api::nop()).build().into_model(),
    started_chain: false,
  };
  let rx = Io::new(model).with_lio(&lio).send_local();

  let open_ids = b.in_flight();
  assert_eq!(open_ids.len(), 1);
  b.complete_ok(open_ids[0], 0);
  lio.try_run().unwrap();

  let close_ids = b.in_flight();
  assert_eq!(close_ids.len(), 1);
  b.complete_ok(close_ids[0], 0);
  lio.try_run().unwrap();

  let chain_ids = b.in_flight();
  assert_eq!(chain_ids.len(), 2);
  b.complete_ok(chain_ids[0], 0);
  b.complete_ok(chain_ids[1], 0);
  lio.try_run().unwrap();

  let (r1, r2) = rx.try_recv().unwrap();
  assert!(r1.is_ok());
  assert!(r2.is_ok());
}

fn run_chain_case(
  native: bool,
  hard0: bool,
  hard1: bool,
  ok: [bool; 3],
) -> [u8; 3] {
  let caps = if native {
    Caps {
      flags: CapFlags::LINKED_SQES,
      max_chain_len: 4,
      chain_ops: OpMask::NOP,
      ..Caps::NONE
    }
  } else {
    Caps::NONE
  };
  let b = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 16).unwrap();
  let c0 = chain().push(crate::api::nop());
  let c0 = if hard0 { c0.hard() } else { c0 };
  let c1 = c0.push(crate::api::nop());
  let c1 = if hard1 { c1.hard() } else { c1 };
  let c2 = c1.push(crate::api::nop());
  let rx = c2.build().with_lio(&lio).send_local();

  if native {
    let ids = b.in_flight();
    assert_eq!(ids.len(), 3);
    let mut aborted = false;
    let edges_hard = [hard0, hard1, false];
    for i in 0..3 {
      if aborted {
        b.complete_err(ids[i], Error::new(ErrorKind::Cancelled));
        if edges_hard[i] {
          aborted = false;
        }
      } else if ok[i] {
        b.complete_ok(ids[i], 0);
      } else {
        b.complete_err(ids[i], Error::new(ErrorKind::InvalidInput));
        if !edges_hard[i] {
          aborted = true;
        }
      }
    }
    lio.try_run().unwrap();
  } else {
    let mut aborted = false;
    let edges_hard = [hard0, hard1, false];
    for i in 0..3 {
      if aborted {
        if edges_hard[i] {
          aborted = false;
        }
        continue;
      }
      let ids = b.in_flight();
      assert_eq!(ids.len(), 1);
      if ok[i] {
        b.complete_ok(ids[0], 0);
      } else {
        b.complete_err(ids[0], Error::new(ErrorKind::InvalidInput));
        if !edges_hard[i] {
          aborted = true;
        }
      }
      lio.try_run().unwrap();
    }
  }

  let (r0, r1, r2) = rx.try_recv().unwrap();
  let tag = |r: Result<()>| match r {
    Ok(()) => 0,
    Err(e) if e.kind() == ErrorKind::Cancelled => 1,
    Err(_) => 2,
  };
  [tag(r0), tag(r1), tag(r2)]
}

#[test]
fn mid_flight_drop_of_batch_join_group_and_timed_drains_cleanly() {
  let b = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 32).unwrap();

  let rx_batch =
    batch((crate::api::nop(), crate::api::nop())).with_lio(&lio).send_local();
  let rx_join =
    join((crate::api::nop(), crate::api::nop())).with_lio(&lio).send_local();
  let rx_timed = crate::api::nop()
    .timeout(Duration::from_millis(50))
    .with_lio(&lio)
    .send_local();

  struct GroupTask {
    group: Group<crate::api::ops::Nop>,
    spawned: bool,
  }
  impl OpModel for GroupTask {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if !self.spawned {
        self.spawned = true;
        let _ = self.group.push(&mut cx, crate::api::nop().into_model());
        let _ = self.group.push(&mut cx, crate::api::nop().into_model());
      }
      match self.group.poll_next(cx) {
        Next::Pending(p) => Step::Pending(p),
        Next::Item(_, next_cx) | Next::End(next_cx) => Step::Done((), next_cx),
      }
    }
  }
  let rx_group = Io::new(GroupTask { group: Group::new(), spawned: false })
    .with_lio(&lio)
    .send_local();

  assert!(!b.in_flight().is_empty());
  drop(rx_batch);
  drop(rx_join);
  drop(rx_timed);
  drop(rx_group);

  for _ in 0..8 {
    let ids = b.in_flight();
    if ids.is_empty() {
      break;
    }
    for id in ids {
      b.complete_err(id, Error::new(ErrorKind::Cancelled));
    }
    lio.try_run().unwrap();
  }
  assert!(b.in_flight().is_empty());
}

mod prop_tests {
  use super::*;
  use proptest::prelude::*;

  proptest! {
    #[test]
    fn chain_native_and_sequential_parity(
      hard0 in any::<bool>(),
      hard1 in any::<bool>(),
      ok0 in any::<bool>(),
      ok1 in any::<bool>(),
      ok2 in any::<bool>(),
    ) {
      let ok = [ok0, ok1, ok2];
      let native = run_chain_case(true, hard0, hard1, ok);
      let seq = run_chain_case(false, hard0, hard1, ok);
      prop_assert_eq!(native, seq);
    }

    #[test]
    fn group_spawn_complete_cancel_roundtrip(
      ops in prop::collection::vec(0u8..3, 1..20),
    ) {
      let b = ScriptedBackend::new();
      let lio = Lio::new_with_backend(Checked::new(b.clone()), 64).unwrap();
      let mut rx = Some(
        Io::new(GroupDriver { ops, idx: 0, group: Group::new(), ids: Vec::new() })
          .with_lio(&lio)
          .send_local(),
      );
      for _ in 0..64 {
        let in_flight = b.in_flight();
        if in_flight.is_empty() {
          break;
        }
        b.complete_ok(in_flight[0], 0);
        lio.try_run().unwrap();
      }
      let finished = rx.take().unwrap().try_recv();
      prop_assert!(finished.is_some());
      prop_assert!(b.in_flight().is_empty());
    }
  }

  struct GroupDriver {
    ops: Vec<u8>,
    idx: usize,
    group: Group<crate::api::ops::Nop>,
    ids: Vec<ChildId>,
  }

  impl OpModel for GroupDriver {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      loop {
        while self.idx < self.ops.len() {
          let op = self.ops[self.idx];
          self.idx += 1;
          match op {
            0 => {
              if self.ids.len() < 6 {
                let id =
                  self.group.push(&mut cx, crate::api::nop().into_model());
                self.ids.push(id);
              }
            }
            1 => {
              if !self.ids.is_empty() {
                let id = self.ids.remove(0);
                let _ = self.group.cancel(id);
              }
            }
            _ => break,
          }
        }
        match self.group.poll_next(cx) {
          Next::Pending(p) => return Step::Pending(p),
          Next::Item(_, next_cx) => {
            cx = next_cx;
            if self.idx >= self.ops.len() && self.group.is_empty() {
              return Step::Done((), cx);
            }
          }
          Next::End(next_cx) => {
            cx = next_cx;
            if self.idx >= self.ops.len() {
              return Step::Done((), cx);
            }
          }
        }
      }
    }
  }
}
