//! Linked leaf-operation chains ([`chain()`]).
//!
//! A [`Chain`] submits a sequence of leaf operations that return a flat tuple
//! of step outputs. On `io_uring`, supported steps lower to linked SQEs
//! (`IOSQE_IO_LINK`, `.hard()` for `IOSQE_IO_HARDLINK`, `.step_timeout(dur)` for
//! `IORING_OP_LINK_TIMEOUT`), and [`ChainBuilder::with_handle`] allocates
//! ring-local fixed descriptor slots without touching the OS descriptor table.
//! On other backends—or when a step or soft link is unsupported natively—the
//! chain runs sequentially with identical cancellation and error semantics.

use core::cell::RefCell;
use core::time::Duration;

use crate::alloc::{AllocHandle, AllocRc};
use crate::backend::sys::{
  CapFlags, Caps, Link, OpId, OpMask, Submission, SysOp,
};
use crate::driver::WeakDriver;
use crate::driver::ops::{NO_IDX, OpKind, RacedCleanup};
use crate::error::{Error, ErrorKind};
use crate::handle::Handle;
use crate::model::{
  Atomic, Cx, FinishCtx, HandleMode, Io, Leaf, OpModel, Step, SubmitStart,
  Ticket, Timed,
};
use crate::slab::SlabKey;
use crate::sync::IntoLeaf;

mod sealed {
  use super::*;

  pub trait ChainOutcome {
    fn is_chain_ok(&self) -> bool;
  }

  pub trait ChainOp: IntoLeaf<Out: ChainOutcome> {
    const MASK: OpMask;

    #[inline]
    fn is_step_ok(out: &Self::Out) -> bool {
      out.is_chain_ok()
    }
  }

  pub trait ChainHandleOut: ChainOutcome {
    fn extract_handle(&self) -> Option<Handle>;
  }

  pub struct StepSpec<L: IntoLeaf> {
    pub(super) leaf: Option<Leaf<L::State, L::Out>>,
    pub(super) mask: OpMask,
    pub(super) edge: Link,
    pub(super) timeout: Option<Duration>,
    pub(super) deferred:
      Option<(super::DeferredSlot, super::ExtractHandleFn<L::Out>)>,
    pub(super) check_ok: super::CheckOkFn<L::Out>,
  }

  pub struct StepRun<S: 'static, Out> {
    pub(super) inner: super::StepRunInner<S, Out>,
  }

  pub trait ChainSpecs {
    type Specs;
  }

  pub trait ChainPoll {
    type Output;

    fn poll_chain<'a>(
      &mut self,
      mode: &mut super::ChainMode,
      cx: Cx<'a>,
    ) -> Step<'a, Self::Output>;
  }

  pub trait ChainSteps {
    type Run: ChainPoll<Output = Self::Output>;
    type Output;
  }
}

pub(crate) use sealed::ChainOp;
use sealed::{
  ChainHandleOut, ChainOutcome, ChainPoll, ChainSpecs, ChainSteps, StepRun,
  StepSpec,
};

impl<T> ChainOutcome for crate::Result<T> {
  #[inline]
  fn is_chain_ok(&self) -> bool {
    self.is_ok()
  }
}

impl<T, B> ChainOutcome for (crate::Result<T>, B) {
  #[inline]
  fn is_chain_ok(&self) -> bool {
    self.0.is_ok()
  }
}

impl<T, B, A> ChainOutcome for (crate::Result<T>, B, A) {
  #[inline]
  fn is_chain_ok(&self) -> bool {
    self.0.is_ok()
  }
}

impl<C: ChainOp> ChainOp for Io<C, crate::model::DefaultDriver> {
  const MASK: OpMask = C::MASK;

  #[inline]
  fn is_step_ok(out: &Self::Out) -> bool {
    C::is_step_ok(out)
  }
}

type DeferredSlot = AllocRc<RefCell<Option<Handle>>>;
type ExtractHandleFn<Out> = fn(&Out) -> Option<Handle>;
type CheckOkFn<Out> = fn(&Out) -> bool;

impl<L: IntoLeaf> StepSpec<L> {
  #[inline]
  fn from_chain_op(op: L) -> Self
  where
    L: ChainOp,
  {
    Self {
      leaf: Some(op.into_leaf()),
      mask: L::MASK,
      edge: Link::Soft,
      timeout: None,
      deferred: None,
      check_ok: L::is_step_ok,
    }
  }

