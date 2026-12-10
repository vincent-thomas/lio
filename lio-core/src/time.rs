//! Monotonic driver [`Instant`] and hierarchical timer wheel.

mod clock;
mod instant_math;
mod time_state;
mod wheel_math;

use time_state::{
  TimeState, advance_state, pause_state, resume_state, sample_ns,
};

use core::alloc::AllocError;
use core::marker::PhantomData;
use core::ops::{Add, Sub};
use core::time::Duration;

use crate::alloc::AllocHandle;
#[doc(hidden)]
pub use clock::{Clock, TimerId};
use clock::{TICK_MS, ticks_duration};

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(verus_keep_ghost)]
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExLio(crate::Lio);

#[cfg(verus_keep_ghost)]
verus! {
  pub assume_specification [crate::Lio::pause_time] (_0: &crate::Lio);
  pub assume_specification [crate::Lio::resume_time] (_0: &crate::Lio);
  pub assume_specification [crate::Lio::advance_time] (_0: &crate::Lio, _1: Duration);
}

#[inline]
pub fn pause(lio: &crate::Lio) {
  lio.pause_time();
}

#[inline]
pub fn resume(lio: &crate::Lio) {
  lio.resume_time();
}

#[inline]
pub fn advance(lio: &crate::Lio, duration: Duration) {
  lio.advance_time(duration);
}

#[cfg(verus_keep_ghost)]
verus! {
  pub uninterp spec fn dur_secs(d: core::time::Duration) -> u64;
  pub uninterp spec fn dur_subsec_nanos(d: core::time::Duration) -> u32;

  pub open spec fn dur_total_nanos(d: core::time::Duration) -> nat {
    (dur_secs(d) as nat) * 1_000_000_000nat + (dur_subsec_nanos(d) as nat)
  }

  pub assume_specification [core::time::Duration::from_nanos] (ns: u64) -> (r: core::time::Duration)
    ensures
      dur_secs(r) == ns / 1_000_000_000u64,
      dur_subsec_nanos(r) == (ns % 1_000_000_000u64) as u32;
  pub assume_specification [core::time::Duration::from_millis] (ms: u64) -> (r: core::time::Duration)
    ensures
      dur_secs(r) == ms / 1_000u64,
      dur_subsec_nanos(r) == ((ms % 1_000u64) * 1_000_000u64) as u32;
  pub assume_specification [core::time::Duration::as_nanos] (_0: &core::time::Duration) -> (r: u128)
    ensures
      r as nat == dur_total_nanos(*_0),
      dur_subsec_nanos(*_0) < 1_000_000_000u32;
  pub assume_specification [core::time::Duration::as_secs] (_0: &core::time::Duration) -> (r: u64)
    ensures
      r == dur_secs(*_0),
      dur_subsec_nanos(*_0) < 1_000_000_000u32;
  pub assume_specification [core::time::Duration::subsec_nanos] (_0: &core::time::Duration) -> (r: u32)
    ensures
      r == dur_subsec_nanos(*_0),
      r < 1_000_000_000u32;
}

