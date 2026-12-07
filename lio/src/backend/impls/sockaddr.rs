use std::mem;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

use crate::backend::impls::errno::from_os_code;
use crate::backend::sys::{
  NetAddr, SockDomain, SockProto, SockType, is_supported_socket,
};
use crate::error::Result;
use crate::handle::OpTarget;

pub(crate) use sys::{SockLen, Storage};

#[cfg(unix)]
mod sys {
  pub(crate) type Storage = libc::sockaddr_storage;
  pub(crate) type SockLen = libc::socklen_t;
  pub(super) type SockaddrIn = libc::sockaddr_in;
  pub(super) type SockaddrIn6 = libc::sockaddr_in6;
  pub(super) type SockaddrUn = libc::sockaddr_un;

  pub(super) const AF_INET: i32 = libc::AF_INET;
  pub(super) const AF_INET6: i32 = libc::AF_INET6;
  pub(super) const AF_UNIX: i32 = libc::AF_UNIX;
  pub(super) const SOCK_STREAM: i32 = libc::SOCK_STREAM;
  pub(super) const SOCK_DGRAM: i32 = libc::SOCK_DGRAM;
  pub(super) const IPPROTO_TCP: i32 = libc::IPPROTO_TCP;
  pub(super) const IPPROTO_UDP: i32 = libc::IPPROTO_UDP;

  pub(super) const EINVAL: i32 = libc::EINVAL;
  pub(super) const EAFNOSUPPORT: i32 = libc::EAFNOSUPPORT;
  pub(super) const ENAMETOOLONG: i32 = libc::ENAMETOOLONG;
}

#[cfg(windows)]
mod sys {
  use windows_sys::Win32::Networking::WinSock as ws;

  pub(crate) type Storage = ws::SOCKADDR_STORAGE;
  pub(crate) type SockLen = i32;
  pub(super) type SockaddrIn = ws::SOCKADDR_IN;
  pub(super) type SockaddrIn6 = ws::SOCKADDR_IN6;
  pub(super) type SockaddrUn = ws::SOCKADDR_UN;

  pub(super) const AF_INET: i32 = ws::AF_INET as i32;
  pub(super) const AF_INET6: i32 = ws::AF_INET6 as i32;
  pub(super) const AF_UNIX: i32 = ws::AF_UNIX as i32;
  pub(super) const SOCK_STREAM: i32 = ws::SOCK_STREAM;
  pub(super) const SOCK_DGRAM: i32 = ws::SOCK_DGRAM;
  pub(super) const IPPROTO_TCP: i32 = ws::IPPROTO_TCP;
  pub(super) const IPPROTO_UDP: i32 = ws::IPPROTO_UDP;

  pub(super) const EINVAL: i32 = ws::WSAEINVAL;
  pub(super) const EAFNOSUPPORT: i32 = ws::WSAEAFNOSUPPORT;
  pub(super) const ENAMETOOLONG: i32 = ws::WSAENAMETOOLONG;
}

pub(crate) fn socket_to_raw(
  domain: SockDomain,
  ty: SockType,
  proto: SockProto,
) -> Result<(i32, i32, i32)> {
  if !is_supported_socket(domain, ty, proto) {
    return Err(from_os_code(sys::EINVAL));
  }
  let domain = match domain {
    SockDomain::IPV4 => sys::AF_INET,
    SockDomain::IPV6 => sys::AF_INET6,
    SockDomain::UNIX => sys::AF_UNIX,
    _ => return Err(from_os_code(sys::EAFNOSUPPORT)),
  };
  let ty = match ty {
    SockType::STREAM => sys::SOCK_STREAM,
    SockType::DGRAM => sys::SOCK_DGRAM,
    _ => return Err(from_os_code(sys::EINVAL)),
  };
  let proto = match proto {
    SockProto::TCP => sys::IPPROTO_TCP,
    SockProto::UDP => sys::IPPROTO_UDP,
    _ => 0,
  };
  Ok((domain, ty, proto))
}

pub(crate) fn zeroed_storage() -> Storage {
  // SAFETY: `sockaddr_storage` is plain old data; all-zero is valid.
  unsafe { mem::zeroed() }
}

fn write_into<T: Copy>(storage: &mut Storage, value: T) {
  const { assert!(mem::size_of::<T>() <= mem::size_of::<Storage>()) };
  // SAFETY: `T` fits in `Storage` and `Storage` is aligned for every sockaddr.
  unsafe { (storage as *mut Storage).cast::<T>().write(value) };
}

fn read_from<T: Copy>(storage: &Storage) -> T {
  const { assert!(mem::size_of::<T>() <= mem::size_of::<Storage>()) };
  // SAFETY: `T` fits in `Storage` and every sockaddr type is plain old data.
  unsafe { (storage as *const Storage).cast::<T>().read() }
}

fn family(storage: &Storage) -> i32 {
  storage.ss_family as i32
}

