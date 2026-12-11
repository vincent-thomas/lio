#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const FILE_OFFSET_MAX: u64 = i64::MAX as u64;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const NANOS_PER_SEC: u32 = 1_000_000_000;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const UNIX_PATH_BUF_LEN: usize = 108;

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res <= UNIX_PATH_BUF_LEN,
      (len as usize) <= UNIX_PATH_BUF_LEN ==> res == len as usize,
      (len as usize) > UNIX_PATH_BUF_LEN ==> res == UNIX_PATH_BUF_LEN,
  )
)]
pub const fn clamp_unix_path_len(len: u8) -> usize {
  let n = len as usize;
  if n <= UNIX_PATH_BUF_LEN { n } else { UNIX_PATH_BUF_LEN }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      match offset {
        Some(off) => res == (off <= FILE_OFFSET_MAX),
        None => res,
      }
  )
)]
pub const fn is_valid_file_offset_raw(offset: Option<u64>) -> bool {
  match offset {
    Some(off) => off <= FILE_OFFSET_MAX,
    None => true,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == (nanos < NANOS_PER_SEC),
  )
)]
pub const fn is_valid_file_time_nanos(nanos: u32) -> bool {
  nanos < NANOS_PER_SEC
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_file_offset_timestamp_and_unix_path_bounds(
  offset: u64,
  nanos: u32,
  path_len: u8,
) {
  let none_ok = is_valid_file_offset_raw(None);
  let max_ok = is_valid_file_offset_raw(Some(u64::MAX));
  let off_ok = is_valid_file_offset_raw(Some(offset));
  assert(none_ok);
  assert(!max_ok);
  assert(off_ok == (offset <= FILE_OFFSET_MAX));

  let boundary_ok = is_valid_file_time_nanos(NANOS_PER_SEC);
  let nanos_ok = is_valid_file_time_nanos(nanos);
  assert(!boundary_ok);
  assert(nanos_ok == (nanos < NANOS_PER_SEC));

  let clamped = clamp_unix_path_len(path_len);
  assert(clamped <= UNIX_PATH_BUF_LEN);
}
}