const NANOS_PER_MS: u64 = 1_000_000;
const NANOS_PER_SEC: u64 = 1_000_000_000;
const _: () = assert!(TICK_MS == 1);

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct Instant(u64);

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl PartialOrd for Instant {
  #[inline]
  fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
    Some(self.cmp(other))
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Ord for Instant {
  #[inline]
  fn cmp(&self, other: &Self) -> core::cmp::Ordering {
    self.0.cmp(&other.0)
  }
}

#[cfg(verus_keep_ghost)]
verus! {
impl Instant {
  pub closed spec fn nanos_spec(self) -> u64 {
    self.0
  }
}
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Instant {
  pub const ZERO: Self = Self(0);
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Instant {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.nanos_spec() == nanos,
    )
  )]
  #[inline]
  pub const fn from_nanos(nanos: u64) -> Self {
    Self(nanos)
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.nanos_spec(),
    )
  )]
  #[inline]
  pub const fn as_nanos(self) -> u64 {
    self.0
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.is_some() <==> self.nanos_spec() >= earlier.nanos_spec(),
        ret matches Some(d) ==> dur_total_nanos(d) == (self.nanos_spec() - earlier.nanos_spec()) as nat,
    )
  )]
  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Option<Duration>| res.is_some() == (self.0 >= earlier.0)))]
  pub const fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
    match instant_math::checked_duration_since_ns(self.0, earlier.0) {
      Some(ns) => Some(Duration::from_nanos(ns)),
      None => None,
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        dur_total_nanos(ret) == (if self.nanos_spec() >= earlier.nanos_spec() {
          (self.nanos_spec() - earlier.nanos_spec()) as nat
        } else {
          0nat
        }),
    )
  )]
  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Duration| (self.0 <= earlier.0) == res.is_zero()))]
  pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
    Duration::from_nanos(instant_math::saturating_duration_since_ns(
      self.0, earlier.0,
    ))
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.is_some() <==> (self.nanos_spec() as nat + dur_total_nanos(duration) <= u64::MAX as nat),
        ret matches Some(out) ==> out.nanos_spec() as nat == self.nanos_spec() as nat + dur_total_nanos(duration),
    )
  )]
  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Option<Self>| match res { Some(out) => out.0 >= self.0, None => true }))]
  pub const fn checked_add(self, duration: Duration) -> Option<Self> {
    let add_ns = duration.as_nanos();
    if add_ns > u64::MAX as u128 {
      return None;
    }
    match instant_math::checked_add_ns(self.0, add_ns as u64) {
      Some(ns) => Some(Self(ns)),
      None => None,
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.nanos_spec() as nat == (if self.nanos_spec() as nat + dur_total_nanos(duration) <= u64::MAX as nat {
          self.nanos_spec() as nat + dur_total_nanos(duration)
        } else {
          u64::MAX as nat
        }),
    )
  )]
  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Self| res.0 >= self.0))]
  pub const fn saturating_add(self, duration: Duration) -> Self {
    let add_ns = duration.as_nanos();
    if add_ns > u64::MAX as u128 {
      return Self(u64::MAX);
    }
    Self(instant_math::saturating_add_ns(self.0, add_ns as u64))
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        dur_total_nanos(ret) == (if self.nanos_spec() >= now.nanos_spec() {
          (self.nanos_spec() - now.nanos_spec()) as nat
        } else {
          0nat
        }),
    )
  )]
  #[inline]
  pub const fn remaining(self, now: Self) -> Duration {
    self.saturating_duration_since(now)
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.nanos_spec() as nat == (if dur_total_nanos(duration) <= u64::MAX as nat {
          dur_total_nanos(duration)
        } else {
          u64::MAX as nat
        }),
    )
  )]
  #[inline]
  pub fn from_duration(duration: Duration) -> Self {
    let secs = duration.as_secs().saturating_mul(NANOS_PER_SEC);
    Self(secs.saturating_add(u64::from(duration.subsec_nanos())))
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Add<Duration> for Instant {
  type Output = Self;

  #[inline]
  fn add(self, rhs: Duration) -> Self::Output {
    self.saturating_add(rhs)
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Sub<Self> for Instant {
  type Output = Duration;

  #[inline]
  fn sub(self, rhs: Self) -> Self::Output {
    self.saturating_duration_since(rhs)
  }
}

#[cfg(verus_keep_ghost)]
#[verifier::external_type_specification]
pub struct ExAllocError(AllocError);

#[cfg(verus_keep_ghost)]
verus! {
impl TimeManager {
  pub closed spec fn wf(&self) -> bool {
    self.clock.wf()
      && self.clock.current_tick_spec() >= self.cached_now.nanos_spec() / 1_000_000u64
      && match self.state {
        TimeState::Paused { logical_ns } =>
          self.clock.current_tick_spec() >= logical_ns / 1_000_000u64,
        TimeState::Running { .. } => true,
      }
  }

  pub closed spec fn timers_view(&self) -> Map<TimerId, u64> {
    self.clock@
  }

  pub closed spec fn is_paused_spec(&self) -> bool {
    matches!(self.state, TimeState::Paused { .. })
  }

  pub closed spec fn is_empty_spec(&self) -> bool {
    self.clock@.dom().len() == 0
  }

  pub closed spec fn state_spec(&self) -> TimeState {
    self.state
  }

  pub closed spec fn cached_now_spec(&self) -> Instant {
    self.cached_now
  }

  pub closed spec fn current_tick_spec(&self) -> u64 {
    self.clock.current_tick_spec()
  }

  pub closed spec fn has_expired_spec(&self) -> bool {
    self.clock.has_expired_spec()
  }

  pub closed spec fn has_active_timer_spec(&self) -> bool {
    exists|id: TimerId| #[trigger] self.clock.is_active_spec(id)
  }

  pub closed spec fn is_active_timer_spec(&self, id: TimerId) -> bool {
    self.clock@.dom().contains(id) && self.clock.is_active_spec(id)
  }

  pub closed spec fn is_undelivered_timer_spec(&self, id: TimerId) -> bool {
    self.clock.is_undelivered_spec(id)
  }
}
}

#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub(crate) struct TimeManager {
  clock: Clock,
  state: TimeState,
  cached_now: Instant,
  _not_send: PhantomData<*const ()>,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl TimeManager {
  #[allow(clippy::question_mark)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        match ret {
          Ok(tm) => tm.wf()
            && tm.timers_view() =~= Map::empty()
            && tm.current_tick_spec() == 0
            && tm.cached_now_spec().nanos_spec() == 0
            && !tm.is_paused_spec(),
          Err(_) => true,
        },
    )
  )]
  pub(crate) fn with_capacity_in(
    capacity: usize,
    origin: Instant,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    let clock = match Clock::with_capacity_in(capacity, alloc) {
      Ok(c) => c,
      Err(e) => return Err(e),
    };
    Ok(Self {
      clock,
      state: TimeState::Running {
        base_raw_ns: origin.as_nanos(),
        base_logical_ns: 0,
      },
      cached_now: Instant::from_nanos(0),
      _not_send: PhantomData,
    })
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.cached_now_spec(),
    )
  )]
  #[inline]
  pub(crate) fn cached_now(&self) -> Instant {
    self.cached_now
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).timers_view() == old(self).timers_view(),
        final(self).state_spec() == old(self).state_spec(),
        final(self).is_paused_spec() == old(self).is_paused_spec(),
        ret == final(self).cached_now_spec(),
        ret.nanos_spec() == time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()),
        final(self).current_tick_spec() == (
          if time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()) / 1_000_000u64
            > old(self).current_tick_spec()
          {
            time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()) / 1_000_000u64
          } else {
            old(self).current_tick_spec()
          }
        ),
        forall|id: TimerId| #[trigger] old(self).is_undelivered_timer_spec(id)
          ==> final(self).is_undelivered_timer_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_undelivered_timer_spec(id)
          ==> old(self).is_undelivered_timer_spec(id) || old(self).is_active_timer_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_timer_spec(id)
          && ((final(self).current_tick_spec() < u64::MAX
            && old(self).timers_view()[id] <= final(self).current_tick_spec())
            || old(self).timers_view()[id] < final(self).current_tick_spec())
          ==> final(self).is_undelivered_timer_spec(id),
    )
  )]
  #[inline]
  pub(crate) fn sample(&mut self, raw_now: Instant) -> Instant {
    #[cfg(verus_keep_ghost)]
    proof! {
      self.clock.lemma_active_in_dom();
    }
    let logical_ns = sample_ns(self.state, raw_now.as_nanos());
    self.cached_now = Instant::from_nanos(logical_ns);
    self.clock.advance_to(logical_ns / NANOS_PER_MS);
    self.cached_now
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        (id as u32) < u32::MAX - 1,
      ensures
        final(self).wf(),
        final(self).state_spec() == old(self).state_spec(),
        final(self).is_paused_spec() == old(self).is_paused_spec(),
        final(self).current_tick_spec() >= old(self).current_tick_spec(),
        final(self).timers_view().dom().contains(id),
        final(self).timers_view()[id] >= final(self).current_tick_spec().saturating_add(1),
        dur_total_nanos(duration) > 0 ==> (
          final(self).timers_view()[id] as nat * 1_000_000nat
            >= (if final(self).cached_now_spec().nanos_spec() as nat + dur_total_nanos(duration) <= u64::MAX as nat {
              final(self).cached_now_spec().nanos_spec() as nat + dur_total_nanos(duration)
            } else {
              u64::MAX as nat
            })
        ),
        forall|other: TimerId| #[trigger] final(self).timers_view().dom().contains(other) && other != id
          ==> (other as u32) != (id as u32)
            && old(self).timers_view().dom().contains(other)
            && final(self).timers_view()[other] == old(self).timers_view()[other],
        forall|other: TimerId| #[trigger] old(self).timers_view().dom().contains(other) && (other as u32) != (id as u32)
          ==> final(self).timers_view().dom().contains(other)
            && final(self).timers_view()[other] == old(self).timers_view()[other],
    )
  )]
  pub(crate) fn schedule(
    &mut self,
    id: TimerId,
    raw_now: Instant,
    duration: Duration,
  ) {
    let now = self.sample(raw_now);
    let target_ns = now.saturating_add(duration).as_nanos();
    let target_ticks =
      if duration.as_secs() == 0 && duration.subsec_nanos() == 0 {
        self.clock.current_tick().saturating_add(1)
      } else {
        let ceil_ticks = match target_ns % NANOS_PER_MS {
          0 => target_ns / NANOS_PER_MS,
          _ => target_ns / NANOS_PER_MS + 1,
        };
        let min_ticks = self.clock.current_tick().saturating_add(1);
        if ceil_ticks >= min_ticks { ceil_ticks } else { min_ticks }
      };
    self.clock.schedule_at(id, target_ticks);
    assert!(self.clock.contains(id), "time: timer {id} was not scheduled");
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret == self.is_empty_spec(),
    )
  )]
  #[inline]
  pub(crate) fn is_empty(&self) -> bool {
    self.clock.is_empty()
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).timers_view() == old(self).timers_view(),
        final(self).state_spec() == old(self).state_spec(),
        final(self).is_paused_spec() == old(self).is_paused_spec(),
        final(self).current_tick_spec() >= old(self).current_tick_spec(),
        old(self).has_expired_spec() ==> (ret matches Some(dur) && dur_total_nanos(dur) == 0),
        !old(self).has_expired_spec() && !old(self).has_active_timer_spec() ==> ret.is_none(),
        !old(self).is_paused_spec() && old(self).has_active_timer_spec() ==> ret.is_some(),
        ret matches Some(dur) ==> (forall|id: TimerId| #[trigger] old(self).is_active_timer_spec(id)
          ==> old(self).timers_view().dom().contains(id)
            && dur_total_nanos(dur) <= (if old(self).timers_view()[id] > final(self).current_tick_spec() {
              (old(self).timers_view()[id] - final(self).current_tick_spec()) as nat
            } else {
              0nat
            }) * 1_000_000nat),
    )
  )]
  pub(crate) fn next_deadline(&mut self, raw_now: Instant) -> Option<Duration> {
    if self.clock.has_expired() {
      return Some(Duration::from_millis(0));
    }
    let deadline_ticks = self.clock.earliest_active_deadline()?;
    self.sample(raw_now);
    let now_ticks = self.clock.current_tick();
    if deadline_ticks <= now_ticks {
      Some(Duration::from_millis(0))
    } else if self.is_paused() {
      None
    } else {
      let dur = ticks_duration(deadline_ticks - now_ticks);
      #[cfg(verus_keep_ghost)]
      proof! {
        assert forall|id: TimerId| #[trigger] old(self).is_active_timer_spec(id)
          implies old(self).timers_view().dom().contains(id)
            && dur_total_nanos(dur) <= (if old(self).timers_view()[id] > self.current_tick_spec() {
              (old(self).timers_view()[id] - self.current_tick_spec()) as nat
            } else {
              0nat
            }) * 1_000_000nat
        by {
          assert(old(self).clock.is_active_spec(id));
          assert(deadline_ticks <= old(self).clock@[id]);
        };
      }
      Some(dur)
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).timers_view() == old(self).timers_view(),
        final(self).state_spec() == old(self).state_spec(),
        final(self).is_paused_spec() == old(self).is_paused_spec(),
        final(self).current_tick_spec() >= old(self).current_tick_spec(),
        old(self).is_empty_spec() ==> ret == timeout,
        !old(self).is_empty_spec() && old(self).has_expired_spec() ==> ret.is_some(),
        !old(self).is_empty_spec() && !old(self).is_paused_spec() && old(self).has_active_timer_spec()
          ==> ret.is_some(),
        !old(self).is_empty_spec() && !old(self).is_paused_spec()
          ==> (ret matches Some(res) ==> (forall|id: TimerId| #[trigger] old(self).is_active_timer_spec(id)
            ==> dur_total_nanos(res) <= (if old(self).timers_view()[id] > final(self).current_tick_spec() {
              (old(self).timers_view()[id] - final(self).current_tick_spec()) as nat
            } else {
              0nat
            }) * 1_000_000nat)),
        match (timeout, ret) {
          (Some(user), Some(res)) =>
            dur_total_nanos(res) <= dur_total_nanos(user),
          (Some(_), None) => false,
          _ => true,
        },
    )
  )]
  pub(crate) fn wait_timeout(
    &mut self,
    raw_now: Instant,
    timeout: Option<Duration>,
  ) -> Option<Duration> {
    if self.is_empty() {
      return timeout;
    }
    match (timeout, self.next_deadline(raw_now)) {
      (Some(user), Some(timer)) => {
        if user.as_secs() < timer.as_secs()
          || (user.as_secs() == timer.as_secs()
            && user.subsec_nanos() <= timer.subsec_nanos())
        {
          Some(user)
        } else {
          Some(timer)
        }
      }
      (Some(user), None) => Some(user),
      (None, Some(timer)) => Some(timer),
      (None, None) => None,
    }
  }

  #[cfg_attr(verus_keep_ghost, verifier::external)]
  pub(crate) fn poll_expired(
    &mut self,
    raw_now: Instant,
  ) -> impl Iterator<Item = TimerId> + '_ {
    if !self.is_empty() {
      self.sample(raw_now);
    }
    self.clock.poll_expired()
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).state_spec() == old(self).state_spec(),
        final(self).is_paused_spec() == old(self).is_paused_spec(),
        final(self).current_tick_spec() == old(self).current_tick_spec(),
        final(self).cached_now_spec() == old(self).cached_now_spec(),
        ret == old(self).timers_view().dom().contains(id),
        final(self).timers_view() =~= old(self).timers_view().remove(id),
        !final(self).is_undelivered_timer_spec(id),
        forall|other: TimerId| #[trigger] old(self).is_undelivered_timer_spec(other) && other != id
          ==> final(self).is_undelivered_timer_spec(other),
        forall|other: TimerId| #[trigger] final(self).is_undelivered_timer_spec(other)
          ==> other != id && old(self).is_undelivered_timer_spec(other),
    )
  )]
  #[inline]
  pub(crate) fn remove(&mut self, id: TimerId) -> bool {
    self.clock.remove(id)
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).timers_view() == old(self).timers_view(),
        final(self).is_paused_spec(),
        final(self).current_tick_spec() >= old(self).current_tick_spec(),
        final(self).cached_now_spec().nanos_spec()
          == time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()),
        forall|t: u64| #[trigger] time_state::spec_sample_ns(final(self).state_spec(), t)
          == time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()),
    )
  )]
  pub(crate) fn pause(&mut self, raw_now: Instant) {
    let _ = self.sample(raw_now);
    self.state = pause_state(self.state, raw_now.as_nanos());
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).timers_view() == old(self).timers_view(),
        !final(self).is_paused_spec(),
        time_state::spec_sample_ns(final(self).state_spec(), raw_now.nanos_spec())
          == time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()),
    )
  )]
  pub(crate) fn resume(&mut self, raw_now: Instant) {
    self.state = resume_state(self.state, raw_now.as_nanos());
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.is_paused_spec(),
    )
  )]
  #[inline]
  pub(crate) fn is_paused(&self) -> bool {
    matches!(self.state, TimeState::Paused { .. })
  }

  #[allow(clippy::cast_lossless)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).timers_view() == old(self).timers_view(),
        final(self).is_paused_spec() == old(self).is_paused_spec(),
        final(self).cached_now_spec().nanos_spec() as nat == (
          if time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()) as nat
            + dur_total_nanos(duration) <= u64::MAX as nat
          {
            time_state::spec_sample_ns(old(self).state_spec(), raw_now.nanos_spec()) as nat
              + dur_total_nanos(duration)
          } else {
            u64::MAX as nat
          }
        ),
        final(self).current_tick_spec() == (
          if final(self).cached_now_spec().nanos_spec() / 1_000_000u64 > old(self).current_tick_spec() {
            final(self).cached_now_spec().nanos_spec() / 1_000_000u64
          } else {
            old(self).current_tick_spec()
          }
        ),
        forall|id: TimerId| #[trigger] old(self).is_undelivered_timer_spec(id)
          ==> final(self).is_undelivered_timer_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_undelivered_timer_spec(id)
          ==> old(self).is_undelivered_timer_spec(id) || old(self).is_active_timer_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_timer_spec(id)
          && ((final(self).current_tick_spec() < u64::MAX
            && old(self).timers_view()[id] <= final(self).current_tick_spec())
            || old(self).timers_view()[id] < final(self).current_tick_spec())
          ==> final(self).is_undelivered_timer_spec(id),
    )
  )]
  pub(crate) fn advance(&mut self, raw_now: Instant, duration: Duration) {
    #[cfg(verus_keep_ghost)]
    proof! {
      self.clock.lemma_active_in_dom();
    }
    let dur_ns = duration.as_nanos();
    let add_ns =
      if dur_ns <= u64::MAX as u128 { dur_ns as u64 } else { u64::MAX };
    let next_state = advance_state(self.state, raw_now.as_nanos(), add_ns);
    let logical_ns = sample_ns(next_state, raw_now.as_nanos());
    self.state = next_state;
    self.cached_now = Instant::from_nanos(logical_ns);
    self.clock.advance_to(logical_ns / NANOS_PER_MS);
  }
}

