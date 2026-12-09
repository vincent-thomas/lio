#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpDatagramAction {
  RetryUdp,
  Accept,
  FallbackTcp,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      !valid_answer ==> res == UdpDatagramAction::RetryUdp,
      valid_answer && !truncated ==> res == UdpDatagramAction::Accept,
      valid_answer && truncated ==> res == UdpDatagramAction::FallbackTcp,
  )
)]
pub const fn decide_udp_datagram(
  valid_answer: bool,
  truncated: bool,
) -> UdpDatagramAction {
  if !valid_answer {
    UdpDatagramAction::RetryUdp
  } else if !truncated {
    UdpDatagramAction::Accept
  } else {
    UdpDatagramAction::FallbackTcp
  }
}
