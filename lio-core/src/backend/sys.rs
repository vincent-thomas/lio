//! Portable `#![no_std]` syscall descriptors ([`SysOp`], [`Submission`], [`Cqe`]), capability masks ([`Caps`]), and flags.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(feature = "alloc")]
use alloc_crate::vec::Vec;
use core::ffi::CStr;
use core::fmt;
use core::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use core::time::Duration;

use crate::alloc::{AllocHandle, CoreBytes, CoreVec};
use crate::buf::{BufSlice, BufSliceMut};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::{FixedSlot, OpTarget, RawHandle};

macro_rules! portable_flags {
  (
    $(#[$meta:meta])*
    pub struct $name:ident;
    $(
      $(#[$flag_meta:meta])*
      const $flag:ident = $bits:expr;
    )*
  ) => {
    $(#[$meta])*
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct $name(u32);

    impl $name {
      $(
        $(#[$flag_meta])*
        pub const $flag: Self = Self($bits);
      )*

      #[inline]
      pub const fn empty() -> Self {
        Self(0)
      }

      #[inline]
      pub const fn from_bits_retain(bits: u32) -> Self {
        Self(bits)
      }

      #[inline]
      pub const fn bits(self) -> u32 {
        self.0
      }

      #[inline]
      pub const fn is_empty(self) -> bool {
        self.0 == 0
      }

      #[inline]
      pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
      }

      #[inline]
      pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
      }
    }

    #[cfg_attr(verus_keep_ghost, verifier::external)]
    impl core::ops::BitOr for $name {
      type Output = Self;

      #[inline]
      fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
      }
    }

    #[cfg_attr(verus_keep_ghost, verifier::external)]
    impl core::ops::BitOrAssign for $name {
      #[inline]
      fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
      }
    }
  };
}

pub const FILE_OFFSET_MAX: u64 = super::sys_valid::FILE_OFFSET_MAX;

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(ret =>
    ensures
      ret == match offset {
        None => true,
        Some(off) => off <= FILE_OFFSET_MAX,
      },
  )
)]
#[inline]
pub const fn is_valid_file_offset(offset: Option<u64>) -> bool {
  super::sys_valid::is_valid_file_offset_raw(offset)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct OpId(pub u32);

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum Link {
  #[default]
  None,
  Soft,
  Hard,
}

portable_flags! {
  pub struct CqeFlags;
  const MORE = 1 << 0;
  const HAS_BUF_ID = 1 << 1;
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Cqe {
  pub id: OpId,
  pub result: Result<usize>,
  pub flags: CqeFlags,
  pub aux: u32,
}

#[cfg(verus_keep_ghost)]
verus! {
impl CqeFlags {
  pub closed spec fn bits_spec(self) -> u32 {
    self.0
  }
}

impl Cqe {
  pub closed spec fn has_more_spec(self) -> bool {
    (self.flags.bits_spec() & CqeFlags::MORE.bits_spec()) == CqeFlags::MORE.bits_spec()
  }

  pub closed spec fn has_buf_id_spec(self) -> bool {
    (self.flags.bits_spec() & CqeFlags::HAS_BUF_ID.bits_spec()) == CqeFlags::HAS_BUF_ID.bits_spec()
  }

  pub closed spec fn flags_raw_spec(self) -> u32 {
    self.flags.bits_spec()
  }
}

proof fn lemma_zero_cqe_flags()
  ensures
    (0u32 & CqeFlags::MORE.bits_spec()) != CqeFlags::MORE.bits_spec(),
    (0u32 & CqeFlags::HAS_BUF_ID.bits_spec()) != CqeFlags::HAS_BUF_ID.bits_spec(),
{
  let m = CqeFlags::MORE.bits_spec();
  let b = CqeFlags::HAS_BUF_ID.bits_spec();
  assert(m == 1u32) by (bit_vector)
    requires m == (1u32 << 0u32);
  assert(b == 2u32) by (bit_vector)
    requires b == (1u32 << 1u32);
  assert((0u32 & 1u32) != 1u32 && (0u32 & 2u32) != 2u32) by (bit_vector);
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Cqe {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.id == id,
        ret.result == Ok(value),
        ret.flags_raw_spec() == 0,
        !ret.has_more_spec(),
        !ret.has_buf_id_spec(),
        ret.aux == 0,
    )
  )]
  #[inline]
  pub const fn ok(id: OpId, value: usize) -> Self {
    #[cfg(verus_keep_ghost)]
    proof! { lemma_zero_cqe_flags(); }
    Self { id, result: Ok(value), flags: CqeFlags(0), aux: 0 }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret.id == id,
        ret.result == Err(err),
        ret.flags_raw_spec() == 0,
        !ret.has_more_spec(),
        !ret.has_buf_id_spec(),
        ret.aux == 0,
    )
  )]
  #[inline]
  pub const fn err(id: OpId, err: Error) -> Self {
    #[cfg(verus_keep_ghost)]
    proof! { lemma_zero_cqe_flags(); }
    Self { id, result: Err(err), flags: CqeFlags(0), aux: 0 }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.has_more_spec(),
    )
  )]
  #[inline]
  pub const fn has_more(self) -> bool {
    (self.flags.0 & CqeFlags::MORE.0) == CqeFlags::MORE.0
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        self.has_buf_id_spec() <==> ret.is_some(),
        ret matches Some(bid) ==> bid == self.aux as u16,
    )
  )]
  #[inline]
  pub const fn buf_id(self) -> Option<u16> {
    if (self.flags.0 & CqeFlags::HAS_BUF_ID.0) == CqeFlags::HAS_BUF_ID.0 {
      Some(self.aux as u16)
    } else {
      None
    }
  }
}

