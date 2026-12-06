//! Test helpers shared by the integration tests.
//!
//! Platform differences live here so the tests themselves stay portable.
//! Each test binary uses only some of them.

#![allow(dead_code)]

use std::{
  cell::RefCell,
  collections::VecDeque,
  ffi::CString,
  fs::File,
  mem::ManuallyDrop,
  net::{SocketAddr, TcpListener, TcpStream},
  path::PathBuf,
  rc::Rc,
  sync::mpsc,
  time::Duration,
};

use lio::{DirHandle, Handle, Lio, LocalReceiver, Receiver, Sender};

#[derive(Clone)]
pub struct LocalTx<T>(Rc<RefCell<VecDeque<T>>>);

pub struct LocalRx<T>(Rc<RefCell<VecDeque<T>>>);

pub fn local_channel<T>() -> (LocalTx<T>, LocalRx<T>) {
  let q = Rc::new(RefCell::new(VecDeque::new()));
  (LocalTx(Rc::clone(&q)), LocalRx(q))
}

impl<T> Sender<T> for LocalTx<T> {
  fn send(self, item: T) {
    self.0.borrow_mut().push_back(item);
  }
}

pub fn poll_until_local_recv<T>(lio: &mut Lio, receiver: &LocalRx<T>) -> T {
  for _ in 0..1_000 {
    if let Some(result) = receiver.0.borrow_mut().pop_front() {
      return result;
    }
    let _ = lio.run_timeout(Duration::from_millis(5));
  }
  panic!("poll_until_local_recv exceeded 1000 waits");
}

#[cfg(unix)]
pub fn socket_resource(socket: impl std::os::fd::IntoRawFd) -> Handle {
  use std::os::fd::{FromRawFd, OwnedFd};
  // SAFETY: the socket hands its owned descriptor to `Handle` once.
  Handle::from(unsafe { OwnedFd::from_raw_fd(socket.into_raw_fd()) })
}

#[cfg(windows)]
pub fn socket_resource(
  socket: impl std::os::windows::io::IntoRawSocket,
) -> Handle {
  use std::os::windows::io::{FromRawHandle, OwnedHandle};
  // SAFETY: the socket hands its owned handle to `Handle` once.
  Handle::from(unsafe {
    OwnedHandle::from_raw_handle(socket.into_raw_socket() as _)
  })
}

pub fn file_resource(file: File) -> Handle {
  #[cfg(unix)]
  {
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
    // SAFETY: the file hands its owned descriptor to `Handle` once.
    Handle::from(unsafe { OwnedFd::from_raw_fd(file.into_raw_fd()) })
  }
  #[cfg(windows)]
  {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};
    // SAFETY: the file hands its owned handle to `Handle` once.
    Handle::from(unsafe {
      OwnedHandle::from_raw_handle(file.into_raw_handle())
    })
  }
}

pub fn file_mode(octal: u32) -> lio::api::FileMode {
  lio::api::FileMode::from_octal(octal).expect("mode sets only permission bits")
}

pub fn open_dir(path: &std::path::Path) -> DirHandle {
  #[cfg(unix)]
  let dir = File::open(path);
  #[cfg(windows)]
  let dir = {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).custom_flags(0x0200_0000).open(path)
  };
  let h = file_resource(dir.expect("failed to open directory"));
  DirHandle::try_from_handle(&h).expect("directory handle")
}

pub fn invalid_resource() -> Handle {
  Handle::invalid()
}

pub fn as_tcp_stream(res: &Handle) -> ManuallyDrop<TcpStream> {
  #[cfg(unix)]
  {
    use std::os::fd::FromRawFd;
    let fd = res.try_as_raw_fd().expect("expected OS fd");
    // SAFETY: `ManuallyDrop` never closes the borrowed descriptor.
    ManuallyDrop::new(unsafe { TcpStream::from_raw_fd(fd) })
  }
  #[cfg(windows)]
  {
    use std::os::windows::io::FromRawSocket;
    let h = res.try_as_raw_handle().expect("expected OS handle");
    // SAFETY: `ManuallyDrop` never closes the borrowed socket.
    ManuallyDrop::new(unsafe { TcpStream::from_raw_socket(h as u64) })
  }
}