#[cfg(test)]
mod unit_tests {
  use super::*;

  #[test]
  fn instant_and_time_manager_track_running_and_paused_time() {
    let mut tm = TimeManager::with_capacity_in(
      16,
      Instant::from_nanos(1_000),
      crate::alloc::test_alloc(),
    )
    .unwrap();
    assert!(tm.is_empty());
    assert_eq!(tm.cached_now(), Instant::ZERO);
    assert_eq!(
      tm.wait_timeout(
        Instant::from_nanos(1_000),
        Some(Duration::from_millis(9))
      ),
      Some(Duration::from_millis(9))
    );
    assert_eq!(tm.next_deadline(Instant::from_nanos(1_000)), None);

    assert_eq!(
      tm.sample(Instant::from_nanos(5_000_000 + 1_000)).as_nanos(),
      5_000_000
    );
    assert_eq!(tm.cached_now().as_nanos(), 5_000_000);

    tm.schedule(
      1,
      Instant::from_nanos(5_000_000 + 1_000),
      Duration::from_millis(10),
    );
    assert!(!tm.is_empty());
    assert_eq!(
      tm.wait_timeout(Instant::from_nanos(5_000_000 + 1_000), None),
      Some(Duration::from_millis(10))
    );
    assert_eq!(
      tm.wait_timeout(
        Instant::from_nanos(5_000_000 + 1_000),
        Some(Duration::from_millis(3))
      ),
      Some(Duration::from_millis(3))
    );
    assert!(
      tm.poll_expired(Instant::from_nanos(10_000_000 + 1_000)).next().is_none()
    );

    tm.pause(Instant::from_nanos(10_000_000 + 1_000));
    assert!(tm.is_paused());
    assert_eq!(tm.next_deadline(Instant::from_nanos(99_000_000)), None);
    assert!(tm.poll_expired(Instant::from_nanos(99_000_000)).next().is_none());

    tm.advance(Instant::from_nanos(99_000_000), Duration::from_millis(5));
    assert_eq!(
      tm.next_deadline(Instant::from_nanos(99_000_000)),
      Some(Duration::ZERO)
    );
    let fired: alloc_crate::vec::Vec<_> =
      tm.poll_expired(Instant::from_nanos(99_000_000)).collect();
    assert_eq!(fired, alloc_crate::vec![1]);

    tm.resume(Instant::from_nanos(100_000_000));
    assert!(!tm.is_paused());
    tm.advance(Instant::from_nanos(101_000_000), Duration::from_millis(2));
    assert_eq!(
      tm.sample(Instant::from_nanos(102_000_000)).as_nanos(),
      19_000_000
    );
    tm.schedule(2, Instant::from_nanos(102_000_000), Duration::ZERO);
    assert!(tm.remove(2));
    assert!(!tm.remove(2));

    tm.schedule(3, Instant::from_nanos(102_000_000), Duration::from_millis(4));
    let fired3: alloc_crate::vec::Vec<_> =
      tm.poll_expired(Instant::from_nanos(110_000_000)).collect();
    assert_eq!(fired3, alloc_crate::vec![3]);
  }

