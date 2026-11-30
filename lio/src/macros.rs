/// Generates documentation for operations with automatic syscall reference links.
///
/// This macro handles consistent documentation generation for lio operations,
/// automatically adding syscall documentation links when specified.
///
/// # Syntax
///
/// ```ignore
/// doc_op! {
///     // Required: short one-sentence description
///     short: "Brief description.",
///
///     // Optional: syscall reference
///     syscall: "name(section)",
///
///     // Optional: custom documentation link (makes syscall a clickable link)
///     doc_link: "https://custom.url/path",
///
///     // Your additional documentation and function definition
///     /// More detailed documentation here
///     pub fn function_name(...) -> Result {
///         // implementation
///     }
/// }
/// ```
///
/// # Examples
///
/// With short description, syscall, and link:
/// ```ignore
/// doc_op! {
///     short: "Shuts down part of a full-duplex connection.",
///     syscall: "shutdown(2)",
///     doc_link: "https://man7.org/linux/man-pages/man2/shutdown.2.html",
///
///     /// # Examples
///     /// ```
///     /// // example code
///     /// ```
///     pub fn shutdown(fd: RawFd, how: i32) -> io::Result<()> {
///         // implementation
///     }
/// }
/// // Generates:
/// // "Shuts down part of a full-duplex connection."
/// //
/// // "Equivalent to the [`shutdown(2)`](https://...) syscall."
/// //
/// // "# Examples ..."
/// ```
///
/// With short and syscall (no link):
/// ```ignore
/// doc_op! {
///     short: "Reads data from a file descriptor.",
///     syscall: "read(2)",
///
///     pub fn read(fd: RawFd) -> io::Result<usize> {
///         // implementation
///     }
/// }
/// // Generates:
/// // "Reads data from a file descriptor."
/// //
/// // "Equivalent to the `read(2)` syscall."
/// ```
///
/// With short only (no syscall):
/// ```ignore
/// doc_op! {
///     short: "Waits for a specified duration.",
///
///     pub fn timeout(duration: Duration) -> io::Result<()> {
///         // implementation
///     }
/// }
/// // Generates: "Waits for a specified duration."
/// ```
macro_rules! doc_op {
    // Variant 1: With short description, syscall, and doc link
    (
        short: $short:literal,
        syscall: $syscall:literal,
        doc_link: $url:literal,

        $($rest:tt)*
    ) => {
        #[doc = $short]
        #[doc = concat!("\n\nEquivalent to the [`", $syscall, "`](", $url, ") syscall.\n")]
        #[inline]
        $($rest)*
    };

    // Variant 2: With short description and syscall (no link)
    (
        short: $short:literal,
        syscall: $syscall:literal,

        $($rest:tt)*
    ) => {
        #[doc = $short]
        #[doc = concat!("\n\nEquivalent to the `", $syscall, "` syscall.\n")]
        #[inline]
        $($rest)*
    };

    // Variant 3: With short description only (no syscall)
    (
        short: $short:literal,

        $($rest:tt)*
    ) => {
        #[doc = $short]
        #[inline]
        $($rest)*
    };
}

/// Builds an [`Action::Io`](crate::api::op::Action::Io) from an [`Op`](crate::backend::op::Op)
/// whose addresses the surrounding model owns.
///
/// Crate-private. [`BorrowedOp::from_op`](crate::backend::op::BorrowedOp::from_op)
/// brands the operation `'static`. A public macro would let a downstream
/// model clone an [`Op`](crate::backend::op::Op) and submit stack memory
/// after `action` returns. External models build a [`BorrowedOp`](crate::backend::op::BorrowedOp)
/// with the safe constructors and convert it with [`From`].
///
/// The operation is bound outside the `unsafe` block. The driver keeps the
/// model pinned until the backend finishes the submission.
macro_rules! action_io {
  ($op:expr) => {{
    let op = $op;
    // SAFETY: `op` points only at memory owned by the model that builds this
    // action, or it borrows nothing. The driver keeps that model pinned, and
    // does not move those buffers, until the backend reports the operation
    // finished.
    $crate::api::op::Action::Io(unsafe {
      $crate::backend::op::BorrowedOp::from_op(op)
    })
  }};
}

