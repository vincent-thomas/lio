//! Calls on `wasi:sockets/ip-name-lookup@0.3.2`.

use alloc::string::String;
use alloc::vec::Vec;

pub use wasip3::sockets::ip_name_lookup::ErrorCode;
pub use wasip3::sockets::types::IpAddress;

use crate::Call;
use crate::reply::{LiftError, LiftOk, Slot, Words, call};
use crate::sealed;
use crate::sys::wasm_imports;

wasm_imports!("wasi:sockets/ip-name-lookup@0.3.2" {
  "[async-lower]resolve-addresses"
    fn resolve_addresses(name: *const u8, len: usize, reply: *mut u8) -> i32;
});

impl LiftError for ErrorCode {
  fn plain(case: u8) -> Option<Self> {
    Some(match case {
      0 => Self::AccessDenied,
      1 => Self::InvalidArgument,
      2 => Self::NameUnresolvable,
      3 => Self::TemporaryResolverFailure,
      4 => Self::PermanentResolverFailure,
      5 => return None,
      other => unreachable!("unknown error-code case {other}"),
    })
  }

  fn other(message: Option<String>) -> Self {
    Self::Other(message)
  }
}

/// The size of one `ip-address` in a list: a case byte, then at offset 2
/// four bytes of IPv4 or eight little-endian 16-bit groups of IPv6.
const ADDRESS_SIZE: usize = 18;
const ADDRESS_ALIGN: usize = 2;

/// Lifts one `ip-address` as the host writes it.
fn lift_address(raw: &[u8; ADDRESS_SIZE]) -> IpAddress {
  match raw[0] {
    0 => IpAddress::Ipv4((raw[2], raw[3], raw[4], raw[5])),
    1 => {
      let group = |at: usize| u16::from_le_bytes([raw[at], raw[at + 1]]);
      IpAddress::Ipv6((
        group(2),
        group(4),
        group(6),
        group(8),
        group(10),
        group(12),
        group(14),
        group(16),
      ))
    }
    other => unreachable!("unknown ip-address case {other}"),
  }
}

#[repr(C, align(2))]
#[derive(Clone, Copy)]
struct RawAddress([u8; ADDRESS_SIZE]);

const _: () = {
  assert!(core::mem::size_of::<RawAddress>() == ADDRESS_SIZE);
  assert!(core::mem::align_of::<RawAddress>() == ADDRESS_ALIGN);
};

impl LiftOk for Vec<IpAddress> {
  unsafe fn lift(words: &Words) -> Self {
    let (ptr, len) = (words.a as *mut RawAddress, words.b);
    if len == 0 {
      return Self::new();
    }
    // SAFETY: the host allocated `len` addresses with `(ADDRESS_SIZE, ADDRESS_ALIGN)`
    // through this component's allocator and transferred ownership.
    let raw = unsafe {
      alloc::boxed::Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, len))
    };
    raw.iter().map(|entry| lift_address(&entry.0)).collect()
  }
}

/// Resolves a host name to its addresses, like `getaddrinfo`.
///
/// `name` is a host name or an address in text form. The host allocates
/// the list of addresses in this component.
pub struct ResolveAddresses<'a> {
  name: &'a str,
  reply: Slot<Vec<IpAddress>, ErrorCode>,
}

impl<'a> ResolveAddresses<'a> {
  pub const fn new(name: &'a str) -> Self {
    Self { name, reply: Slot::new() }
  }
}

call!(ResolveAddresses => Vec<IpAddress>, |op, reply| {
  imports::resolve_addresses(op.name.as_ptr(), op.name.len(), reply)
});

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn error_cases_are_in_wit_order() {
    assert!(matches!(ErrorCode::plain(0), Some(ErrorCode::AccessDenied)));
    assert!(matches!(ErrorCode::plain(2), Some(ErrorCode::NameUnresolvable)));
    assert!(matches!(
      ErrorCode::plain(4),
      Some(ErrorCode::PermanentResolverFailure)
    ));
    assert!(ErrorCode::plain(5).is_none());
  }

  #[test]
  fn an_ipv4_address_is_four_bytes_after_the_case() {
    let mut raw = [0xee; ADDRESS_SIZE];
    raw[0] = 0;
    raw[2..6].copy_from_slice(&[127, 0, 0, 1]);
    assert!(matches!(lift_address(&raw), IpAddress::Ipv4((127, 0, 0, 1))));
  }

  #[test]
  fn an_ipv6_address_is_eight_little_endian_groups() {
    let mut raw = [0; ADDRESS_SIZE];
    raw[0] = 1;
    raw[2..4].copy_from_slice(&0x2001u16.to_le_bytes());
    raw[16..18].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
      lift_address(&raw),
      IpAddress::Ipv6((0x2001, 0, 0, 0, 0, 0, 0, 1))
    ));
  }

  #[test]
  fn an_empty_list_reads_no_pointer() {
    let mut slot = Slot::<Vec<IpAddress>, ErrorCode>::new();
    slot.set(0, Words::zeroed());
    let addresses = slot.take().unwrap().unwrap();
    assert!(addresses.is_empty());
  }

  #[test]
  fn a_list_is_lifted_and_freed() {
    let mut raw =
      alloc::vec![RawAddress([0; ADDRESS_SIZE]); 2].into_boxed_slice();
    raw[0].0[2..6].copy_from_slice(&[10, 0, 0, 7]);
    raw[1].0[0] = 1;
    let ptr = alloc::boxed::Box::into_raw(raw).cast::<RawAddress>();
    let mut slot = Slot::<Vec<IpAddress>, ErrorCode>::new();
    slot.set(0, Words { a: ptr as usize, b: 2, ..Words::zeroed() });
    let addresses = slot.take().unwrap().unwrap();
    assert!(matches!(addresses[0], IpAddress::Ipv4((10, 0, 0, 7))));
    assert!(matches!(addresses[1], IpAddress::Ipv6((0, 0, 0, 0, 0, 0, 0, 0))));
  }
}
