#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      raw >= -(i32::MAX as isize),
    ensures
      raw >= 0 ==> res == Ok::<usize, i32>(raw as usize),
      raw < 0 ==> res == Err::<usize, i32>((-(raw as int)) as i32),
  )
)]
pub const fn decode_raw_errno(raw: isize) -> Result<usize, i32> {
  if raw >= 0 { Ok(raw as usize) } else { Err((-raw) as i32) }
}