/// [`action_io!`] for an operation that names its resources by
/// [`Resource::alias`](crate::api::resource::Resource::alias) of ones the
/// model holds, and owns nothing else.
macro_rules! action_lent {
  ($op:expr) => {{
    let op = $op;
    // SAFETY: as for `action_io!`. The resources `op` names are aliases
    // of ones in the model that builds this action, which the action
    // borrows, and `op` owns nothing besides.
    $crate::api::op::Action::Io(unsafe {
      $crate::backend::op::BorrowedOp::aliasing(op)
    })
  }};
}

/// Declares the type of one operation: what it was asked to do, held
/// until it is polled, and the [`Cx`](crate::model::Cx) method that then
/// starts it.
///
/// `= cx.method` names that method. `= status Op::X { .. }` stands for a
/// method that only submits that op, which points at no memory, and
/// reports whether it succeeded.
///
/// The generated type is an [`OpModel`](crate::model::OpModel) whose `poll`
/// calls that method.
macro_rules! leaf {
  (
    $(#[$meta:meta])*
    [$($generics:tt)*] $vis:vis struct $name:ident $(<$param:ident>)? (
      $($arg:ident : $ty:ty),* $(,)?
    ) -> $item:ty = cx.$method:ident
  ) => {
    leaf!(@type [$(#[$meta])*] [$($generics)*] $vis $name [$($param)?]
      [$($arg: $ty),*] $item, |cx| cx.$method($($arg),*));
  };
  (
    $(#[$meta:meta])*
    [$($generics:tt)*] $vis:vis struct $name:ident $(<$param:ident>)? (
      $($arg:ident : $ty:ty),* $(,)?
    ) -> $item:ty = status $op:expr
  ) => {
    leaf!(@type [$(#[$meta])*] [$($generics)*] $vis $name [$($param)?]
      [$($arg: $ty),*] $item, |cx| cx.status($op));
  };
  (
    @type [$(#[$meta:meta])*] [$($generics:tt)*] $vis:vis $name:ident
    [$($param:ident)?] [$($arg:ident : $ty:ty),*] $item:ty,
    |$cx:ident| $start:expr
  ) => {
    $(#[$meta])*
    $vis struct $name<$($generics)*> {
      state: $crate::model::Leaf<($($ty,)*), $item>,
    }

    impl<$($generics)*> $name$(<$param>)? {
      #[inline]
      pub(crate) fn new($($arg: $ty),*) -> Self {
        Self { state: $crate::model::Leaf::Idle(($($arg,)*)) }
      }
    }

    impl<$($generics)*> $crate::model::OpModel for $name$(<$param>)? {
      type Item = $item;

      #[inline]
      fn poll(
        &mut self,
        cx: &mut $crate::model::Cx<'_>,
      ) -> $crate::model::Step<Self::Item> {
        self.state.poll(cx, |$cx, ($($arg,)*)| $start)
      }
    }
  };
}

/// Implements [`IntoResource`](crate::api::resource::IntoResource),
/// [`AsResource`](crate::api::resource::AsResource) and
/// [`FromResource`](crate::api::resource::FromResource) for a newtype over a
/// `Resource`, or over another newtype that has them.
#[cfg(feature = "high")]
macro_rules! resource_newtype {
  ($ty:ident(Resource)) => {
    impl crate::api::resource::IntoResource for $ty {
      fn into_resource(self) -> crate::api::resource::Resource {
        self.0
      }
    }

    impl crate::api::resource::AsResource for $ty {
      fn as_resource(&self) -> &crate::api::resource::Resource {
        &self.0
      }
    }

    impl crate::api::resource::FromResource for $ty {
      fn from_resource(resource: crate::api::resource::Resource) -> Self {
        Self(resource)
      }
    }
  };
  ($ty:ident($inner:ident)) => {
    impl crate::api::resource::IntoResource for $ty {
      fn into_resource(self) -> crate::api::resource::Resource {
        crate::api::resource::IntoResource::into_resource(self.0)
      }
    }

    impl crate::api::resource::AsResource for $ty {
      fn as_resource(&self) -> &crate::api::resource::Resource {
        crate::api::resource::AsResource::as_resource(&self.0)
      }
    }

    impl crate::api::resource::FromResource for $ty {
      fn from_resource(resource: crate::api::resource::Resource) -> Self {
        Self(<$inner as crate::api::resource::FromResource>::from_resource(
          resource,
        ))
      }
    }
  };
}