pub fn raw_id(res: &Handle) -> u64 {
  if let Some(slot) = res.fixed_slot() {
    return (1u64 << 63) | u64::from(slot.as_raw());
  }
  #[cfg(unix)]
  {
    res.try_as_raw_fd().expect("expected OS fd") as u64
  }
  #[cfg(windows)]
  {
    res.try_as_raw_handle().expect("expected OS handle") as u64
  }
}

// ============================================================================
// Socket creation and inspection
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
  Stream,
  Datagram,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
  Ipv4,
  Ipv6,
  Unix,
}

#[cfg(unix)]
fn create_socket(family: Family, kind: SocketKind) -> Handle {
  use std::os::fd::{FromRawFd, OwnedFd};
  let domain = match family {
    Family::Ipv4 => libc::AF_INET,
    Family::Ipv6 => libc::AF_INET6,
    Family::Unix => libc::AF_UNIX,
  };
  let ty = match kind {
    SocketKind::Stream => libc::SOCK_STREAM,
    SocketKind::Datagram => libc::SOCK_DGRAM,
  };
  // SAFETY: plain socket creation.
  let fd = unsafe { libc::socket(domain, ty, 0) };
  assert!(fd >= 0, "socket() failed: {}", std::io::Error::last_os_error());
  // SAFETY: `fd` is a fresh descriptor owned by the returned Handle.
  Handle::from(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(windows)]
fn create_socket(family: Family, kind: SocketKind) -> Handle {
  use std::os::windows::io::{FromRawHandle, OwnedHandle};
  use windows_sys::Win32::Networking::WinSock as ws;
  drop(std::net::UdpSocket::bind("127.0.0.1:0"));
  let domain = match family {
    Family::Ipv4 => ws::AF_INET,
    Family::Ipv6 => ws::AF_INET6,
    Family::Unix => ws::AF_UNIX,
  };
  let ty = match kind {
    SocketKind::Stream => ws::SOCK_STREAM,
    SocketKind::Datagram => ws::SOCK_DGRAM,
  };
  // SAFETY: plain socket creation.
  let socket = unsafe {
    ws::WSASocketW(
      domain as i32,
      ty,
      0,
      std::ptr::null(),
      0,
      ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
    )
  };
  assert_ne!(
    socket,
    ws::INVALID_SOCKET,
    "WSASocketW failed: {}",
    std::io::Error::last_os_error()
  );
  // SAFETY: `socket` is fresh and owned by the returned Handle.
  Handle::from(unsafe { OwnedHandle::from_raw_handle(socket as _) })
}

pub fn unix_stream_socket() -> Handle {
  create_socket(Family::Unix, SocketKind::Stream)
}

pub fn tcp_socket() -> Handle {
  create_socket(Family::Ipv4, SocketKind::Stream)
}

pub fn tcp6_socket() -> Handle {
  create_socket(Family::Ipv6, SocketKind::Stream)
}

pub fn udp_socket() -> Handle {
  create_socket(Family::Ipv4, SocketKind::Datagram)
}

pub fn socket_kind(res: &Handle) -> SocketKind {
  let mut ty: i32 = 0;
  #[cfg(unix)]
  {
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    let fd = res.try_as_raw_fd().expect("expected OS fd");
    // SAFETY: `ty`/`len` are valid output storage for `SO_TYPE`.
    let rc = unsafe {
      libc::getsockopt(
        fd,
        libc::SOL_SOCKET,
        libc::SO_TYPE,
        (&mut ty as *mut i32).cast(),
        &mut len,
      )
    };
    assert_eq!(rc, 0, "getsockopt: {}", std::io::Error::last_os_error());
    match ty {
      libc::SOCK_STREAM => SocketKind::Stream,
      libc::SOCK_DGRAM => SocketKind::Datagram,
      other => panic!("unexpected socket type {other}"),
    }
  }
  #[cfg(windows)]
  {
    use windows_sys::Win32::Networking::WinSock as ws;
    let mut len = std::mem::size_of::<i32>() as i32;
    let h = res.try_as_raw_handle().expect("expected OS handle");
    // SAFETY: `ty`/`len` are valid output storage for `SO_TYPE`.
    let rc = unsafe {
      ws::getsockopt(
        h as ws::SOCKET,
        ws::SOL_SOCKET,
        ws::SO_TYPE,
        (&mut ty as *mut i32).cast(),
        &mut len,
      )
    };
    assert_eq!(rc, 0, "getsockopt: {}", std::io::Error::last_os_error());
    match ty {
      ws::SOCK_STREAM => SocketKind::Stream,
      ws::SOCK_DGRAM => SocketKind::Datagram,
      other => panic!("unexpected socket type {other}"),
    }
  }
}

pub fn set_reuse_addr(res: &Handle) {
  let on: i32 = 1;
  #[cfg(unix)]
  // SAFETY: `on` is a valid `int` option value.
  let rc = unsafe {
    let fd = res.try_as_raw_fd().expect("expected OS fd");
    libc::setsockopt(
      fd,
      libc::SOL_SOCKET,
      libc::SO_REUSEADDR,
      (&on as *const i32).cast(),
      std::mem::size_of::<i32>() as libc::socklen_t,
    )
  };
  #[cfg(windows)]
  // SAFETY: `on` is a valid `int` option value.
  let rc = unsafe {
    use windows_sys::Win32::Networking::WinSock as ws;
    let h = res.try_as_raw_handle().expect("expected OS handle");
    ws::setsockopt(
      h as ws::SOCKET,
      ws::SOL_SOCKET,
      ws::SO_REUSEADDR,
      (&on as *const i32).cast(),
      std::mem::size_of::<i32>() as i32,
    )
  };
  assert_eq!(rc, 0, "setsockopt: {}", std::io::Error::last_os_error());
}

/// The error code for "the caller's buffer is too small" (`getcwd`):
/// `ERANGE` on Unix, `ERROR_INSUFFICIENT_BUFFER` on Windows.
#[cfg(unix)]
pub const BUFFER_TOO_SMALL: i32 = libc::ERANGE;
#[cfg(windows)]
pub const BUFFER_TOO_SMALL: i32 = 122;

// ============================================================================
// Paths
// ============================================================================

/// Creates a symlink to a file.
pub fn symlink_file(target: &std::path::Path, link: &std::path::Path) {
  #[cfg(unix)]
  std::os::unix::fs::symlink(target, link).expect("symlink failed");
  #[cfg(windows)]
  std::os::windows::fs::symlink_file(target, link).expect("symlink failed");
}

/// A path in the system temp directory, unique to this process and `name`.
pub fn temp_path(name: &str) -> PathBuf {
  std::env::temp_dir().join(format!("lio_test_{}_{}", name, std::process::id()))
}

/// Like [`temp_path`], as the `CString` the path-based APIs take.
pub fn temp_cpath(name: &str) -> CString {
  path_to_cstring(&temp_path(name))
}

pub fn path_to_cstring(path: &std::path::Path) -> CString {
  CString::new(path.to_str().expect("test paths are UTF-8"))
    .expect("test paths have no NUL bytes")
}

pub struct TcpPair {
  pub server_sock: Handle,
  pub client_sock: Handle,
  pub accepted_fd: Handle,
}

pub fn setup_tcp_pair(_lio: &mut Lio) -> TcpPair {
  let listener =
    TcpListener::bind("127.0.0.1:0").expect("Failed to bind server socket");
  let addr =
    listener.local_addr().expect("Failed to query bound server address");
  let client =
    TcpStream::connect(addr).expect("Failed to connect client socket");
  let (accepted, _) =
    listener.accept().expect("Failed to accept client connection");

  TcpPair {
    server_sock: socket_resource(listener),
    client_sock: socket_resource(client),
    accepted_fd: socket_resource(accepted),
  }
}

pub fn get_bound_addr(sock: &Handle) -> SocketAddr {
  as_tcp_stream(sock).local_addr().expect("getsockname failed")
}

/// RAII temporary file that cleans up on drop.
pub struct TempFile {
  pub path: CString,
}

impl TempFile {
  pub fn new(name: &str) -> Self {
    Self { path: temp_cpath(&format!("{name}.txt")) }
  }
}

impl Drop for TempFile {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(self.path.to_str().unwrap());
  }
}

