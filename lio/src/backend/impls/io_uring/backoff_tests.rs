//! The backoff from tries on the calling thread (`Backoff`).

use super::Backoff;

/// Makes one `attempt` that returns `result`, and says whether it ran.
fn ran(backoff: &mut Backoff, result: Option<()>) -> bool {
  let mut ran = false;
  let _ = backoff.attempt(|| {
    ran = true;
    result
  });
  ran
}

#[test]
fn tries_every_time_while_tries_work() {
  let mut backoff = Backoff::default();
  for _ in 0..1000 {
    assert_eq!(backoff.attempt(|| Some(1)), Some(1));
  }
}

#[test]
fn failures_double_the_tries_left_out() {
  let mut backoff = Backoff::default();
  let mut gaps = Vec::new();
  let mut since = 0;
  while gaps.len() < 9 {
    if ran(&mut backoff, None) {
      gaps.push(since);
      since = 0;
    } else {
      since += 1;
    }
  }
  // The first try is made at once; then 1, 2, 4, ... are left out, up to
  // the cap.
  assert_eq!(gaps, [0, 1, 2, 4, 8, 16, 32, 64, 64]);
}

#[test]
fn one_try_that_works_makes_them_all_again() {
  let mut backoff = Backoff::default();
  // Fail until 64 tries are left out after each one.
  for _ in 0..200 {
    ran(&mut backoff, None);
  }
  // Wait out the gap to the next try, and let that one work.
  while !ran(&mut backoff, Some(())) {}
  for _ in 0..100 {
    assert_eq!(backoff.attempt(|| Some(2)), Some(2));
  }
  // A failure now leaves out one try, not 64.
  assert!(ran(&mut backoff, None));
  assert!(!ran(&mut backoff, Some(())));
  assert!(ran(&mut backoff, Some(())));
}

#[test]
fn a_try_left_out_is_not_run_and_reports_nothing() {
  let mut backoff = Backoff::default();
  assert!(ran(&mut backoff, None));
  let mut ran = false;
  let result = backoff.attempt(|| {
    ran = true;
    Some(())
  });
  assert!(!ran);
  assert_eq!(result, None);
}
