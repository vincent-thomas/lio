#[cfg(feature = "std")]
mod std_path {
  #[cfg(unix)]
  use std::ffi::OsStr;
  use std::ffi::OsString;
  use std::path::{Path, PathBuf};

  use lio_core::Result;
  use lio_core::alloc::AllocHandle;
  use lio_core::api::{CPath, IntoPath, NetAddr, UnixAddr};

  #[derive(Clone, Debug)]
  pub struct OsPath(Result<CPath>);

  impl OsPath {
    #[inline]
    pub fn from_bytes(bytes: impl AsRef<[u8]>) -> Self {
      Self(CPath::new_in(bytes.as_ref(), crate::alloc::global()))
    }
  }

  #[inline]
  pub fn path(p: impl AsRef<Path>) -> OsPath {
    OsPath(CPath::new_in(
      p.as_ref().as_os_str().as_encoded_bytes(),
      crate::alloc::global(),
    ))
  }

  impl IntoPath for OsPath {
    #[inline]
    fn into_cpath_in(self, _alloc: AllocHandle) -> Result<CPath> {
      self.0
    }

    #[inline]
    fn into_unix_net_addr(self) -> Result<NetAddr> {
      self.0.and_then(|c| NetAddr::unix(c.as_bytes()))
    }
  }

  #[allow(clippy::unnecessary_wraps)]
  pub fn bytes_to_path(bytes: &[u8]) -> Option<&Path> {
    #[cfg(unix)]
    {
      use std::os::unix::ffi::OsStrExt;
      Some(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
      core::str::from_utf8(bytes).ok().map(Path::new)
    }
  }

  pub fn bytes_to_os_string(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
      use std::os::unix::ffi::OsStringExt;
      OsString::from_vec(bytes.to_vec())
    }
    #[cfg(not(unix))]
    {
      OsString::from(String::from_utf8_lossy(bytes).into_owned())
    }
  }

  mod sealed {
    pub trait CPathSealed {}
    pub trait UnixAddrSealed {}
  }

  impl sealed::CPathSealed for CPath {}
  impl sealed::UnixAddrSealed for UnixAddr {}

  pub trait CPathStdExt: sealed::CPathSealed + Sized {
    fn from_path(path: impl AsRef<Path>) -> Result<Self>;

    fn from_path_in(path: impl AsRef<Path>, alloc: AllocHandle)
    -> Result<Self>;

    fn as_path(&self) -> Option<&Path>;

    fn to_os_string(&self) -> OsString;

    fn to_path_buf(&self) -> PathBuf;
  }

  impl CPathStdExt for CPath {
    #[inline]
    fn from_path(path: impl AsRef<Path>) -> Result<Self> {
      Self::from_path_in(path, crate::alloc::global())
    }

    #[inline]
    fn from_path_in(
      path: impl AsRef<Path>,
      alloc: AllocHandle,
    ) -> Result<Self> {
      Self::new_in(path.as_ref().as_os_str().as_encoded_bytes(), alloc)
    }

    #[inline]
    fn as_path(&self) -> Option<&Path> {
      bytes_to_path(self.as_bytes())
    }

    #[inline]
    fn to_os_string(&self) -> OsString {
      bytes_to_os_string(self.as_bytes())
    }

    #[inline]
    fn to_path_buf(&self) -> PathBuf {
      PathBuf::from(self.to_os_string())
    }
  }

  pub trait UnixAddrStdExt: sealed::UnixAddrSealed {
    fn as_pathname(&self) -> Option<&Path>;
  }

  impl UnixAddrStdExt for UnixAddr {
    #[inline]
    fn as_pathname(&self) -> Option<&Path> {
      self.as_bytes().and_then(bytes_to_path)
    }
  }
}

#[cfg(feature = "std")]
pub use std_path::{CPathStdExt, OsPath, UnixAddrStdExt, path};

#[cfg(all(test, feature = "std"))]
mod tests {
  use super::*;
  use lio_core::Reason;
  use lio_core::api::{CPath, IntoPath, UnixAddr};
  use std::path::Path;

  #[test]
  fn os_path_cpath_and_unix_addr_std_extensions() {
    let alloc = crate::alloc::global();
    let p = path(Path::new("/tmp/lio.txt"));
    let cp = p.clone().into_cpath_in(alloc.clone()).unwrap();
    assert_eq!(cp.as_path(), Some(Path::new("/tmp/lio.txt")));
    assert_eq!(cp.to_path_buf(), Path::new("/tmp/lio.txt"));
    let addr = p.into_unix_net_addr().unwrap();
    assert!(addr.to_socket_addr().is_none());

    let from_b = OsPath::from_bytes(b"rel/file").into_cpath_in(alloc).unwrap();
    assert_eq!(from_b.as_bytes(), b"rel/file");

    let c2 = CPath::from_path("sub/dir").unwrap();
    assert_eq!(c2.to_os_string(), "sub/dir");

    let bad = path("bad\0name").into_cpath_in(crate::alloc::global());
    assert_eq!(bad.unwrap_err().reason(), Some(Reason::InteriorNul));

    assert_eq!(UnixAddr::unnamed().as_pathname(), None);
    let named = UnixAddr::from_net_addr(Some(addr)).unwrap();
    assert_eq!(named.as_pathname(), Some(Path::new("/tmp/lio.txt")));
  }
}