/// Poll the lio event loop until a result is received on the channel.
/// Blocks in kqueue/epoll for up to 5ms per iteration — no busy-spin, no attempt cap.
pub fn poll_until_recv<T>(lio: &mut Lio, receiver: &mpsc::Receiver<T>) -> T {
  {
    for _ in 0..1_000 {
      match receiver.try_recv() {
        Ok(result) => return result,
        Err(mpsc::TryRecvError::Empty) => {
          let _ = lio.run_timeout(Duration::from_millis(5));
        }
        Err(mpsc::TryRecvError::Disconnected) => panic!("Channel disconnected"),
      }
    }
    panic!("poll_until_recv exceeded 1000 waits under Miri");
  }
}

/// Poll the lio event loop until a lio [`Receiver`] has a result.
///
/// This helper runs the event loop in short iterations (5ms timeout each) until
/// the async operation completes. Unlike blocking `.recv()`, this ensures the
/// event loop continues processing, preventing deadlocks in tests.
///
/// # Example
///
/// ```ignore
/// let mut recv = api::connect(&sock, addr).with_lio(&mut lio).send();
/// let result = poll_recv(&mut lio, &mut recv);
/// ```
///
/// # Panics
///
/// - Panics if the operation doesn't complete within 5 seconds.
/// - Panics if the sender is dropped without sending (internal lio error).
pub fn poll_local<T>(lio: &mut Lio, receiver: &LocalReceiver<T>) -> T {
  #[cfg(miri)]
  {
    for _ in 0..1_000 {
      if let Some(result) = receiver.try_recv() {
        return result;
      }
      let _ = lio.run().unwrap();
    }
    panic!("poll_local exceeded 1000 waits under Miri");
  }

  #[cfg(not(miri))]
  let start = std::time::Instant::now();
  #[cfg(not(miri))]
  let timeout = Duration::from_secs(5);

  #[cfg(not(miri))]
  loop {
    if let Some(result) = receiver.try_recv() {
      return result;
    }
    if start.elapsed() > timeout {
      panic!(
        "poll_local timed out after {:?} waiting for operation to complete",
        timeout
      );
    }
    lio.run_timeout(Duration::from_millis(5)).unwrap();
  }
}

pub fn poll_recv<T>(lio: &mut Lio, receiver: &mut Receiver<T>) -> T {
  #[cfg(miri)]
  {
    for _ in 0..1_000 {
      if let Some(result) = receiver.try_recv() {
        return result;
      }
      let _ = lio.run().unwrap();
    }
    panic!("poll_recv exceeded 1000 waits under Miri");
  }

  #[cfg(not(miri))]
  let start = std::time::Instant::now();
  #[cfg(not(miri))]
  let timeout = Duration::from_secs(5);

  #[cfg(not(miri))]
  loop {
    if let Some(result) = receiver.try_recv() {
      return result;
    }
    if start.elapsed() > timeout {
      panic!(
        "poll_recv timed out after {:?} waiting for operation to complete",
        timeout
      );
    }
    lio.run_timeout(Duration::from_millis(5)).unwrap();
  }
}
