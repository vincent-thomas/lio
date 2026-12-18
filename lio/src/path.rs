#[cfg(feature = "std")]
mod std_path {
  #[cfg(any(unix, windows))]
  use std::ffi::OsStr;
  use std::ffi::OsString;
  use std::path::{Path, PathBuf};

  use lio_core::Result;
  use lio_core::alloc::AllocHandle;
  use lio_core::api::{CPath, IntoPath, NetAddr, UnixAddr};

  /// An owned OS path buffer that converts into a [`CPath`] using the
  /// operation's allocator or into a Unix domain [`NetAddr`].
  #[derive(Clone, Debug)]
  pub struct OsPath(Vec<u8>);

  impl OsPath {
    /// Creates an `OsPath` from raw platform-encoded path bytes.
    #[inline]
    pub fn from_bytes(bytes: impl AsRef<[u8]>) -> Self {
      Self(bytes.as_ref().to_vec())
    }
  }

  /// Wraps a `std::path::Path` (or anything implementing `AsRef<Path>`) as an
  /// [`OsPath`] for use with `lio` filesystem and Unix-socket operations.
  #[inline]
  pub fn path(p: impl AsRef<Path>) -> OsPath {
    OsPath(p.as_ref().as_os_str().as_encoded_bytes().to_vec())
  }

  impl IntoPath for OsPath {
    #[inline]
    fn into_cpath_in(self, alloc: AllocHandle) -> Result<CPath> {
      CPath::new_in(&self.0, alloc)
    }

    #[inline]
    fn into_unix_net_addr(self) -> Result<NetAddr> {
      NetAddr::unix_checked(&self.0)
    }
  }

  #[cfg(any(windows, test))]
  pub(super) fn is_valid_wtf8(mut bytes: &[u8]) -> bool {
    let mut prev_high_surrogate = false;
    while !bytes.is_empty() {
      match core::str::from_utf8(bytes) {
        Ok(_) => return true,
        Err(err) => {
          let valid_len = err.valid_up_to();
          if valid_len > 0 {
            prev_high_surrogate = false;
            bytes = &bytes[valid_len..];
          }
          if bytes.len() < 3 || bytes[0] != 0xED {
            return false;
          }
          let b1 = bytes[1];
          let b2 = bytes[2];
          if !(0xA0..=0xBF).contains(&b1) || !(0x80..=0xBF).contains(&b2) {
            return false;
          }
          let is_low = b1 >= 0xB0;
          if prev_high_surrogate && is_low {
            return false;
          }
          prev_high_surrogate = !is_low;
          bytes = &bytes[3..];
        }
      }
    }
    true
  }