#[allow(clippy::redundant_pub_crate, clippy::wildcard_imports)]
#[cfg_attr(verus_keep_ghost, verifier::external)]
mod descriptors {
  use super::*;
  enum CompletionsBuf<'a> {
    Core(&'a mut CoreVec<Cqe>),
    #[cfg(feature = "alloc")]
    Alloc(&'a mut Vec<Cqe, AllocHandle>),
  }

  pub struct Completions<'a> {
    buf: CompletionsBuf<'a>,
  }

  impl<'a> Completions<'a> {
    #[inline]
    pub(crate) fn from_core(buf: &'a mut CoreVec<Cqe>) -> Self {
      Self { buf: CompletionsBuf::Core(buf) }
    }

    #[cfg(feature = "alloc")]
    #[inline]
    pub fn new(buf: &'a mut Vec<Cqe, AllocHandle>) -> Self {
      Self { buf: CompletionsBuf::Alloc(buf) }
    }

    #[inline]
    pub fn push(&mut self, cqe: Cqe) {
      match &mut self.buf {
        CompletionsBuf::Core(buf) => buf.push(cqe),
        #[cfg(feature = "alloc")]
        CompletionsBuf::Alloc(buf) => buf.push(cqe),
      }
    }

    #[inline]
    pub fn len(&self) -> usize {
      match &self.buf {
        CompletionsBuf::Core(buf) => buf.len(),
        #[cfg(feature = "alloc")]
        CompletionsBuf::Alloc(buf) => buf.len(),
      }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
      self.len() == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[Cqe] {
      match &self.buf {
        CompletionsBuf::Core(buf) => buf.as_slice(),
        #[cfg(feature = "alloc")]
        CompletionsBuf::Alloc(buf) => buf.as_slice(),
      }
    }
  }

  portable_flags! {
    pub struct CapFlags;
    const LINKED_SQES = 1 << 0;
    const FIXED_FILES = 1 << 1;
    const ACCEPT_MULTI = 1 << 2;
    const RECV_MULTI = 1 << 3;
  }

  portable_flags! {
    pub struct OpMask;
    const NOP = 1 << 0;
    const READ = 1 << 1;
    const WRITE = 1 << 2;
    const FSYNC = 1 << 3;
    const FTRUNCATE = 1 << 4;
    const SOCKET = 1 << 5;
    const BIND = 1 << 6;
    const LISTEN = 1 << 7;
    const CONNECT = 1 << 8;
    const ACCEPT = 1 << 9;
    const RECV = 1 << 10;
    const SEND = 1 << 11;
    const SHUTDOWN = 1 << 12;
    const OPEN_AT = 1 << 13;
    const STAT = 1 << 14;
    const READLINK_AT = 1 << 15;
    const READ_DIR = 1 << 16;
    const GET_CWD = 1 << 17;
    const MKDIR_AT = 1 << 18;
    const UNLINK_AT = 1 << 19;
    const RENAME_AT = 1 << 20;
    const LINK_AT = 1 << 21;
    const SET_TIMES = 1 << 22;
    const SPAWN = 1 << 23;
    const CLOSE_FIXED = 1 << 24;
    const LINK_TIMEOUT = 1 << 25;
    const ACCEPT_MULTI = 1 << 26;
    const RECV_MULTI = 1 << 27;
    const SOCK_NAME = 1 << 28;
  }

  #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
  pub struct Caps {
    pub flags: CapFlags,
    pub max_chain_len: u16,
    pub chain_ops: OpMask,
    pub hard_only_chain_ops: OpMask,
    pub fixed_base: u32,
    pub fixed_files: u32,
  }

  impl Caps {
    pub const NONE: Self = Self {
      flags: CapFlags(0),
      max_chain_len: 0,
      chain_ops: OpMask(0),
      hard_only_chain_ops: OpMask(0),
      fixed_base: 0,
      fixed_files: 0,
    };
  }

  pub trait BufRings {
    /// # Safety
    ///
    /// `base` must point to `count * buf_size` writable bytes that stay valid at
    /// that address until `unregister_buf_ring(group)` returns or the backend is
    /// dropped.
    unsafe fn register_buf_ring(
      &mut self,
      group: u16,
      base: *mut u8,
      buf_size: u32,
      count: u16,
    ) -> Result<()>;

    /// # Safety
    ///
    /// `ptr` must point to `len` writable bytes belonging to `group`'s slab, and
    /// `buf_id` must not currently be owned by the kernel ring.
    unsafe fn replenish_buf(
      &mut self,
      group: u16,
      buf_id: u16,
      ptr: *mut u8,
      len: u32,
    );

    fn unregister_buf_ring(&mut self, group: u16) -> Result<()>;
  }

