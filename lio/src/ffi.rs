//! # `lio` C API
//!
//! The C API is built around an opaque `lio_t` handle that wraps a [`Lio`]
//! driver. Each handle is single-threaded; the caller is responsible for
//! ensuring that no two threads call functions on the same handle concurrently.
//!
//! ## Typical usage
//!
//! ```c
//! lio_t *lio = lio_create(1024);  // capacity
//! if (!lio) { /* handle error */ }
//!
//! // Submit an operation
//! lio_timeout(lio, 100, my_callback);
//!
//! // Drive the event loop (non-blocking)
//! while (pending_work) {
//!     lio_tick(lio);
//! }
//!
//! lio_destroy(lio);
//! ```
//!
//! ## File descriptor / handle types
//!
//! `intptr_t` is used for file descriptors / handles so that the same header
//! works on both Unix (32-bit `int` fd) and Windows (pointer-sized `HANDLE`).
//!
//! ## Buffer ownership
//!
//! The caller always owns the buffers it passes in; lio only **borrows** them.
//! An operation that takes `buf`/`buf_len` reads from or writes into that
//! memory and never frees it, so it can come from `malloc`, [`lio_buf_alloc`],
//! the stack, or anywhere else. Until the callback fires, the memory must stay
//! valid and the caller must not touch it. The callback receives the same
//! pointer and the number of bytes in it that hold data: the bytes read for
//! read-like operations (0 on error), or `buf_len` for write-like ones.
//!
//! If the handle is destroyed while an operation is in flight, its callback
//! never fires and the buffer simply stays with the caller; it must remain
//! valid until [`lio_destroy`] returns.
//!
//! Memory lio allocates and hands out has exactly one release function, which
//! takes only the pointer: [`lio_buf_free`] for bytes, [`lio_dir_entries_free`]
//! for directory entries and [`lio_sockaddr_free`] for addresses.

use std::{
  mem::{self, MaybeUninit},
  net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
  ptr::{self, NonNull},
  time::Duration,
};

use crate::{
  Error, ErrorKind, Handle, HandleOsExt, Lio, LioConfig, LioOsExt,
  api::{
    self, CPath, FileStat, FileType, ReadDirBuf, ShutdownHow, SockDomain,
    SockProto, SockType,
  },
  backend::sys::is_valid_file_offset,
  buf::{IoBytes, IoBytesMut},
};
#[cfg(unix)]
use lio_backends::raw::{from_raw_fd, to_raw_fd};

#[cfg(unix)]
use std::os::fd::RawFd;

#[repr(C)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, Default)]
pub struct lio_file_stat_t {
  pub file_type: libc::c_int,
  pub size: u64,
  pub permissions: u32,
  pub mode: u32,
  pub nlink: u64,
  pub uid: u32,
  pub gid: u32,
}

#[repr(C)]
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, Default)]
pub struct lio_dir_entry_t {
  pub name_offset: u32,
  pub name_len: u16,
  pub file_type: libc::c_int,
  pub has_ino: libc::c_int,
  pub ino: u64,
}

// ─── Opaque handle ────────────────────────────────────────────────────────────

/// Opaque lio driver handle.  Create with [`lio_create`], destroy with
/// [`lio_destroy`].  Not thread-safe; use one handle per thread.
#[allow(non_camel_case_types)]
pub struct lio_handle_t {
  inner: Lio,
}

/// Cast a raw `*mut lio_handle_t` back to `&lio_handle_t`, returning `None` if
/// null.
///
/// # Safety
/// If non-null, `ptr` must point to a valid, live `lio_handle_t` returned by
/// `lio_create` that outlives `'a`.
#[inline]
unsafe fn handle<'a>(ptr: *mut lio_handle_t) -> Option<&'a lio_handle_t> {
  // SAFETY: caller guarantees validity when non-null.
  unsafe { ptr.as_ref() }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

#[cfg(unix)]
unsafe fn fd_to_borrowed_resource(fd: libc::intptr_t) -> Handle {
  if fd == libc::AT_FDCWD as libc::intptr_t {
    Handle::cwd()
  } else {
    // SAFETY: caller guarantees `fd` outlives the borrowed `Handle`.
    unsafe { Handle::borrow_raw(from_raw_fd(fd as RawFd)) }
  }
}

#[cfg(unix)]
fn handle_into_raw_fd(handle: Handle) -> libc::intptr_t {
  match handle.into_send() {
    Ok(send_handle) => {
      let (raw, _close) = send_handle.into_raw();
      to_raw_fd(raw) as libc::intptr_t
    }
    Err((_, handle)) => {
      let fd = handle.try_as_raw_fd().unwrap_or(-1) as libc::intptr_t;
      let _ = mem::ManuallyDrop::new(handle);
      fd
    }
  }
}

/// Allocate `len` zeroed bytes.
///
/// A convenience only: operations borrow their buffers, so any memory works.
/// Release the result with [`lio_buf_free`], never `free`.
///
/// Returns null if the allocation fails.
#[unsafe(no_mangle)]
pub extern "C" fn lio_buf_alloc(len: usize) -> *mut u8 {
  // SAFETY: `calloc` with a non-zero count is safe; null is returned on OOM.
  unsafe { libc::calloc(len.max(1), 1) }.cast()
}

/// Free a byte buffer from [`lio_buf_alloc`] or one lio handed out, such as the
/// names buffer of [`lio_readdir`]. Null is ignored.
///
/// Do not pass it memory from anywhere else; lio never frees buffers it
/// borrowed for an operation, so those stay the caller's to release.
///
/// # Safety
/// `buf` must be null or such a buffer, not freed before, and must not be used
/// after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_buf_free(buf: *mut u8) {
  // SAFETY: caller guarantees `buf` is null or from `lio_buf_alloc`/malloc.
  unsafe { libc::free(buf.cast()) };
}

/// A byte count as the C API's `int` result code.
///
/// A count above `INT_MAX` cannot be represented and saturates; callbacks
/// that hand a buffer back still report the real count in `len`.
fn ffi_count(n: usize) -> i32 {
  i32::try_from(n).unwrap_or(i32::MAX)
}

/// A buffer the C caller owns and lends to one operation.
///
/// lio reads from or fills the memory but never frees it: dropping a `CBuf`,
/// whether the operation completed or [`lio_destroy`] discarded it in flight,
/// leaves the allocation to C, whichever allocator it came from.
struct CBuf {
  /// The caller's pointer, handed back unchanged. Null only if `cap` is 0.
  ptr: *mut u8,
  /// Bytes lent.
  cap: usize,
  /// Leading bytes that hold data, and so are initialized.
  len: usize,
}

// SAFETY: a `CBuf` is only a pointer and lengths. The caller of the operation
// that holds it guarantees the memory is valid and untouched by anything else
// until the operation ends, and memory has no thread affinity.
unsafe impl Send for CBuf {}
// SAFETY: as for `Send`; `&CBuf` only exposes the bytes for reading.
unsafe impl Sync for CBuf {}

impl CBuf {
  /// Lends `len` initialized bytes at `ptr` for an operation to read from.
  ///
  /// Returns `None` if `ptr` is null but `len` is not 0.
  ///
  /// # Safety
  /// Unless `len` is 0, `ptr` must be valid for reads of `len` initialized
  /// bytes, and for writes if the operation fills the buffer, until the
  /// operation ends. Nothing else may access the bytes in that time.
  unsafe fn filled(ptr: *mut u8, len: usize) -> Option<Self> {
    (!ptr.is_null() || len == 0).then_some(Self { ptr, cap: len, len })
  }

  /// Lends `cap` bytes at `ptr`, which need not be initialized, for an
  /// operation to fill.
  ///
  /// Returns `None` if `ptr` is null but `cap` is not 0.
  ///
  /// # Safety
  /// Unless `cap` is 0, `ptr` must be valid for reads and writes of `cap`
  /// bytes until the operation ends. Nothing else may access them in that
  /// time.
  unsafe fn empty(ptr: *mut u8, cap: usize) -> Option<Self> {
    (!ptr.is_null() || cap == 0).then_some(Self { ptr, cap, len: 0 })
  }

  /// The start of the region, which slices need non-null even when empty.
  const fn base(&self) -> *mut u8 {
    if self.ptr.is_null() { NonNull::dangling().as_ptr() } else { self.ptr }
  }
}

// SAFETY: `CBuf` points at caller memory that the C contract keeps in place
// until the operation completes.
unsafe impl IoBytes for CBuf {
  fn as_slice(&self) -> &[u8] {
    // SAFETY: `base` is non-null, and the first `len` bytes are initialized and
    // lent for as long as `self` lives (or `len` is 0).
    unsafe { std::slice::from_raw_parts(self.base(), self.len) }
  }
}

// SAFETY: the writable region is the caller buffer; `set_init` records the
// length the completion proved.
unsafe impl IoBytesMut for CBuf {
  fn capacity(&self) -> usize {
    self.cap
  }

  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    // SAFETY: `base` is non-null, and `cap` bytes are lent exclusively for as
    // long as `self` lives (or `cap` is 0).
    unsafe { std::slice::from_raw_parts_mut(self.base().cast(), self.cap) }
  }

  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= self.cap, "set_init length exceeds the C buffer");
    self.len = len;
  }
}

/// Lends a C buffer holding `len` bytes of data, or reports `EINVAL` through
/// `callback` if `buf` is null with a nonzero length.
///
/// # Safety
/// As [`CBuf::filled`].
unsafe fn lend_filled(
  buf: *mut u8,
  len: usize,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) -> Option<CBuf> {
  // SAFETY: caller guarantees `buf` is valid for `len` initialized bytes.
  let lent = unsafe { CBuf::filled(buf, len) };
  if lent.is_none() {
    callback(-libc::EINVAL, buf, 0);
  }
  lent
}

