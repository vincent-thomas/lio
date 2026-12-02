use super::super::{Interest, ReadinessPoll};
use crate::alloc::AllocHandle;
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;
use std::{io, ptr};

fn epoll_pwait2_raw(
  epfd: RawFd,
  events: *mut libc::epoll_event,
  maxevents: i32,
  timeout: *const libc::timespec,
  sigmask: *const libc::sigset_t,
) -> io::Result<i32> {
  // SAFETY: arguments are forwarded directly to the kernel syscall with the
  // exact ABI expected by `epoll_pwait2`.
  let res = unsafe {
    libc::syscall(
      libc::SYS_epoll_pwait2,
      epfd,
      events,
      maxevents,
      timeout,
      sigmask,
      std::mem::size_of::<libc::sigset_t>(),
    )
  };

  if res >= 0 { Ok(res as i32) } else { Err(io::Error::last_os_error()) }
}

/// Wrapper around an epoll file descriptor
///
/// This type is intentionally `!Send` to ensure it's only used from a single thread.
pub struct OsPoller {
  /// File descriptor for the epoll instance.
  epoll_fd: OwnedFd,
  /// Marker to make this type `!Send`
  _not_send: PhantomData<*const ()>,
}

impl OsPoller {
  /// Create a new epoll instance
  pub fn new() -> io::Result<Self> {
    // Create epoll instance with CLOEXEC
    let epoll_fd = {
      let fd = syscall!(epoll_create1(libc::EPOLL_CLOEXEC))?;
      // SAFETY: fd is valid, just returned successfully from epoll_create1
      unsafe { OwnedFd::from_raw_fd(fd) }
    };
    Ok(Self { epoll_fd, _not_send: PhantomData })
  }

  pub fn new_in(_alloc: AllocHandle) -> io::Result<Self> {
    Self::new()
  }
}

impl OsPoller {
  /// Has epoll watch `fd` for `interest`, edge-triggered, as `operation`
  /// says: adding the descriptor or changing what it is watched for.
  fn control(
    &self,
    operation: libc::c_int,
    fd: RawFd,
    key: u64,
    interest: Interest,
  ) -> io::Result<()> {
    // Hang-ups and errors are reported whatever is asked for.
    let mut events = libc::EPOLLET as u32;
    if interest.is_readable() {
      events |= libc::EPOLLIN as u32;
    }
    if interest.is_writable() {
      events |= libc::EPOLLOUT as u32;
    }

    let mut event = libc::epoll_event { events, u64: key };

    syscall!(epoll_ctl(
      self.epoll_fd.as_raw_fd(),
      operation,
      fd,
      &mut event as *mut libc::epoll_event,
    ))?;

    Ok(())
  }
}

impl ReadinessPoll for OsPoller {
  type NativeEvent = libc::epoll_event;

  fn add(&self, fd: RawFd, key: u64, interest: Interest) -> io::Result<()> {
    self.control(libc::EPOLL_CTL_ADD, fd, key, interest)
  }

  fn modify(&self, fd: RawFd, key: u64, interest: Interest) -> io::Result<()> {
    self.control(libc::EPOLL_CTL_MOD, fd, key, interest)
  }

  fn forget(&self, _fd: RawFd) {
    // epoll keeps nothing here. What it watched went with the descriptor,
    // or reports under a key nobody uses now.
  }

  fn delete(&self, fd: RawFd) -> io::Result<()> {
    // For EPOLL_CTL_DEL, event pointer can be NULL in Linux 2.6.9+
    match syscall!(epoll_ctl(
      self.epoll_fd.as_raw_fd(),
      libc::EPOLL_CTL_DEL,
      fd,
      ptr::null_mut(),
    )) {
      Ok(_) => Ok(()),
      Err(err) => Err(match err.raw_os_error() {
        Some(libc::EBADF) => io::Error::from_raw_os_error(libc::ENOENT),
        _ => err,
      }),
    }
  }

  /// Returns [`libc::EINVAL`] if events.is_empty()
  fn wait(
    &self,
    events: &mut [Self::NativeEvent],
    timeout: Option<Duration>,
  ) -> io::Result<usize> {
    // `epoll_pwait2` takes the timeout to the nanosecond.
    let timeout = super::timespec(timeout);

    let n = epoll_pwait2_raw(
      self.epoll_fd.as_raw_fd(),
      events.as_mut_ptr(),
      events.len() as i32,
      timeout.as_ref().map(|v| v as *const _).unwrap_or(ptr::null()),
      ptr::null(),
    )?;

    Ok(n as usize)
  }

  fn event_key(event: &Self::NativeEvent) -> u64 {
    event.u64
  }

  fn event_interest(event: &Self::NativeEvent) -> Interest {
    // epoll can return both read and write in a single event
    let readable = (event.events & libc::EPOLLIN as u32) != 0;
    let writable = (event.events & libc::EPOLLOUT as u32) != 0;

    // EPOLLHUP, EPOLLERR, and EPOLLRDHUP should be treated as making the fd readable
    // so that operations can be attempted and will return appropriate errors
    let is_hup = (event.events & libc::EPOLLHUP as u32) != 0;
    let is_err = (event.events & libc::EPOLLERR as u32) != 0;
    let is_rdhup = (event.events & libc::EPOLLRDHUP as u32) != 0;

    let error_or_hup = is_hup || is_err || is_rdhup;
    let effective_readable = readable || error_or_hup;

    match (effective_readable, writable) {
      (true, true) => Interest::READ_AND_WRITE,
      (true, false) => Interest::READ,
      (false, true) => Interest::WRITE,
      (false, false) => Interest::READ, // Fallback, shouldn't happen
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  crate::test_readiness_poll_contract!(OsPoller::new().unwrap());
}