  const CPATH_INLINE_CAP: usize = 30;

  enum CPathRepr {
    Static(&'static CStr),
    Inline { len: u8, buf: [u8; CPATH_INLINE_CAP] },
    Owned(CoreBytes),
  }

  impl Clone for CPathRepr {
    fn clone(&self) -> Self {
      match self {
        Self::Static(s) => Self::Static(s),
        Self::Inline { len, buf } => Self::Inline { len: *len, buf: *buf },
        Self::Owned(v) => Self::Owned(v.clone()),
      }
    }
  }

  pub struct CPath(CPathRepr);

  const _: () = assert!(core::mem::size_of::<CPath>() <= 32);

  impl Clone for CPath {
    #[inline]
    fn clone(&self) -> Self {
      Self(self.0.clone())
    }
  }

  impl PartialEq for CPath {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
      self.as_bytes() == other.as_bytes()
    }
  }

  impl Eq for CPath {}

  impl core::hash::Hash for CPath {
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
      self.as_bytes().hash(state);
    }
  }

  impl CPath {
    #[inline]
    pub const fn from_static(cstr: &'static CStr) -> Self {
      Self(CPathRepr::Static(cstr))
    }

    fn inline_from_non_nul(bytes: &[u8]) -> Self {
      let mut buf = [0u8; CPATH_INLINE_CAP];
      buf[..bytes.len()].copy_from_slice(bytes);
      Self(CPathRepr::Inline { len: (bytes.len() + 1) as u8, buf })
    }

    fn from_non_nul_in(bytes: &[u8], alloc: AllocHandle) -> Self {
      if bytes.len() < CPATH_INLINE_CAP {
        return Self::inline_from_non_nul(bytes);
      }
      Self(CPathRepr::Owned(CoreBytes::from_parts_in(&[bytes, &[0]], alloc)))
    }

    pub fn new_in(bytes: &[u8], alloc: AllocHandle) -> Result<Self> {
      if bytes.contains(&0) {
        return Err(Error::with_reason(
          ErrorKind::InvalidInput,
          Reason::InteriorNul,
        ));
      }
      Ok(Self::from_non_nul_in(bytes, alloc))
    }

    #[cfg(feature = "alloc")]
    pub fn from_vec(buf: Vec<u8, AllocHandle>) -> Result<Self> {
      if buf.contains(&0) {
        return Err(Error::with_reason(
          ErrorKind::InvalidInput,
          Reason::InteriorNul,
        ));
      }
      if buf.len() < CPATH_INLINE_CAP {
        return Ok(Self::inline_from_non_nul(&buf));
      }
      let alloc = buf.allocator().clone();
      Ok(Self(CPathRepr::Owned(CoreBytes::from_parts_in(&[&buf, &[0]], alloc))))
    }

    pub fn from_cstr_in(cstr: &CStr, alloc: AllocHandle) -> Self {
      let bytes = cstr.to_bytes_with_nul();
      if bytes.len() <= CPATH_INLINE_CAP {
        let mut buf = [0u8; CPATH_INLINE_CAP];
        buf[..bytes.len()].copy_from_slice(bytes);
        return Self(CPathRepr::Inline { len: bytes.len() as u8, buf });
      }
      Self(CPathRepr::Owned(CoreBytes::from_parts_in(&[bytes], alloc)))
    }

    #[inline]
    pub fn as_cstr(&self) -> &CStr {
      match &self.0 {
        CPathRepr::Static(cstr) => cstr,
        // SAFETY: `CPath` constructors enforce a trailing NUL with no interior NULs within `..*len`.
        CPathRepr::Inline { len, buf } => unsafe {
          CStr::from_bytes_with_nul_unchecked(&buf[..usize::from(*len)])
        },
        // SAFETY: `CPath` constructors enforce a trailing NUL with no interior NULs.
        CPathRepr::Owned(buf) => unsafe {
          CStr::from_bytes_with_nul_unchecked(buf.as_slice())
        },
      }
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
      self.as_cstr().to_bytes()
    }

    #[inline]
    pub fn as_str(&self) -> Option<&str> {
      core::str::from_utf8(self.as_bytes()).ok()
    }

    pub fn join_in(&self, child: &[u8], alloc: AllocHandle) -> Result<Self> {
      if child.contains(&0) {
        return Err(Error::with_reason(
          ErrorKind::InvalidInput,
          Reason::InteriorNul,
        ));
      }
      let base = self.as_bytes();
      if base.is_empty() || child.starts_with(b"/") {
        return Ok(Self::from_non_nul_in(child, alloc));
      }
      let needs_sep = !base.ends_with(b"/");
      let total = base.len() + usize::from(needs_sep) + child.len() + 1;
      if total <= CPATH_INLINE_CAP {
        let mut buf = [0u8; CPATH_INLINE_CAP];
        buf[..base.len()].copy_from_slice(base);
        let mut pos = base.len();
        if needs_sep {
          buf[pos] = b'/';
          pos += 1;
        }
        buf[pos..pos + child.len()].copy_from_slice(child);
        return Ok(Self(CPathRepr::Inline { len: total as u8, buf }));
      }
      let sep: &[u8] = if needs_sep { b"/" } else { b"" };
      Ok(Self(CPathRepr::Owned(CoreBytes::from_parts_in(
        &[base, sep, child, &[0]],
        alloc,
      ))))
    }
  }

