#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SourceTag {
  None = 0,
  Os = 1,
  Reason = 2,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ErrorSource {
  pub tag: SourceTag,
  pub reason: u8,
  pub os_code: i32,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.tag == SourceTag::None,
      res.reason == 0,
      res.os_code == 0,
  )
)]
pub const fn source_none() -> ErrorSource {
  ErrorSource { tag: SourceTag::None, reason: 0, os_code: 0 }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      code == 0 ==> (res.tag == SourceTag::None && res.os_code == 0),
      code != 0 ==> (res.tag == SourceTag::Os && res.os_code == code),
      res.reason == 0,
  )
)]
pub const fn source_from_os(code: i32) -> ErrorSource {
  if code != 0 {
    ErrorSource { tag: SourceTag::Os, reason: 0, os_code: code }
  } else {
    source_none()
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.tag == SourceTag::Reason,
      res.reason == reason,
      res.os_code == 0,
  )
)]
pub const fn source_from_reason(reason: u8) -> ErrorSource {
  ErrorSource { tag: SourceTag::Reason, reason, os_code: 0 }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (src.tag == SourceTag::Os) ==> res == Some(src.os_code),
      (src.tag != SourceTag::Os) ==> res == None::<i32>,
  )
)]
pub const fn raw_os_code(src: ErrorSource) -> Option<i32> {
  if matches!(src.tag, SourceTag::Os) { Some(src.os_code) } else { None }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (src.tag == SourceTag::Reason) ==> res == Some(src.reason),
      (src.tag != SourceTag::Reason) ==> res == None::<u8>,
  )
)]
pub const fn raw_reason_code(src: ErrorSource) -> Option<u8> {
  if matches!(src.tag, SourceTag::Reason) { Some(src.reason) } else { None }
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_os_and_reason_mutually_exclusive(src: ErrorSource) {
  let os = raw_os_code(src);
  let r = raw_reason_code(src);
  assert(!(os.is_some() && r.is_some()));
}
}