/// Lends a C buffer of `cap` bytes to fill, or reports `EINVAL` through
/// `callback` if `buf` is null with a nonzero capacity.
///
/// # Safety
/// As [`CBuf::empty`].
unsafe fn lend_empty(
  buf: *mut u8,
  cap: usize,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) -> Option<CBuf> {
  // SAFETY: caller guarantees `buf` is valid for `cap` writable bytes.
  let lent = unsafe { CBuf::empty(buf, cap) };
  if lent.is_none() {
    callback(-libc::EINVAL, buf, 0);
  }
  lent
}

fn return_buf(
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
  res: crate::Result<usize>,
  buf: CBuf,
) {
  let code = match res {
    Ok(n) => ffi_count(n),
    Err(e) => -e.raw_os_error().unwrap_or(1),
  };
  callback(code, buf.ptr, buf.len);
}

/// Free a socket address allocated by lio, such as the address returned by
/// [`lio_accept`] or [`lio_recvfrom`]. Null is ignored.
///
/// # Safety
/// `addr` must be null or a pointer returned by lio, not freed before, and
/// must not be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_sockaddr_free(
  addr: *const libc::sockaddr_storage,
) {
  if !addr.is_null() {
    // SAFETY: caller guarantees `addr` was allocated by `Box::into_raw` in lio.
    drop(unsafe { Box::from_raw(addr.cast_mut()) });
  }
}

/// Free a directory entry array returned by [`lio_readdir`]. Null is ignored.
///
/// # Safety
/// `entries` must be null or an array returned by [`lio_readdir`], not freed
/// before. The entries must not be used after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_dir_entries_free(entries: *mut lio_dir_entry_t) {
  // SAFETY: caller guarantees `entries` is null or from `malloc_copy`.
  unsafe { libc::free(entries.cast()) };
}

/// Copies `items` into a `malloc` allocation, the kind [`lio_buf_free`] and
/// [`lio_dir_entries_free`] release, so freeing needs only the pointer.
///
/// Returns null for an empty slice, and `None` if the allocation fails.
fn malloc_copy<T: Copy>(items: &[T]) -> Option<*mut T> {
  // `malloc` aligns for every fundamental type, which covers 8 bytes.
  const { assert!(align_of::<T>() <= 8) };
  if items.is_empty() {
    return Some(ptr::null_mut());
  }
  // SAFETY: `malloc` with a non-zero byte size is safe; null is checked below.
  let out = unsafe { libc::malloc(size_of_val(items)) }.cast::<T>();
  if out.is_null() {
    return None;
  }
  // SAFETY: `out` is a fresh, suitably aligned allocation of `items.len()`
  // elements.
  unsafe { ptr::copy_nonoverlapping(items.as_ptr(), out, items.len()) };
  Some(out)
}

const fn file_type_to_ffi(file_type: FileType) -> libc::c_int {
  match file_type {
    FileType::Unknown => 0,
    FileType::File => 1,
    FileType::Directory => 2,
    FileType::Symlink => 3,
    FileType::BlockDevice => 4,
    FileType::CharDevice => 5,
    FileType::Fifo => 6,
    FileType::Socket => 7,
  }
}

fn file_stat_to_ffi(stat: FileStat) -> lio_file_stat_t {
  lio_file_stat_t {
    file_type: file_type_to_ffi(stat.file_type),
    size: stat.size,
    permissions: stat.permissions(),
    mode: stat.mode,
    nlink: u64::from(stat.nlink),
    uid: stat.uid,
    gid: stat.gid,
  }
}

unsafe fn cstr_to_owned(ptr: *const libc::c_char) -> Option<CPath> {
  if ptr.is_null() {
    return None;
  }
  Some(CPath::from_cstr_in(
    // SAFETY: caller guarantees `ptr` is a valid NUL-terminated C string.
    unsafe { std::ffi::CStr::from_ptr(ptr) },
    crate::alloc::global(),
  ))
}

/// Decode a C address. Non-null pointers must be readable for `addr_len` bytes,
/// but need not be aligned.
fn sockaddr_to_socketaddr(
  raw_addr_ptr: *const libc::sockaddr,
  addr_len: libc::socklen_t,
) -> Option<SocketAddr> {
  if raw_addr_ptr.is_null() {
    return None;
  }

  // On some platforms sa_family is not the first byte (sa_len precedes it).
  // Check the field's complete byte range before reading even the family.
  let family_offset = mem::offset_of!(libc::sockaddr, sa_family);
  if (addr_len as usize) < family_offset + size_of::<libc::sa_family_t>() {
    return None;
  }
  // SAFETY: The field lies within the caller-provided readable range. The
  // address may be unaligned, so do not dereference a sockaddr reference.
  let family = i32::from(unsafe {
    raw_addr_ptr
      .cast::<u8>()
      .add(family_offset)
      .cast::<libc::sa_family_t>()
      .read_unaligned()
  });

  match family {
    libc::AF_INET => {
      if addr_len < size_of::<libc::sockaddr_in>() as libc::socklen_t {
        return None;
      }
      let raw_v4 = raw_addr_ptr.cast::<libc::sockaddr_in>();
      // SAFETY: The full structure is readable, but alignment is not guaranteed.
      let sockaddr_v4 = unsafe { raw_v4.read_unaligned() };
      let port = u16::from_be(sockaddr_v4.sin_port);
      let ipv4_addr = Ipv4Addr::from(u32::from_be(sockaddr_v4.sin_addr.s_addr));
      Some(SocketAddr::V4(SocketAddrV4::new(ipv4_addr, port)))
    }
    libc::AF_INET6 => {
      if addr_len < size_of::<libc::sockaddr_in6>() as libc::socklen_t {
        return None;
      }
      let raw_v6 = raw_addr_ptr.cast::<libc::sockaddr_in6>();
      // SAFETY: The full structure is readable, but alignment is not guaranteed.
      let sockaddr_v6 = unsafe { raw_v6.read_unaligned() };
      let port = u16::from_be(sockaddr_v6.sin6_port);
      let ipv6_addr = Ipv6Addr::from(sockaddr_v6.sin6_addr.s6_addr);
      Some(SocketAddr::V6(SocketAddrV6::new(
        ipv6_addr,
        port,
        // Unlike the port, neither field is in network byte order.
        sockaddr_v6.sin6_flowinfo,
        sockaddr_v6.sin6_scope_id,
      )))
    }
    _ => None,
  }
}

#[cfg(unix)]
const fn std_socketaddr_into_libc(addr: SocketAddr) -> libc::sockaddr_storage {
  // SAFETY: `sockaddr_storage` is plain old data; all-zero is valid.
  let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
  match addr {
    SocketAddr::V4(v4) => {
      // SAFETY: `sockaddr_in` is plain old data; all-zero is valid.
      let mut out: libc::sockaddr_in = unsafe { mem::zeroed() };
      #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
      ))]
      {
        out.sin_len = size_of::<libc::sockaddr_in>() as u8;
      }
      out.sin_family = libc::AF_INET as _;
      out.sin_port = v4.port().to_be();
      out.sin_addr =
        libc::in_addr { s_addr: u32::from_ne_bytes(v4.ip().octets()) };
      // SAFETY: `sockaddr_storage` is large and aligned enough for `sockaddr_in`.
      unsafe { (&raw mut storage).cast::<libc::sockaddr_in>().write(out) };
    }
    SocketAddr::V6(v6) => {
      // SAFETY: `sockaddr_in6` is plain old data; all-zero is valid.
      let mut out: libc::sockaddr_in6 = unsafe { mem::zeroed() };
      #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
      ))]
      {
        out.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
      }
      out.sin6_family = libc::AF_INET6 as _;
      out.sin6_port = v6.port().to_be();
      out.sin6_flowinfo = v6.flowinfo();
      out.sin6_addr = libc::in6_addr { s6_addr: v6.ip().octets() };
      out.sin6_scope_id = v6.scope_id();
      // SAFETY: `sockaddr_storage` is large and aligned enough for `sockaddr_in6`.
      unsafe { (&raw mut storage).cast::<libc::sockaddr_in6>().write(out) };
    }
  }
  storage
}

// ─── Lifecycle ───────────────────────────────────────────────────────────────

/// Create a new lio driver with the given operation capacity.
///
/// Returns a non-null opaque pointer on success, or null on failure.
/// The caller owns the returned handle and must pass it to [`lio_destroy`]
/// when done.
#[unsafe(no_mangle)]
pub extern "C" fn lio_create(capacity: libc::c_uint) -> *mut lio_handle_t {
  let cfg = LioConfig::with_capacity(capacity as usize).growable_tasks(true);
  Lio::with_config(cfg).map_or(ptr::null_mut(), |inner| {
    Box::into_raw(Box::new(lio_handle_t { inner }))
  })
}

/// Destroy a lio handle created by [`lio_create`].
///
/// After this call `lio` is invalid.
///
/// Operations still in flight are cancelled and their callbacks never fire.
/// lio does not free their buffers: they stay owned by the caller, and must
/// remain valid until this call returns. (If a backend cannot confirm in time
/// that the kernel let go of an operation, lio leaks its own state rather than
/// free it under the kernel; a caller that cannot rule this out should not
/// reuse the buffers of operations it destroyed in flight.)
///
/// # Safety
/// `lio` must have been returned by [`lio_create`] and must not be used
/// after this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_destroy(lio: *mut lio_handle_t) {
  if !lio.is_null() {
    // SAFETY: caller guarantees lio is valid and no longer used
    drop(unsafe { Box::from_raw(lio) });
  }
}

/// Drive the event loop once (non-blocking).
///
/// Returns the number of operations that completed, or -1 on error.
///
/// # Safety
/// `lio` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_tick(lio: *mut lio_handle_t) -> libc::c_int {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return -1;
  };
  lio.inner.try_run().map_or(-1, |n| n as libc::c_int)
}

