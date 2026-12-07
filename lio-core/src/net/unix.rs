use crate::api::{
  IntoPath, ShutdownHow,
  ops::{self, Recv, Shutdown},
};
use crate::buf::{IoBuf, IoBufMut};
use crate::error::Result;
use crate::handle::AsHandle;
use crate::model::Io;
use crate::net::ops::{
  BindListener, StreamConnect, UnixAccept, UnixBindListener, UnixStreamConnect,
};

use super::socket::Socket;

pub struct UnixListener(Socket);

handle_newtype!(UnixListener(Socket));

impl UnixListener {
  pub fn bind(path: impl IntoPath) -> Result<Io<UnixBindListener>> {
    let addr = path.into_unix_net_addr()?;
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
  pub fn connect(path: impl IntoPath) -> Result<Io<UnixStreamConnect>> {
    let addr = path.into_unix_net_addr()?;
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

#[cfg(test)]
mod tests {
  use super::*;
  use crate::api::UnixAddr;
  use crate::error::ErrorKind;

  #[test]
  fn unix_path_to_addr_validates_nul_and_length_and_roundtrips() {
    assert_eq!(
      "a\0b".into_unix_net_addr().unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    let long = [b'x'; 200];
    assert_eq!(
      (&long[..]).into_unix_net_addr().unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    let addr = "/tmp/lio.sock".into_unix_net_addr().unwrap();
    assert_eq!(addr.unix_bytes(), Some(&b"/tmp/lio.sock"[..]));
    let decoded = UnixAddr::from_net_addr(Some(addr)).unwrap();
    assert_eq!(decoded.as_bytes(), Some(&b"/tmp/lio.sock"[..]));
  }
}
