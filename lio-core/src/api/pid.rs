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