// ─── Socket / fd operations ───────────────────────────────────────────────────

fn errno_result(res: crate::Result<impl Sized>) -> libc::c_int {
  match res {
    Ok(_) => 0,
    Err(e) => -e.raw_os_error().unwrap_or(1),
  }
}

const fn socket_parts_from_ffi(
  domain: libc::c_int,
  ty: libc::c_int,
  proto: libc::c_int,
) -> Result<(SockDomain, SockType, SockProto), libc::c_int> {
  // Only the platform's own constants: small private aliases would collide
  // with them (AF_UNIX is 1, IPPROTO_ICMP is 1).
  let domain = match domain {
    libc::AF_INET => SockDomain::IPV4,
    libc::AF_INET6 => SockDomain::IPV6,
    libc::AF_UNIX => SockDomain::UNIX,
    _ => return Err(libc::EAFNOSUPPORT),
  };
  let ty = match ty {
    libc::SOCK_STREAM => SockType::STREAM,
    libc::SOCK_DGRAM => SockType::DGRAM,
    _ => return Err(libc::EINVAL),
  };
  let proto = match proto {
    0 => SockProto::DEFAULT,
    libc::IPPROTO_TCP => SockProto::TCP,
    libc::IPPROTO_UDP => SockProto::UDP,
    _ => return Err(libc::EPROTONOSUPPORT),
  };

  if matches!(domain, SockDomain::UNIX) && !matches!(proto, SockProto::DEFAULT)
  {
    return Err(libc::EINVAL);
  }
  if !matches!(
    (ty, proto),
    (SockType::STREAM | SockType::DGRAM, SockProto::DEFAULT)
      | (SockType::STREAM, SockProto::TCP)
      | (SockType::DGRAM, SockProto::UDP)
  ) {
    return Err(libc::EINVAL);
  }

  Ok((domain, ty, proto))
}

/// Shut down part of a full-duplex connection.
///
/// # Safety
/// `lio` must be a valid handle, and `fd` must be a valid open socket that
/// remains open until the operation completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_shutdown(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  how: libc::c_int,
  callback: extern "C" fn(libc::c_int),
) {
  let how = match how {
    x if x == libc::SHUT_RD => ShutdownHow::Read,
    x if x == libc::SHUT_WR => ShutdownHow::Write,
    x if x == libc::SHUT_RDWR => ShutdownHow::Both,
    _ => {
      callback(-libc::EINVAL);
      return;
    }
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::shutdown(&resource, how)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Synchronize a file's in-core state with the storage device.
///
/// # Safety
/// `lio` must be a valid handle, and `fd` must be a valid open file descriptor
/// that remains open until the operation completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_fsync(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::fsync(&resource)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Bind a socket to an address.
///
/// # Safety
/// `lio` must be a valid handle, and `fd` must be a valid open socket. If
/// `sock` is non-null, it must point to a readable socket address of at least
/// `sock_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_bind(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  sock: *const libc::sockaddr,
  sock_len: libc::socklen_t,
  callback: extern "C" fn(libc::c_int),
) {
  let Some(addr) = sockaddr_to_socketaddr(sock, sock_len) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::bind(&resource, addr)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Listen for connections on a socket.
///
/// # Safety
/// `lio` must be a valid handle, and `fd` must be a valid open socket that
/// remains open until the operation completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_listen(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  backlog: libc::c_int,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::listen(&resource, backlog)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Write data to `fd` at the absolute file `offset`.  Use [`lio_write`] to
/// write at the current position.
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `callback(result, buf, len)`: bytes written (or negative errno), the
///   same `buf`, and `len = buf_len`; `-EINVAL` without writing when `offset`
///   exceeds `INT64_MAX`
///
/// # Safety
/// `lio` must be valid; `fd` must be a valid open file descriptor; and `buf`
/// must point to `buf_len` initialized bytes (it may be null if `buf_len` is
/// 0) that stay valid and untouched until the callback fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_write_at(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  offset: u64,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  if !is_valid_file_offset(Some(offset)) {
    callback(-libc::EINVAL, buf, buf_len);
    return;
  }
  // SAFETY: the caller lends `buf_len` initialized bytes per fn contract.
  let Some(buf) = (unsafe { lend_filled(buf, buf_len, callback) }) else {
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::write_at(&resource, buf, offset)
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Read from `fd` at the absolute file `offset` into `buf`.  Use [`lio_read`]
/// to read from the current position.
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `callback(result, buf, len)`: bytes read (or negative errno), the same
///   `buf`, and `len` = bytes read (0 on error); `-EINVAL` without reading
///   when `offset` exceeds `INT64_MAX`
///
/// # Safety
/// `lio` must be valid; `fd` must be a valid open file descriptor; and `buf`
/// must point to `buf_len` writable bytes, which need not be initialized (it
/// may be null if `buf_len` is 0), that stay valid and untouched until the
/// callback fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_read_at(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  offset: u64,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  if !is_valid_file_offset(Some(offset)) {
    callback(-libc::EINVAL, buf, 0);
    return;
  }
  // SAFETY: the caller lends `buf_len` writable bytes per fn contract.
  let Some(buf) = (unsafe { lend_empty(buf, buf_len, callback) }) else {
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::read_at(&resource, buf, offset)
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Create a socket.
///
/// - `callback(result)`: new socket fd (`intptr_t`) on success, negative errno
///   on error
///
/// # Safety
/// `lio` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_socket(
  lio: *mut lio_handle_t,
  domain: libc::c_int,
  ty: libc::c_int,
  proto: libc::c_int,
  callback: extern "C" fn(libc::intptr_t),
) {
  let (domain, ty, proto) = match socket_parts_from_ffi(domain, ty, proto) {
    Ok(parts) => parts,
    Err(errno) => {
      callback(-(errno as libc::intptr_t));
      return;
    }
  };

  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-(libc::EINVAL as libc::intptr_t));
    return;
  };

  api::socket(domain, ty, proto).os_handle().with_lio(&lio.inner).when_done(
    move |res| {
      callback(match res {
        Ok(r) => handle_into_raw_fd(r),
        Err(e) => -e.raw_os_error().unwrap_or(1) as libc::intptr_t,
      });
    },
  );
}

/// Accept a connection.
///
/// - `callback(result, addr)`: new socket fd on success (negative errno on
///   error); `addr` is the peer address, allocated by lio, which the caller
///   must release with [`lio_sockaddr_free`] — or null on error.
///
/// # Safety
/// `lio` must be valid; `fd` must be a listening socket.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_accept(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  callback: extern "C" fn(libc::intptr_t, *const libc::sockaddr_storage),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-(libc::EINVAL as libc::intptr_t), ptr::null());
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::accept(&resource).os_handle().with_lio(&lio.inner).when_done(
    move |res| {
      let (code, addr_ptr) = match res {
        Ok((new_res, addr)) => (
          handle_into_raw_fd(new_res),
          Box::into_raw(Box::new(std_socketaddr_into_libc(addr))).cast_const(),
        ),
        Err(e) => {
          (-e.raw_os_error().unwrap_or(1) as libc::intptr_t, ptr::null())
        }
      };
      callback(code, addr_ptr);
    },
  );
}

/// Send data on a connected socket.
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `flags`: `MSG_OOB` or `MSG_DONTROUTE`; `MSG_NOSIGNAL` is accepted and
///   always applied. Other flags fail with `EINVAL`.
/// - `callback(result, buf, len)`: bytes sent (or negative errno), the same
///   `buf`, and `len = buf_len`
///
/// # Safety
/// `lio` must be valid; `fd` must be a valid open socket; and `buf` must point
/// to `buf_len` initialized bytes (it may be null if `buf_len` is 0) that stay
/// valid and untouched until the callback fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_send(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  flags: libc::c_int,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  // SAFETY: the caller lends `buf_len` initialized bytes per fn contract.
  let Some(buf) = (unsafe { lend_filled(buf, buf_len, callback) }) else {
    return;
  };
  let Some(flags) = send_flags_from_posix(flags) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::send(&resource, buf, Some(flags))
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Receive data from a socket.
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `flags`: `MSG_PEEK` or `MSG_OOB`. Other flags fail with `EINVAL`.
/// - `callback(result, buf, len)`: bytes received (or negative errno), the
///   same `buf`, and `len` = bytes received (0 on error)
///
/// # Safety
/// `lio` must be valid; `fd` must be a valid open socket; and `buf` must point
/// to `buf_len` writable bytes, which need not be initialized (it may be null
/// if `buf_len` is 0), that stay valid and untouched until the callback fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_recv(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  flags: libc::c_int,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  // SAFETY: the caller lends `buf_len` writable bytes per fn contract.
  let Some(buf) = (unsafe { lend_empty(buf, buf_len, callback) }) else {
    return;
  };
  let Some(flags) = recv_flags_from_posix(flags) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::recv(&resource, buf, Some(flags))
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Receive data and sender address from a socket.
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `flags`: `MSG_PEEK` or `MSG_OOB`. Other flags fail with `EINVAL`.
/// - `callback(result, buf, len, addr)`: bytes received (or negative errno),
///   the same `buf`, `len` = bytes received (0 on error), and the sender
///   address, which the caller must release with [`lio_sockaddr_free`], or
///   null
///
/// # Safety
/// `lio` must be a valid handle; `fd` must be a valid open socket; and `buf`
/// must point to `buf_len` writable bytes, which need not be initialized (it
/// may be null if `buf_len` is 0), that stay valid and untouched until the
/// callback fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_recvfrom(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  flags: libc::c_int,
  callback: extern "C" fn(
    libc::c_int,
    *mut u8,
    usize,
    *const libc::sockaddr_storage,
  ),
) {
  // SAFETY: caller lends `buf_len` writable bytes per fn contract.
  let Some(buf) = (unsafe { CBuf::empty(buf, buf_len) }) else {
    callback(-libc::EINVAL, buf, 0, ptr::null());
    return;
  };
  let Some(flags) = recv_flags_from_posix(flags) else {
    callback(-libc::EINVAL, buf.ptr, 0, ptr::null());
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL, buf.ptr, 0, ptr::null());
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::recvfrom(&resource, buf, Some(flags)).with_lio(&lio.inner).when_done(
    move |(res, buf, addr)| {
      let (code, addr_ptr): (libc::c_int, *const libc::sockaddr_storage) =
        match res {
          Ok(n) => {
            let addr_ptr = addr.map_or(ptr::null(), |addr| {
              Box::into_raw(Box::new(std_socketaddr_into_libc(addr)))
                .cast_const()
            });
            (ffi_count(n), addr_ptr)
          }
          Err(e) => (-e.raw_os_error().unwrap_or(1), ptr::null()),
        };
      callback(code, buf.ptr, buf.len, addr_ptr);
    },
  );
}