  #[inline]
  pub fn hard_link(mut self) -> Self {
    self.edge = Link::Hard;
    self
  }

  #[inline]
  pub fn timeout(mut self, duration: Duration) -> Self {
    self.timeout = Some(duration);
    self
  }
}

enum StepRunInner<S: 'static, Out> {
  Unstarted {
    leaf: Leaf<S, Out>,
    mask: OpMask,
    edge: Link,
    timeout: Option<Duration>,
    deferred: Option<(DeferredSlot, ExtractHandleFn<Out>)>,
    check_ok: CheckOkFn<Out>,
  },
  Native {
    leaf: Leaf<S, Out>,
    ticket: Ticket<S>,
    fixed_handle: Option<Handle>,
    op_cqe: Option<(crate::backend::sys::Cqe, S)>,
    timeout_ticket: Option<Ticket<()>>,
    timeout_cqe: Option<crate::backend::sys::Cqe>,
  },
  SeqPlain {
    leaf: Leaf<S, Out>,
    edge: Link,
    deferred: Option<(DeferredSlot, ExtractHandleFn<Out>)>,
    check_ok: CheckOkFn<Out>,
  },
  SeqTimed {
    timed: Timed<Leaf<S, Out>>,
    edge: Link,
    deferred: Option<(DeferredSlot, ExtractHandleFn<Out>)>,
    check_ok: CheckOkFn<Out>,
  },
  Done {
    out: Option<Out>,
  },
}