pub(crate) fn socket_addr_to_storage(addr: SocketAddr) -> (Storage, SockLen) {
  let mut storage = zeroed_storage();
  let len = match addr {
    SocketAddr::V4(v4) => {
      write_into(&mut storage, sockaddr_in(v4));
      mem::size_of::<sys::SockaddrIn>()
    }
    SocketAddr::V6(v6) => {
      write_into(&mut storage, sockaddr_in6(v6));
      mem::size_of::<sys::SockaddrIn6>()
    }
  };
  (storage, len as SockLen)
}

#[cfg(all(unix, feature = "unstable_ffi"))]
pub(crate) fn std_socketaddr_into_libc(addr: SocketAddr) -> Storage {
  socket_addr_to_storage(addr).0
}

pub(crate) fn net_addr_to_storage(addr: NetAddr) -> Result<(Storage, SockLen)> {
  match addr {
    NetAddr::V4(v4) => Ok(socket_addr_to_storage(SocketAddr::V4(v4))),
    NetAddr::V6(v6) => Ok(socket_addr_to_storage(SocketAddr::V6(v6))),
    NetAddr::Unix { path, len } => {
      unix_path_to_storage(&path[..usize::from(len)])
    }
  }
}

pub(crate) fn net_addr_from_storage(
  storage: &Storage,
  len: SockLen,
) -> Result<NetAddr> {
  match family(storage) {
    sys::AF_INET => {
      let addr: sys::SockaddrIn = read_from(storage);
      Ok(NetAddr::V4(socket_addr_v4(&addr)))
    }
    sys::AF_INET6 => {
      let addr: sys::SockaddrIn6 = read_from(storage);
      Ok(NetAddr::V6(socket_addr_v6(&addr)))
    }
    sys::AF_UNIX => {
      let addr: sys::SockaddrUn = read_from(storage);
      let offset = mem::offset_of!(sys::SockaddrUn, sun_path);
      let path_len =
        (len as usize).saturating_sub(offset).min(addr.sun_path.len());
      // SAFETY: `sun_path` is a C char array; reading up to `path_len` bytes is valid.
      let bytes = unsafe {
        std::slice::from_raw_parts(
          addr.sun_path.as_ptr().cast::<u8>(),
          path_len,
        )
      };
      let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
      NetAddr::unix(&bytes[..end])
    }
    _ => Err(from_os_code(sys::EAFNOSUPPORT)),
  }
}

fn unix_path_to_storage(path: &[u8]) -> Result<(Storage, SockLen)> {
  // SAFETY: `sockaddr_un` is plain old data; all-zero is valid.
  let mut addr: sys::SockaddrUn = unsafe { mem::zeroed() };
  if path.len() >= addr.sun_path.len() {
    return Err(from_os_code(sys::ENAMETOOLONG));
  }
  for (dst, src) in addr.sun_path.iter_mut().zip(path) {
    *dst = *src as _;
  }
  addr.sun_family = sys::AF_UNIX as _;
  let len = mem::offset_of!(sys::SockaddrUn, sun_path) + path.len() + 1;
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
    addr.sun_len = len as u8;
  }

  let mut storage = zeroed_storage();
  write_into(&mut storage, addr);
  Ok((storage, len as SockLen))
}

#[cfg(unix)]
fn sockaddr_in(addr: SocketAddrV4) -> sys::SockaddrIn {
  // SAFETY: `sockaddr_in` is plain old data; all-zero is valid.
  let mut out: sys::SockaddrIn = unsafe { mem::zeroed() };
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
    out.sin_len = mem::size_of::<sys::SockaddrIn>() as u8;
  }
  out.sin_family = sys::AF_INET as _;
  out.sin_port = addr.port().to_be();
  out.sin_addr =
    libc::in_addr { s_addr: u32::from_ne_bytes(addr.ip().octets()) };
  out
}

#[cfg(unix)]
fn sockaddr_in6(addr: SocketAddrV6) -> sys::SockaddrIn6 {
  // SAFETY: `sockaddr_in6` is plain old data; all-zero is valid.
  let mut out: sys::SockaddrIn6 = unsafe { mem::zeroed() };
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
    out.sin6_len = mem::size_of::<sys::SockaddrIn6>() as u8;
  }
  out.sin6_family = sys::AF_INET6 as _;
  out.sin6_port = addr.port().to_be();
  out.sin6_flowinfo = addr.flowinfo();
  out.sin6_addr = libc::in6_addr { s6_addr: addr.ip().octets() };
  out.sin6_scope_id = addr.scope_id();
  out
}

#[cfg(unix)]
fn socket_addr_v4(addr: &sys::SockaddrIn) -> SocketAddrV4 {
  SocketAddrV4::new(
    Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()),
    u16::from_be(addr.sin_port),
  )
}

#[cfg(unix)]
fn socket_addr_v6(addr: &sys::SockaddrIn6) -> SocketAddrV6 {
  SocketAddrV6::new(
    Ipv6Addr::from(addr.sin6_addr.s6_addr),
    u16::from_be(addr.sin6_port),
    addr.sin6_flowinfo,
    addr.sin6_scope_id,
  )
}

