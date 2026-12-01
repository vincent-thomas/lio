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

/// [`action_io!`] with backend [`SubmitHints`](crate::backend::SubmitHints).
macro_rules! action_io_hinted {
  ($op:expr, $hints:expr) => {{
    let op = $op;
    let hints = $hints;
    // SAFETY: `op` points only at memory owned by the model that builds this
    // action, or borrows nothing. The driver keeps that memory pinned until
    // the backend reports completion.
    let borrowed = unsafe { $crate::backend::op::BorrowedOp::from_op(op) };
    $crate::api::op::Action::IoHinted(borrowed, hints)
  }};
}

/// [`action_lent!`] with backend [`SubmitHints`](crate::backend::SubmitHints).
macro_rules! action_lent_hinted {
  ($op:expr, $hints:expr) => {{
    let op = $op;
    let hints = $hints;
    // SAFETY: as for `action_lent!`. The resources `op` names are aliases of
    // ones owned by the model that builds this action, and `op` owns nothing
    // besides.
    let borrowed = unsafe { $crate::backend::op::BorrowedOp::aliasing(op) };
    $crate::api::op::Action::IoHinted(borrowed, hints)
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