impl<S: 'static, Out: ChainOutcome> StepRun<S, Out> {
  fn from_spec<L: IntoLeaf<State = S, Out = Out>>(
    mut spec: StepSpec<L>,
  ) -> Self {
    let leaf = spec.leaf.take().unwrap_or_else(|| unreachable!());
    Self {
      inner: StepRunInner::Unstarted {
        leaf,
        mask: spec.mask,
        edge: spec.edge,
        timeout: spec.timeout,
        deferred: spec.deferred,
        check_ok: spec.check_ok,
      },
    }
  }

  fn add_reqs(&self, reqs: &mut ChainReqs, is_last: bool) {
    if let StepRunInner::Unstarted { mask, edge, timeout, deferred, .. } =
      &self.inner
    {
      reqs.mask |=
        if timeout.is_some() { *mask | OpMask::LINK_TIMEOUT } else { *mask };
      if timeout.is_some() || (!is_last && *edge == Link::Soft) {
        reqs.soft_mask |= *mask;
      }
      reqs.sqes += if timeout.is_some() { 2 } else { 1 };
      reqs.fds += u32::from(deferred.is_some());
    }
  }

  fn submit_native(
    &mut self,
    d: &mut crate::driver::DriverInner,
    task: SlabKey,
    weak: &WeakDriver,
    fctx: &FinishCtx<'_>,
    is_last: bool,
  ) {
    let StepRunInner::Unstarted { mut leaf, edge, timeout, deferred, .. } =
      core::mem::replace(&mut self.inner, StepRunInner::Done { out: None })
    else {
      unreachable!()
    };
    let outgoing = if is_last { Link::None } else { edge };
    let primary_link = if timeout.is_some() { Link::Soft } else { outgoing };
    let start = if let Some((slot_rc, _)) = deferred {
      let fixed_slot = d
        .fixed
        .alloc()
        .unwrap_or_else(|| unreachable!("chain pre-checked fixed slots"));
      let fixed_h = Handle::from_fixed_in(
        fixed_slot,
        false,
        d.lease.clone(),
        d.alloc.clone(),
      );
      *slot_rc.borrow_mut() = Some(fixed_h.clone());
      leaf.try_submit_with_fixed(d, task, primary_link, fixed_slot, fixed_h)
    } else {
      leaf.try_submit_into_batch(d, task, primary_link, NO_IDX)
    };
    match start {
      SubmitStart::Parked => unreachable!("chain pre-checked op capacity"),
      SubmitStart::EarlyErr(err, s) => {
        let out = leaf.complete_early(err, s, fctx);
        self.inner = StepRunInner::Done { out: Some(out) };
      }
      SubmitStart::Submitted { key, fixed_handle } => {
        let timeout_ticket = timeout.map(|dur| {
          let (tkey, tblock, tslot) = d
            .ops
            .alloc_slot()
            .unwrap_or_else(|| unreachable!("chain pre-checked op capacity"));
          tslot.parent_task = task;
          tslot.kind = OpKind::Single {
            cqe: None,
            cleanup: RacedCleanup::None,
            in_backend: true,
            cancelled: false,
            abandoned: false,
            batch_leader: NO_IDX,
          };
          // SAFETY: `tkey` exclusively owns `tblock`.
          let _ = unsafe { tslot.state.store((), tblock, &d.alloc.clone()) };
          d.turn_batch.push(Submission {
            id: OpId(tkey.slot()),
            op: SysOp::LinkTimeout { duration: dur },
            link: outgoing,
            target_slot: None,
          });
          Ticket::new(tkey, weak.clone())
        });
        self.inner = StepRunInner::Native {
          leaf,
          ticket: Ticket::new(key, weak.clone()),
          fixed_handle,
          op_cqe: None,
          timeout_ticket,
          timeout_cqe: None,
        };
      }
    }
  }

  fn poll_native(&mut self, cx: &mut Cx<'_>) -> bool {
    match &mut self.inner {
      StepRunInner::Done { .. } => true,
      StepRunInner::Native {
        leaf,
        ticket,
        fixed_handle,
        op_cqe,
        timeout_ticket,
        timeout_cqe,
      } => {
        if op_cqe.is_none()
          && let Step::Done(pair, _) = ticket.poll(cx.reborrow())
        {
          *op_cqe = Some(pair);
        }
        if let Some(tt) = timeout_ticket {
          if timeout_cqe.is_none()
            && let Step::Done((tcqe, ()), _) = tt.poll(cx.reborrow())
          {
            *timeout_cqe = Some(tcqe);
          }
          let Some(tcqe) = *timeout_cqe else {
            return false;
          };
          let Some((mut ocqe, s)) = op_cqe.take() else {
            return false;
          };
          if matches!(ocqe.result, Err(e) if e.kind() == ErrorKind::Cancelled)
            && !matches!(tcqe.result, Err(e) if e.kind() == ErrorKind::Cancelled)
          {
            ocqe.result = Err(Error::timed_out());
          }
          let fctx = cx.finish_ctx();
          let out = leaf.complete_cqe(ocqe, s, fixed_handle.take(), &fctx);
          self.inner = StepRunInner::Done { out: Some(out) };
          true
        } else if let Some((ocqe, s)) = op_cqe.take() {
          let fctx = cx.finish_ctx();
          let out = leaf.complete_cqe(ocqe, s, fixed_handle.take(), &fctx);
          self.inner = StepRunInner::Done { out: Some(out) };
          true
        } else {
          false
        }
      }
      _ => unreachable!(),
    }
  }

  fn finish_seq_step(
    &mut self,
    out: Out,
    edge: Link,
    mut deferred: Option<(DeferredSlot, ExtractHandleFn<Out>)>,
    check_ok: CheckOkFn<Out>,
    aborted: &mut bool,
  ) -> bool {
    if let Some((slot_rc, extract)) = deferred.take()
      && let Some(h) = extract(&out)
    {
      *slot_rc.borrow_mut() = Some(h);
    }
    if !(check_ok)(&out) && edge == Link::Soft {
      *aborted = true;
    }
    self.inner = StepRunInner::Done { out: Some(out) };
    true
  }

  fn poll_seq(&mut self, cx: &mut Cx<'_>, aborted: &mut bool) -> bool {
    if matches!(self.inner, StepRunInner::Unstarted { .. }) {
      let StepRunInner::Unstarted {
        mut leaf,
        edge,
        timeout,
        deferred,
        check_ok,
        ..
      } = core::mem::replace(&mut self.inner, StepRunInner::Done { out: None })
      else {
        unreachable!()
      };
      if *aborted {
        leaf.cancel();
        let Step::Done(out, _) = leaf.poll(cx.reborrow()) else {
          unreachable!("cancelled idle leaf finishes immediately")
        };
        if edge == Link::Hard {
          *aborted = false;
        }
        self.inner = StepRunInner::Done { out: Some(out) };
        return true;
      }
      if deferred.is_some() {
        leaf.set_handle_mode(HandleMode::CreateOs);
      }
      self.inner = match timeout {
        Some(dur) => StepRunInner::SeqTimed {
          timed: leaf.timeout(dur),
          edge,
          deferred,
          check_ok,
        },
        None => StepRunInner::SeqPlain { leaf, edge, deferred, check_ok },
      };
    }
    match &mut self.inner {
      StepRunInner::Done { .. } => true,
      StepRunInner::SeqPlain { leaf, edge, deferred, check_ok } => {
        match leaf.poll(cx.reborrow()) {
          Step::Pending(_) => false,
          Step::Done(out, _) => {
            let (edge, def, chk) = (*edge, deferred.take(), *check_ok);
            self.finish_seq_step(out, edge, def, chk, aborted)
          }
        }
      }
      StepRunInner::SeqTimed { timed, edge, deferred, check_ok } => {
        match timed.poll(cx.reborrow()) {
          Step::Pending(_) => false,
          Step::Done(out, _) => {
            let (edge, def, chk) = (*edge, deferred.take(), *check_ok);
            self.finish_seq_step(out, edge, def, chk, aborted)
          }
        }
      }
      StepRunInner::Native { .. } | StepRunInner::Unstarted { .. } => {
        unreachable!()
      }
    }
  }

  fn take_out(&mut self) -> Out {
    let StepRunInner::Done { out } = &mut self.inner else {
      unreachable!("Chain step output taken before completion");
    };
    out
      .take()
      .unwrap_or_else(|| unreachable!("Chain step output already taken"))
  }
}

