#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SingleOwnership {
  Owned,
  FireAndForget,
  Abandoned,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SingleOpFlags {
  pub in_backend: bool,
  pub cancelled: bool,
  pub ownership: SingleOwnership,
  pub has_cqe: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiOpFlags {
  pub in_backend: bool,
  pub cancelled: bool,
  pub abandoned: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerOpFlags {
  pub fired: bool,
  pub cancelled: bool,
  pub abandoned: bool,
}

#[cfg(verus_keep_ghost)]
verus! {
impl SingleOpFlags {
  pub open spec fn wf(self) -> bool {
    !(self.in_backend && self.has_cqe)
      && (self.ownership == SingleOwnership::FireAndForget ==> (self.in_backend && !self.cancelled))
      && (self.ownership == SingleOwnership::Abandoned ==> (self.in_backend && self.cancelled))
  }
}

impl MultiOpFlags {
  pub open spec fn wf(self) -> bool {
    self.abandoned ==> (self.in_backend && self.cancelled)
  }
}

impl TimerOpFlags {
  pub open spec fn wf(self) -> bool {
    !(self.fired && self.cancelled)
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbandonDecision {
  pub new_cancelled: bool,
  pub send_cancel: bool,
  pub release_now: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelDecision {
  NoOp,
  SendBackendCancel,
  ImmediateCancel,
}

#[allow(clippy::struct_excessive_bools)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SingleCqeOutcome {
  pub next: SingleOpFlags,
  pub cleanup_cqe: bool,
  pub store_cqe: bool,
  pub release_now: bool,
  pub wake_parent: bool,
}

#[allow(clippy::struct_excessive_bools)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiCqeOutcome {
  pub next: MultiOpFlags,
  pub cleanup_cqe: bool,
  pub enqueue_more: bool,
  pub store_terminal: bool,
  pub release_now: bool,
  pub wake_parent: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerFireOutcome {
  pub next: TimerOpFlags,
  pub release_now: bool,
  pub wake_parent: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiCancelDecision {
  pub next: MultiOpFlags,
  pub send_cancel: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerCancelDecision {
  pub next: TimerOpFlags,
  pub remove_timer: bool,
  pub wake_parent: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerAbandonDecision {
  pub next: TimerOpFlags,
  pub remove_timer: bool,
  pub release_now: bool,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      in_backend ==> !res.release_now,
      !in_backend ==> res.release_now,
      res.send_cancel == (in_backend && !cancelled),
      in_backend ==> res.new_cancelled,
      !in_backend ==> res.new_cancelled == cancelled,
  )
)]
pub const fn decide_abandon(
  in_backend: bool,
  cancelled: bool,
) -> AbandonDecision {
  if in_backend {
    AbandonDecision {
      new_cancelled: true,
      send_cancel: !cancelled,
      release_now: false,
    }
  } else {
    AbandonDecision {
      new_cancelled: cancelled,
      send_cancel: false,
      release_now: true,
    }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (cancelled || already_done) ==> res == CancelDecision::NoOp,
      (!cancelled && !already_done && in_backend) ==> res == CancelDecision::SendBackendCancel,
      (!cancelled && !already_done && !in_backend) ==> res == CancelDecision::ImmediateCancel,
  )
)]
pub const fn decide_single_cancel(
  in_backend: bool,
  cancelled: bool,
  already_done: bool,
) -> CancelDecision {
  if cancelled || already_done {
    CancelDecision::NoOp
  } else if in_backend {
    CancelDecision::SendBackendCancel
  } else {
    CancelDecision::ImmediateCancel
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.in_backend,
      !state.has_cqe,
    ensures
      !res.next.in_backend,
      res.next.ownership == state.ownership,
      res.next.cancelled == state.cancelled,
      state.ownership != SingleOwnership::Owned ==> (
        res.cleanup_cqe
          && !res.store_cqe
          && res.next.has_cqe == state.has_cqe
          && res.release_now
          && !res.wake_parent
      ),
      state.ownership == SingleOwnership::Owned ==> (
        !res.cleanup_cqe
          && res.store_cqe
          && res.next.has_cqe
          && !res.release_now
          && res.wake_parent == !has_batch_leader
      ),
  )
)]
pub const fn on_single_cqe(
  state: SingleOpFlags,
  has_batch_leader: bool,
) -> SingleCqeOutcome {
  match state.ownership {
    SingleOwnership::FireAndForget | SingleOwnership::Abandoned => {
      SingleCqeOutcome {
        next: SingleOpFlags { in_backend: false, ..state },
        cleanup_cqe: true,
        store_cqe: false,
        release_now: true,
        wake_parent: false,
      }
    }
    SingleOwnership::Owned => SingleCqeOutcome {
      next: SingleOpFlags { in_backend: false, has_cqe: true, ..state },
      cleanup_cqe: false,
      store_cqe: true,
      release_now: false,
      wake_parent: !has_batch_leader,
    },
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.in_backend,
    ensures
      res.next.in_backend == has_more,
      res.next.abandoned == state.abandoned,
      res.next.cancelled == state.cancelled,
      res.release_now ==> !res.next.in_backend,
      state.abandoned ==> (
        res.cleanup_cqe
          && !res.enqueue_more
          && !res.store_terminal
          && res.release_now == !has_more
          && !res.wake_parent
      ),
      !state.abandoned ==> (
        !res.cleanup_cqe
          && res.enqueue_more == has_more
          && res.store_terminal == !has_more
          && !res.release_now
          && res.wake_parent
      ),
  )
)]
pub const fn on_multi_cqe(
  state: MultiOpFlags,
  has_more: bool,
) -> MultiCqeOutcome {
  let next_in_backend = if has_more { state.in_backend } else { false };
  let next = MultiOpFlags { in_backend: next_in_backend, ..state };
  if state.abandoned {
    MultiCqeOutcome {
      next,
      cleanup_cqe: true,
      enqueue_more: false,
      store_terminal: false,
      release_now: !has_more,
      wake_parent: false,
    }
  } else {
    MultiCqeOutcome {
      next,
      cleanup_cqe: false,
      enqueue_more: has_more,
      store_terminal: !has_more,
      release_now: false,
      wake_parent: true,
    }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      !state.fired,
    ensures
      res.next.abandoned == state.abandoned,
      res.next.cancelled == state.cancelled,
      (state.abandoned || state.cancelled) ==> res.next.fired == state.fired,
      state.abandoned ==> (res.release_now && !res.wake_parent),
      (!state.abandoned && state.cancelled) ==> (!res.release_now && !res.wake_parent),
      (!state.abandoned && !state.cancelled) ==> (
        res.next.fired && !res.release_now && res.wake_parent
      ),
  )
)]
pub const fn on_timer_fire(state: TimerOpFlags) -> TimerFireOutcome {
  if state.abandoned {
    TimerFireOutcome { next: state, release_now: true, wake_parent: false }
  } else if state.cancelled {
    TimerFireOutcome { next: state, release_now: false, wake_parent: false }
  } else {
    TimerFireOutcome {
      next: TimerOpFlags { fired: true, ..state },
      release_now: false,
      wake_parent: true,
    }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.wf(),
    ensures
      res.next.wf(),
      res.next.in_backend == state.in_backend,
      res.next.abandoned == state.abandoned,
      res.send_cancel == (state.in_backend && !state.cancelled),
      res.next.cancelled == (state.cancelled || state.in_backend),
  )
)]
pub const fn decide_multi_cancel(state: MultiOpFlags) -> MultiCancelDecision {
  if !state.cancelled && state.in_backend {
    MultiCancelDecision {
      next: MultiOpFlags { cancelled: true, ..state },
      send_cancel: true,
    }
  } else {
    MultiCancelDecision { next: state, send_cancel: false }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.wf(),
    ensures
      res.next.wf(),
      res.next.fired == state.fired,
      res.next.abandoned == state.abandoned,
      res.remove_timer == (!state.fired && !state.cancelled),
      res.wake_parent == (!state.fired && !state.cancelled),
      res.next.cancelled == (state.cancelled || !state.fired),
  )
)]
pub const fn decide_timer_cancel(state: TimerOpFlags) -> TimerCancelDecision {
  if !state.fired && !state.cancelled {
    TimerCancelDecision {
      next: TimerOpFlags { cancelled: true, ..state },
      remove_timer: true,
      wake_parent: true,
    }
  } else {
    TimerCancelDecision { next: state, remove_timer: false, wake_parent: false }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.wf(),
    ensures
      res.next.wf(),
      res.next.fired == state.fired,
      res.next.cancelled == state.cancelled,
      res.next.abandoned,
      res.remove_timer,
      res.release_now,
  )
)]
pub const fn decide_timer_abandon(state: TimerOpFlags) -> TimerAbandonDecision {
  TimerAbandonDecision {
    next: TimerOpFlags { abandoned: true, ..state },
    remove_timer: true,
    release_now: true,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.wf(),
  )
)]
pub const fn stage_pending_fixed_close_flags() -> SingleOpFlags {
  SingleOpFlags {
    in_backend: true,
    cancelled: false,
    ownership: SingleOwnership::FireAndForget,
    has_cqe: false,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(
    requires
      old(fixed).wf(),
      !old(fixed).free_set().contains(slot.raw_spec()),
      !old(fixed).pending_close_set().contains(slot.raw_spec()),
    ensures
      final(fixed).wf(),
      cqe_ok ==> final(fixed).pending_close_set() == old(fixed).pending_close_set(),
      !cqe_ok ==> final(fixed).free_set() == old(fixed).free_set(),
      (!cqe_ok && retry) ==> (
        final(fixed).pending_close_set()
          =~= old(fixed).pending_close_set().insert(slot.raw_spec())
      ),
      (!cqe_ok && !retry) ==> (
        final(fixed).pending_close_set() == old(fixed).pending_close_set()
      ),
  )
)]
pub fn cleanup_closed_fixed_slot(
  cqe_ok: bool,
  retry: bool,
  slot: crate::handle::FixedSlot,
  fixed: &mut crate::driver::fixed_table::FixedTable,
) {
  if cqe_ok {
    if fixed.owns(slot) {
      fixed.release_unused(slot);
    }
  } else if retry {
    fixed.enqueue_close(slot);
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(
    requires
      old(fixed).wf(),
      (*old(has_target) && !cqe_ok) ==> (
        old(fixed).owns_raw_spec(slot.raw_spec())
          && !old(fixed).free_set().contains(slot.raw_spec())
          && !old(fixed).pending_close_set().contains(slot.raw_spec())
      ),
    ensures
      final(fixed).wf(),
      (*old(has_target) && !cqe_ok) ==> (
        !*final(has_target)
          && final(fixed).free_set() =~= old(fixed).free_set().insert(slot.raw_spec())
      ),
      (!*old(has_target) || cqe_ok) ==> (
        *final(has_target) == *old(has_target)
          && final(fixed).free_set() == old(fixed).free_set()
      ),
  )
)]
pub fn release_fixed_target_on_err(
  cqe_ok: bool,
  has_target: &mut bool,
  slot: crate::handle::FixedSlot,
  fixed: &mut crate::driver::fixed_table::FixedTable,
) {
  if *has_target && !cqe_ok {
    fixed.release_unused(slot);
    *has_target = false;
  }
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_fixed_target_err_then_abandon_no_double_release(
  slot: crate::handle::FixedSlot,
  fixed: &mut crate::driver::fixed_table::FixedTable,
)
  requires
    old(fixed).wf(),
    old(fixed).owns_raw_spec(slot.raw_spec()),
    !old(fixed).free_set().contains(slot.raw_spec()),
    !old(fixed).pending_close_set().contains(slot.raw_spec()),
{
  let flags = SingleOpFlags {
    in_backend: true,
    cancelled: false,
    ownership: SingleOwnership::Owned,
    has_cqe: false,
  };
  let mut has_target = true;
  let cqe_out = on_single_cqe(flags, false);
  release_fixed_target_on_err(false, &mut has_target, slot, fixed);
  let ab = decide_abandon(cqe_out.next.in_backend, cqe_out.next.cancelled);
  if ab.release_now && cqe_out.store_cqe {
    release_fixed_target_on_err(false, &mut has_target, slot, fixed);
  }
}

fn verify_abandoned_in_flight_single_converges_on_cqe(
  state: SingleOpFlags,
  has_batch_leader: bool,
)
  requires
    state.wf(),
    state.in_backend,
{
  let ab = decide_abandon(state.in_backend, state.cancelled);
  assert(!ab.release_now);
  assert(ab.new_cancelled);
  let after_ab = SingleOpFlags {
    in_backend: state.in_backend,
    cancelled: ab.new_cancelled,
    ownership: SingleOwnership::Abandoned,
    has_cqe: state.has_cqe,
  };
  assert(after_ab.wf());
  let ab2 = decide_abandon(after_ab.in_backend, after_ab.cancelled);
  assert(!ab2.send_cancel);
  let cqe_out = on_single_cqe(after_ab, has_batch_leader);
  assert(cqe_out.release_now);
  assert(cqe_out.cleanup_cqe);
  assert(!cqe_out.next.in_backend);
}

fn verify_abandoned_in_flight_multi_stays_pinned_until_terminal(
  state: MultiOpFlags,
)
  requires
    state.wf(),
    state.in_backend,
{
  let ab = decide_abandon(state.in_backend, state.cancelled);
  assert(!ab.release_now);
  let after_ab = MultiOpFlags {
    in_backend: state.in_backend,
    cancelled: ab.new_cancelled,
    abandoned: true,
  };
  assert(after_ab.wf());
  let mid = on_multi_cqe(after_ab, true);
  assert(!mid.release_now);
  assert(mid.next.in_backend);
  assert(mid.next.wf());
  assert(mid.cleanup_cqe);
  let term = on_multi_cqe(mid.next, false);
  assert(term.release_now);
  assert(!term.next.in_backend);
  assert(term.cleanup_cqe);
}
}