/// Wait for `millis` milliseconds.
///
/// - `callback(result)`: 0 on success
///
/// # Safety
/// `lio` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_sleep(
  lio: *mut lio_handle_t,
  millis: libc::c_uint,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  api::sleep(Duration::from_millis(u64::from(millis)))
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Runs an interval and invokes `callback` for every tick until the lio handle is destroyed.
///
/// # Safety
/// `lio` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_interval(
  lio: *mut lio_handle_t,
  millis: libc::c_uint,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  api::interval(Duration::from_millis(u64::from(millis)))
    .with_lio(&lio.inner)
    .for_each(move |res| callback(errno_result(res)));
}

/// A no-op that completes immediately.
///
/// Useful for waking up the event loop or testing.
///
/// - `callback(result)`: always 0
///
/// # Safety
/// `lio` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_nop(
  lio: *mut lio_handle_t,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  api::nop()
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Connect a socket to an address.
///
/// - `callback(result)`: 0 on success, negative errno on error
///
/// # Safety
/// `lio` must be valid; `fd` must be a valid socket; `addr` must point to a
/// valid sockaddr.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_connect(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  addr: *const libc::sockaddr,
  addr_len: libc::socklen_t,
  callback: extern "C" fn(libc::c_int),
) {
  let Some(socket_addr) = sockaddr_to_socketaddr(addr, addr_len) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::connect(&resource, socket_addr)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Send data to a specific address (UDP).
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `flags`: `MSG_OOB` or `MSG_DONTROUTE`; `MSG_NOSIGNAL` is accepted and
///   always applied. Other flags fail with `EINVAL`.
/// - `callback(result, buf, len)`: bytes sent (or negative errno), the same
///   `buf`, and `len = buf_len`
///
/// # Safety
/// `lio` must be valid; `fd` must be a valid open socket; `buf` must point to
/// `buf_len` initialized bytes (it may be null if `buf_len` is 0) that stay
/// valid and untouched until the callback fires; and a non-null `addr` must be
/// readable for `addr_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_sendto(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  flags: libc::c_int,
  addr: *const libc::sockaddr,
  addr_len: libc::socklen_t,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  // SAFETY: the caller lends `buf_len` initialized bytes per fn contract.
  let Some(buf) = (unsafe { lend_filled(buf, buf_len, callback) }) else {
    return;
  };
  let Some(socket_addr) = sockaddr_to_socketaddr(addr, addr_len) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  let Some(flags) = send_flags_from_posix(flags) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::sendto(&resource, buf, socket_addr, Some(flags))
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Open a file relative to a directory fd.
///
/// - `path`: null-terminated path string
/// - `flags`: open flags (`O_RDONLY`, `O_WRONLY`, `O_RDWR`, `O_CREAT`, etc.)
/// - `mode`: permission bits if `O_CREAT` is set; other bits fail with `EINVAL`
/// - `callback(result)`: new fd on success, negative errno on error
///
/// # Safety
/// `lio` must be valid; `dir_fd` must be a valid directory fd or `AT_FDCWD`;
/// `path` must be a valid null-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_openat(
  lio: *mut lio_handle_t,
  dir_fd: libc::intptr_t,
  path: *const libc::c_char,
  flags: libc::c_int,
  mode: libc::mode_t,
  callback: extern "C" fn(libc::intptr_t),
) {
  // SAFETY: caller guarantees path is a valid null-terminated string
  let Some(path_owned) = (unsafe { cstr_to_owned(path) }) else {
    callback(-libc::EINVAL as libc::intptr_t);
    return;
  };

  let (Some(flags), Some(mode)) =
    (open_flags_from_posix(flags), file_mode_from_posix(mode))
  else {
    callback(-libc::EINVAL as libc::intptr_t);
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL as libc::intptr_t);
    return;
  };
  // SAFETY: caller guarantees dir_fd is valid per fn contract
  let dir_resource = unsafe { fd_to_borrowed_resource(dir_fd) };
  api::openat(&dir_resource, path_owned, flags, mode)
    .os_handle()
    .with_lio(&lio.inner)
    .when_done(move |res| {
      callback(match res {
        Ok(r) => handle_into_raw_fd(r),
        Err(e) => -e.raw_os_error().unwrap_or(1) as libc::intptr_t,
      });
    });
}

