//! High-level TCP, UDP, Unix-domain, and raw [`Socket`] types over [`Handle`](crate::Handle).
//!
//! Provides [`TcpListener`], [`TcpStream`], [`UdpSocket`], [`UnixListener`],
//! [`UnixStream`], and [`Socket`]. All operations return [`Io`](crate::Io) or
//! [`IoStream`](crate::IoStream) and return owned buffers via [`BufResult`](crate::BufResult).

pub mod ops;
mod socket;
mod tcp;
mod udp;
mod unix;

pub use socket::*;
pub use tcp::*;
pub use udp::*;
pub use unix::*;
