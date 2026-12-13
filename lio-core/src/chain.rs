//! Linked leaf-operation chains ([`chain()`]).
//!
//! A [`Chain`] submits a sequence of leaf operations that return a flat tuple
//! of step outputs. On `io_uring`, supported steps lower to linked SQEs
//! (`IOSQE_IO_LINK`, `.hard()` for `IOSQE_IO_HARDLINK`, `.step_timeout(dur)` for
//! `IORING_OP_LINK_TIMEOUT`), and [`ChainWithHandle::with_handle_alloc`]
//! allocates ring-local fixed descriptor slots without touching the OS
//! descriptor table.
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
  Atomic, Cx, HandleMode, Io, Leaf, OpModel, Step, SubmitStart, Ticket, Timed,
};
use crate::slab::SlabKey;
use crate::sync::IntoLeaf;

mod sealed {
  use super::{Cx, Duration, Handle, IntoLeaf, Leaf, Link, OpMask, Step};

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
    pub(super) mask: OpMask,
    pub(super) edge: Link,
    pub(super) timeout: Option<Duration>,
    pub(super) deferred:
      Option<(super::DeferredSlot, super::ExtractHandleFn<Out>)>,
    pub(super) check_ok: super::CheckOkFn<Out>,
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

impl<C: ChainOp> ChainOp for Io<C, crate::model::Unbound> {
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
  Unstarted(Leaf<S, Out>),
  Native {
    leaf: Leaf<S, Out>,
    ticket: Ticket<S>,
    fixed_handle: Option<Handle>,
    op_cqe: Option<(crate::backend::sys::Cqe, S)>,
    timeout_ticket: Option<Ticket<()>>,
    timeout_cqe: Option<crate::backend::sys::Cqe>,
  },
  SeqPlain(Leaf<S, Out>),
  SeqTimed(Timed<Leaf<S, Out>>),
  Done(Option<Out>),
}

impl<S: 'static, Out: ChainOutcome> StepRun<S, Out> {
  fn from_spec<L: IntoLeaf<State = S, Out = Out>>(
    mut spec: StepSpec<L>,
  ) -> Self {
    let leaf = spec.leaf.take().unwrap_or_else(|| unreachable!());
    Self {
      mask: spec.mask,
      edge: spec.edge,
      timeout: spec.timeout,
      deferred: spec.deferred,
      check_ok: spec.check_ok,
      inner: StepRunInner::Unstarted(leaf),
    }
  }

  fn add_reqs(&self, reqs: &mut ChainReqs, is_last: bool) {
    if let StepRunInner::Unstarted(leaf) = &self.inner {
      reqs.mask |= if self.timeout.is_some() {
        self.mask | OpMask::LINK_TIMEOUT
      } else {
        self.mask
      };
      if self.timeout.is_some() || (!is_last && self.edge == Link::Soft) {
        reqs.soft_mask |= self.mask;
      }
      reqs.sqes += if self.timeout.is_some() { 2 } else { 1 };
      if self.deferred.is_some() {
        reqs.fds += 1;
      } else if matches!(leaf.handle_mode(), HandleMode::CreateAutoFixed) {
        reqs.auto_fds += 1;
      }
      if self.deferred.is_some()
        && matches!(leaf.handle_mode(), HandleMode::CreateOs)
      {
        reqs.force_seq = true;
      }
    }
  }

  fn try_submit_native(
    &mut self,
    d: &mut crate::driver::DriverInner,
    task: SlabKey,
    weak: &WeakDriver,
    is_last: bool,
  ) -> bool {
    let StepRunInner::Unstarted(mut leaf) =
      core::mem::replace(&mut self.inner, StepRunInner::Done(None))
    else {
      unreachable!()
    };
    let outgoing = if is_last { Link::None } else { self.edge };
    let primary_link =
      if self.timeout.is_some() { Link::Soft } else { outgoing };
    let start = if self.deferred.is_some() {
      let fixed_slot = d
        .fixed
        .alloc()
        .unwrap_or_else(|| unreachable!("chain pre-checked fixed slots"));
      let fixed_h = Handle::from_fixed_in(
        fixed_slot,
        false,
        true,
        d.lease.clone(),
        d.alloc.clone(),
      );
      leaf.try_submit_with_fixed(d, task, primary_link, fixed_slot, fixed_h)
    } else {
      leaf.try_submit_into_batch(d, task, primary_link, NO_IDX)
    };
    match start {
      SubmitStart::Parked => unreachable!("chain pre-checked op capacity"),
      SubmitStart::EarlyErr(_err, s) => {
        leaf.restore_idle_state(s);
        self.inner = StepRunInner::Unstarted(leaf);
        false
      }
      SubmitStart::Submitted { key, fixed_handle } => {
        if let (Some((slot_rc, _)), Some(fh)) = (&self.deferred, &fixed_handle)
        {
          *slot_rc.borrow_mut() = Some(fh.clone());
        }
        let timeout_ticket = self
          .timeout
          .map(|dur| Self::push_native_timeout(d, task, weak, dur, outgoing));
        self.inner = StepRunInner::Native {
          leaf,
          ticket: Ticket::new(key, weak.clone()),
          fixed_handle,
          op_cqe: None,
          timeout_ticket,
          timeout_cqe: None,
        };
        true
      }
    }
  }