/// Read from fd at current position.
///
/// Equivalent to [`lio_read_at`] with `offset = -1`, with the same buffer
/// rules and callback.
///
/// # Safety
/// Same requirements as [`lio_read_at`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_read(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  // SAFETY: the caller lends `buf_len` writable bytes per fn contract.
  let Some(buf) = (unsafe { lend_empty(buf, buf_len, callback) }) else {
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::read(&resource, buf)
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Write to fd at current position.
///
/// Equivalent to [`lio_write_at`] with `offset = -1`, with the same buffer
/// rules and callback.
///
/// # Safety
/// Same requirements as [`lio_write_at`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_write(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  buf: *mut u8,
  buf_len: usize,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  // SAFETY: the caller lends `buf_len` initialized bytes per fn contract.
  let Some(buf) = (unsafe { lend_filled(buf, buf_len, callback) }) else {
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::write(&resource, buf)
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Create a hard or symbolic link.
///
/// - `kind`: 0 for hard links, 1 for symbolic links
/// - `source_dir_fd`: Directory fd for source path (ignored for symbolic links)
/// - `source_path`: Existing path or symlink target (null-terminated)
/// - `new_dir_fd`: Directory fd for new path
/// - `new_path`: New link path (null-terminated)
/// - `callback(result)`: 0 on success, negative errno on error
///
/// # Safety
/// `lio` must be valid; paths must be valid null-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_linkat(
  lio: *mut lio_handle_t,
  kind: libc::c_int,
  source_dir_fd: libc::intptr_t,
  source_path: *const libc::c_char,
  new_dir_fd: libc::intptr_t,
  new_path: *const libc::c_char,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees `source_path` is null or a valid C string.
  let Some(source_path_cstr) = (unsafe { cstr_to_owned(source_path) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees `new_path` is null or a valid C string.
  let Some(new_path_cstr) = (unsafe { cstr_to_owned(new_path) }) else {
    callback(-libc::EINVAL);
    return;
  };
  let Ok(kind) = link_kind_from_ffi(kind) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees dir fds are valid per fn contract.
  let source_dir_res = unsafe { fd_to_borrowed_resource(source_dir_fd) };
  // SAFETY: caller guarantees dir fds are valid per fn contract.
  let new_dir_res = unsafe { fd_to_borrowed_resource(new_dir_fd) };
  api::linkat(
    &source_dir_res,
    source_path_cstr,
    &new_dir_res,
    new_path_cstr,
    kind,
  )
  .with_lio(&lio.inner)
  .when_done(move |res| callback(errno_result(res)));
}

/// Remove a file or directory.
///
/// - `dir_fd`: Directory fd (or `AT_FDCWD` for current directory)
/// - `path`: Path to remove (null-terminated)
/// - `flags`: 0 for files, `AT_REMOVEDIR` for directories
/// - `callback(result)`: 0 on success, negative errno on error
///
/// # Safety
/// `lio` must be valid; `path` must be a valid null-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_unlinkat(
  lio: *mut lio_handle_t,
  dir_fd: libc::intptr_t,
  path: *const libc::c_char,
  flags: libc::c_int,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees string is valid per fn contract
  // SAFETY: caller guarantees `path` is null or a valid C string.
  let Some(path_cstr) = (unsafe { cstr_to_owned(path) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees dir_fd is valid per fn contract
  let dir_res = unsafe { fd_to_borrowed_resource(dir_fd) };
  let kind = if flags & libc::AT_REMOVEDIR != 0 {
    api::UnlinkKind::Directory
  } else {
    api::UnlinkKind::File
  };
  api::unlinkat(&dir_res, path_cstr, kind)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Rename a file or directory.
///
/// - `old_dir_fd`: Directory fd for old path
/// - `old_path`: Current path (null-terminated)
/// - `new_dir_fd`: Directory fd for new path
/// - `new_path`: New path (null-terminated)
/// - `callback(result)`: 0 on success, negative errno on error
///
/// # Safety
/// `lio` must be valid; paths must be valid null-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_renameat(
  lio: *mut lio_handle_t,
  old_dir_fd: libc::intptr_t,
  old_path: *const libc::c_char,
  new_dir_fd: libc::intptr_t,
  new_path: *const libc::c_char,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees `old_path` is null or a valid C string.
  let Some(old_path_cstr) = (unsafe { cstr_to_owned(old_path) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees `new_path` is null or a valid C string.
  let Some(new_path_cstr) = (unsafe { cstr_to_owned(new_path) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees dir fds are valid per fn contract.
  let old_dir_res = unsafe { fd_to_borrowed_resource(old_dir_fd) };
  // SAFETY: caller guarantees dir fds are valid per fn contract.
  let new_dir_res = unsafe { fd_to_borrowed_resource(new_dir_fd) };
  api::renameat(&old_dir_res, old_path_cstr, &new_dir_res, new_path_cstr)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Create a directory.
///
/// - `dir_fd`: Directory fd (or `AT_FDCWD` for current directory)
/// - `path`: Path to create (null-terminated)
/// - `mode`: Permission bits (e.g., 0755); other bits fail with `EINVAL`
/// - `callback(result)`: 0 on success, negative errno on error
///
/// # Safety
/// `lio` must be valid; `path` must be a valid null-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_mkdirat(
  lio: *mut lio_handle_t,
  dir_fd: libc::intptr_t,
  path: *const libc::c_char,
  mode: libc::mode_t,
  callback: extern "C" fn(libc::c_int),
) {
  // SAFETY: caller guarantees `path` is null or a valid C string.
  let Some(path_cstr) = (unsafe { cstr_to_owned(path) }) else {
    callback(-libc::EINVAL);
    return;
  };
  let Some(mode) = file_mode_from_posix(mode) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL);
    return;
  };
  // SAFETY: caller guarantees dir_fd is valid per fn contract.
  let dir_res = unsafe { fd_to_borrowed_resource(dir_fd) };
  api::mkdirat(&dir_res, path_cstr, mode)
    .with_lio(&lio.inner)
    .when_done(move |res| callback(errno_result(res)));
}

/// Reads metadata for a path relative to a directory file descriptor.
///
/// # Safety
/// `lio` must be a valid handle; `dir_fd` must be a valid open directory file
/// descriptor; and a non-null `path` must point to a valid NUL-terminated
/// string. The descriptor must remain open until the operation completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_statat(
  lio: *mut lio_handle_t,
  dir_fd: libc::intptr_t,
  path: *const libc::c_char,
  follow_symlinks: libc::c_int,
  callback: extern "C" fn(libc::c_int, lio_file_stat_t),
) {
  // SAFETY: caller guarantees `path` is null or a valid C string.
  let Some(path) = (unsafe { cstr_to_owned(path) }) else {
    callback(-libc::EINVAL, lio_file_stat_t::default());
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL, lio_file_stat_t::default());
    return;
  };
  // SAFETY: caller guarantees dir_fd is valid per fn contract.
  let dir_res = unsafe { fd_to_borrowed_resource(dir_fd) };
  api::statat(&dir_res, path, follow_symlinks != 0)
    .with_lio(&lio.inner)
    .when_done(move |res| match res {
      Ok(stat) => callback(0, file_stat_to_ffi(stat)),
      Err(e) => {
        callback(-e.raw_os_error().unwrap_or(1), lio_file_stat_t::default());
      }
    });
}

/// Reads metadata for an open file descriptor.
///
/// # Safety
/// `lio` must be a valid handle, and `fd` must be a valid open file descriptor
/// that remains open until the operation completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_fstat(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  callback: extern "C" fn(libc::c_int, lio_file_stat_t),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL, lio_file_stat_t::default());
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::fstat(&resource).with_lio(&lio.inner).when_done(move |res| match res {
    Ok(stat) => callback(0, file_stat_to_ffi(stat)),
    Err(e) => {
      callback(-e.raw_os_error().unwrap_or(1), lio_file_stat_t::default());
    }
  });
}

/// Reads the target of a symbolic link relative to a directory file descriptor.
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `callback(result, buf, len)`: the target's length (or negative errno),
///   the same `buf`, and `len` = bytes of the target written into `buf` (0 on
///   error). The target is not NUL-terminated.
///
/// # Safety
/// `lio` must be a valid handle; `dir_fd` must be a valid open directory file
/// descriptor; a non-null `path` must point to a valid NUL-terminated string;
/// and `buf` must point to `buf_len` writable bytes, which need not be
/// initialized (it may be null if `buf_len` is 0), that stay valid and
/// untouched until the callback fires. The descriptor must remain open until
/// the operation completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_readlinkat(
  lio: *mut lio_handle_t,
  dir_fd: libc::intptr_t,
  path: *const libc::c_char,
  buf: *mut u8,
  buf_len: usize,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  // SAFETY: caller lends `buf_len` writable bytes per fn contract.
  let Some(buf) = (unsafe { lend_empty(buf, buf_len, callback) }) else {
    return;
  };
  // SAFETY: caller guarantees `path` is null or a valid C string.
  let Some(path) = (unsafe { cstr_to_owned(path) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  // SAFETY: caller guarantees dir_fd is valid per fn contract.
  let dir_res = unsafe { fd_to_borrowed_resource(dir_fd) };
  api::readlinkat(&dir_res, path, buf)
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Reads the current working directory into a caller-provided buffer.
///
/// lio borrows `buf` until the callback fires and never frees it.
///
/// - `callback(result, buf, len)`: the path's length (or negative errno), the
///   same `buf`, and `len` = bytes of the path written into `buf` (0 on
///   error). The path is not NUL-terminated.
///
/// # Safety
/// `lio` must be a valid handle, and `buf` must point to `buf_len` writable
/// bytes, which need not be initialized (it may be null if `buf_len` is 0),
/// that stay valid and untouched until the callback fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_getcwd(
  lio: *mut lio_handle_t,
  buf: *mut u8,
  buf_len: usize,
  callback: extern "C" fn(libc::c_int, *mut u8, usize),
) {
  // SAFETY: caller lends `buf_len` writable bytes per fn contract.
  let Some(buf) = (unsafe { lend_empty(buf, buf_len, callback) }) else {
    return;
  };
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    return_buf(
      callback,
      Err(Error::from_os(ErrorKind::InvalidInput, libc::EINVAL)),
      buf,
    );
    return;
  };
  api::getcwd(buf)
    .with_lio(&lio.inner)
    .when_done(move |(res, buf)| return_buf(callback, res, buf));
}

/// Reads one batch of directory entries from an open directory descriptor.
///
/// - `callback(result, names, names_len, entries, entries_len, eof)`: 0 (or
///   negative errno); the entry names, `names_len` bytes, which each entry
///   indexes with `name_offset`/`name_len`; `entries_len` entries; and whether
///   the end of the directory was reached. Both arrays are allocated by lio
///   (null when empty or on error) and the caller must release them with
///   [`lio_buf_free`] and [`lio_dir_entries_free`], respectively.
///
/// # Safety
/// `lio` must be a valid handle, and `fd` must be a valid open directory file
/// descriptor that remains open until the operation completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_readdir(
  lio: *mut lio_handle_t,
  fd: libc::intptr_t,
  raw_capacity: usize,
  entries_capacity: usize,
  callback: extern "C" fn(
    libc::c_int,
    *mut u8,
    usize,
    *mut lio_dir_entry_t,
    usize,
    libc::c_int,
  ),
) {
  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL, ptr::null_mut(), 0, ptr::null_mut(), 0, 1);
    return;
  };
  // SAFETY: caller guarantees fd is valid per fn contract.
  let resource = unsafe { fd_to_borrowed_resource(fd) };
  api::readdir(
    &resource,
    ReadDirBuf::with_capacity_in(
      raw_capacity,
      entries_capacity,
      crate::alloc::global(),
    ),
  )
  .with_lio(&lio.inner)
  .when_done(move |res| match res {
    Ok(buf) => {
      let entries: Vec<lio_dir_entry_t> = buf
        .entries
        .iter()
        .take(buf.result.entries)
        .map(|entry| lio_dir_entry_t {
          name_offset: entry.name_offset,
          name_len: entry.name_len,
          file_type: entry.file_type.map_or(0, file_type_to_ffi),
          has_ino: i32::from(entry.ino.is_some()),
          ino: entry.ino.map_or(0, core::num::NonZeroU64::get),
        })
        .collect();
      let raw = &buf.raw[..buf.result.raw_written];
      let eof = i32::from(buf.result.eof);
      match (malloc_copy(raw), malloc_copy(&entries)) {
        (Some(raw_ptr), Some(entries_ptr)) => {
          callback(0, raw_ptr, raw.len(), entries_ptr, entries.len(), eof);
        }
        (raw_ptr, entries_ptr) => {
          // SAFETY: whichever copy succeeded is ours alone and unused.
          unsafe {
            lio_buf_free(raw_ptr.unwrap_or(ptr::null_mut()));
            lio_dir_entries_free(entries_ptr.unwrap_or(ptr::null_mut()));
          }
          callback(-libc::ENOMEM, ptr::null_mut(), 0, ptr::null_mut(), 0, 1);
        }
      }
    }
    Err(e) => callback(
      -e.raw_os_error().unwrap_or(1),
      ptr::null_mut(),
      0,
      ptr::null_mut(),
      0,
      1,
    ),
  });
}

