#[inline]
pub(crate) fn last_os_error_code() -> i32 {
  std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

#[inline]
pub(crate) fn neg_errno(err: &std::io::Error) -> isize {
  -(err.raw_os_error().unwrap_or(libc::EIO) as isize)
}

macro_rules! syscall {
  (raw $fn: ident ( $($arg: expr),* $(,)* ) ? ) => {{
    let val = syscall!(raw $fn ($($arg),*));
    if val < 0 {
      return val;
    }
    val
  }};
  (raw $fn: ident ( $($arg: expr),* $(,)* ) ) => {{
    #[allow(unused_unsafe)]
    {
      // SAFETY: caller upholds the preconditions of the `libc` function.
      let res = unsafe { libc::$fn($($arg, )*) };
      if res != -1 {
        res as isize
      } else {
        let err = $crate::backend::impls::syscall::last_os_error_code();
        -(err as isize)
      }
    }
  }};
  ($fn: ident ( $($arg: expr),* $(,)* ) ) => {{
    let result = syscall!(raw $fn($($arg),*));
    if result >= 0 {
      Ok(result as i32)
    } else {
      Err(std::io::Error::from_raw_os_error(-(result as i32)))
    }
  }};
}
