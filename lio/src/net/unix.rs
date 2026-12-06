use std::path::Path;

pub use crate::api::UnixAddr;
use crate::api::{
  NetAddr, ShutdownHow,
  ops::{self, Recv, Shutdown},
};
use crate::buf::{IoBuf, IoBufMut};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::AsHandle;
use crate::model::Io;
use crate::net::ops::{BindListener, StreamConnect, UnixAccept};

use super::socket::Socket;

pub type UnixBindListener = BindListener<UnixListener>;
pub type UnixStreamConnect = StreamConnect<UnixStream>;

pub struct UnixListener(Socket);

handle_newtype!(UnixListener(Socket));

impl UnixListener {
  pub fn bind(path: impl AsRef<Path>) -> Result<Io<UnixBindListener>> {
    let addr = path_to_addr(path.as_ref())?;
    Ok(Io::new(BindListener::unix(addr)))
  }

  #[inline]
  pub fn accept(&self) -> Io<UnixAccept> {
    Io::new(UnixAccept::new(self.as_handle().clone()))
  }
}

pub struct UnixStream(Socket);

handle_newtype!(UnixStream(Socket));

impl UnixStream {
  pub fn connect(path: impl AsRef<Path>) -> Result<Io<UnixStreamConnect>> {
    let addr = path_to_addr(path.as_ref())?;
    Ok(Io::new(StreamConnect::unix(addr)))
  }

  #[inline]
  pub fn recv<B: IoBufMut + 'static>(&self, buf: B) -> Io<Recv<B>> {
    self.0.recv(buf)
  }

  #[inline]
  pub fn send<B: IoBuf + 'static>(&self, buf: B) -> Io<ops::Send<B>> {
    self.0.send(buf)
  }

  #[inline]
  pub fn shutdown(&self, how: ShutdownHow) -> Io<Shutdown> {
    self.0.shutdown(how)
  }
}

fn path_to_addr(path: &Path) -> Result<NetAddr> {
  let bytes = path.as_os_str().as_encoded_bytes();
  if bytes.contains(&0) {
    return Err(Error::with_reason(
      ErrorKind::InvalidInput,
      Reason::InteriorNul,
    ));
  }
  NetAddr::unix(bytes)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn path_to_addr_validates_nul_and_length_and_roundtrips() {
    assert_eq!(
      path_to_addr(Path::new("a\0b")).unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    assert_eq!(
      path_to_addr(Path::new(&"x".repeat(200))).unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    let addr = path_to_addr(Path::new("/tmp/lio.sock")).unwrap();
    assert_eq!(addr.unix_bytes(), Some(&b"/tmp/lio.sock"[..]));
    let decoded = UnixAddr::from_net_addr(Some(addr)).unwrap();
    assert_eq!(decoded.as_pathname(), Some(Path::new("/tmp/lio.sock")));
  }
}