/// Spawn a process.
///
/// # Safety
/// `lio` must be a valid handle. A non-null `path` must point to a valid
/// NUL-terminated string. `argv` and `envp` must each be null or point to a
/// null-terminated array of pointers to valid NUL-terminated strings.
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lio_spawn(
  lio: *mut lio_handle_t,
  path: *const libc::c_char,
  argv: *const *const libc::c_char,
  envp: *const *const libc::c_char,
  callback: extern "C" fn(libc::intptr_t),
) {
  // SAFETY: caller guarantees `path` is null or a valid C string.
  let Some(path) = (unsafe { cstr_to_owned(path) }) else {
    callback(-libc::EINVAL as libc::intptr_t);
    return;
  };

  #[allow(clippy::unnecessary_wraps, clippy::items_after_statements)]
  unsafe fn collect_cstr_array(
    ptrs: *const *const libc::c_char,
  ) -> Option<Vec<CPath>> {
    if ptrs.is_null() {
      return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut i = 0;
    loop {
      // SAFETY: caller guarantees `ptrs` is a null-terminated pointer array.
      let ptr = unsafe { *ptrs.add(i) };
      if ptr.is_null() {
        break;
      }
      out.push(CPath::from_cstr_in(
        // SAFETY: caller guarantees each entry is a valid NUL-terminated string.
        unsafe { std::ffi::CStr::from_ptr(ptr) },
        crate::alloc::global(),
      ));
      i += 1;
    }
    Some(out)
  }

  // SAFETY: caller guarantees `argv` is null or a null-terminated C string array.
  let Some(argv) = (unsafe { collect_cstr_array(argv) }) else {
    callback(-libc::EINVAL as libc::intptr_t);
    return;
  };
  let envp = if envp.is_null() {
    None
  } else {
    // SAFETY: caller guarantees `envp` is a null-terminated C string array.
    Some(unsafe { collect_cstr_array(envp) }.unwrap_or_default())
  };

  // SAFETY: caller guarantees lio is null or valid per fn contract.
  let Some(lio) = (unsafe { handle(lio) }) else {
    callback(-libc::EINVAL as libc::intptr_t);
    return;
  };

  api::spawn(path, argv, envp).with_lio(&lio.inner).when_done(move |res| {
    callback(match res {
      Ok(pid) => pid.as_raw() as libc::intptr_t,
      Err(e) => -e.raw_os_error().unwrap_or(1) as libc::intptr_t,
    });
  });
}

const fn link_kind_from_ffi(kind: libc::c_int) -> Result<api::LinkKind, ()> {
  match kind {
    0 => Ok(api::LinkKind::Hard),
    1 => Ok(api::LinkKind::Soft),
    _ => Err(()),
  }
}

#[cfg(test)]
#[cfg(unix)]
#[allow(clippy::undocumented_unsafe_blocks)]
mod sockaddr_tests {
  use super::*;
  use std::sync::atomic::{AtomicI32, Ordering};

  // Separate callback slots: these tests run concurrently by default.
  const PENDING: libc::c_int = 12345;
  static INVALID_ADDR_RESULT: AtomicI32 = AtomicI32::new(PENDING);
  static BIND_ROUTE_RESULT: AtomicI32 = AtomicI32::new(PENDING);
  extern "C" fn invalid_addr_callback(code: libc::c_int) {
    INVALID_ADDR_RESULT.store(code, Ordering::SeqCst);
  }
  extern "C" fn invalid_sendto_callback(
    code: libc::c_int,
    buf: *mut u8,
    len: usize,
  ) {
    assert!(buf.is_null());
    assert_eq!(len, 0);
    INVALID_ADDR_RESULT.store(code, Ordering::SeqCst);
  }
  extern "C" fn bind_route_callback(code: libc::c_int) {
    BIND_ROUTE_RESULT.store(code, Ordering::SeqCst);
  }

  #[test]
  fn socket_parts_use_platform_constants() {
    let parts =
      |d, t, p| socket_parts_from_ffi(d, t, p).map(|(d, t, _)| (d, t));
    assert!(matches!(
      parts(libc::AF_UNIX, libc::SOCK_STREAM, 0),
      Ok((SockDomain::UNIX, SockType::STREAM))
    ));
    assert!(matches!(
      parts(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP),
      Ok((SockDomain::IPV4, SockType::DGRAM))
    ));
    assert!(matches!(
      parts(libc::AF_INET6, libc::SOCK_STREAM, libc::IPPROTO_TCP),
      Ok((SockDomain::IPV6, SockType::STREAM))
    ));
    assert_eq!(
      parts(libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_ICMP).err(),
      Some(libc::EPROTONOSUPPORT)
    );
    assert_eq!(parts(3, libc::SOCK_STREAM, 0).err(), Some(libc::EAFNOSUPPORT));
  }

  #[test]
  fn short_and_unaligned_addresses() {
    for addr in [
      SocketAddr::from(([127, 0, 0, 1], 4321)),
      SocketAddr::from((Ipv6Addr::LOCALHOST, 4321)),
      SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
        4321,
        7,
        3,
      )),
    ] {
      short_and_unaligned_addresses_parse(addr);
    }
  }

  /// Parses `addr` from an unaligned copy, and rejects every truncation of
  /// it, both directly and through the FFI calls that take an address.
  fn short_and_unaligned_addresses_parse(addr: SocketAddr) {
    let len = match addr {
      SocketAddr::V4(_) => size_of::<libc::sockaddr_in>(),
      SocketAddr::V6(_) => size_of::<libc::sockaddr_in6>(),
    };
    let storage = std_socketaddr_into_libc(addr);
    let mut bytes = vec![0u8; len + 1];
    // SAFETY: Both byte ranges are valid and do not overlap.
    unsafe {
      ptr::copy_nonoverlapping(
        (&raw const storage).cast::<u8>(),
        bytes.as_mut_ptr().add(1),
        len,
      );
    }
    let raw = unsafe { bytes.as_ptr().add(1) }.cast::<libc::sockaddr>();
    assert_eq!(sockaddr_to_socketaddr(raw, len as libc::socklen_t), Some(addr));
    let family_end = mem::offset_of!(libc::sockaddr, sa_family)
      + size_of::<libc::sa_family_t>();
    for short in [0, family_end - 1, family_end, len - 1] {
      assert_eq!(sockaddr_to_socketaddr(raw, short as libc::socklen_t), None);
    }
    assert_eq!(
      sockaddr_to_socketaddr(ptr::null(), len as libc::socklen_t),
      None
    );
    short_and_unaligned_addresses_reject(raw, len);
  }

  /// The address FFI paths must reject a truncated address before accessing
  /// the handle or fd, and keep their EINVAL callback contract.
  fn short_and_unaligned_addresses_reject(
    raw: *const libc::sockaddr,
    len: usize,
  ) {
    INVALID_ADDR_RESULT.store(PENDING, Ordering::SeqCst);
    unsafe {
      lio_bind(ptr::null_mut(), -1, raw, (len - 1) as _, invalid_addr_callback);
    };
    assert_eq!(INVALID_ADDR_RESULT.load(Ordering::SeqCst), -libc::EINVAL);
    INVALID_ADDR_RESULT.store(PENDING, Ordering::SeqCst);
    unsafe {
      lio_connect(
        ptr::null_mut(),
        -1,
        raw,
        (len - 1) as _,
        invalid_addr_callback,
      );
    };
    assert_eq!(INVALID_ADDR_RESULT.load(Ordering::SeqCst), -libc::EINVAL);
    INVALID_ADDR_RESULT.store(PENDING, Ordering::SeqCst);
    unsafe {
      lio_sendto(
        ptr::null_mut(),
        -1,
        ptr::null_mut(),
        0,
        0,
        raw,
        (len - 1) as _,
        invalid_sendto_callback,
      );
    };
    assert_eq!(INVALID_ADDR_RESULT.load(Ordering::SeqCst), -libc::EINVAL);
  }

  #[test]
  fn unaligned_ipv4_bind_route() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let storage = std_socketaddr_into_libc(addr);
    let len = size_of::<libc::sockaddr_in>();
    let mut bytes = vec![0u8; len + 1];
    unsafe {
      ptr::copy_nonoverlapping(
        (&raw const storage).cast::<u8>(),
        bytes.as_mut_ptr().add(1),
        len,
      );
    }
    let raw = unsafe { bytes.as_ptr().add(1) }.cast::<libc::sockaddr>();
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    assert!(fd >= 0);
    let lio = lio_create(16);
    assert!(!lio.is_null());
    BIND_ROUTE_RESULT.store(PENDING, Ordering::SeqCst);
    unsafe { lio_bind(lio, fd as _, raw, len as _, bind_route_callback) };
    for _ in 0..1000 {
      if BIND_ROUTE_RESULT.load(Ordering::SeqCst) != PENDING {
        break;
      }
      unsafe { lio_tick(lio) };
    }
    assert_eq!(BIND_ROUTE_RESULT.load(Ordering::SeqCst), 0);
    unsafe {
      lio_destroy(lio);
      libc::close(fd);
    }
  }
}

#[cfg(test)]
#[cfg(unix)]
mod rw_offset_tests {
  use super::*;
  use std::os::fd::AsRawFd;
  use std::sync::Mutex;

  /// `(result, buf, len)` from the last read or write callback.
  static DONE: Mutex<Option<(libc::c_int, usize, usize)>> = Mutex::new(None);
  /// Held by each test: they share `DONE`.
  static SERIAL: Mutex<()> = Mutex::new(());
  extern "C" fn on_rw(code: libc::c_int, buf: *mut u8, len: usize) {
    *DONE.lock().unwrap() = Some((code, buf as usize, len));
  }

  /// Ticks `lio` until the callback ran; returns its result and the buffer.
  fn wait(lio: *mut lio_handle_t) -> (libc::c_int, Vec<u8>) {
    for _ in 0..5_000 {
      if let Some((code, buf, len)) = DONE.lock().unwrap().take() {
        // SAFETY: the callback hands back the buffer from `lio_buf_alloc`.
        let bytes =
          unsafe { std::slice::from_raw_parts(buf as *const u8, len) }.to_vec();
        // SAFETY: as above; it is not used after this.
        unsafe { lio_buf_free(buf as *mut u8) };
        return (code, bytes);
      }
      // SAFETY: `lio` is a live handle from `lio_create`.
      unsafe { lio_tick(lio) };
      std::thread::sleep(Duration::from_millis(1));
    }
    panic!("read/write callback never ran");
  }

  fn buf_with(bytes: &[u8]) -> *mut u8 {
    let buf = lio_buf_alloc(bytes.len());
    // SAFETY: `buf` holds `bytes.len()` bytes.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len()) };
    buf
  }