#[derive(Copy, Clone, Default)]
struct ChainReqs {
  mask: OpMask,
  soft_mask: OpMask,
  sqes: u16,
  fds: u32,
}

#[inline]
fn can_run_native(
  caps: Caps,
  reqs: ChainReqs,
  free_fds: usize,
  op_cap: usize,
) -> bool {
  caps.flags.contains(CapFlags::LINKED_SQES)
    && (reqs.mask.bits() & !caps.chain_ops.bits()) == 0
    && (reqs.soft_mask.bits() & caps.hard_only_chain_ops.bits()) == 0
    && reqs.sqes <= caps.max_chain_len
    && (reqs.sqes as usize) <= op_cap
    && (reqs.fds == 0
      || (caps.flags.contains(CapFlags::FIXED_FILES)
        && free_fds >= reqs.fds as usize))
}

impl ChainHandleOut for crate::Result<Handle> {
  #[inline]
  fn extract_handle(&self) -> Option<Handle> {
    self.as_ref().ok().cloned()
  }
}

impl<A> ChainHandleOut for crate::Result<(Handle, A)> {
  #[inline]
  fn extract_handle(&self) -> Option<Handle> {
    self.as_ref().ok().map(|(h, _)| h.clone())
  }
}

impl ChainSpecs for () {
  type Specs = ();
}

pub struct ChainBuilder<Steps: ChainSpecs = ()> {
  steps: Steps::Specs,
}

#[inline]
pub const fn chain() -> ChainBuilder<()> {
  ChainBuilder { steps: () }
}

impl ChainBuilder<()> {
  #[inline]
  pub(crate) fn push_spec<L: IntoLeaf>(
    self,
    spec: StepSpec<L>,
  ) -> ChainBuilder<(L,)>
  where
    (L,): ChainSpecs<Specs = (StepSpec<L>,)>,
  {
    ChainBuilder { steps: (spec,) }
  }

  #[inline]
  pub fn push<C: ChainOp>(self, op: C) -> ChainBuilder<(C,)> {
    self.push_spec(StepSpec::from_chain_op(op))
  }

  pub(crate) fn with_handle_in<C, R>(
    self,
    alloc: AllocHandle,
    creator: C,
    f: impl FnOnce(Handle, ChainBuilder<(C,)>) -> R,
  ) -> R
  where
    C: ChainOp<Out: ChainHandleOut>,
  {
    let (deferred_handle, slot_rc) = Handle::deferred_in(alloc);
    let mut spec = StepSpec::from_chain_op(creator);
    spec.deferred = Some((slot_rc, ChainHandleOut::extract_handle));
    f(deferred_handle, ChainBuilder { steps: (spec,) })
  }