  fn push_native_timeout(
    d: &mut crate::driver::DriverInner,
    task: SlabKey,
    weak: &WeakDriver,
    dur: Duration,
    outgoing: Link,
  ) -> Ticket<()> {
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
      ownership: crate::driver::SingleOwnership::Owned,
      batch_leader: NO_IDX,
    };
    // SAFETY: `tkey` exclusively owns `tblock`.
    let _ = unsafe { tslot.state.store((), tblock, &d.alloc.clone()) };
    d.push_turn_batch(Submission {
      id: OpId(tkey.slot()),
      op: SysOp::LinkTimeout { duration: dur },
      link: outgoing,
      target_slot: None,
    });
    Ticket::new(tkey, weak.clone())
  }

  fn rollback_native(&mut self, d: &mut crate::driver::DriverInner) {
    if matches!(self.inner, StepRunInner::Native { .. }) {
      let StepRunInner::Native {
        mut leaf,
        mut ticket,
        fixed_handle,
        mut timeout_ticket,
        ..
      } = core::mem::replace(&mut self.inner, StepRunInner::Done(None))
      else {
        unreachable!()
      };
      if let Some(mut tt) = timeout_ticket.take() {
        tt.rollback_unsubmitted(d);
      }
      let s = ticket.rollback_unsubmitted(d);
      if let Some((slot_rc, _)) = &self.deferred {
        *slot_rc.borrow_mut() = None;
      }
      if let Some(fh) = fixed_handle
        && let Some(fslot) = fh.fixed_slot()
      {
        fh.mark_fixed_opened(false);
        d.fixed.release_unused(fslot);
      }
      leaf.restore_idle_state(s);
      self.inner = StepRunInner::Unstarted(leaf);
    }
  }

  fn poll_native(&mut self, cx: &mut Cx<'_>) -> bool {
    match &mut self.inner {
      StepRunInner::Done(_) => true,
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
          if matches!(
            crate::model::timed_state::resolve_cancelled_primary(
              matches!(ocqe.result, Err(e) if e.kind() == ErrorKind::Cancelled),
              false,
              !matches!(tcqe.result, Err(e) if e.kind() == ErrorKind::Cancelled),
            ),
            crate::model::timed_state::TimedResolution::TimedOut
          ) {
            ocqe.result = Err(Error::timed_out());
          }
          let fctx = cx.finish_ctx();
          let out = leaf.complete_cqe(ocqe, s, fixed_handle.take(), &fctx);
          self.inner = StepRunInner::Done(Some(out));
          true
        } else if let Some((ocqe, s)) = op_cqe.take() {
          let fctx = cx.finish_ctx();
          let out = leaf.complete_cqe(ocqe, s, fixed_handle.take(), &fctx);
          self.inner = StepRunInner::Done(Some(out));
          true
        } else {
          false
        }
      }
      _ => unreachable!(),
    }
  }

  fn finish_seq_step(&mut self, out: Out, aborted: &mut bool) -> bool {
    if let Some((slot_rc, extract)) = self.deferred.take()
      && let Some(h) = extract(&out)
    {
      *slot_rc.borrow_mut() = Some(h);
    }
    *aborted = crate::chain_state::next_sequential_aborted(
      *aborted,
      (self.check_ok)(&out),
      self.edge,
    );
    self.inner = StepRunInner::Done(Some(out));
    true
  }

  fn poll_seq(&mut self, cx: &mut Cx<'_>, aborted: &mut bool) -> bool {
    if matches!(self.inner, StepRunInner::Unstarted(_)) {
      let StepRunInner::Unstarted(mut leaf) =
        core::mem::replace(&mut self.inner, StepRunInner::Done(None))
      else {
        unreachable!()
      };
      if *aborted {
        leaf.cancel();
        let Step::Done(out, _) = leaf.poll(cx.reborrow()) else {
          unreachable!("cancelled idle leaf finishes immediately")
        };
        *aborted = crate::chain_state::next_sequential_aborted(
          *aborted, false, self.edge,
        );
        self.inner = StepRunInner::Done(Some(out));
        return true;
      }
      if self.deferred.is_some() {
        leaf.set_handle_mode(HandleMode::CreateOs);
      }
      self.inner = match self.timeout {
        Some(dur) => StepRunInner::SeqTimed(leaf.timeout(dur)),
        None => StepRunInner::SeqPlain(leaf),
      };
    }
    match &mut self.inner {
      StepRunInner::Done(_) => true,
      StepRunInner::SeqPlain(leaf) => match leaf.poll(cx.reborrow()) {
        Step::Pending(_) => false,
        Step::Done(out, _) => self.finish_seq_step(out, aborted),
      },
      StepRunInner::SeqTimed(timed) => {
        match timed.poll_with_mask(cx.reborrow(), self.mask) {
          Step::Pending(_) => false,
          Step::Done(out, _) => self.finish_seq_step(out, aborted),
        }
      }
      StepRunInner::Native { .. } | StepRunInner::Unstarted(_) => {
        unreachable!()
      }
    }
  }

  fn take_out(&mut self) -> Out {
    let StepRunInner::Done(out) = &mut self.inner else {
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
  auto_fds: u32,
  force_seq: bool,
}

#[inline]
fn can_run_native(
  caps: Caps,
  reqs: ChainReqs,
  free_fds: usize,
  op_cap: usize,
) -> bool {
  crate::chain_state::can_run_native_chain(
    reqs.force_seq,
    caps.flags.contains(CapFlags::LINKED_SQES),
    reqs.mask.bits(),
    caps.chain_ops.bits(),
    reqs.soft_mask.bits(),
    caps.hard_only_chain_ops.bits(),
    reqs.sqes,
    caps.max_chain_len,
    op_cap,
    reqs.fds,
    reqs.auto_fds,
    caps.flags.contains(CapFlags::FIXED_FILES),
    free_fds,
  )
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

#[doc(hidden)]
pub trait ChainWithHandle<C> {
  type Next;

  fn with_handle_alloc<R>(
    self,
    alloc: AllocHandle,
    creator: C,
    f: impl FnOnce(Handle, Self::Next) -> R,
  ) -> R;
}

impl ChainBuilder<()> {
  #[inline]
  #[allow(clippy::unused_self)]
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

  pub fn with_handle_in<C, R>(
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
}

impl<C: ChainOp<Out: ChainHandleOut>> ChainWithHandle<C> for ChainBuilder<()> {
  type Next = ChainBuilder<(C,)>;

  #[inline]
  fn with_handle_alloc<R>(
    self,
    alloc: AllocHandle,
    creator: C,
    f: impl FnOnce(Handle, Self::Next) -> R,
  ) -> R {
    self.with_handle_in(alloc, creator, f)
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

      pub fn with_handle_in<$NextL, R>(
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
    }

    impl<$($L: IntoLeaf<Out: ChainOutcome>,)+ $NextL: ChainOp<Out: ChainHandleOut>>
      ChainWithHandle<$NextL> for ChainBuilder<($($L,)+)>
    {
      type Next = ChainBuilder<($($L,)+ $NextL,)>;

      #[inline]
      fn with_handle_alloc<R>(
        self,
        alloc: AllocHandle,
        creator: $NextL,
        f: impl FnOnce(Handle, Self::Next) -> R,
      ) -> R {
        self.with_handle_in(alloc, creator, f)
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

use crate::chain_state::{ChainMode, decide_chain_mode};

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
          let weak = WeakDriver::from_rc(cx.driver());
          let mut d = cx.driver().borrow_mut();
          let caps = d.caps;
          d.drain_deferred();
          if can_run_native(caps, reqs, d.fixed.free_len(), d.ops.max_capacity())
          {
            let task = cx.task_key_in(&mut d);
            if !d.ops.can_alloc(reqs.sqes as usize) {
              d.tasks.push_op_waiter(task);
              drop(d);
              return Step::Pending(cx.park());
            }
            let batch_start = d.turn_batch.len();
            let mut native_ok = true;
            $(
              if native_ok
                && !self.$idx.try_submit_native(
                  &mut d,
                  task,
                  &weak,
                  $idx == $last_idx,
                )
              {
                native_ok = false;
              }
            )+
            if !native_ok {
              $(
                self.$idx.rollback_native(&mut d);
              )+
              d.truncate_turn_batch(batch_start);
            }
            *mode = decide_chain_mode(true, native_ok);
            if *mode == ChainMode::Native {
              drop(d);
              return Step::Pending(cx.park());
            }
          } else {
            *mode = decide_chain_mode(false, false);
          }
        }
        match mode {
          ChainMode::Native => {
            let mut all_done = true;
            $(
              all_done &= self.$idx.poll_native(&mut cx);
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

#[cfg(kani)]
mod kani_proofs {
  use super::*;
  use crate::error::{Error, ErrorKind};

  #[kani::proof]
  fn chain_outcome_and_mode_consistency() {
    let ok: bool = kani::any();
    let res: crate::Result<u32> =
      if ok { Ok(kani::any()) } else { Err(Error::new(ErrorKind::Other)) };
    assert_eq!(res.is_chain_ok(), ok);
    let pair = (res, 0u8);
    assert_eq!(pair.is_chain_ok(), ok);
    let triple = (pair.0, 0u8, 1u8);
    assert_eq!(triple.is_chain_ok(), ok);
  }
}