  /// Offsets past 4 GiB reach the file. `lio_write_at` used to truncate them
  /// to 32 bits, so a write at 5 GiB landed at 1 GiB. The file is sparse.
  #[test]
  #[cfg_attr(miri, ignore = "needs a real backend")]
  fn read_write_at_past_4_gib() {
    let _serial =
      SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    const OFFSET: u64 = 5 << 30;
    let data = b"past 4 GiB";
    let path = std::env::temp_dir()
      .join(format!("lio_ffi_rw_past_4_gib_{}", std::process::id()));
    let file = std::fs::OpenOptions::new()
      .read(true)
      .write(true)
      .create(true)
      .truncate(true)
      .open(&path)
      .unwrap();
    let fd = file.as_raw_fd() as libc::intptr_t;
    let lio = lio_create(16);
    assert!(!lio.is_null());

    // SAFETY: valid handle, fd and `lio_buf_alloc` buffer of `data.len()`.
    unsafe { lio_write_at(lio, fd, buf_with(data), data.len(), OFFSET, on_rw) };
    assert_eq!(wait(lio), (data.len() as libc::c_int, data.to_vec()));
    assert_eq!(file.metadata().unwrap().len(), OFFSET + data.len() as u64);

    let zeros = vec![0; data.len()];
    // SAFETY: as above.
    unsafe {
      lio_read_at(lio, fd, buf_with(&zeros), data.len(), OFFSET, on_rw);
    };
    assert_eq!(wait(lio), (data.len() as libc::c_int, data.to_vec()));

    // Where the truncated offset pointed, the file is still a hole.
    // SAFETY: as above.
    unsafe {
      lio_read_at(
        lio,
        fd,
        buf_with(data),
        data.len(),
        u64::from(OFFSET as u32),
        on_rw,
      );
    };
    assert_eq!(wait(lio), (data.len() as libc::c_int, zeros));

    // SAFETY: `lio` is not used after this.
    unsafe { lio_destroy(lio) };
    drop(file);
    std::fs::remove_file(path).unwrap();
  }

  /// An offset past `INT64_MAX` fails with `-EINVAL` and hands the buffer
  /// back untouched, without a handle or descriptor being used. A write
  /// reports `len = buf_len`, a failed read `len = 0`.
  #[test]
  fn offset_past_int64_max_is_einval() {
    let _serial =
      SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for offset in [i64::MAX as u64 + 1, u64::MAX] {
      // SAFETY: rejected before `lio` or the fd are used; the buffer comes
      // from `lio_buf_alloc`.
      unsafe {
        lio_write_at(ptr::null_mut(), -1, buf_with(b"data"), 4, offset, on_rw);
      };
      assert_eq!(wait(ptr::null_mut()), (-libc::EINVAL, b"data".to_vec()));
      // SAFETY: as above.
      unsafe {
        lio_read_at(ptr::null_mut(), -1, buf_with(b"data"), 4, offset, on_rw);
      };
      assert_eq!(wait(ptr::null_mut()), (-libc::EINVAL, Vec::new()));
    }
  }
}

/// Translates POSIX `O_*` open flags from C callers to [`api::OpenFlags`].
///
/// Returns `None` for flags lio does not model, so they are rejected rather
/// than silently dropped. `O_CLOEXEC` is accepted; lio always sets it.
fn open_flags_from_posix(bits: libc::c_int) -> Option<api::OpenFlags> {
  use api::OpenFlags;
  let mut flags = match bits & libc::O_ACCMODE {
    libc::O_RDONLY => OpenFlags::READ,
    libc::O_WRONLY => OpenFlags::WRITE,
    libc::O_RDWR => OpenFlags::READ | OpenFlags::WRITE,
    _ => return None,
  };
  let mut rest = bits & !libc::O_ACCMODE & !libc::O_CLOEXEC;
  for (native, flag) in [
    (libc::O_APPEND, OpenFlags::APPEND),
    (libc::O_CREAT, OpenFlags::CREATE),
    (libc::O_TRUNC, OpenFlags::TRUNCATE),
    (libc::O_EXCL, OpenFlags::EXCLUSIVE),
    (libc::O_DIRECTORY, OpenFlags::DIRECTORY),
    (libc::O_NOFOLLOW, OpenFlags::NOFOLLOW),
  ] {
    if rest & native != 0 {
      flags |= flag;
      rest &= !native;
    }
  }
  (rest == 0).then_some(flags)
}

/// Translates POSIX `MSG_*` receive flags from C callers to
/// [`api::RecvFlags`].
///
/// Returns `None` for flags lio does not model, so they are rejected rather
/// than silently dropped.
fn recv_flags_from_posix(bits: libc::c_int) -> Option<api::RecvFlags> {
  use api::RecvFlags;
  let mut flags = RecvFlags::empty();
  let mut rest = bits;
  for (native, flag) in
    [(libc::MSG_PEEK, RecvFlags::PEEK), (libc::MSG_OOB, RecvFlags::OOB)]
  {
    if rest & native != 0 {
      flags |= flag;
      rest &= !native;
    }
  }
  (rest == 0).then_some(flags)
}

/// Translates POSIX `MSG_*` send flags from C callers to [`api::SendFlags`].
///
/// Returns `None` for flags lio does not model, so they are rejected rather
/// than silently dropped. `MSG_NOSIGNAL` is accepted; lio always sets it.
fn send_flags_from_posix(bits: libc::c_int) -> Option<api::SendFlags> {
  use api::SendFlags;
  let mut flags = SendFlags::empty();
  let mut rest = bits & !libc::MSG_NOSIGNAL;
  for (native, flag) in [
    (libc::MSG_OOB, SendFlags::OOB),
    (libc::MSG_DONTROUTE, SendFlags::DONTROUTE),
  ] {
    if rest & native != 0 {
      flags |= flag;
      rest &= !native;
    }
  }
  (rest == 0).then_some(flags)
}

/// Translates a POSIX `mode_t` from C callers to [`api::FileMode`].
///
/// Returns `None` if `mode` sets anything but permission bits, such as
/// file-type bits.
fn file_mode_from_posix(mode: libc::mode_t) -> Option<api::FileMode> {
  use api::FileMode;
  let mut out = FileMode::empty();
  let mut rest = mode;
  for (native, flag) in [
    (libc::S_IRUSR, FileMode::OWNER_READ),
    (libc::S_IWUSR, FileMode::OWNER_WRITE),
    (libc::S_IXUSR, FileMode::OWNER_EXECUTE),
    (libc::S_IRGRP, FileMode::GROUP_READ),
    (libc::S_IWGRP, FileMode::GROUP_WRITE),
    (libc::S_IXGRP, FileMode::GROUP_EXECUTE),
    (libc::S_IROTH, FileMode::OTHER_READ),
    (libc::S_IWOTH, FileMode::OTHER_WRITE),
    (libc::S_IXOTH, FileMode::OTHER_EXECUTE),
    (libc::S_ISUID, FileMode::SET_USER_ID),
    (libc::S_ISGID, FileMode::SET_GROUP_ID),
    (libc::S_ISVTX, FileMode::STICKY),
  ] {
    if rest & native != 0 {
      out |= flag;
      rest &= !native;
    }
  }
  (rest == 0).then_some(out)
}

#[cfg(test)]
#[allow(clippy::undocumented_unsafe_blocks)]
mod buffer_ownership_tests {
  //! lio borrows C buffers and never frees them. These tests drive the
  //! scripted backend, which writes into read buffers when an operation
  //! completes or is stopped, as the kernel would, so Miri also checks that lio neither frees nor
  //! touches C memory it does not own at the wrong time.

  use super::*;
  use crate::backend::Checked;
  use crate::backend::testing::{POISON, ScriptedBackend};
  use std::sync::Mutex;

  /// What a buffer callback reported: result, pointer and length.
  type Report = Mutex<Vec<(libc::c_int, usize, usize)>>;

  fn record(report: &Report, code: libc::c_int, buf: *mut u8, len: usize) {
    report.lock().unwrap().push((code, buf as usize, len));
  }

  fn take(report: &Report) -> Vec<(libc::c_int, usize, usize)> {
    mem::take(&mut *report.lock().unwrap())
  }

  /// A C handle over a scripted backend, which never touches a descriptor.
  fn scripted_handle(backend: &ScriptedBackend) -> *mut lio_handle_t {
    let inner =
      Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    Box::into_raw(Box::new(lio_handle_t { inner }))
  }

  fn complete_all(lio: *mut lio_handle_t, backend: &ScriptedBackend, n: isize) {
    unsafe { lio_tick(lio) };
    let res = if n >= 0 {
      Ok(n as usize)
    } else {
      Err(Error::from_os(ErrorKind::Other, -n as i32))
    };
    backend.complete_all(res);
    unsafe { lio_tick(lio) };
  }

  #[test]
  fn read_reports_bytes_read_and_frees_by_pointer_alone() {
    static READ: Report = Mutex::new(Vec::new());
    extern "C" fn on_read(code: libc::c_int, buf: *mut u8, len: usize) {
      record(&READ, code, buf, len);
    }

    let backend = ScriptedBackend::new_in(crate::alloc::global());
    let lio = scripted_handle(&backend);
    let buf = lio_buf_alloc(4096);
    assert!(!buf.is_null());
    unsafe { lio_read(lio, 0, buf, 4096, on_read) };
    complete_all(lio, &backend, 100);

    assert_eq!(take(&READ), [(100, buf as usize, 100)]);
    let read = unsafe { std::slice::from_raw_parts(buf, 100) };
    assert!(read.iter().all(|&b| b == POISON));
    // The documented release takes no length. It used to take one, and C
    // passing the reported `len` (100, not 4096) freed with the wrong layout.
    unsafe {
      lio_buf_free(buf);
      lio_destroy(lio);
    }
  }