  #[test]
  fn public_pause_advance_and_resume_drive_lio_clock() {
    let lio = crate::Lio::new_with_backend(
      crate::backend::testing::ScriptedBackend::new(),
      4,
    )
    .unwrap();
    pause(&lio);
    lio.run_timeout(Duration::from_millis(10)).unwrap();
    assert_eq!(lio.now(), Instant::ZERO);
    advance(&lio, Duration::from_millis(25));
    assert_eq!(lio.now(), Instant::from_nanos(25_000_000));
    resume(&lio);
    lio.run_timeout(Duration::from_millis(10)).unwrap();
    assert_eq!(lio.now(), Instant::from_nanos(35_000_000));
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn instant_ord_add_sub_roundtrip() {
    let a_ns: u64 = kani::any();
    let d_ns: u64 = kani::any();
    kani::assume(a_ns < 1_000_000_000 && d_ns < 1_000_000_000);

    let a = Instant::from_nanos(a_ns);
    let dur = Duration::from_nanos(d_ns);
    let b = a + dur;
    assert!(a <= b);
    assert_eq!(b - a, dur);
  }

  #[kani::proof]
  #[kani::unwind(4)]
  fn time_manager_schedule_pause_resume_and_remove() {
    let Ok(mut tm) = TimeManager::with_capacity_in(
      2,
      Instant::ZERO,
      crate::alloc::test_alloc(),
    ) else {
      return;
    };
    tm.schedule(0, Instant::ZERO, Duration::from_millis(2));
    assert!(!tm.is_empty());

    tm.pause(Instant::ZERO);
    assert!(tm.is_paused());
    assert_eq!(tm.next_deadline(Instant::from_nanos(10_000_000)), None);

    assert!(tm.remove(0));
    assert!(!tm.remove(0));
    assert!(tm.is_empty());

    tm.resume(Instant::ZERO);
    assert!(!tm.is_paused());
  }
}
