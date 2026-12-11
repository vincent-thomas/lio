#[allow(clippy::wildcard_imports)]
use super::*;

pub(super) struct LazyLeaf<Init, S: 'static, Out> {
  init: Option<Init>,
  make_state: fn(Init, AllocHandle) -> S,
  build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
  finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
  handle_mode: HandleMode,
  cancelled: bool,
  active: Option<Leaf<S, Out>>,
}

impl<Init, S: 'static, Out> LazyLeaf<Init, S, Out> {
  pub(super) const fn new(
    init: Init,
    make_state: fn(Init, AllocHandle) -> S,
    build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
    finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    handle_mode: HandleMode,
  ) -> Self {
    Self {
      init: Some(init),
      make_state,
      build,
      finish,
      handle_mode,
      cancelled: false,
      active: None,
    }
  }

  pub(super) fn set_handle_mode(&mut self, mode: HandleMode) {
    self.handle_mode = mode;
    if let Some(leaf) = &mut self.active {
      leaf.set_handle_mode(mode);
    }
  }

  fn materialize(&mut self, alloc: AllocHandle) -> &mut Leaf<S, Out> {
    if self.active.is_none() {
      let init = self.init.take().unwrap_or_else(|| unreachable!());
      let state = (self.make_state)(init, alloc);
      let mut leaf =
        Leaf::new(state, self.build, self.finish, self.handle_mode);
      if self.cancelled {
        crate::model::sealed::Sealed::cancel_inner(&mut leaf);
      }
      self.active = Some(leaf);
    }
    self.active.as_mut().unwrap_or_else(|| unreachable!())
  }
  pub(super) fn poll_timed_with_mask<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
    op_mask: OpMask,
  ) -> Step<'a, Out> {
    let alloc = cx.alloc();
    self.materialize(alloc).poll_timed_with_mask(cx, duration, timed, op_mask)
  }
}

impl<Init, S: 'static, Out> OpModel for LazyLeaf<Init, S, Out> {
  type Item = Out;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    let alloc = cx.alloc();
    self.materialize(alloc).poll(cx)
  }
}

impl<Init, S: 'static, Out> crate::model::sealed::Sealed
  for LazyLeaf<Init, S, Out>
{
  type Out = Out;

  #[inline]
  fn cancel_inner(&mut self) {
    self.cancelled = true;
    if let Some(leaf) = &mut self.active {
      crate::model::sealed::Sealed::cancel_inner(leaf);
    }
  }

  #[inline]
  fn poll_timed<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
  ) -> Step<'a, Self::Out> {
    let alloc = cx.alloc();
    self.materialize(alloc).poll_timed(cx, duration, timed)
  }
}

fn build_lazy_chain<'a, Init, S, Out>(
  lcs: &'a mut LazyChainState<Init, S, Out>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if lcs.state.is_none() {
    let (init, make_state) = lcs.init.take().unwrap_or_else(|| unreachable!());
    lcs.state = Some(make_state(init, bctx.alloc()));
  }
  let state = lcs.state.as_mut().unwrap_or_else(|| unreachable!());
  (lcs.build)(state, bctx)
}

fn finish_lazy_chain<Init, S, Out>(
  cqe: Cqe,
  mut lcs: LazyChainState<Init, S, Out>,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Out {
  let state = if let Some(s) = lcs.state.take() {
    s
  } else {
    let (init, make_state) = lcs.init.take().unwrap_or_else(|| unreachable!());
    make_state(init, fctx.alloc())
  };
  (lcs.finish)(cqe, state, fh, fctx)
}

impl<Init: 'static, S: 'static, Out: 'static> IntoLeaf
  for LazyLeaf<Init, S, Out>
{
  type State = LazyChainState<Init, S, Out>;
  type Out = Out;

  fn into_leaf(mut self) -> Leaf<Self::State, Self::Out> {
    assert!(self.active.is_none(), "cannot convert active LazyLeaf into Leaf");
    let init = self.init.take().unwrap_or_else(|| unreachable!());
    let mut leaf = Leaf::new(
      LazyChainState {
        init: Some((init, self.make_state)),
        state: None,
        build: self.build,
        finish: self.finish,
      },
      build_lazy_chain::<Init, S, Out>,
      finish_lazy_chain::<Init, S, Out>,
      self.handle_mode,
    );
    if self.cancelled {
      crate::model::sealed::Sealed::cancel_inner(&mut leaf);
    }
    leaf
  }
}
