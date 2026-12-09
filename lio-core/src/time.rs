//! Monotonic driver [`Instant`] and hierarchical timer wheel.

mod clock;

use core::alloc::AllocError;
use core::marker::PhantomData;
use core::ops::{Add, Sub};
use core::time::Duration;

use crate::alloc::AllocHandle;
#[doc(hidden)]
pub use clock::{Clock, TimerId};
use clock::{TICK_MS, ticks_duration};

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

const NANOS_PER_MS: u64 = 1_000_000;
const NANOS_PER_SEC: u64 = 1_000_000_000;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Instant(u64);

impl Instant {
  pub const ZERO: Self = Self(0);

  #[inline]
  pub const fn from_nanos(nanos: u64) -> Self {
    Self(nanos)
  }

  #[inline]
  pub const fn as_nanos(self) -> u64 {
    self.0
  }

  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Option<Duration>| res.is_some() == (self.0 >= earlier.0)))]
  pub const fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
    match self.0.checked_sub(earlier.0) {
      Some(ns) => Some(Duration::from_nanos(ns)),
      None => None,
    }
  }

  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Duration| (self.0 <= earlier.0) == res.is_zero()))]
  pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
    Duration::from_nanos(self.0.saturating_sub(earlier.0))
  }

  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Option<Self>| match res { Some(out) => out.0 >= self.0, None => true }))]
  pub const fn checked_add(self, duration: Duration) -> Option<Self> {
    let add_ns = duration.as_nanos();
    if add_ns > u64::MAX as u128 {
      return None;
    }
    match self.0.checked_add(add_ns as u64) {
      Some(ns) => Some(Self(ns)),
      None => None,
    }
  }

  #[inline]
  #[cfg_attr(kani, kani::ensures(|res: &Self| res.0 >= self.0))]
  pub const fn saturating_add(self, duration: Duration) -> Self {
    match self.checked_add(duration) {
      Some(ns) => ns,
      None => Self(u64::MAX),
    }
  }

  #[inline]
  pub const fn remaining(self, now: Self) -> Duration {
    self.saturating_duration_since(now)
  }

  #[inline]
  pub fn from_duration(duration: Duration) -> Self {
    let secs = duration.as_secs().saturating_mul(NANOS_PER_SEC);
    Self(secs.saturating_add(u64::from(duration.subsec_nanos())))
  }
}

impl Add<Duration> for Instant {
  type Output = Self;

  #[inline]
  fn add(self, rhs: Duration) -> Self::Output {
    self.saturating_add(rhs)
  }
}

impl Sub<Self> for Instant {
  type Output = Duration;

  #[inline]
  fn sub(self, rhs: Self) -> Self::Output {
    self.saturating_duration_since(rhs)
  }
}

#[derive(Debug)]
pub(crate) struct TimeManager {
  clock: Clock,
  state: TimeState,
  cached_now: Instant,
  _not_send: PhantomData<*const ()>,
}

#[derive(Debug, Clone, Copy)]
enum TimeState {
  Running { base_raw_ns: u64, base_logical_ns: u64 },
  Paused { logical_ns: u64 },
}

impl TimeManager {
  pub(crate) fn with_capacity_in(
    capacity: usize,
    origin: Instant,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    Ok(Self {
      clock: Clock::with_capacity_in(capacity, alloc)?,
      state: TimeState::Running {
        base_raw_ns: origin.as_nanos(),
        base_logical_ns: 0,
      },
      cached_now: Instant::ZERO,
      _not_send: PhantomData,
    })
  }

  #[inline]
  pub(crate) fn cached_now(&self) -> Instant {
    self.cached_now
  }

  #[inline]
  pub(crate) fn sample(&mut self, raw_now: Instant) -> Instant {
    const { assert!(TICK_MS == 1) };
    let logical_ns = match self.state {
      TimeState::Running { base_raw_ns, base_logical_ns } => base_logical_ns
        .saturating_add(raw_now.as_nanos().saturating_sub(base_raw_ns)),
      TimeState::Paused { logical_ns } => logical_ns,
    };
    self.cached_now = Instant::from_nanos(logical_ns);
    self.clock.advance_to(logical_ns / NANOS_PER_MS);
    self.cached_now
  }

  pub(crate) fn schedule(
    &mut self,
    id: TimerId,
    raw_now: Instant,
    duration: Duration,
  ) {
    let now = self.sample(raw_now);
    let target_ns = now.saturating_add(duration).as_nanos();
    let target_ticks = if duration.is_zero() {
      self.clock.current_tick().saturating_add(1)
    } else {
      target_ns
        .div_ceil(NANOS_PER_MS)
        .max(self.clock.current_tick().saturating_add(1))
    };
    self.clock.schedule_at(id, target_ticks);
    assert!(self.clock.contains(id), "time: timer {id} was not scheduled");
  }

  #[inline]
  pub(crate) fn is_empty(&self) -> bool {
    self.clock.is_empty()
  }

  pub(crate) fn next_deadline(&mut self, raw_now: Instant) -> Option<Duration> {
    if self.clock.has_expired() {
      return Some(Duration::ZERO);
    }
    let deadline_ticks = self.clock.earliest_active_deadline()?;
    self.sample(raw_now);
    let now_ticks = self.clock.current_tick();
    if deadline_ticks <= now_ticks {
      Some(Duration::ZERO)
    } else if self.is_paused() {
      None
    } else {
      Some(ticks_duration(deadline_ticks - now_ticks))
    }
  }

