#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const MAX_JUMPS: u8 = 64;
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const MAX_WIRE_LEN: usize = 255;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireNameError {
  TruncatedName,
  TruncatedPointer,
  PointerOutOfBounds,
  PointerLoop,
  InvalidLabelHeader,
  TruncatedLabel,
  NameTooLong,
}

impl WireNameError {
  #[cfg(not(verus_keep_ghost))]
  pub(crate) const fn message(self) -> &'static str {
    match self {
      Self::TruncatedName => "truncated domain name",
      Self::TruncatedPointer => "truncated compression pointer",
      Self::PointerOutOfBounds => "compression pointer out of bounds",
      Self::PointerLoop => "compression pointer loop",
      Self::InvalidLabelHeader => "invalid label header",
      Self::TruncatedLabel => "truncated label",
      Self::NameTooLong => "domain name exceeds 255 bytes",
    }
  }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireNameSpan {
  pub next_offset: usize,
  pub wire_len: usize,
  pub label_count: usize,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      jumps <= MAX_JUMPS,
      1 <= wire_len <= MAX_WIRE_LEN,
      label_count < wire_len,
      jumped ==> (offset < next_offset && next_offset <= packet.len()),
      !jumped ==> next_offset == offset,
      !jumped ==> pos >= offset,
    ensures
      match res {
        Ok(out) => {
          offset < out.next_offset
            && out.next_offset <= packet.len()
            && 1 <= out.wire_len
            && out.wire_len <= MAX_WIRE_LEN
            && out.label_count < out.wire_len
        }
        Err(_) => true,
      },
    decreases
      (MAX_JUMPS as int - jumps as int),
      (MAX_WIRE_LEN as int - wire_len as int),
  )
)]
#[allow(clippy::too_many_arguments, clippy::only_used_in_recursion)]
fn scan_name_step(
  packet: &[u8],
  offset: usize,
  pos: usize,
  next_offset: usize,
  jumped: bool,
  jumps: u8,
  wire_len: usize,
  label_count: usize,
) -> Result<WireNameSpan, WireNameError> {
  if pos >= packet.len() {
    return Err(WireNameError::TruncatedName);
  }
  let len: u8 = packet[pos];
  if len == 0 {
    let final_offset = if jumped { next_offset } else { pos + 1 };
    return Ok(WireNameSpan {
      next_offset: final_offset,
      wire_len,
      label_count,
    });
  }
  if (len & 0xC0) == 0xC0 {
    if pos + 1 >= packet.len() {
      return Err(WireNameError::TruncatedPointer);
    }
    let hi: u16 = u16::from(len & 0x3F);
    let lo: u16 = u16::from(packet[pos + 1]);
    let ptr: usize = usize::from((hi << 8) | lo);
    if ptr >= packet.len() {
      return Err(WireNameError::PointerOutOfBounds);
    }
    if jumps >= MAX_JUMPS {
      return Err(WireNameError::PointerLoop);
    }
    let new_next = if jumped { next_offset } else { pos + 2 };
    return scan_name_step(
      packet,
      offset,
      ptr,
      new_next,
      true,
      jumps + 1,
      wire_len,
      label_count,
    );
  }
  if (len & 0xC0) != 0 {
    return Err(WireNameError::InvalidLabelHeader);
  }
  let label_len: usize = usize::from(len);
  if label_len > packet.len() - pos - 1 {
    return Err(WireNameError::TruncatedLabel);
  }
  let step: usize = 1 + label_len;
  if step > MAX_WIRE_LEN - wire_len {
    return Err(WireNameError::NameTooLong);
  }
  scan_name_step(
    packet,
    offset,
    pos + step,
    next_offset,
    jumped,
    jumps,
    wire_len + step,
    label_count + 1,
  )
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      match res {
        Ok(out) => {
          offset < out.next_offset
            && out.next_offset <= packet.len()
            && 1 <= out.wire_len
            && out.wire_len <= MAX_WIRE_LEN
            && out.label_count < out.wire_len
        }
        Err(_) => true,
      }
  )
)]
pub fn scan_name_wire(
  packet: &[u8],
  offset: usize,
) -> Result<WireNameSpan, WireNameError> {
  scan_name_step(packet, offset, offset, offset, false, 0, 1, 0)
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireHeader {
  pub id: u16,
  pub flags: u16,
  pub qd: u16,
  pub an: u16,
  pub ns: u16,
  pub ar: u16,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.is_some() == (packet.len() >= 12),
      match res {
        Some(h) => {
          h.id == ((packet[0] as u16) << 8) | (packet[1] as u16)
            && h.flags == ((packet[2] as u16) << 8) | (packet[3] as u16)
            && h.qd == ((packet[4] as u16) << 8) | (packet[5] as u16)
            && h.an == ((packet[6] as u16) << 8) | (packet[7] as u16)
            && h.ns == ((packet[8] as u16) << 8) | (packet[9] as u16)
            && h.ar == ((packet[10] as u16) << 8) | (packet[11] as u16)
        }
        None => packet.len() < 12,
      }
  )
)]
pub const fn decode_header(packet: &[u8]) -> Option<WireHeader> {
  if packet.len() < 12 {
    return None;
  }
  Some(WireHeader {
    id: ((packet[0] as u16) << 8) | (packet[1] as u16),
    flags: ((packet[2] as u16) << 8) | (packet[3] as u16),
    qd: ((packet[4] as u16) << 8) | (packet[5] as u16),
    an: ((packet[6] as u16) << 8) | (packet[7] as u16),
    ns: ((packet[8] as u16) << 8) | (packet[9] as u16),
    ar: ((packet[10] as u16) << 8) | (packet[11] as u16),
  })
}
