#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchOrder {
  FqdnOnly,
  AsIsFirst,
  SearchFirst,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      is_fqdn ==> res == SearchOrder::FqdnOnly,
      (!is_fqdn && (if num_labels > 0 { num_labels - 1 } else { 0 }) >= ndots) ==> res == SearchOrder::AsIsFirst,
      (!is_fqdn && (if num_labels > 0 { num_labels - 1 } else { 0 }) < ndots) ==> res == SearchOrder::SearchFirst,
  )
)]
#[allow(clippy::implicit_saturating_sub)]
pub const fn decide_search_order(
  is_fqdn: bool,
  num_labels: u8,
  ndots: u8,
) -> SearchOrder {
  if is_fqdn {
    SearchOrder::FqdnOnly
  } else {
    let dots = if num_labels > 0 { num_labels - 1 } else { 0 };
    if dots >= ndots {
      SearchOrder::AsIsFirst
    } else {
      SearchOrder::SearchFirst
    }
  }
}
