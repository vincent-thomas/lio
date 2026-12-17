#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) enum LazyLeaf<Init, S: 'static, Out> {
  Init {
    init: Init,
    make_state: fn(Init, AllocHandle) -> S,
    build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
    finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    handle_mode: HandleMode,
    cancelled: bool,
  },
  Ready {
    state: S,
    build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
    finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    handle_mode: HandleMode,
    cancelled: bool,
  },
  Active(Leaf<S, Out>),
  Done,
}

impl<Init, S: 'static, Out> LazyLeaf<Init, S, Out> {
  pub(super) const fn new(
    init: Init,
    make_state: fn(Init, AllocHandle) -> S,
    build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
    finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    handle_mode: HandleMode,
  ) -> Self {
    Self::Init {
      init,
      make_state,
      build,
      finish,
      handle_mode,
      cancelled: false,
    }
  }

  pub(super) const fn from_ready(
    state: S,
    build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
    finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    handle_mode: HandleMode,
  ) -> Self {
    Self::Ready { state, build, finish, handle_mode, cancelled: false }
  }

  pub(super) fn set_handle_mode(&mut self, mode: HandleMode) {
    match self {
      Self::Init { handle_mode, .. } | Self::Ready { handle_mode, .. } => {
        *handle_mode = mode;
      }
      Self::Active(leaf) => leaf.set_handle_mode(mode),
      Self::Done => {}
    }
  }

  fn materialize(&mut self, cx: &Cx<'_>) -> &mut Leaf<S, Out> {
    if !matches!(self, Self::Active(_)) {
      let prev = core::mem::replace(self, Self::Done);
      let (state, build, finish, handle_mode, cancelled) = match prev {
        Self::Init {
          init,
          make_state,
          build,
          finish,
          handle_mode,
          cancelled,
        } => {
          (make_state(init, cx.alloc()), build, finish, handle_mode, cancelled)
        }
        Self::Ready { state, build, finish, handle_mode, cancelled } => {
          (state, build, finish, handle_mode, cancelled)
        }
        Self::Active(_) | Self::Done => unreachable!(),
      };
      let mut leaf = Leaf::new(state, build, finish, handle_mode);
      if cancelled {
        crate::model::sealed::Sealed::cancel_inner(&mut leaf);
      }
      *self = Self::Active(leaf);
    }
    let Self::Active(leaf) = self else { unreachable!() };
    leaf
  }

  pub(super) fn poll_timed_with_mask<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
    op_mask: OpMask,
  ) -> Step<'a, Out> {
    let leaf = self.materialize(&cx);
    leaf.poll_timed_with_mask(cx, duration, timed, op_mask)
  }
}

impl<Init, S: 'static, Out> OpModel for LazyLeaf<Init, S, Out> {
  type Item = Out;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    let leaf = self.materialize(&cx);
    leaf.poll(cx)
  }
}

impl<Init, S: 'static, Out> crate::model::sealed::Sealed
  for LazyLeaf<Init, S, Out>
{
  type Out = Out;

  #[inline]
  fn cancel_inner(&mut self) {
    match self {
      Self::Init { cancelled, .. } | Self::Ready { cancelled, .. } => {
        *cancelled = true;
      }
      Self::Active(leaf) => crate::model::sealed::Sealed::cancel_inner(leaf),
      Self::Done => {}
    }
  }

  #[inline]
  fn poll_timed<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
  ) -> Step<'a, Self::Out> {
    let leaf = self.materialize(&cx);
    leaf.poll_timed(cx, duration, timed)
  }
}

fn build_lazy_chain<'a, Init, S, Out>(
  lcs: &'a mut LazyChainState<Init, S, Out>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if !matches!(lcs, LazyChainState::Active { .. }) {
    let LazyChainState::Init { init, make_state, build, finish } =
      core::mem::replace(lcs, LazyChainState::Empty)
    else {
      unreachable!()
    };
    *lcs = LazyChainState::Active {
      state: make_state(init, bctx.alloc()),
      build,
      finish,
    };
  }
  let LazyChainState::Active { state, build, .. } = lcs else { unreachable!() };
  build(state, bctx)
}

fn finish_lazy_chain<Init, S, Out>(
  cqe: Cqe,
  lcs: LazyChainState<Init, S, Out>,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Out {
  let (state, finish) = match lcs {
    LazyChainState::Active { state, finish, .. } => (state, finish),
    LazyChainState::Init { init, make_state, finish, .. } => {
      (make_state(init, fctx.alloc()), finish)
    }
    LazyChainState::Empty => unreachable!(),
  };
  finish(cqe, state, fh, fctx)
}

impl<Init: 'static, S: 'static, Out: 'static> IntoLeaf
  for LazyLeaf<Init, S, Out>
{
  type State = LazyChainState<Init, S, Out>;
  type Out = Out;

  fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
    let (chain_state, handle_mode, cancelled) = match self {
      Self::Init {
        init,
        make_state,
        build,
        finish,
        handle_mode,
        cancelled,
      } => (
        LazyChainState::Init { init, make_state, build, finish },
        handle_mode,
        cancelled,
      ),
      Self::Ready { state, build, finish, handle_mode, cancelled } => (
        LazyChainState::Active { state, build, finish },
        handle_mode,
        cancelled,
      ),
      Self::Active(_) => panic!("cannot convert active LazyLeaf into Leaf"),
      Self::Done => unreachable!(),
    };
    let mut leaf = Leaf::new(
      chain_state,
      build_lazy_chain::<Init, S, Out>,
      finish_lazy_chain::<Init, S, Out>,
      handle_mode,
    );
    if cancelled {
      crate::model::sealed::Sealed::cancel_inner(&mut leaf);
    }
    leaf
  }
}