  /// Binds a descriptor-creating step (`socket`, `openat`, `accept`) and passes
  /// a deferred [`Handle`] to `f` for subsequent steps in the chain.
  #[inline]
  pub fn with_handle<C, R>(
    self,
    creator: C,
    f: impl FnOnce(Handle, ChainBuilder<(C,)>) -> R,
  ) -> R
  where
    C: ChainOp<Out: ChainHandleOut>,
  {
    self.with_handle_in(AllocHandle::global(), creator, f)
  }
}

macro_rules! impl_chain_arity {
  (
    $last_idx:tt,
    [ $(($idx:tt, $L:ident)),+ ],
    $NextL:ident
  ) => {
    impl<$($L: IntoLeaf<Out: ChainOutcome>),+> ChainBuilder<($($L,)+)> {
      /// Continues to the next step even if the preceding step fails
      /// (`IOSQE_IO_HARDLINK` on `io_uring`).
      #[inline]
      pub fn hard(mut self) -> Self {
        self.steps.$last_idx = self.steps.$last_idx.hard_link();
        self
      }

      /// Attaches a per-step deadline (`IORING_OP_LINK_TIMEOUT` on `io_uring`).
      #[inline]
      pub fn step_timeout(mut self, duration: Duration) -> Self {
        self.steps.$last_idx = self.steps.$last_idx.timeout(duration);
        self
      }

      #[inline]
      pub(crate) fn push_spec<$NextL: IntoLeaf<Out: ChainOutcome>>(
        self,
        spec: StepSpec<$NextL>,
      ) -> ChainBuilder<($($L,)+ $NextL,)> {
        ChainBuilder { steps: ($(self.steps.$idx,)+ spec,) }
      }

      #[inline]
      pub fn push<$NextL: ChainOp>(
        self,
        op: $NextL,
      ) -> ChainBuilder<($($L,)+ $NextL,)> {
        self.push_spec(StepSpec::from_chain_op(op))
      }

      #[inline]
      pub fn then<$NextL: ChainOp>(
        self,
        op: $NextL,
      ) -> ChainBuilder<($($L,)+ $NextL,)> {
        self.push(op)
      }

      pub(crate) fn with_handle_in<$NextL, R>(
        self,
        alloc: AllocHandle,
        creator: $NextL,
        f: impl FnOnce(
          Handle,
          ChainBuilder<($($L,)+ $NextL,)>,
        ) -> R,
      ) -> R
      where
        $NextL: ChainOp<Out: ChainHandleOut>,
      {
        let (deferred_handle, slot_rc) = Handle::deferred_in(alloc);
        let mut spec = StepSpec::from_chain_op(creator);
        spec.deferred = Some((slot_rc, ChainHandleOut::extract_handle));
        let next = ChainBuilder { steps: ($(self.steps.$idx,)+ spec,) };
        f(deferred_handle, next)
      }

      #[inline]
      pub fn with_handle<$NextL, R>(
        self,
        creator: $NextL,
        f: impl FnOnce(
          Handle,
          ChainBuilder<($($L,)+ $NextL,)>,
        ) -> R,
      ) -> R
      where
        $NextL: ChainOp<Out: ChainHandleOut>,
      {
        self.with_handle_in(AllocHandle::global(), creator, f)
      }
    }
  };
}

impl_chain_arity!(0, [(0, L0)], L1);
impl_chain_arity!(1, [(0, L0), (1, L1)], L2);
impl_chain_arity!(2, [(0, L0), (1, L1), (2, L2)], L3);
impl_chain_arity!(3, [(0, L0), (1, L1), (2, L2), (3, L3)], L4);
impl_chain_arity!(4, [(0, L0), (1, L1), (2, L2), (3, L3), (4, L4)], L5);
impl_chain_arity!(
  5,
  [(0, L0), (1, L1), (2, L2), (3, L3), (4, L4), (5, L5)],
  L6
);
impl_chain_arity!(
  6,
  [(0, L0), (1, L1), (2, L2), (3, L3), (4, L4), (5, L5), (6, L6)],
  L7
);

