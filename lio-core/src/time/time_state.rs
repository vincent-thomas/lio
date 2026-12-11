#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeState {
  Running { base_raw_ns: u64, base_logical_ns: u64 },
  Paused { logical_ns: u64 },
}

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn spec_sample_ns(state: TimeState, raw_now_ns: u64) -> u64 {
  match state {
    TimeState::Running { base_raw_ns, base_logical_ns } => {
      let elapsed: int = if raw_now_ns >= base_raw_ns {
        raw_now_ns as int - base_raw_ns as int
      } else {
        0
      };
      if base_logical_ns as int + elapsed <= u64::MAX as int {
        (base_logical_ns as int + elapsed) as u64
      } else {
        u64::MAX
      }
    }
    TimeState::Paused { logical_ns } => logical_ns,
  }
}

proof fn lemma_pause_freezes_logical_time(state: TimeState, t1: u64, t2: u64)
  ensures
    spec_sample_ns(TimeState::Paused { logical_ns: spec_sample_ns(state, t1) }, t2)
      == spec_sample_ns(state, t1),
{}

proof fn lemma_pause_resume_preserves_time(state: TimeState, t1: u64, t2: u64)
  ensures
    spec_sample_ns(
      TimeState::Running { base_raw_ns: t2, base_logical_ns: spec_sample_ns(state, t1) },
      t2,
    ) == spec_sample_ns(state, t1),
{}

proof fn lemma_running_sample_monotonic(
  base_raw_ns: u64,
  base_logical_ns: u64,
  t1: u64,
  t2: u64,
)
  requires
    t1 <= t2,
  ensures
    spec_sample_ns(TimeState::Running { base_raw_ns, base_logical_ns }, t1)
      <= spec_sample_ns(TimeState::Running { base_raw_ns, base_logical_ns }, t2),
{}
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == spec_sample_ns(state, raw_now_ns),
      match state {
        TimeState::Running { base_raw_ns, base_logical_ns } => {
          res >= base_logical_ns
            && (raw_now_ns <= base_raw_ns ==> res == base_logical_ns)
        }
        TimeState::Paused { logical_ns } => res == logical_ns,
      }
  )
)]
#[allow(clippy::implicit_saturating_sub)]
pub const fn sample_ns(state: TimeState, raw_now_ns: u64) -> u64 {
  match state {
    TimeState::Running { base_raw_ns, base_logical_ns } => {
      let elapsed =
        if raw_now_ns >= base_raw_ns { raw_now_ns - base_raw_ns } else { 0 };
      if elapsed <= u64::MAX - base_logical_ns {
        base_logical_ns + elapsed
      } else {
        u64::MAX
      }
    }
    TimeState::Paused { logical_ns } => logical_ns,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == (TimeState::Paused { logical_ns: spec_sample_ns(state, raw_now_ns) }),
      forall|t: u64| #[trigger] spec_sample_ns(res, t) == spec_sample_ns(state, raw_now_ns),
  )
)]
pub const fn pause_state(state: TimeState, raw_now_ns: u64) -> TimeState {
  TimeState::Paused { logical_ns: sample_ns(state, raw_now_ns) }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      matches!(res, TimeState::Running { .. }),
      spec_sample_ns(res, raw_now_ns) == spec_sample_ns(state, raw_now_ns),
      match state {
        TimeState::Paused { logical_ns } =>
          res == (TimeState::Running { base_raw_ns: raw_now_ns, base_logical_ns: logical_ns })
            && (forall|t: u64| t >= raw_now_ns ==> #[trigger] spec_sample_ns(res, t) == (
              if (t - raw_now_ns) <= u64::MAX - logical_ns {
                (logical_ns + (t - raw_now_ns)) as u64
              } else {
                u64::MAX
              }
            )),
        TimeState::Running { .. } => res == state,
      },
  )
)]
pub const fn resume_state(state: TimeState, raw_now_ns: u64) -> TimeState {
  match state {
    TimeState::Paused { logical_ns } => TimeState::Running {
      base_raw_ns: raw_now_ns,
      base_logical_ns: logical_ns,
    },
    TimeState::Running { .. } => state,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      spec_sample_ns(res, raw_now_ns) == (
        if add_ns <= u64::MAX - spec_sample_ns(state, raw_now_ns) {
          (spec_sample_ns(state, raw_now_ns) + add_ns) as u64
        } else {
          u64::MAX
        }
      ),
      match (state, res) {
        (TimeState::Paused { .. }, TimeState::Paused { logical_ns }) => {
          logical_ns == spec_sample_ns(res, raw_now_ns)
            && logical_ns >= spec_sample_ns(state, raw_now_ns)
        }
        (TimeState::Running { .. }, TimeState::Running { base_raw_ns, base_logical_ns }) => {
          base_raw_ns == raw_now_ns
            && base_logical_ns == spec_sample_ns(res, raw_now_ns)
            && base_logical_ns >= spec_sample_ns(state, raw_now_ns)
        }
        _ => false,
      }
  )
)]
pub const fn advance_state(
  state: TimeState,
  raw_now_ns: u64,
  add_ns: u64,
) -> TimeState {
  let now = sample_ns(state, raw_now_ns);
  let next = if add_ns <= u64::MAX - now { now + add_ns } else { u64::MAX };
  match state {
    TimeState::Paused { .. } => TimeState::Paused { logical_ns: next },
    TimeState::Running { .. } => {
      TimeState::Running { base_raw_ns: raw_now_ns, base_logical_ns: next }
    }
  }
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_pause_advance_resume_monotonic(
  state: TimeState,
  t0: u64,
  t1: u64,
  t2: u64,
  delta: u64,
)
  requires
    t0 <= t1 <= t2,
{
  let n0 = sample_ns(state, t0);
  let paused = pause_state(state, t0);
  let n_paused = sample_ns(paused, t1);
  assert(n_paused == n0);
  let advanced = advance_state(paused, t1, delta);
  let n_adv = sample_ns(advanced, t1);
  assert(n_adv >= n_paused);
  let resumed = resume_state(advanced, t1);
  let n_res = sample_ns(resumed, t2);
  assert(n_res >= n_adv);
}
}