#[cfg(windows)]
fn sockaddr_in(addr: SocketAddrV4) -> sys::SockaddrIn {
  use windows_sys::Win32::Networking::WinSock::{IN_ADDR, IN_ADDR_0};
  sys::SockaddrIn {
    sin_family: sys::AF_INET as _,
    sin_port: addr.port().to_be(),
    sin_addr: IN_ADDR {
      S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes(addr.ip().octets()) },
    },
    sin_zero: [0; 8],
  }
}

#[cfg(windows)]
fn sockaddr_in6(addr: SocketAddrV6) -> sys::SockaddrIn6 {
  use windows_sys::Win32::Networking::WinSock::{
    IN6_ADDR, IN6_ADDR_0, SOCKADDR_IN6_0,
  };
  sys::SockaddrIn6 {
    sin6_family: sys::AF_INET6 as _,
    sin6_port: addr.port().to_be(),
    sin6_flowinfo: addr.flowinfo(),
    sin6_addr: IN6_ADDR { u: IN6_ADDR_0 { Byte: addr.ip().octets() } },
    Anonymous: SOCKADDR_IN6_0 { sin6_scope_id: addr.scope_id() },
  }
}

#[cfg(windows)]
fn socket_addr_v4(addr: &sys::SockaddrIn) -> SocketAddrV4 {
  // SAFETY: every variant of the `IN_ADDR` union views the same 4 bytes.
  let raw = unsafe { addr.sin_addr.S_un.S_addr };
  SocketAddrV4::new(
    Ipv4Addr::from(raw.to_ne_bytes()),
    u16::from_be(addr.sin_port),
  )
}

#[cfg(windows)]
fn socket_addr_v6(addr: &sys::SockaddrIn6) -> SocketAddrV6 {
  // SAFETY: both union variants view plain-old-data bytes.
  let (octets, scope_id) =
    unsafe { (addr.sin6_addr.u.Byte, addr.Anonymous.sin6_scope_id) };
  SocketAddrV6::new(
    Ipv6Addr::from(octets),
    u16::from_be(addr.sin6_port),
    addr.sin6_flowinfo,
    scope_id,
  )
}

pub(crate) fn exec_sock_name(
  target: OpTarget,
  peer: bool,
  out: *mut Option<NetAddr>,
) -> isize {
  match query_sock_name(target, peer) {
    Ok(addr) => {
      // SAFETY: `out` points to the caller's pinned `Option<NetAddr>` until CQE.
      unsafe { out.write(Some(addr)) };
      0
    }
    Err(code) => -(code as isize),
  }
}

fn query_sock_name(
  target: OpTarget,
  peer: bool,
) -> core::result::Result<NetAddr, i32> {
  let mut storage = zeroed_storage();
  let mut len = mem::size_of::<Storage>() as SockLen;
  let addr = (&mut storage as *mut Storage).cast();

  #[cfg(unix)]
  {
    let Ok(fd) = crate::backend::impls::native::target_fd(target) else {
      return Err(libc::ENOTSUP);
    };
    // SAFETY: `storage` and `len` are valid output storage for `getsockname`/`getpeername`.
    let rc = unsafe {
      if peer {
        libc::getpeername(fd, addr, &mut len)
      } else {
        libc::getsockname(fd, addr, &mut len)
      }
    };
    if rc != 0 {
      return Err(crate::backend::impls::syscall::last_os_error_code());
    }
  }
  #[cfg(windows)]
  {
    use windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED;
    use windows_sys::Win32::Networking::WinSock as ws;
    let Ok(h) = crate::backend::impls::native::target_handle(target) else {
      return Err(ERROR_NOT_SUPPORTED as i32);
    };
    let s = h as ws::SOCKET;
    // SAFETY: `storage` and `len` are valid output storage for `getsockname`/`getpeername`.
    let rc = unsafe {
      if peer {
        ws::getpeername(s, addr, &mut len)
      } else {
        ws::getsockname(s, addr, &mut len)
      }
    };
    if rc != 0 {
      // SAFETY: reads the calling thread's last Winsock error.
      return Err(unsafe { ws::WSAGetLastError() });
    }
  }

  net_addr_from_storage(&storage, len)
    .map_err(|e| e.raw_os_error().unwrap_or(sys::EAFNOSUPPORT))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn round_trip(addr: NetAddr) -> NetAddr {
    let (storage, len) = net_addr_to_storage(addr).unwrap();
    net_addr_from_storage(&storage, len).unwrap()
  }

  #[test]
  fn ip_addresses_round_trip() {
    for addr in ["127.0.0.1:8080", "[fe80::1%3]:443"] {
      let addr: SocketAddr = addr.parse().unwrap();
      let net = NetAddr::from(addr);
      assert_eq!(round_trip(net), net, "{addr}");
    }
  }

  #[test]
  fn unix_path_round_trips() {
    let net = NetAddr::unix(b"/tmp/lio.sock").unwrap();
    assert_eq!(round_trip(net), net);
  }
}