  #[test]
  fn buffers_from_any_allocator_stay_with_the_caller() {
    static DONE: Report = Mutex::new(Vec::new());
    extern "C" fn on_done(code: libc::c_int, buf: *mut u8, len: usize) {
      record(&DONE, code, buf, len);
    }

    let backend = ScriptedBackend::new_in(crate::alloc::global());
    let lio = scripted_handle(&backend);

    // Part of a Rust allocation, a `malloc` allocation, and a stack array.
    let mut vec = vec![7u8; 64];
    let part = unsafe { vec.as_mut_ptr().add(16) };
    let malloced = unsafe { libc::malloc(32) }.cast::<u8>();
    assert!(!malloced.is_null());
    let mut stack = *b"stack data";
    unsafe {
      lio_read(lio, 0, part, 8, on_done);
      lio_recv(lio, 0, malloced, 32, 0, on_done);
      lio_send(lio, 0, stack.as_mut_ptr(), stack.len(), 0, on_done);
    }
    complete_all(lio, &backend, 3);

    let mut reports = take(&DONE);
    reports.sort_unstable();
    let mut expected = [
      (3, part as usize, 3),
      (3, malloced as usize, 3),
      (3, stack.as_ptr() as usize, stack.len()),
    ];
    expected.sort_unstable();
    assert_eq!(reports, expected);

    // Only the lent bytes were written, and every buffer is still ours.
    assert!(vec[..16].iter().all(|&b| b == 7));
    assert!(vec[16..24].iter().all(|&b| b == POISON));
    assert!(vec[24..].iter().all(|&b| b == 7));
    assert_eq!(&stack, b"stack data");
    vec.extend_from_slice(&[1; 1024]);
    unsafe {
      libc::free(malloced.cast());
      lio_destroy(lio);
    }
  }

  #[test]
  fn destroy_with_operations_in_flight_leaves_buffers_to_the_caller() {
    static NEVER: Report = Mutex::new(Vec::new());
    extern "C" fn on_done(code: libc::c_int, buf: *mut u8, len: usize) {
      record(&NEVER, code, buf, len);
    }

    let backend = ScriptedBackend::new_in(crate::alloc::global());
    let lio = scripted_handle(&backend);
    let mut read_buf = vec![0u8; 32];
    let mut write_buf = b"in flight".to_vec();
    unsafe {
      lio_read(lio, 0, read_buf.as_mut_ptr(), read_buf.len(), on_done);
      lio_write(lio, 0, write_buf.as_mut_ptr(), write_buf.len(), on_done);
      lio_tick(lio);
    }
    assert_eq!(backend.in_flight().len(), 2);

    unsafe { lio_destroy(lio) };

    assert!(take(&NEVER).is_empty(), "destroyed operations never call back");
    // Draining wrote into the read buffer like a kernel finishing the request,
    // and both buffers are still valid and owned here.
    assert!(read_buf.iter().all(|&b| b == POISON));
    assert_eq!(write_buf, b"in flight");
    read_buf.extend_from_slice(&[1; 1024]);
    write_buf.extend_from_slice(&[1; 1024]);
  }

  #[test]
  fn null_buffer_is_rejected_unless_empty() {
    static DONE: Report = Mutex::new(Vec::new());
    extern "C" fn on_done(code: libc::c_int, buf: *mut u8, len: usize) {
      record(&DONE, code, buf, len);
    }

    // Rejected before the handle is used.
    unsafe {
      lio_read(ptr::null_mut(), 0, ptr::null_mut(), 16, on_done);
      lio_write(ptr::null_mut(), 0, ptr::null_mut(), 16, on_done);
    }
    assert_eq!(take(&DONE), [(-libc::EINVAL, 0, 0), (-libc::EINVAL, 0, 0)]);

    let backend = ScriptedBackend::new_in(crate::alloc::global());
    let lio = scripted_handle(&backend);
    unsafe { lio_read(lio, 0, ptr::null_mut(), 0, on_done) };
    complete_all(lio, &backend, 0);
    assert_eq!(take(&DONE), [(0, 0, 0)]);
    unsafe { lio_destroy(lio) };
  }

  #[test]
  fn readdir_allocations_free_by_pointer_alone() {
    for len in [0, 1, 2, 3, 7, 32, 100, 1024] {
      let raw: Vec<u8> = (0..len).map(|i| i as u8).collect();
      let raw_ptr = malloc_copy(&raw).unwrap();
      assert_eq!(raw_ptr.is_null(), len == 0);
      if len > 0 {
        assert_eq!(unsafe { std::slice::from_raw_parts(raw_ptr, len) }, raw);
      }
      unsafe { lio_buf_free(raw_ptr) };

      let entries: Vec<lio_dir_entry_t> = (0..len)
        .map(|i| lio_dir_entry_t {
          name_offset: i as u32,
          ..Default::default()
        })
        .collect();
      let entries_ptr = malloc_copy(&entries).unwrap();
      if len > 0 {
        assert!(entries_ptr.is_aligned());
        let copied = unsafe { std::slice::from_raw_parts(entries_ptr, len) };
        for (i, entry) in copied.iter().enumerate() {
          assert_eq!(entry.name_offset, i as u32);
        }
      }
      unsafe { lio_dir_entries_free(entries_ptr) };
    }
    unsafe {
      lio_buf_free(ptr::null_mut());
      lio_dir_entries_free(ptr::null_mut());
      lio_sockaddr_free(ptr::null());
    }
  }
}

#[cfg(test)]
#[allow(clippy::undocumented_unsafe_blocks)]
mod soundness_tests {
  use super::*;
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
  use std::thread::ThreadId;

  #[test]
  fn null_handle_is_rejected_safely() {
    static CODE: AtomicI32 = AtomicI32::new(0);
    extern "C" fn on_code(code: libc::c_int) {
      CODE.store(code, Ordering::SeqCst);
    }

    assert_eq!(unsafe { lio_tick(ptr::null_mut()) }, -1);

    CODE.store(0, Ordering::SeqCst);
    unsafe { lio_nop(ptr::null_mut(), on_code) };
    assert_eq!(CODE.load(Ordering::SeqCst), -libc::EINVAL);

    CODE.store(0, Ordering::SeqCst);
    unsafe { lio_interval(ptr::null_mut(), 10, on_code) };
    assert_eq!(CODE.load(Ordering::SeqCst), -libc::EINVAL);
  }

  #[test]
  fn reentrant_ffi_call_inside_tick_callback() {
    static HANDLE: Mutex<usize> = Mutex::new(0);
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn on_first(code: libc::c_int) {
      assert_eq!(code, 0);
      CALLS.fetch_add(1, Ordering::SeqCst);
      let lio = *HANDLE.lock().unwrap() as *mut lio_handle_t;
      unsafe { lio_nop(lio, on_second) };
    }
    extern "C" fn on_second(code: libc::c_int) {
      assert_eq!(code, 0);
      CALLS.fetch_add(1, Ordering::SeqCst);
    }

    let lio = lio_create(16);
    assert!(!lio.is_null());
    *HANDLE.lock().unwrap() = lio as usize;
    CALLS.store(0, Ordering::SeqCst);

    unsafe { lio_nop(lio, on_first) };
    for _ in 0..100 {
      if CALLS.load(Ordering::SeqCst) == 2 {
        break;
      }
      unsafe { lio_tick(lio) };
    }
    assert_eq!(CALLS.load(Ordering::SeqCst), 2);
    unsafe { lio_destroy(lio) };
  }

  #[test]
  #[cfg_attr(miri, ignore = "needs a real backend")]
  fn interval_runs_on_tick_thread_and_stops_after_destroy() {
    static TICKS: AtomicUsize = AtomicUsize::new(0);
    static TICK_THREAD: Mutex<Option<ThreadId>> = Mutex::new(None);
    extern "C" fn on_tick(code: libc::c_int) {
      assert_eq!(code, 0);
      *TICK_THREAD.lock().unwrap() = Some(std::thread::current().id());
      TICKS.fetch_add(1, Ordering::SeqCst);
    }

    let lio = lio_create(16);
    assert!(!lio.is_null());
    TICKS.store(0, Ordering::SeqCst);
    *TICK_THREAD.lock().unwrap() = None;

    unsafe { lio_interval(lio, 5, on_tick) };
    for _ in 0..200 {
      if TICKS.load(Ordering::SeqCst) >= 2 {
        break;
      }
      unsafe { lio_tick(lio) };
      std::thread::sleep(Duration::from_millis(2));
    }
    let count_before_destroy = TICKS.load(Ordering::SeqCst);
    assert!(count_before_destroy >= 2);
    assert_eq!(*TICK_THREAD.lock().unwrap(), Some(std::thread::current().id()));

    unsafe { lio_destroy(lio) };
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(TICKS.load(Ordering::SeqCst), count_before_destroy);
  }
}

#[cfg(test)]
mod header_tests {
  /// cbindgen emits every public item it finds in the crate, whatever its
  /// `cfg`. Only the C API's own names may reach the header: anything else
  /// (errno codes above all) would clash with the system headers.
  #[test]
  fn header_defines_only_c_api_names() {
    let header = include_str!("../include/lio.h");
    for line in header.lines() {
      let name = if let Some(rest) = line.strip_prefix("#define ") {
        rest.split_whitespace().next()
      } else if let Some(rest) = line.strip_prefix("typedef struct ") {
        rest.split_whitespace().next()
      } else {
        None
      };
      let Some(name) = name else { continue };
      if !name.starts_with("lio_") {
        assert!(
          matches!(name, "LIO_H" | "sockaddr" | "sockaddr_storage"),
          "lio.h defines `{name}`, which is not part of the C API"
        );
      }
    }
  }
}
