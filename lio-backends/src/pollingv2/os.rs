#[cfg(target_os = "linux")]
pub(crate) mod epoll;
#[cfg(any(
  target_os = "macos",
  target_os = "ios",
  target_os = "tvos",
  target_os = "watchos",
  target_os = "freebsd",
  target_os = "dragonfly",
  target_os = "openbsd",
  target_os = "netbsd"
))]
pub(crate) mod kqueue;

/// `timeout` as the kernel takes it, to the nanosecond. One too long to
/// say is no timeout.
fn timespec(timeout: Option<std::time::Duration>) -> Option<libc::timespec> {
  let timeout = timeout?;
  Some(libc::timespec {
    tv_sec: libc::time_t::try_from(timeout.as_secs()).ok()?,
    tv_nsec: timeout.subsec_nanos() as _,
  })
}
