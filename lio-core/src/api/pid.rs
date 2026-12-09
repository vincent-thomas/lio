#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pid(i64);

impl Pid {
  #[inline]
  pub const fn from_raw(raw: i64) -> Self {
    Self(raw)
  }

  #[inline]
  pub const fn as_raw(self) -> i64 {
    self.0
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn pid_roundtrip() {
    let raw: i64 = kani::any();
    assert_eq!(Pid::from_raw(raw).as_raw(), raw);
  }
}
