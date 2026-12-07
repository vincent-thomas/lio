/// Polls an [`OpModel`](crate::model::OpModel) inside `poll`, returning [`Step::Pending`](crate::model::Step::Pending)
/// if pending or rebinding `$cx` and evaluating to the completed item.
#[macro_export]
macro_rules! ready {
  ($cx:ident, $op:expr) => {
    match $crate::model::OpModel::poll(&mut ($op), $cx) {
      $crate::model::Step::Pending(__parked) => {
        return $crate::model::Step::Pending(__parked);
      }
      $crate::model::Step::Done(__val, __next_cx) => {
        $cx = __next_cx;
        __val
      }
    }
  };
}

/// Polls an [`OpModel`](crate::model::OpModel) inside [`OpStream::poll_next`](crate::model::OpStream::poll_next),
/// returning [`Next::Pending`](crate::model::Next::Pending) if pending or rebinding `$cx`.
#[macro_export]
macro_rules! ready_in_stream {
  ($cx:ident, $op:expr) => {
    match $crate::model::OpModel::poll(&mut ($op), $cx) {
      $crate::model::Step::Pending(__parked) => {
        return $crate::model::Next::Pending(__parked);
      }
      $crate::model::Step::Done(__val, __next_cx) => {
        $cx = __next_cx;
        __val
      }
    }
  };
}

/// Polls an [`OpStream`](crate::model::OpStream) inside [`OpModel::poll`](crate::model::OpModel::poll),
/// rebinding `$cx` and evaluating to `Some(item)` or `None` when the stream ends.
#[macro_export]
macro_rules! ready_next {
  ($cx:ident, $stream:expr) => {
    match $crate::model::OpStream::poll_next(&mut ($stream), $cx) {
      $crate::model::Next::Pending(__parked) => {
        return $crate::model::Step::Pending(__parked);
      }
      $crate::model::Next::Item(__item, __next_cx) => {
        $cx = __next_cx;
        ::core::option::Option::Some(__item)
      }
      $crate::model::Next::End(__next_cx) => {
        $cx = __next_cx;
        ::core::option::Option::None
      }
    }
  };
}

/// Like [`ready!`], short-circuiting `Err(e)` into `Step::Done(Err(e.into()), $cx)`.
#[macro_export]
macro_rules! try_ready {
  ($cx:ident, $op:expr) => {
    match $crate::ready!($cx, $op) {
      ::core::result::Result::Ok(__val) => __val,
      ::core::result::Result::Err(__err) => {
        return $crate::model::Step::Done(
          ::core::result::Result::Err(::core::convert::From::from(__err)),
          $cx,
        );
      }
    }
  };
}

/// Unwraps a `Result` inside [`OpModel::poll`](crate::model::OpModel::poll), returning
/// `Step::Done(Err(e.into()), $cx)` on `Err`.
#[macro_export]
macro_rules! try_ok {
  ($cx:ident, $res:expr) => {
    match $res {
      ::core::result::Result::Ok(__val) => __val,
      ::core::result::Result::Err(__err) => {
        return $crate::model::Step::Done(
          ::core::result::Result::Err(::core::convert::From::from(__err)),
          $cx,
        );
      }
    }
  };
}

