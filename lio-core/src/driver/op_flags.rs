#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbandonDecision {
  pub new_cancelled: bool,
  pub send_cancel: bool,
  pub release_now: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelDecision {
  NoOp,
  SendBackendCancel,
  ImmediateCancel,
}

#[cfg(verus_keep_ghost)]
verus! {
pub open spec fn decide_abandon_spec(
  in_backend: bool,
  cancelled: bool,
) -> AbandonDecision {
  if in_backend {
    AbandonDecision {
      new_cancelled: true,
      send_cancel: !cancelled,
      release_now: false,
    }
  } else {
    AbandonDecision {
      new_cancelled: cancelled,
      send_cancel: false,
      release_now: true,
    }
  }
}

pub open spec fn decide_single_cancel_spec(
  in_backend: bool,
  cancelled: bool,
  already_done: bool,
) -> CancelDecision {
  if cancelled || already_done {
    CancelDecision::NoOp
  } else if in_backend {
    CancelDecision::SendBackendCancel
  } else {
    CancelDecision::ImmediateCancel
  }
}

proof fn lemma_abandon_makes_subsequent_abandon_not_send_cancel(
  in_backend: bool,
  cancelled: bool,
)
  ensures
    in_backend ==> !decide_abandon_spec(
      in_backend,
      decide_abandon_spec(in_backend, cancelled).new_cancelled,
    ).send_cancel,
    in_backend ==> decide_single_cancel_spec(
      in_backend,
      decide_abandon_spec(in_backend, cancelled).new_cancelled,
      false,
    ) == CancelDecision::NoOp,
{
}
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == decide_abandon_spec(in_backend, cancelled),
      in_backend ==> !res.release_now,
      !in_backend ==> res.release_now,
      res.send_cancel == (in_backend && !cancelled),
      in_backend ==> res.new_cancelled,
      !in_backend ==> res.new_cancelled == cancelled,
  )
)]
pub const fn decide_abandon(
  in_backend: bool,
  cancelled: bool,
) -> AbandonDecision {
  if in_backend {
    AbandonDecision {
      new_cancelled: true,
      send_cancel: !cancelled,
      release_now: false,
    }
  } else {
    AbandonDecision {
      new_cancelled: cancelled,
      send_cancel: false,
      release_now: true,
    }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == decide_single_cancel_spec(in_backend, cancelled, already_done),
      (cancelled || already_done) ==> res == CancelDecision::NoOp,
      (!cancelled && !already_done && in_backend) ==> res == CancelDecision::SendBackendCancel,
      (!cancelled && !already_done && !in_backend) ==> res == CancelDecision::ImmediateCancel,
  )
)]
pub const fn decide_single_cancel(
  in_backend: bool,
  cancelled: bool,
  already_done: bool,
) -> CancelDecision {
  if cancelled || already_done {
    CancelDecision::NoOp
  } else if in_backend {
    CancelDecision::SendBackendCancel
  } else {
    CancelDecision::ImmediateCancel
  }
}

#[allow(clippy::cast_lossless, clippy::manual_let_else)]
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(ret =>
    ensures
      match ret {
        Ok(total) => total > 0 && total == (buf_size as int) * (count as int),
        Err(_) => (buf_size as int) * (count as int) == 0
          || (buf_size as int) * (count as int) > usize::MAX as int,
      },
  )
)]
pub fn validate_buf_group_layout(
  buf_size: u32,
  count: u16,
) -> crate::error::Result<usize> {
  let total = match (buf_size as usize).checked_mul(count as usize) {
    Some(v) => v,
    None => {
      return Err(crate::error::Error::new(
        crate::error::ErrorKind::InvalidInput,
      ));
    }
  };
  if total == 0 {
    return Err(crate::error::Error::with_reason(
      crate::error::ErrorKind::InvalidInput,
      crate::error::Reason::EmptyBuffer,
    ));
  }
  Ok(total)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(ret =>
    ensures
      ret.is_ok() <==> (buf_id < count && bytes <= buf_size as usize),
  )
)]
pub fn validate_buf_resolve(
  buf_id: u16,
  count: u16,
  bytes: usize,
  buf_size: u32,
) -> crate::error::Result<()> {
  if buf_id >= count || bytes > buf_size as usize {
    return Err(crate::error::Error::new(crate::error::ErrorKind::InvalidData));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::error::{ErrorKind, Reason};

  #[test]
  fn buf_group_layout_and_resolve_validation() {
    assert_eq!(validate_buf_group_layout(64, 4).unwrap(), 256);
    assert_eq!(
      validate_buf_group_layout(0, 4).unwrap_err(),
      crate::error::Error::with_reason(
        ErrorKind::InvalidInput,
        Reason::EmptyBuffer,
      )
    );
    assert_eq!(
      validate_buf_group_layout(64, 0).unwrap_err(),
      crate::error::Error::with_reason(
        ErrorKind::InvalidInput,
        Reason::EmptyBuffer,
      )
    );
    assert!(validate_buf_resolve(0, 4, 64, 64).is_ok());
    assert!(validate_buf_resolve(4, 4, 0, 64).is_err());
    assert!(validate_buf_resolve(0, 4, 65, 64).is_err());
  }
}