#[derive(Copy, Clone, Eq, PartialEq)]
enum ChainMode {
  Undecided,
  Native,
  Sequential { aborted: bool },
}

pub struct Chain<Steps: ChainSteps> {
  mode: ChainMode,
  steps: Steps::Run,
}

impl<Steps: ChainSteps> OpModel for Chain<Steps> {
  type Item = Steps::Output;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.steps.poll_chain(&mut self.mode, cx)
  }
}

macro_rules! impl_chain_build_and_poll {
  ($last_idx:tt, $(($idx:tt, $L:ident, $S:ident, $O:ident)),+) => {
    impl<$($L: IntoLeaf),+> ChainSpecs for ($($L,)+) {
      type Specs = ($(StepSpec<$L>,)+);
    }

    impl<$($L: IntoLeaf<Out: ChainOutcome>),+> ChainSteps for ($($L,)+) {
      type Run = ($(StepRun<$L::State, $L::Out>,)+);
      type Output = ($($L::Out,)+);
    }

    impl<$($L: IntoLeaf<Out: ChainOutcome>),+> ChainBuilder<($($L,)+)> {
      #[inline]
      pub fn build(self) -> Io<Chain<($($L,)+)>> {
        Io::new(Chain {
          mode: ChainMode::Undecided,
          steps: ($(StepRun::from_spec(self.steps.$idx),)+),
        })
      }
    }

    impl<$($S: 'static, $O: ChainOutcome),+> ChainPoll
      for ($(StepRun<$S, $O>,)+)
    {
      type Output = ($($O,)+);

      fn poll_chain<'a>(
        &mut self,
        mode: &mut ChainMode,
        mut cx: Cx<'a>,
      ) -> Step<'a, Self::Output> {
        if *mode == ChainMode::Undecided {
          let mut reqs = ChainReqs::default();
          $(
            self.$idx.add_reqs(&mut reqs, $idx == $last_idx);
          )+
          let caps = cx.caps();
          let (free_fds, op_cap) = {
            let d = cx.driver().borrow();
            (d.fixed.free_len(), d.ops.max_capacity())
          };
          if can_run_native(caps, reqs, free_fds, op_cap) {
            let fctx = cx.finish_ctx();
            let weak = WeakDriver::from_rc(cx.driver());
            let mut d = cx.driver().borrow_mut();
            let task = cx.task_key_in(&mut d);
            if !d.ops.can_alloc(reqs.sqes as usize) {
              d.tasks.push_op_waiter(task);
              drop(d);
              return Step::Pending(cx.park());
            }
            $(
              self.$idx.submit_native(
                &mut d,
                task,
                &weak,
                &fctx,
                $idx == $last_idx,
              );
            )+
            *mode = ChainMode::Native;
          } else {
            *mode = ChainMode::Sequential { aborted: false };
          }
        }
        match mode {
          ChainMode::Native => {
            let mut all_done = true;
            $(
              if !self.$idx.poll_native(&mut cx) {
                all_done = false;
              }
            )+
            if all_done {
              Step::Done(($(self.$idx.take_out(),)+), cx)
            } else {
              Step::Pending(cx.park())
            }
          }
          ChainMode::Sequential { aborted } => {
            $(
              if !self.$idx.poll_seq(&mut cx, aborted) {
                return Step::Pending(cx.park());
              }
            )+
            Step::Done(($(self.$idx.take_out(),)+), cx)
          }
          ChainMode::Undecided => unreachable!(),
        }
      }
    }
  };
}

impl_chain_build_and_poll!(0, (0, L0, S0, O0));
impl_chain_build_and_poll!(1, (0, L0, S0, O0), (1, L1, S1, O1));
impl_chain_build_and_poll!(
  2,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2)
);
impl_chain_build_and_poll!(
  3,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3)
);
impl_chain_build_and_poll!(
  4,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4)
);
impl_chain_build_and_poll!(
  5,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4),
  (5, L5, S5, O5)
);
impl_chain_build_and_poll!(
  6,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4),
  (5, L5, S5, O5),
  (6, L6, S6, O6)
);
impl_chain_build_and_poll!(
  7,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4),
  (5, L5, S5, O5),
  (6, L6, S6, O6),
  (7, L7, S7, O7)
);