/// Generates a zero-copy [`OpModel`](crate::model::OpModel) state machine whose state
/// enum holds only the active operation (`max` size across steps rather than `sum`).
///
/// Accepts two forms:
/// - **`steps(self, cx) { Variant(op: OpTy) -> Next => { ... } Final(op: OpTy) => { ... } }`**:
///   linear pipeline where each non-final arm returns the next step's operation and the
///   final arm returns `Item`.
/// - **`states(self, cx) { Variant(op: OpTy) => { ... } ... }`**: arbitrary state graph where
///   arms return [`Transition::Next`](crate::model::Transition::Next) or
///   [`Transition::Done`](crate::model::Transition::Done).
#[macro_export]
macro_rules! op_states {
  (
    $(#[$meta:meta])*
    $vis:vis struct $name:ident ($state_enum:ident) -> $item:ty {
      fields {
        $($fvis:vis $field:ident : $fty:ty),* $(,)?
      }
      states($self_id:ident, $cx_id:ident) {
        $(
          $variant:ident ($op_id:ident : $op_ty:ty) => $body:block
        )+
      }
    }
  ) => {
    #[allow(clippy::large_enum_variant)]
    enum $state_enum {
      $( $variant($op_ty), )+
    }

    $(#[$meta])*
    $vis struct $name {
      state: $state_enum,
      $( $fvis $field : $fty, )*
    }

    impl $name {
      #[allow(clippy::too_many_arguments)]
      fn from_parts(state: $state_enum $(, $field : $fty)*) -> Self {
        Self { state $(, $field)* }
      }
    }

    impl $crate::model::OpModel for $name {
      type Item = $item;

      fn poll<'__cx>(
        &mut self,
        mut $cx_id: $crate::model::Cx<'__cx>,
      ) -> $crate::model::Step<'__cx, Self::Item> {
        let $self_id = self;
        loop {
          let __tr: $crate::model::Transition<$state_enum, Self::Item> =
            match &mut $self_id.state {
              $(
                $state_enum::$variant($op_id) => {
                  #[allow(unused_mut)]
                  let mut $op_id = $op_id;
                  $body
                }
              )+
            };
          match __tr {
            $crate::model::Transition::Next(__next) => $self_id.state = __next,
            $crate::model::Transition::Done(__val) => {
              return $crate::model::Step::Done(__val, $cx_id);
            }
          }
        }
      }
    }
  };

  (
    $(#[$meta:meta])*
    $vis:vis struct $name:ident [ $($generics:tt)+ ] (
      $state_enum:ident [ $($args:tt)+ ]
    ) -> $item:ty {
      fields {
        $($fvis:vis $field:ident : $fty:ty),* $(,)?
      }
      states($self_id:ident, $cx_id:ident) {
        $(
          $variant:ident ($op_id:ident : $op_ty:ty) => $body:block
        )+
      }
    }
  ) => {
    #[allow(clippy::large_enum_variant)]
    enum $state_enum < $($generics)+ > {
      $( $variant($op_ty), )+
    }

    $(#[$meta])*
    $vis struct $name < $($generics)+ > {
      state: $state_enum < $($args)+ >,
      $( $fvis $field : $fty, )*
    }

    impl < $($generics)+ > $name < $($args)+ > {
      #[allow(clippy::too_many_arguments)]
      fn from_parts(
        state: $state_enum < $($args)+ > $(, $field : $fty)*
      ) -> Self {
        Self { state $(, $field)* }
      }
    }

    impl < $($generics)+ > $crate::model::OpModel for $name < $($args)+ > {
      type Item = $item;

      fn poll<'__cx>(
        &mut self,
        mut $cx_id: $crate::model::Cx<'__cx>,
      ) -> $crate::model::Step<'__cx, Self::Item> {
        let $self_id = self;
        loop {
          let __tr: $crate::model::Transition<$state_enum<$($args)+>, Self::Item> =
            match &mut $self_id.state {
              $(
                $state_enum::$variant($op_id) => {
                  #[allow(unused_mut)]
                  let mut $op_id = $op_id;
                  $body
                }
              )+
            };
          match __tr {
            $crate::model::Transition::Next(__next) => $self_id.state = __next,
            $crate::model::Transition::Done(__val) => {
              return $crate::model::Step::Done(__val, $cx_id);
            }
          }
        }
      }
    }
  };

  (
    @steps [$state_enum:ident]
    [ $( $acc:tt )* ]
    $variant:ident ($op_id:ident : $op_ty:ty) -> $next_var:ident => $step_body:block
    $( $rest:tt )+
  ) => {
    $crate::op_states!(
      @steps [$state_enum]
      [
        $( $acc )*
        $variant ($op_id : $op_ty) => {
          let __next_op = $step_body;
          $crate::model::Transition::Next($state_enum::$next_var(__next_op))
        }
      ]
      $( $rest )+
    );
  };

  (
    @steps [$state_enum:ident]
    [ $( $acc:tt )* ]
    $last_var:ident ($last_op:ident : $last_ty:ty) => $last_body:block
  ) => {
    $crate::op_states!(
      @emit_from_steps
      $( $acc )*
      $last_var ($last_op : $last_ty) => {
        let __out = $last_body;
        $crate::model::Transition::Done(__out)
      }
    );
  };

  (
    @steps_struct
    [ $(#[$meta:meta])* ] [$vis:vis] [$name:ident] [$state_enum:ident] [$item:ty]
    [ $($fvis:vis $field:ident : $fty:ty),* ]
    [$self_id:ident, $cx_id:ident]
    [ $( $acc:tt )* ]
    $variant:ident ($op_id:ident : $op_ty:ty) -> $next_var:ident => $step_body:block
    $( $rest:tt )+
  ) => {
    $crate::op_states!(
      @steps_struct
      [ $(#[$meta])* ] [$vis] [$name] [$state_enum] [$item]
      [ $($fvis $field : $fty),* ]
      [$self_id, $cx_id]
      [
        $( $acc )*
        $variant ($op_id : $op_ty) => {
          let __next_op = $step_body;
          $crate::model::Transition::Next($state_enum::$next_var(__next_op))
        }
      ]
      $( $rest )+
    );
  };

  (
    @steps_struct
    [ $(#[$meta:meta])* ] [$vis:vis] [$name:ident] [$state_enum:ident] [$item:ty]
    [ $($fvis:vis $field:ident : $fty:ty),* ]
    [$self_id:ident, $cx_id:ident]
    [ $( $acc:tt )* ]
    $last_var:ident ($last_op:ident : $last_ty:ty) => $last_body:block
  ) => {
    $crate::op_states! {
      $(#[$meta])*
      $vis struct $name ($state_enum) -> $item {
        fields { $($fvis $field : $fty),* }
        states($self_id, $cx_id) {
          $( $acc )*
          $last_var ($last_op : $last_ty) => {
            let __out = $last_body;
            $crate::model::Transition::Done(__out)
          }
        }
      }
    }
  };

  (
    @steps_gen
    [ $(#[$meta:meta])* ] [$vis:vis] [$name:ident] [ $($generics:tt)+ ]
    [$state_enum:ident] [ $($args:tt)+ ] [$item:ty]
    [ $($fvis:vis $field:ident : $fty:ty),* ]
    [$self_id:ident, $cx_id:ident]
    [ $( $acc:tt )* ]
    $variant:ident ($op_id:ident : $op_ty:ty) -> $next_var:ident => $step_body:block
    $( $rest:tt )+
  ) => {
    $crate::op_states!(
      @steps_gen
      [ $(#[$meta])* ] [$vis] [$name] [ $($generics)+ ]
      [$state_enum] [ $($args)+ ] [$item]
      [ $($fvis $field : $fty),* ]
      [$self_id, $cx_id]
      [
        $( $acc )*
        $variant ($op_id : $op_ty) => {
          let __next_op = $step_body;
          $crate::model::Transition::Next($state_enum::$next_var(__next_op))
        }
      ]
      $( $rest )+
    );
  };

  (
    @steps_gen
    [ $(#[$meta:meta])* ] [$vis:vis] [$name:ident] [ $($generics:tt)+ ]
    [$state_enum:ident] [ $($args:tt)+ ] [$item:ty]
    [ $($fvis:vis $field:ident : $fty:ty),* ]
    [$self_id:ident, $cx_id:ident]
    [ $( $acc:tt )* ]
    $last_var:ident ($last_op:ident : $last_ty:ty) => $last_body:block
  ) => {
    $crate::op_states! {
      $(#[$meta])*
      $vis struct $name [ $($generics)+ ] (
        $state_enum [ $($args)+ ]
      ) -> $item {
        fields { $($fvis $field : $fty),* }
        states($self_id, $cx_id) {
          $( $acc )*
          $last_var ($last_op : $last_ty) => {
            let __out = $last_body;
            $crate::model::Transition::Done(__out)
          }
        }
      }
    }
  };

  (
    $(#[$meta:meta])*
    $vis:vis struct $name:ident ($state_enum:ident) -> $item:ty {
      fields {
        $($fvis:vis $field:ident : $fty:ty),* $(,)?
      }
      steps($self_id:ident, $cx_id:ident) {
        $( $steps_tt:tt )+
      }
    }
  ) => {
    $crate::op_states!(
      @steps_struct
      [ $(#[$meta])* ] [$vis] [$name] [$state_enum] [$item]
      [ $($fvis $field : $fty),* ]
      [$self_id, $cx_id]
      []
      $( $steps_tt )+
    );
  };

  (
    $(#[$meta:meta])*
    $vis:vis struct $name:ident [ $($generics:tt)+ ] (
      $state_enum:ident [ $($args:tt)+ ]
    ) -> $item:ty {
      fields {
        $($fvis:vis $field:ident : $fty:ty),* $(,)?
      }
      steps($self_id:ident, $cx_id:ident) {
        $( $steps_tt:tt )+
      }
    }
  ) => {
    $crate::op_states!(
      @steps_gen
      [ $(#[$meta])* ] [$vis] [$name] [ $($generics)+ ]
      [$state_enum] [ $($args)+ ] [$item]
      [ $($fvis $field : $fty),* ]
      [$self_id, $cx_id]
      []
      $( $steps_tt )+
    );
  };
}

/// Variadic shorthand for [`lio::sync::join((a, b, ...))`](crate::sync::join).
#[macro_export]
macro_rules! join {
  ($($arm:expr),+ $(,)?) => {
    $crate::sync::join(($($arm,)+))
  };
}

/// Variadic shorthand for [`lio::sync::select((a, b, ...))`](crate::sync::select).
#[macro_export]
macro_rules! select {
  ($($arm:expr),+ $(,)?) => {
    $crate::sync::select(($($arm,)+))
  };
}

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

    impl $crate::handle::AsHandle for $ty {
      #[inline]
      fn as_handle(&self) -> &$crate::handle::Handle {
        $crate::handle::AsHandle::as_handle(&self.0)
      }
    }

    impl $crate::handle::AsHandle for &$ty {
      #[inline]
      fn as_handle(&self) -> &$crate::handle::Handle {
        $crate::handle::AsHandle::as_handle(&self.0)
      }
    }

    impl $crate::handle::FromHandle for $ty {
      #[inline]
      fn from_handle(handle: $crate::handle::Handle) -> Self {
        Self(<$inner as $crate::handle::FromHandle>::from_handle(handle))
      }
    }

    impl $crate::handle::IntoHandle for $ty {
      #[inline]
      fn into_handle(self) -> $crate::handle::Handle {
        $crate::handle::IntoHandle::into_handle(self.0)
      }
    }

    impl From<$crate::handle::Handle> for $ty {
      #[inline]
      fn from(handle: $crate::handle::Handle) -> Self {
        <$ty as $crate::handle::FromHandle>::from_handle(handle)
      }
    }

    impl From<$ty> for $crate::handle::Handle {
      #[inline]
      fn from(val: $ty) -> Self {
        <$ty as $crate::handle::IntoHandle>::into_handle(val)
      }
    }
  };
}
