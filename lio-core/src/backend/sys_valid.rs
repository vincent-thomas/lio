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