  pub(crate) fn wait_timeout(
    &mut self,
    raw_now: Instant,
    timeout: Option<Duration>,
  ) -> Option<Duration> {
    if self.is_empty() {
      return timeout;
    }
    match (timeout, self.next_deadline(raw_now)) {
      (Some(user), Some(timer)) => Some(user.min(timer)),
      (user, timer) => user.or(timer),
    }
  }

  pub(crate) fn poll_expired(
    &mut self,
    raw_now: Instant,
  ) -> impl Iterator<Item = TimerId> + '_ {
    if !self.is_empty() {
      self.sample(raw_now);
    }
    self.clock.poll_expired()
  }

  #[inline]
  pub(crate) fn remove(&mut self, id: TimerId) -> bool {
    self.clock.remove(id)
  }

  pub(crate) fn pause(&mut self, raw_now: Instant) {
    let now = self.sample(raw_now);
    self.state = TimeState::Paused { logical_ns: now.as_nanos() };
  }

  pub(crate) fn resume(&mut self, raw_now: Instant) {
    if let TimeState::Paused { logical_ns } = self.state {
      self.state = TimeState::Running {
        base_raw_ns: raw_now.as_nanos(),
        base_logical_ns: logical_ns,
      };
    }
  }

  #[inline]
  pub(crate) fn is_paused(&self) -> bool {
    matches!(self.state, TimeState::Paused { .. })
  }

  pub(crate) fn advance(&mut self, raw_now: Instant, duration: Duration) {
    let next = self.sample(raw_now).saturating_add(duration);
    match &mut self.state {
      TimeState::Paused { logical_ns } => *logical_ns = next.as_nanos(),
      TimeState::Running { base_raw_ns, base_logical_ns } => {
        *base_raw_ns = raw_now.as_nanos();
        *base_logical_ns = next.as_nanos();
      }
    }
    self.sample(raw_now);
  }
}

#[cfg(test)]
mod unit_tests {
  use super::*;

  #[test]
  fn instant_arithmetic_and_saturation() {
    let t10 = Instant::from_nanos(10);
    let t25 = Instant::from_nanos(25);
    assert_eq!(t10.as_nanos(), 10);
    assert_eq!(t25.checked_duration_since(t10), Some(Duration::from_nanos(15)));
    assert_eq!(t10.checked_duration_since(t10), Some(Duration::ZERO));
    assert_eq!(t10.checked_duration_since(t25), None);
    assert_eq!(t10.saturating_duration_since(t25), Duration::ZERO);
    assert_eq!(t25 - t10, Duration::from_nanos(15));
    assert_eq!(t25.remaining(t10), Duration::from_nanos(15));
    assert_eq!(t10.remaining(t25), Duration::ZERO);

    assert_eq!(
      t10.checked_add(Duration::from_nanos(5)),
      Some(Instant::from_nanos(15))
    );
    assert_eq!(
      Instant::from_nanos(u64::MAX).checked_add(Duration::from_nanos(1)),
      None
    );
    assert_eq!(
      Instant::ZERO.checked_add(Duration::from_nanos(u64::MAX)),
      Some(Instant::from_nanos(u64::MAX))
    );
    assert_eq!(t10.checked_add(Duration::new(1 << 35, 0)), None);
    assert_eq!(t10.checked_add(Duration::MAX), None);
    assert_eq!(t10 + Duration::from_nanos(5), Instant::from_nanos(15));
    assert_eq!(
      t10.saturating_add(Duration::new(1 << 35, 0)),
      Instant::from_nanos(u64::MAX)
    );
    assert_eq!(
      t10.saturating_add(Duration::MAX),
      Instant::from_nanos(u64::MAX)
    );
    assert_eq!(
      Instant::from_duration(Duration::new(2, 345)),
      Instant::from_nanos(2_000_000_345)
    );
  }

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
  fn instant_checked_duration_since_defined() {
    let a: u64 = kani::any();
    let b: u64 = kani::any();
    let ia = Instant::from_nanos(a);
    let ib = Instant::from_nanos(b);
    assert_eq!(ia.checked_duration_since(ib).is_some(), a >= b);
  }

  #[kani::proof]
  fn instant_saturating_add_monotonic() {
    let ns: u64 = kani::any();
    let secs: u64 = kani::any();
    let subsec: u32 = kani::any();
    kani::assume(subsec < 1_000_000_000);
    let instant = Instant::from_nanos(ns);
    let dur = Duration::new(secs, subsec);
    assert!(instant.saturating_add(dur) >= instant);
  }

  #[kani::proof_for_contract(Instant::checked_duration_since)]
  fn verify_checked_duration_since_contract() {
    let a = Instant::from_nanos(kani::any());
    let b = Instant::from_nanos(kani::any());
    let _ = a.checked_duration_since(b);
  }

  #[kani::proof_for_contract(Instant::saturating_duration_since)]
  fn verify_saturating_duration_since_contract() {
    let a = Instant::from_nanos(kani::any());
    let b = Instant::from_nanos(kani::any());
    let _ = a.saturating_duration_since(b);
  }

  #[kani::proof_for_contract(Instant::checked_add)]
  fn verify_checked_add_contract() {
    let instant = Instant::from_nanos(kani::any());
    let secs: u64 = kani::any();
    let subsec: u32 = kani::any();
    kani::assume(subsec < 1_000_000_000);
    let _ = instant.checked_add(Duration::new(secs, subsec));
  }

  #[kani::proof_for_contract(Instant::saturating_add)]
  fn verify_saturating_add_contract() {
    let instant = Instant::from_nanos(kani::any());
    let secs: u64 = kani::any();
    let subsec: u32 = kani::any();
    kani::assume(subsec < 1_000_000_000);
    let _ = instant.saturating_add(Duration::new(secs, subsec));
  }
}
