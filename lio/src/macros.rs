macro_rules! handle_newtype {
  ($ty:ident($inner:ty)) => {
    impl Clone for $ty {
      #[inline]
      fn clone(&self) -> Self {
        Self(self.0.clone())
      }
    }

    impl core::fmt::Debug for $ty {
      fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple(stringify!($ty)).field(&self.0).finish()
      }
    }

    impl $crate::AsHandle for $ty {
      #[inline]
      fn as_handle(&self) -> &$crate::Handle {
        $crate::AsHandle::as_handle(&self.0)
      }
    }

    impl $crate::AsHandle for &$ty {
      #[inline]
      fn as_handle(&self) -> &$crate::Handle {
        $crate::AsHandle::as_handle(&self.0)
      }
    }

    impl $crate::FromHandle for $ty {
      #[inline]
      fn from_handle(handle: $crate::Handle) -> Self {
        Self(<$inner as $crate::FromHandle>::from_handle(handle))
      }
    }

    impl $crate::IntoHandle for $ty {
      #[inline]
      fn into_handle(self) -> $crate::Handle {
        $crate::IntoHandle::into_handle(self.0)
      }
    }

    impl From<$crate::Handle> for $ty {
      #[inline]
      fn from(handle: $crate::Handle) -> Self {
        <$ty as $crate::FromHandle>::from_handle(handle)
      }
    }

    impl From<$ty> for $crate::Handle {
      #[inline]
      fn from(val: $ty) -> Self {
        <$ty as $crate::IntoHandle>::into_handle(val)
      }
    }
  };
}
