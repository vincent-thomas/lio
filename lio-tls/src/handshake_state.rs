#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandshakeStep {
  Complete,
  UnexpectedEof,
  ReadMore,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      !is_handshaking ==> res == HandshakeStep::Complete,
      is_handshaking && !wants_read ==> res == HandshakeStep::UnexpectedEof,
      is_handshaking && wants_read ==> res == HandshakeStep::ReadMore,
  )
)]
pub const fn decide_handshake_step(
  is_handshaking: bool,
  wants_read: bool,
) -> HandshakeStep {
  if !is_handshaking {
    HandshakeStep::Complete
  } else if !wants_read {
    HandshakeStep::UnexpectedEof
  } else {
    HandshakeStep::ReadMore
  }
}