  impl core::ops::Deref for CPath {
    type Target = CStr;

    #[inline]
    fn deref(&self) -> &CStr {
      self.as_cstr()
    }
  }

  impl AsRef<CStr> for CPath {
    #[inline]
    fn as_ref(&self) -> &CStr {
      self.as_cstr()
    }
  }

  impl fmt::Debug for CPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      fmt::Debug::fmt(self.as_cstr(), f)
    }
  }

  impl From<&'static CStr> for CPath {
    #[inline]
    fn from(value: &'static CStr) -> Self {
      Self::from_static(value)
    }
  }

  pub trait IntoPath: Sized {
    fn into_cpath_in(self, alloc: AllocHandle) -> Result<CPath>;

    fn into_unix_net_addr(self) -> Result<NetAddr>;
  }

  macro_rules! impl_into_path {
    ($ty:ty, |$s:ident, $a:ident| $cpath:expr, |$u:ident| $unix:expr) => {
      impl IntoPath for $ty {
        #[inline]
        fn into_cpath_in($s, $a: AllocHandle) -> Result<CPath> { $cpath }
        #[inline]
        fn into_unix_net_addr($u) -> Result<NetAddr> { $unix }
      }
    };
  }

  impl_into_path!(CPath, |self, _a| Ok(self), |self| NetAddr::unix(
    self.as_bytes()
  ));
  impl_into_path!(&CPath, |self, _a| Ok(self.clone()), |self| NetAddr::unix(
    self.as_bytes()
  ));
  impl_into_path!(&CStr, |self, a| Ok(CPath::from_cstr_in(self, a)), |self| {
    NetAddr::unix(self.to_bytes())
  });
  impl_into_path!(&str, |self, a| CPath::new_in(self.as_bytes(), a), |self| {
    NetAddr::unix_checked(self.as_bytes())
  });
  impl_into_path!(&[u8], |self, a| CPath::new_in(self, a), |self| {
    NetAddr::unix_checked(self)
  });
  #[cfg(feature = "alloc")]
  impl_into_path!(
    &alloc_crate::string::String,
    |self, a| CPath::new_in(self.as_bytes(), a),
    |self| NetAddr::unix_checked(self.as_bytes())
  );
  #[cfg(feature = "alloc")]
  impl_into_path!(
    &alloc_crate::ffi::CString,
    |self, a| Ok(CPath::from_cstr_in(self.as_c_str(), a)),
    |self| NetAddr::unix(self.as_bytes())
  );

  #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
  pub struct SockDomain(u8);

  impl SockDomain {
    pub const IPV4: Self = Self(1);
    pub const IPV6: Self = Self(2);
    pub const UNIX: Self = Self(3);
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
  pub struct SockType(u8);

  impl SockType {
    pub const STREAM: Self = Self(1);
    pub const DGRAM: Self = Self(2);
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
  pub struct SockProto(u8);

  impl SockProto {
    pub const DEFAULT: Self = Self(0);
    pub const TCP: Self = Self(1);
    pub const UDP: Self = Self(2);
  }

  pub const fn is_supported_socket(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> bool {
    if proto.0 == SockProto::DEFAULT.0 {
      true
    } else if domain.0 == SockDomain::UNIX.0 {
      false
    } else {
      (ty.0 == SockType::STREAM.0 && proto.0 == SockProto::TCP.0)
        || (ty.0 == SockType::DGRAM.0 && proto.0 == SockProto::UDP.0)
    }
  }

  portable_flags! {
    pub struct ReadFlags;
  }

  portable_flags! {
    pub struct WriteFlags;
    const DSYNC = 1 << 0;
    const SYNC = 1 << 1;
    const APPEND = 1 << 2;
  }

  portable_flags! {
    pub struct RecvFlags;
    const PEEK = 1 << 0;
    const OOB = 1 << 1;
  }

  portable_flags! {
    pub struct SendFlags;
    const OOB = 1 << 0;
    const DONTROUTE = 1 << 1;
  }

  portable_flags! {
    pub struct OpenFlags;
    const READ = 1 << 0;
    const WRITE = 1 << 1;
    const APPEND = 1 << 2;
    const CREATE = 1 << 3;
    const TRUNCATE = 1 << 4;
    const EXCLUSIVE = 1 << 5;
    const DIRECTORY = 1 << 6;
    const NOFOLLOW = 1 << 7;
  }

  impl OpenFlags {
    #[inline]
    pub const fn reads(self) -> bool {
      self.contains(Self::READ)
    }

    #[inline]
    pub const fn writes(self) -> bool {
      self.contains(Self::WRITE) || self.contains(Self::APPEND)
    }
  }

  portable_flags! {
    pub struct FileMode;
    const OWNER_READ = 0o400;
    const OWNER_WRITE = 0o200;
    const OWNER_EXECUTE = 0o100;
    const GROUP_READ = 0o040;
    const GROUP_WRITE = 0o020;
    const GROUP_EXECUTE = 0o010;
    const OTHER_READ = 0o004;
    const OTHER_WRITE = 0o002;
    const OTHER_EXECUTE = 0o001;
    const SET_USER_ID = 0o4000;
    const SET_GROUP_ID = 0o2000;
    const STICKY = 0o1000;
  }

  impl FileMode {
    const ALL: u32 = 0o7777;

    #[inline]
    pub const fn from_octal(octal: u32) -> Option<Self> {
      if octal & !Self::ALL == 0 { Some(Self(octal)) } else { None }
    }

    #[inline]
    pub const fn octal(self) -> u32 {
      self.0
    }
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
  pub enum UnlinkKind {
    File,
    Directory,
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
  pub enum ShutdownHow {
    Read,
    Write,
    Both,
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
  pub enum LinkKind {
    Hard,
    Soft,
  }

  pub const UNIX_PATH_MAX: usize = 107;

  #[cfg_attr(
    not(verus_keep_ghost),
    derive(Copy, Clone, Debug, Eq, PartialEq, Hash)
  )]
  #[cfg_attr(verus_keep_ghost, derive(Copy, Clone))]
  pub enum NetAddr {
    V4(SocketAddrV4),
    V6(SocketAddrV6),
    Unix { path: [u8; 108], len: u8 },
  }

  impl NetAddr {
    pub fn unix_checked(bytes: &[u8]) -> Result<Self> {
      if bytes.contains(&0) {
        return Err(Error::with_reason(
          ErrorKind::InvalidInput,
          Reason::InteriorNul,
        ));
      }
      Self::unix(bytes)
    }

    pub fn unix(bytes: &[u8]) -> Result<Self> {
      if bytes.len() > UNIX_PATH_MAX {
        return Err(Error::with_reason(
          ErrorKind::InvalidInput,
          Reason::InvalidAddress,
        ));
      }
      let mut path = [0u8; 108];
      path[..bytes.len()].copy_from_slice(bytes);
      Ok(Self::Unix { path, len: bytes.len() as u8 })
    }

    #[inline]
    pub const fn v4(ip: Ipv4Addr, port: u16) -> Self {
      Self::V4(SocketAddrV4::new(ip, port))
    }

    #[inline]
    pub const fn v6(
      ip: Ipv6Addr,
      port: u16,
      flowinfo: u32,
      scope_id: u32,
    ) -> Self {
      Self::V6(SocketAddrV6::new(ip, port, flowinfo, scope_id))
    }

    #[inline]
    pub const fn to_socket_addr(self) -> Option<SocketAddr> {
      match self {
        Self::V4(v4) => Some(SocketAddr::V4(v4)),
        Self::V6(v6) => Some(SocketAddr::V6(v6)),
        Self::Unix { .. } => None,
      }
    }

    #[inline]
    pub fn unix_bytes(&self) -> Option<&[u8]> {
      match self {
        Self::Unix { path, len } => {
          Some(&path[..crate::backend::sys_valid::clamp_unix_path_len(*len)])
        }
        Self::V4(_) | Self::V6(_) => None,
      }
    }
  }

  impl From<SocketAddr> for NetAddr {
    #[inline]
    fn from(addr: SocketAddr) -> Self {
      match addr {
        SocketAddr::V4(v4) => Self::V4(v4),
        SocketAddr::V6(v6) => Self::V6(v6),
      }
    }
  }

  impl From<SocketAddrV4> for NetAddr {
    #[inline]
    fn from(addr: SocketAddrV4) -> Self {
      Self::V4(addr)
    }
  }

  impl From<SocketAddrV6> for NetAddr {
    #[inline]
    fn from(addr: SocketAddrV6) -> Self {
      Self::V6(addr)
    }
  }

  impl TryFrom<NetAddr> for SocketAddr {
    type Error = Error;

    #[inline]
    fn try_from(addr: NetAddr) -> Result<Self> {
      addr.to_socket_addr().ok_or_else(|| {
        Error::with_reason(ErrorKind::Unsupported, Reason::InvalidAddress)
      })
    }
  }

  #[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
  pub enum FileType {
    #[default]
    Unknown,
    File,
    Directory,
    Symlink,
    BlockDevice,
    CharDevice,
    Fifo,
    Socket,
  }

  #[derive(
    Copy, Clone, Debug, Default, Eq, PartialEq, PartialOrd, Ord, Hash,
  )]
  pub struct FileTime {
    pub secs: i64,
    pub nanos: u32,
  }

  impl FileTime {
    #[inline]
    pub const fn new(secs: i64, nanos: u32) -> Option<Self> {
      if nanos < 1_000_000_000 { Some(Self { secs, nanos }) } else { None }
    }
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
  pub enum FileTimeUpdate {
    Omit,
    Now,
    At(FileTime),
  }

  #[inline]
  pub const fn is_valid_file_time(update: FileTimeUpdate) -> bool {
    match update {
      FileTimeUpdate::Omit | FileTimeUpdate::Now => true,
      FileTimeUpdate::At(time) => {
        crate::backend::sys_valid::is_valid_file_time_nanos(time.nanos)
      }
    }
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq)]
  pub struct FileStat {
    pub file_type: FileType,
    pub size: u64,
    pub permissions: u32,
    pub mode: u32,
    pub nlink: u64,
    pub uid: u32,
    pub gid: u32,
    pub dev: Option<u64>,
    pub ino: Option<u64>,
    pub accessed: Option<FileTime>,
    pub modified: Option<FileTime>,
    pub changed: Option<FileTime>,
  }

  impl FileStat {
    pub const fn zeroed() -> Self {
      Self {
        file_type: FileType::Unknown,
        size: 0,
        permissions: 0,
        mode: 0,
        nlink: 0,
        uid: 0,
        gid: 0,
        dev: None,
        ino: None,
        accessed: None,
        modified: None,
        changed: None,
      }
    }

    #[inline]
    pub const fn is_file(&self) -> bool {
      matches!(self.file_type, FileType::File)
    }

    #[inline]
    pub const fn is_dir(&self) -> bool {
      matches!(self.file_type, FileType::Directory)
    }

    #[inline]
    pub const fn is_symlink(&self) -> bool {
      matches!(self.file_type, FileType::Symlink)
    }

    #[inline]
    pub const fn len(&self) -> u64 {
      self.size
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
      self.size == 0
    }
  }

  #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
  pub struct DirEntryRef {
    pub name_offset: u32,
    pub name_len: u16,
    pub file_type: Option<FileType>,
    pub ino: Option<u64>,
  }

  #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
  pub struct ReadDirResult {
    pub entries: usize,
    pub raw_written: usize,
    pub eof: bool,
  }

  #[doc(hidden)]
  #[cfg_attr(not(verus_keep_ghost), derive(Copy, Clone, Debug))]
  pub struct OpaqueDrop {
    call: unsafe fn(*mut ()),
  }

  impl OpaqueDrop {
    /// # Safety
    ///
    /// `call(ptr)` must release the backend-owned state at `ptr` once.
    #[inline]
    pub const unsafe fn new(call: unsafe fn(*mut ())) -> Self {
      Self { call }
    }

    pub(crate) unsafe fn call(self, ptr: *mut ()) {
      // SAFETY: paired by the backend that stored `ptr` and `self`.
      unsafe { (self.call)(ptr) };
    }
  }

  pub type OpaqueDropFn = OpaqueDrop;

  #[cfg_attr(not(verus_keep_ghost), derive(Debug))]
  pub struct ReadDirBuf {
    pub(crate) raw: CoreVec<u8>,
    pub(crate) entries: CoreVec<DirEntryRef>,
    pub result: ReadDirResult,
    opaque: *mut (),
    opaque_drop: Option<OpaqueDropFn>,
  }

  impl Drop for ReadDirBuf {
    fn drop(&mut self) {
      if !self.opaque.is_null()
        && let Some(drop_fn) = self.opaque_drop.take()
      {
        // SAFETY: `opaque` and `opaque_drop` were paired by the backend.
        unsafe { drop_fn.call(self.opaque) };
      }
    }
  }

  impl ReadDirBuf {
    pub fn with_capacity_in(
      scratch_bytes: usize,
      entries_cap: usize,
      alloc: AllocHandle,
    ) -> Self {
      let mut raw = CoreVec::with_capacity_in(scratch_bytes, alloc.clone());
      raw.resize(scratch_bytes, 0);
      let mut entries = CoreVec::with_capacity_in(entries_cap, alloc);
      entries.resize(entries_cap, DirEntryRef::default());
      Self {
        raw,
        entries,
        result: ReadDirResult::default(),
        opaque: core::ptr::null_mut(),
        opaque_drop: None,
      }
    }

    #[inline]
    pub fn raw(&self) -> &[u8] {
      self.raw.as_slice()
    }

    #[inline]
    pub fn raw_mut(&mut self) -> &mut [u8] {
      self.raw.as_mut_slice()
    }

    #[inline]
    pub fn entries(&self) -> &[DirEntryRef] {
      self.entries.as_slice()
    }

    #[inline]
    pub fn entries_mut(&mut self) -> &mut [DirEntryRef] {
      self.entries.as_mut_slice()
    }

    #[doc(hidden)]
    #[inline]
    pub const fn opaque_ptr(&self) -> *mut () {
      self.opaque
    }

    /// # Safety
    ///
    /// `ptr` and `drop_fn` must remain a valid pair until cleared or dropped.
    #[doc(hidden)]
    #[inline]
    pub unsafe fn set_opaque(
      &mut self,
      ptr: *mut (),
      drop_fn: Option<OpaqueDrop>,
    ) {
      self.opaque = ptr;
      self.opaque_drop = drop_fn;
    }

    /// # Safety
    ///
    /// Any non-null pointer written into the returned `opaque` slot must be
    /// paired with a matching `OpaqueDrop` in the `opaque_drop` slot.
    #[doc(hidden)]
    #[inline]
    pub unsafe fn parts_mut(
      &mut self,
    ) -> (&mut *mut (), &mut Option<OpaqueDrop>, &mut [u8], &mut [DirEntryRef])
    {
      (
        &mut self.opaque,
        &mut self.opaque_drop,
        &mut self.raw,
        &mut self.entries,
      )
    }

    #[inline]
    pub fn iter(&self) -> ReadDirIter<'_> {
      ReadDirIter {
        raw: &self.raw[..self.result.raw_written],
        iter: self.entries[..self.result.entries].iter(),
      }
    }
  }

  impl<'a> IntoIterator for &'a ReadDirBuf {
    type Item = DirEntryView<'a>;
    type IntoIter = ReadDirIter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
      self.iter()
    }
  }

  #[derive(Copy, Clone, Debug, Eq, PartialEq)]
  pub struct DirEntryView<'a> {
    pub name: &'a [u8],
    pub file_type: Option<FileType>,
    pub ino: Option<u64>,
  }

  pub struct ReadDirIter<'a> {
    raw: &'a [u8],
    iter: core::slice::Iter<'a, DirEntryRef>,
  }

  impl<'a> Iterator for ReadDirIter<'a> {
    type Item = DirEntryView<'a>;

    fn next(&mut self) -> Option<Self::Item> {
      let entry = self.iter.next()?;
      let start = entry.name_offset as usize;
      let end = start + usize::from(entry.name_len);
      Some(DirEntryView {
        name: &self.raw[start..end],
        file_type: entry.file_type,
        ino: entry.ino,
      })
    }
  }

  #[cfg(feature = "alloc")]
  #[cfg_attr(not(verus_keep_ghost), derive(Clone, Debug, Eq, PartialEq))]
  pub struct SpawnSpec {
    pub program: CPath,
    pub args: Vec<CPath, AllocHandle>,
    pub env: Option<Vec<CPath, AllocHandle>>,
  }

  #[cfg(feature = "alloc")]
  impl SpawnSpec {
    #[inline]
    pub fn new_in(program: CPath, alloc: AllocHandle) -> Self {
      Self { program, args: Vec::new_in(alloc), env: None }
    }
  }

  #[repr(transparent)]
  #[cfg_attr(not(verus_keep_ghost), derive(Debug))]
  pub struct OutMut<'a, T> {
    ptr: core::ptr::NonNull<T>,
    _lt: core::marker::PhantomData<&'a mut T>,
  }

  // SAFETY: `OutMut` represents unique mutable access to `T`, equivalent to `&'a mut T`.
  unsafe impl<T: Send> Send for OutMut<'_, T> {}
  // SAFETY: `&OutMut` only hands out a raw pointer and performs no unsynchronized mutation.
  unsafe impl<T: Sync> Sync for OutMut<'_, T> {}

  impl<'a, T> OutMut<'a, T> {
    #[inline]
    pub fn new(slot: &'a mut T) -> Self {
      Self {
        ptr: core::ptr::NonNull::from(slot),
        _lt: core::marker::PhantomData,
      }
    }

    #[inline]
    pub const fn as_mut_ptr(&self) -> *mut T {
      self.ptr.as_ptr()
    }
  }

  impl<'a, T> From<&'a mut T> for OutMut<'a, T> {
    #[inline]
    fn from(slot: &'a mut T) -> Self {
      Self::new(slot)
    }
  }

  #[cfg_attr(not(verus_keep_ghost), derive(Copy, Clone, Debug))]
  pub enum PathOrFd<'a> {
    Path { dir: RawHandle, path: &'a CStr, follow_symlinks: bool },
    Fd(OpTarget),
  }

  #[non_exhaustive]
  #[cfg_attr(not(verus_keep_ghost), derive(Debug))]
  pub enum SysOp<'a> {
    Nop,
    Read {
      fd: OpTarget,
      bufs: &'a mut [BufSliceMut<'a>],
      offset: Option<u64>,
      flags: ReadFlags,
    },
    Write {
      fd: OpTarget,
      bufs: &'a [BufSlice<'a>],
      offset: Option<u64>,
      flags: WriteFlags,
    },
    Fsync {
      fd: OpTarget,
      data_only: bool,
    },
    Ftruncate {
      fd: OpTarget,
      len: u64,
    },
    Socket {
      domain: SockDomain,
      ty: SockType,
      proto: SockProto,
    },
    Bind {
      fd: OpTarget,
      addr: NetAddr,
    },
    Listen {
      fd: OpTarget,
      backlog: i32,
    },
    Connect {
      fd: OpTarget,
      addr: NetAddr,
    },
    Accept {
      fd: OpTarget,
      peer: Option<OutMut<'a, Option<NetAddr>>>,
    },
    Recv {
      fd: OpTarget,
      bufs: &'a mut [BufSliceMut<'a>],
      from: Option<OutMut<'a, Option<NetAddr>>>,
      flags: RecvFlags,
    },
    Send {
      fd: OpTarget,
      bufs: &'a [BufSlice<'a>],
      to: Option<NetAddr>,
      flags: SendFlags,
    },
    Shutdown {
      fd: OpTarget,
      how: ShutdownHow,
    },
    SockName {
      fd: OpTarget,
      peer: bool,
      out: OutMut<'a, Option<NetAddr>>,
    },
    OpenAt {
      dir: RawHandle,
      path: &'a CStr,
      flags: OpenFlags,
      mode: FileMode,
    },
    Stat {
      target: PathOrFd<'a>,
      out: OutMut<'a, FileStat>,
    },
    ReadlinkAt {
      dir: RawHandle,
      path: &'a CStr,
      buf: BufSliceMut<'a>,
    },
    ReadDir {
      fd: OpTarget,
      buf: OutMut<'a, ReadDirBuf>,
    },
    GetCwd {
      buf: BufSliceMut<'a>,
    },
    MkdirAt {
      dir: RawHandle,
      path: &'a CStr,
      mode: FileMode,
    },
    UnlinkAt {
      dir: RawHandle,
      path: &'a CStr,
      kind: UnlinkKind,
    },
    RenameAt {
      old_dir: RawHandle,
      old_path: &'a CStr,
      new_dir: RawHandle,
      new_path: &'a CStr,
    },
    LinkAt {
      kind: LinkKind,
      source_dir: RawHandle,
      source_path: &'a CStr,
      new_dir: RawHandle,
      new_path: &'a CStr,
    },
    SetTimes {
      target: PathOrFd<'a>,
      accessed: FileTimeUpdate,
      modified: FileTimeUpdate,
    },
    Spawn {
      program: &'a CStr,
      args: &'a [&'a CStr],
      env: Option<&'a [&'a CStr]>,
    },
    CloseFixed {
      slot: FixedSlot,
    },
    LinkTimeout {
      duration: Duration,
    },
    AcceptMulti {
      fd: OpTarget,
      allocate_fixed: bool,
    },
    RecvMulti {
      fd: OpTarget,
      buf_group: u16,
      flags: RecvFlags,
    },
  }

  impl SysOp<'_> {
    pub const fn mask(&self) -> OpMask {
      match self {
        Self::Nop => OpMask::NOP,
        Self::Read { .. } => OpMask::READ,
        Self::Write { .. } => OpMask::WRITE,
        Self::Fsync { .. } => OpMask::FSYNC,
        Self::Ftruncate { .. } => OpMask::FTRUNCATE,
        Self::Socket { .. } => OpMask::SOCKET,
        Self::Bind { .. } => OpMask::BIND,
        Self::Listen { .. } => OpMask::LISTEN,
        Self::Connect { .. } => OpMask::CONNECT,
        Self::Accept { .. } => OpMask::ACCEPT,
        Self::Recv { .. } => OpMask::RECV,
        Self::Send { .. } => OpMask::SEND,
        Self::Shutdown { .. } => OpMask::SHUTDOWN,
        Self::SockName { .. } => OpMask::SOCK_NAME,
        Self::OpenAt { .. } => OpMask::OPEN_AT,
        Self::Stat { .. } => OpMask::STAT,
        Self::ReadlinkAt { .. } => OpMask::READLINK_AT,
        Self::ReadDir { .. } => OpMask::READ_DIR,
        Self::GetCwd { .. } => OpMask::GET_CWD,
        Self::MkdirAt { .. } => OpMask::MKDIR_AT,
        Self::UnlinkAt { .. } => OpMask::UNLINK_AT,
        Self::RenameAt { .. } => OpMask::RENAME_AT,
        Self::LinkAt { .. } => OpMask::LINK_AT,
        Self::SetTimes { .. } => OpMask::SET_TIMES,
        Self::Spawn { .. } => OpMask::SPAWN,
        Self::CloseFixed { .. } => OpMask::CLOSE_FIXED,
        Self::LinkTimeout { .. } => OpMask::LINK_TIMEOUT,
        Self::AcceptMulti { .. } => OpMask::ACCEPT_MULTI,
        Self::RecvMulti { .. } => OpMask::RECV_MULTI,
      }
    }
  }

  #[cfg_attr(not(verus_keep_ghost), derive(Debug))]
  pub struct Submission<'a> {
    pub id: OpId,
    pub op: SysOp<'a>,
    pub link: Link,
    pub target_slot: Option<FixedSlot>,
  }

  impl<'a> Submission<'a> {
    #[inline]
    pub const fn new(id: OpId, op: SysOp<'a>) -> Self {
      Self { id, op, link: Link::None, target_slot: None }
    }
  }
}
pub use descriptors::*;

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn completions_push_and_slice() {
    let alloc = crate::alloc::test_alloc();
    let mut buf = Vec::with_capacity_in(2, alloc);
    let mut comps = Completions::new(&mut buf);
    assert!(comps.is_empty());
    let id = OpId(kani::any());
    let val: usize = kani::any();
    comps.push(Cqe::ok(id, val));
    assert!(!comps.is_empty());
    assert_eq!(comps.len(), 1);
    assert_eq!(comps.as_slice()[0].id, id);
  }

  #[kani::proof]
  fn cpath_static_roundtrip() {
    fn check(bytes: &'static [u8]) {
      let Ok(cstr) = core::ffi::CStr::from_bytes_with_nul(bytes) else {
        unreachable!();
      };
      let p = CPath::from_static(cstr);
      let cloned = p.clone();
      assert_eq!(p, cloned);
      assert_eq!(p.to_bytes(), cstr.to_bytes());
    }
    let choice: u8 = kani::any();
    match choice % 3 {
      0 => check(b"/\0"),
      1 => check(b"/tmp\0"),
      _ => check(b"a/b\0"),
    }
  }
}