  #[allow(clippy::unnecessary_wraps)]
  pub fn bytes_to_path(bytes: &[u8]) -> Option<&Path> {
    #[cfg(unix)]
    {
      use std::os::unix::ffi::OsStrExt;
      Some(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(windows)]
    {
      if is_valid_wtf8(bytes) {
        // SAFETY: `is_valid_wtf8` verified `bytes` is well-formed WTF-8,
        // matching `OsStr`'s encoding on Windows.
        Some(Path::new(unsafe { OsStr::from_encoded_bytes_unchecked(bytes) }))
      } else {
        None
      }
    }
    #[cfg(not(any(unix, windows)))]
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
    #[cfg(windows)]
    {
      if is_valid_wtf8(bytes) {
        // SAFETY: `is_valid_wtf8` verified `bytes` is well-formed WTF-8,
        // matching `OsString`'s encoding on Windows.
        unsafe { OsString::from_encoded_bytes_unchecked(bytes.to_vec()) }
      } else {
        OsString::from(String::from_utf8_lossy(bytes).into_owned())
      }
    }
    #[cfg(not(any(unix, windows)))]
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

  /// `std` path conversions for [`CPath`].
  pub trait CPathStdExt: sealed::CPathSealed + Sized {
    /// Creates a [`CPath`] from a `std` path using the global allocator.
    fn from_path(path: impl AsRef<Path>) -> Result<Self>;

    /// Creates a [`CPath`] from a `std` path using `alloc`.
    fn from_path_in(path: impl AsRef<Path>, alloc: AllocHandle)
    -> Result<Self>;

    /// Borrows the path as a [`Path`], or returns `None` if the bytes are not
    /// valid for the platform's `OsStr` encoding.
    fn as_path(&self) -> Option<&Path>;

    /// Converts the path into an owned [`OsString`].
    fn to_os_string(&self) -> OsString;

    /// Converts the path into an owned [`PathBuf`].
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

  /// `std` path conversion for [`UnixAddr`].
  pub trait UnixAddrStdExt: sealed::UnixAddrSealed {
    /// Returns the socket's pathname as a [`Path`] if it is a named Unix
    /// address with valid platform path bytes.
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
  use core::alloc::{AllocError, Allocator, Layout};
  use core::ptr::NonNull;
  use core::sync::atomic::{AtomicUsize, Ordering};
  use lio_core::Reason;
  use lio_core::alloc::StaticAlloc;
  use lio_core::api::{CPath, IntoPath, UnixAddr};
  use std::path::Path;

  static TEST_ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

  struct CountingAlloc;

  // SAFETY: delegates all allocations and deallocations to `Global`.
  unsafe impl Allocator for CountingAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
      TEST_ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
      alloc_crate::alloc::Global.allocate(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
      // SAFETY: forwarded to `Global` with the matching layout.
      unsafe { alloc_crate::alloc::Global.deallocate(ptr, layout) }
    }
  }

  static TEST_ALLOC: StaticAlloc<CountingAlloc> =
    StaticAlloc::new(CountingAlloc);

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

    let bad_unix = path("bad\0name").into_unix_net_addr();
    assert_eq!(bad_unix.unwrap_err().reason(), Some(Reason::InteriorNul));

    assert_eq!(UnixAddr::unnamed().as_pathname(), None);
    let named = UnixAddr::from_net_addr(Some(addr)).unwrap();
    assert_eq!(named.as_pathname(), Some(Path::new("/tmp/lio.txt")));
  }

  #[test]
  fn os_path_into_cpath_in_uses_provided_allocator() {
    let before_short = TEST_ALLOC_COUNT.load(Ordering::Relaxed);
    let short =
      path("/tmp/custom-alloc").into_cpath_in(TEST_ALLOC.handle()).unwrap();
    let after_short = TEST_ALLOC_COUNT.load(Ordering::Relaxed);
    assert_eq!(after_short, before_short);
    assert_eq!(short.as_bytes(), b"/tmp/custom-alloc");

    let long_path = "/tmp/custom-allocator-path-longer-than-inline-sso";
    let before = TEST_ALLOC_COUNT.load(Ordering::Relaxed);
    let cp = path(long_path).into_cpath_in(TEST_ALLOC.handle()).unwrap();
    let after = TEST_ALLOC_COUNT.load(Ordering::Relaxed);
    assert!(after > before);
    assert_eq!(cp.as_bytes(), long_path.as_bytes());
  }

  #[test]
  fn wtf8_validation_handles_surrogates() {
    // Valid UTF-8
    assert!(std_path::is_valid_wtf8(b"C:\\Users\\test"));
    // Unpaired high surrogate U+D800
    assert!(std_path::is_valid_wtf8(&[b'a', 0xED, 0xA0, 0x80, b'b']));
    // Unpaired low surrogate U+DC00
    assert!(std_path::is_valid_wtf8(&[0xED, 0xB0, 0x80]));
    // High surrogate followed by ASCII then low surrogate is valid WTF-8
    assert!(std_path::is_valid_wtf8(&[
      0xED, 0xA0, 0x80, b'x', 0xED, 0xB0, 0x80
    ]));
    // Low surrogate followed by high surrogate is valid WTF-8
    assert!(std_path::is_valid_wtf8(&[0xED, 0xB0, 0x80, 0xED, 0xA0, 0x80]));
    // Paired high + low surrogate is NOT valid WTF-8
    assert!(!std_path::is_valid_wtf8(&[0xED, 0xA0, 0x80, 0xED, 0xB0, 0x80]));
    // Invalid non-surrogate UTF-8 byte
    assert!(!std_path::is_valid_wtf8(&[0xFF]));
    // Truncated surrogate
    assert!(!std_path::is_valid_wtf8(&[0xED, 0xA0]));
    // Invalid second byte with valid third byte, and valid second byte with invalid third byte
    assert!(!std_path::is_valid_wtf8(&[0xED, 0x00, 0x80]));
    assert!(!std_path::is_valid_wtf8(&[0xED, 0xA0, 0x00]));
  }
}
