use super::lazy::LazyLeaf;
#[allow(clippy::wildcard_imports)]
use super::*;

type OpenAtInit<P> =
  (Result<DirHandle>, Result<CPath>, Option<P>, Result<OpenFlags>, FileMode);

#[must_use = "an operation does nothing until it is run or polled"]
pub struct OpenAt<P = CPath>(
  LazyLeaf<OpenAtInit<P>, OpenAtState, Result<Handle>>,
);

impl<P: IntoPath> OpenAt<P> {
  pub fn new_lazy(
    dir: Result<DirHandle>,
    path: P,
    flags: Result<OpenFlags>,
    mode: FileMode,
  ) -> Self {
    let handle_mode = match flags {
      Ok(f) if f.contains(OpenFlags::DIRECTORY) => HandleMode::CreateOs,
      _ => HandleMode::CreateAutoFixed,
    };
    Self(LazyLeaf::new(
      (dir, Err(Error::cancelled()), Some(path), flags, mode),
      |(dir, pre, raw, flags, mode), alloc| {
        let path = raw.map_or(pre, |p| p.into_cpath_in(alloc));
        OpenAtState { dir, path, flags, mode }
      },
      build_openat,
      finish_created,
      handle_mode,
    ))
  }

  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl OpenAt<CPath> {
  pub fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    flags: Result<OpenFlags>,
    mode: FileMode,
  ) -> Self {
    let handle_mode = match flags {
      Ok(f) if f.contains(OpenFlags::DIRECTORY) => HandleMode::CreateOs,
      _ => HandleMode::CreateAutoFixed,
    };
    Self(LazyLeaf::new(
      (dir, path, None, flags, mode),
      |(dir, pre, _, flags, mode), _| OpenAtState {
        dir,
        path: pre,
        flags,
        mode,
      },
      build_openat,
      finish_created,
      handle_mode,
    ))
  }
}

impl<P: IntoPath, D> Io<OpenAt<P>, D> {
  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.model_mut().0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl<P> OpModel for OpenAt<P> {
  type Item = Result<Handle>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.0.poll(cx)
  }
}

impl<P> crate::model::sealed::Sealed for OpenAt<P> {
  type Out = Result<Handle>;

  #[inline]
  fn cancel_inner(&mut self) {
    self.0.cancel_inner();
  }

  #[inline]
  fn poll_timed<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
  ) -> Step<'a, Self::Out> {
    self.0.poll_timed(cx, duration, timed)
  }
}

impl<P: 'static> IntoLeaf for OpenAt<P> {
  type State = LazyChainState<OpenAtInit<P>, OpenAtState, Result<Handle>>;
  type Out = Result<Handle>;

  #[inline]
  fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
    self.0.into_leaf()
  }
}

impl<P: 'static> ChainOp for OpenAt<P> {
  const MASK: OpMask = OpMask::OPEN_AT;
}

fn build_openat<'a>(
  s: &'a mut OpenAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  let flags = s.flags?;
  Ok(SysOp::OpenAt { dir, path, flags, mode: s.mode })
}

#[allow(clippy::redundant_pub_crate)]
pub(crate) enum TargetSpec {
  Fd(Handle),
  Path { dir: Result<DirHandle>, path: Result<CPath>, follow_symlinks: bool },
}

impl<P: IntoPath> TargetInit<P> {
  fn into_spec(self, alloc: AllocHandle) -> TargetSpec {
    match self {
      Self::Fd(fd) => TargetSpec::Fd(fd),
      Self::Path { dir, path, follow_symlinks } => TargetSpec::Path {
        dir,
        path: path.into_cpath_in(alloc),
        follow_symlinks,
      },
      Self::ResolvedPath { dir, path, follow_symlinks } => {
        TargetSpec::Path { dir, path, follow_symlinks }
      }
    }
  }
}

fn resolve_target<'a>(
  spec: &'a TargetSpec,
  bctx: &BuildCtx<'a>,
) -> Result<PathOrFd<'a>> {
  match spec {
    TargetSpec::Fd(h) => Ok(PathOrFd::Fd(bctx.check_target(h)?)),
    TargetSpec::Path { dir, path, follow_symlinks } => {
      let raw = dir.as_ref().map_err(|e| *e)?.raw();
      let cstr = path.as_ref().map_err(|e| *e)?.as_cstr();
      Ok(PathOrFd::Path {
        dir: raw,
        path: cstr,
        follow_symlinks: *follow_symlinks,
      })
    }
  }
}

macro_rules! impl_lazy_op {
  (
    pub struct $name:ident < $($T:ident $(= $def:ty)?),+ > (
      $init:ty,
      $state:ty,
      $out:ty,
      $mask:expr $(,)?
    );
  ) => {
    #[must_use = "an operation does nothing until it is run or polled"]
    pub struct $name<$($T $(= $def)?),+>(LazyLeaf<$init, $state, $out>);

    impl<$($T),+> OpModel for $name<$($T),+> {
      type Item = $out;

      #[inline]
      fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
        self.0.poll(cx)
      }
    }

    impl<$($T),+> crate::model::sealed::Sealed for $name<$($T),+> {
      type Out = $out;

      #[inline]
      fn cancel_inner(&mut self) {
        self.0.cancel_inner();
      }

      #[inline]
      fn poll_timed<'a>(
        &mut self,
        cx: Cx<'a>,
        duration: Duration,
        timed: &mut TimedDriverState,
      ) -> Step<'a, Self::Out> {
        self.0.poll_timed(cx, duration, timed)
      }
    }

    impl<$($T: 'static),+> IntoLeaf for $name<$($T),+> {
      type State = LazyChainState<$init, $state, $out>;
      type Out = $out;

      #[inline]
      fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
        self.0.into_leaf()
      }
    }

    impl<$($T: 'static),+> ChainOp for $name<$($T),+> {
      const MASK: OpMask = $mask;
    }
  };
}

impl_lazy_op!(
  pub struct Stat<P = CPath>(
    TargetInit<P>,
    StatState,
    Result<FileStat>,
    OpMask::STAT,
  );
);

fn build_stat<'a>(
  s: &'a mut StatState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let target = resolve_target(&s.target, bctx)?;
  Ok(SysOp::Stat { target, out: crate::backend::sys::OutMut::new(&mut s.out) })
}

fn finish_stat(
  cqe: Cqe,
  s: StatState,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<FileStat> {
  cqe.result.map(|_| s.out)
}

impl<P: IntoPath> Stat<P> {
  pub fn from_path(
    dir: Result<DirHandle>,
    path: P,
    follow_symlinks: bool,
  ) -> Self {
    Self(LazyLeaf::new(
      TargetInit::Path { dir, path, follow_symlinks },
      |init, alloc| StatState {
        target: init.into_spec(alloc),
        out: FileStat::zeroed(),
      },
      build_stat,
      finish_stat,
      HandleMode::None,
    ))
  }
}

impl Stat<CPath> {
  pub fn from_fd(fd: Handle) -> Self {
    Self::from_init(TargetInit::Fd(fd))
  }

  fn from_init(init: TargetInit<CPath>) -> Self {
    Self(LazyLeaf::new(
      init,
      |init, alloc| StatState {
        target: init.into_spec(alloc),
        out: FileStat::zeroed(),
      },
      build_stat,
      finish_stat,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(ReadDir, ReadDirState, Result<ReadDirBuf>, OpMask::READ_DIR);

impl ReadDir {
  pub fn new(dir: Handle, buf: ReadDirBuf) -> Self {
    Self(Leaf::new(
      ReadDirState { dir, buf },
      |s, bctx| {
        let fd = bctx.check_target(&s.dir)?;
        Ok(SysOp::ReadDir {
          fd,
          buf: crate::backend::sys::OutMut::new(&mut s.buf),
        })
      },
      |cqe, s, _, _| cqe.result.map(|_| s.buf),
      HandleMode::None,
    ))
  }
}

type ReadlinkInit<B, P> = (Result<DirHandle>, Result<CPath>, Option<P>, B);

#[must_use = "an operation does nothing until it is run or polled"]
pub struct ReadlinkAt<B: IoBytesMut + 'static, P = CPath>(
  LazyLeaf<ReadlinkInit<B, P>, ReadlinkAtState<B>, BufResult<usize, B>>,
);

fn build_readlinkat<'a, B: IoBytesMut>(
  s: &'a mut ReadlinkAtState<B>,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  let buf = BufSliceMut::from_uninit(s.buf.as_uninit_mut());
  Ok(SysOp::ReadlinkAt { dir, path, buf })
}

impl<B: IoBytesMut + 'static, P: IntoPath> ReadlinkAt<B, P> {
  pub(crate) fn new_lazy(dir: Result<DirHandle>, path: P, buf: B) -> Self {
    Self(LazyLeaf::new(
      (dir, Err(Error::cancelled()), Some(path), buf),
      |(dir, pre, raw, buf), alloc| {
        let path = raw.map_or(pre, |p| p.into_cpath_in(alloc));
        ReadlinkAtState { dir, path, buf }
      },
      build_readlinkat::<B>,
      finish_bytes_mut_readlink::<B>,
      HandleMode::None,
    ))
  }
}

impl<B: IoBytesMut + 'static> ReadlinkAt<B, CPath> {
  pub fn new(dir: Result<DirHandle>, path: Result<CPath>, buf: B) -> Self {
    Self(LazyLeaf::new(
      (dir, path, None, buf),
      |(dir, pre, _, buf), _| ReadlinkAtState { dir, path: pre, buf },
      build_readlinkat::<B>,
      finish_bytes_mut_readlink::<B>,
      HandleMode::None,
    ))
  }
}

impl<B: IoBytesMut + 'static, P> OpModel for ReadlinkAt<B, P> {
  type Item = BufResult<usize, B>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.0.poll(cx)
  }
}

impl<B: IoBytesMut + 'static, P> crate::model::sealed::Sealed
  for ReadlinkAt<B, P>
{
  type Out = BufResult<usize, B>;

  #[inline]
  fn cancel_inner(&mut self) {
    self.0.cancel_inner();
  }

  #[inline]
  fn poll_timed<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
  ) -> Step<'a, Self::Out> {
    self.0.poll_timed(cx, duration, timed)
  }
}

impl<B: IoBytesMut + 'static, P: 'static> IntoLeaf for ReadlinkAt<B, P> {
  type State =
    LazyChainState<ReadlinkInit<B, P>, ReadlinkAtState<B>, BufResult<usize, B>>;
  type Out = BufResult<usize, B>;

  #[inline]
  fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
    self.0.into_leaf()
  }
}

impl<B: IoBytesMut + 'static, P: 'static> ChainOp for ReadlinkAt<B, P> {
  const MASK: OpMask = OpMask::READLINK_AT;
}

fn finish_bytes_mut_readlink<B: IoBytesMut>(
  cqe: Cqe,
  mut s: ReadlinkAtState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result {
    let init = n.min(s.buf.capacity());
    // SAFETY: backend reported `n` bytes written into `s.buf`.
    unsafe { s.buf.set_init(init) };
  }
  (cqe.result, s.buf)
}

impl_leaf_op_generic!(
  GetCwd<B: IoBytesMut>,
  GetCwdState<B>,
  BufResult<usize, B>,
  OpMask::GET_CWD
);

impl<B: IoBytesMut + 'static> GetCwd<B> {
  pub(crate) fn new(buf: B) -> Self {
    Self(Leaf::new(
      GetCwdState { buf },
      |s, _| {
        let buf = BufSliceMut::from_uninit(s.buf.as_uninit_mut());
        Ok(SysOp::GetCwd { buf })
      },
      finish_bytes_mut_getcwd,
      HandleMode::None,
    ))
  }
}

fn finish_bytes_mut_getcwd<B: IoBytesMut>(
  cqe: Cqe,
  mut s: GetCwdState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result {
    let init = n.min(s.buf.capacity());
    // SAFETY: backend reported `n` bytes written into `s.buf`.
    unsafe { s.buf.set_init(init) };
  }
  (cqe.result, s.buf)
}

type MkdirInit<P> = (Result<DirHandle>, P, FileMode);

impl_lazy_op!(
  pub struct MkdirAt<P = CPath>(
    MkdirInit<P>,
    MkdirAtState,
    Result<()>,
    OpMask::MKDIR_AT,
  );
);

fn build_mkdirat<'a>(
  s: &'a mut MkdirAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::MkdirAt { dir, path, mode: s.mode })
}

impl<P: IntoPath> MkdirAt<P> {
  pub(crate) fn new_lazy(
    dir: Result<DirHandle>,
    path: P,
    mode: FileMode,
  ) -> Self {
    Self(LazyLeaf::new(
      (dir, path, mode),
      |(dir, path, mode), alloc| MkdirAtState {
        dir,
        path: path.into_cpath_in(alloc),
        mode,
      },
      build_mkdirat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type UnlinkInit<P> = (Result<DirHandle>, Result<CPath>, Option<P>, UnlinkKind);

impl_lazy_op!(
  pub struct UnlinkAt<P = CPath>(
    UnlinkInit<P>,
    UnlinkAtState,
    Result<()>,
    OpMask::UNLINK_AT,
  );
);

fn build_unlinkat<'a>(
  s: &'a mut UnlinkAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::UnlinkAt { dir, path, kind: s.kind })
}

impl<P: IntoPath> UnlinkAt<P> {
  pub(crate) fn new_lazy(
    dir: Result<DirHandle>,
    path: P,
    kind: UnlinkKind,
  ) -> Self {
    Self(LazyLeaf::new(
      (dir, Err(Error::cancelled()), Some(path), kind),
      |(dir, pre, raw, kind), alloc| UnlinkAtState {
        dir,
        path: raw.map_or(pre, |p| p.into_cpath_in(alloc)),
        kind,
      },
      build_unlinkat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl UnlinkAt<CPath> {
  pub fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    kind: UnlinkKind,
  ) -> Self {
    Self(LazyLeaf::new(
      (dir, path, None, kind),
      |(dir, pre, _, kind), _| UnlinkAtState { dir, path: pre, kind },
      build_unlinkat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type RenameInit<P1, P2> = (Result<DirHandle>, P1, Result<DirHandle>, P2);

impl_lazy_op!(
  pub struct RenameAt<P1 = CPath, P2 = CPath>(
    RenameInit<P1, P2>,
    RenameAtState,
    Result<()>,
    OpMask::RENAME_AT,
  );
);

fn build_renameat<'a>(
  s: &'a mut RenameAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let old_dir = s.old_dir.as_ref().map_err(|e| *e)?.raw();
  let old_path = s.old_path.as_ref().map_err(|e| *e)?.as_cstr();
  let new_dir = s.new_dir.as_ref().map_err(|e| *e)?.raw();
  let new_path = s.new_path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::RenameAt { old_dir, old_path, new_dir, new_path })
}

impl<P1: IntoPath, P2: IntoPath> RenameAt<P1, P2> {
  pub(crate) fn new_lazy(
    old_dir: Result<DirHandle>,
    old_path: P1,
    new_dir: Result<DirHandle>,
    new_path: P2,
  ) -> Self {
    Self(LazyLeaf::new(
      (old_dir, old_path, new_dir, new_path),
      |(old_dir, old_path, new_dir, new_path), alloc| RenameAtState {
        old_dir,
        old_path: old_path.into_cpath_in(alloc.clone()),
        new_dir,
        new_path: new_path.into_cpath_in(alloc),
      },
      build_renameat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type LinkInit<P1, P2> =
  (Result<DirHandle>, P1, Result<DirHandle>, P2, LinkKind);

impl_lazy_op!(
  pub struct LinkAt<P1 = CPath, P2 = CPath>(
    LinkInit<P1, P2>,
    LinkAtState,
    Result<()>,
    OpMask::LINK_AT,
  );
);

fn build_linkat<'a>(
  s: &'a mut LinkAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let source_dir = s.source_dir.as_ref().map_err(|e| *e)?.raw();
  let source_path = s.source_path.as_ref().map_err(|e| *e)?.as_cstr();
  let new_dir = s.new_dir.as_ref().map_err(|e| *e)?.raw();
  let new_path = s.new_path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::LinkAt { kind: s.kind, source_dir, source_path, new_dir, new_path })
}

impl<P1: IntoPath, P2: IntoPath> LinkAt<P1, P2> {
  pub(crate) fn new_lazy(
    source_dir: Result<DirHandle>,
    source_path: P1,
    new_dir: Result<DirHandle>,
    new_path: P2,
    kind: LinkKind,
  ) -> Self {
    Self(LazyLeaf::new(
      (source_dir, source_path, new_dir, new_path, kind),
      |(source_dir, source_path, new_dir, new_path, kind), alloc| LinkAtState {
        source_dir,
        source_path: source_path.into_cpath_in(alloc.clone()),
        new_dir,
        new_path: new_path.into_cpath_in(alloc),
        kind,
      },
      build_linkat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type SetTimesInit<P> = (TargetInit<P>, FileTimeUpdate, FileTimeUpdate);

impl_lazy_op!(
  pub struct SetTimes<P = CPath>(
    SetTimesInit<P>,
    SetTimesState,
    Result<()>,
    OpMask::SET_TIMES,
  );
);

fn build_set_times<'a>(
  s: &'a mut SetTimesState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if !is_valid_file_time(s.accessed) || !is_valid_file_time(s.modified) {
    return Err(Error::with_reason(
      ErrorKind::InvalidInput,
      Reason::InvalidTimestamp,
    ));
  }
  let target = resolve_target(&s.target, bctx)?;
  Ok(SysOp::SetTimes { target, accessed: s.accessed, modified: s.modified })
}

impl SetTimes<CPath> {
  pub(crate) fn from_fd(
    fd: Handle,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Self {
    Self::from_init((TargetInit::Fd(fd), accessed, modified))
  }

  fn from_init(init: SetTimesInit<CPath>) -> Self {
    Self(LazyLeaf::new(
      init,
      |(t, accessed, modified), alloc| SetTimesState {
        target: t.into_spec(alloc),
        accessed,
        modified,
      },
      build_set_times,
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl<P: IntoPath> SetTimes<P> {
  pub(crate) fn from_path(
    dir: Result<DirHandle>,
    path: P,
    follow_symlinks: bool,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Self {
    Self(LazyLeaf::new(
      (TargetInit::Path { dir, path, follow_symlinks }, accessed, modified),
      |(t, accessed, modified), alloc| SetTimesState {
        target: t.into_spec(alloc),
        accessed,
        modified,
      },
      build_set_times,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type SpawnInit<P, I, E> = (P, I, Option<E>);

impl_lazy_op!(
  pub struct Spawn<P = CPath, I = [P; 0], E = I>(
    SpawnInit<P, I, E>,
    SpawnState,
    Result<Pid>,
    OpMask::SPAWN,
  );
);

fn make_spawn_spec<P, I, E>(
  (path, argv, envp): SpawnInit<P, I, E>,
  alloc: AllocHandle,
) -> Result<SpawnSpec>
where
  P: IntoPath,
  I: IntoIterator<Item = P>,
  E: IntoIterator<Item = P>,
{
  let program = path.into_cpath_in(alloc.clone())?;
  let mut collected = Vec::new_in(alloc.clone());
  for arg in argv {
    collected.push(arg.into_cpath_in(alloc.clone())?);
  }
  let env = match envp {
    Some(list) => {
      let mut out = Vec::new_in(alloc.clone());
      for item in list {
        out.push(item.into_cpath_in(alloc.clone())?);
      }
      Some(out)
    }
    None => None,
  };
  Ok(SpawnSpec { program, args: collected, env })
}

fn finish_spawn(
  cqe: Cqe,
  _s: SpawnState,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<Pid> {
  cqe.result.map(|raw| Pid::from_raw(raw as i64))
}

impl<P, A> Spawn<P, A, A>
where
  P: IntoPath,
  A: IntoIterator<Item = P>,
{
  pub(crate) fn new_lazy(path: P, argv: A, envp: Option<A>) -> Self {
    Self::new_lazy_env(path, argv, envp)
  }
}

impl<P, I, E> Spawn<P, I, E>
where
  P: IntoPath,
  I: IntoIterator<Item = P>,
  E: IntoIterator<Item = P>,
{
  pub(crate) fn new_lazy_env(path: P, argv: I, envp: Option<E>) -> Self {
    Self(LazyLeaf::new(
      (path, argv, envp),
      |init, alloc| SpawnState {
        spec: make_spawn_spec(init, alloc),
        args_ptrs: None,
        env_ptrs: None,
      },
      build_spawn,
      finish_spawn,
      HandleMode::None,
    ))
  }
}

fn build_spawn<'a>(
  s: &'a mut SpawnState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let spec = s.spec.as_ref().map_err(|e| *e)?;
  let args_vec = s.args_ptrs.get_or_insert_with(|| {
    let mut ptrs = Vec::with_capacity_in(spec.args.len(), bctx.alloc());
    for arg in &spec.args {
      // SAFETY: `spec` is pinned in `SpawnState` alongside `args_ptrs` until CQE.
      let cstr: &'static CStr = unsafe { core::mem::transmute(arg.as_cstr()) };
      ptrs.push(cstr);
    }
    ptrs
  });
  let env = if let Some(env_list) = &spec.env {
    let env_vec = s.env_ptrs.get_or_insert_with(|| {
      let mut ptrs = Vec::with_capacity_in(env_list.len(), bctx.alloc());
      for entry in env_list {
        // SAFETY: `spec` is pinned in `SpawnState` alongside `env_ptrs` until CQE.
        let cstr: &'static CStr =
          unsafe { core::mem::transmute(entry.as_cstr()) };
        ptrs.push(cstr);
      }
      ptrs
    });
    // SAFETY: `env_vec` lives for `'a` and borrows strings pinned in `s.spec`.
    let slice: &'a [&'a CStr] =
      unsafe { core::mem::transmute(env_vec.as_slice()) };
    Some(slice)
  } else {
    None
  };
  // SAFETY: `args_vec` lives for `'a` and borrows strings pinned in `s.spec`.
  let args: &'a [&'a CStr] =
    unsafe { core::mem::transmute(args_vec.as_slice()) };
  Ok(SysOp::Spawn { program: spec.program.as_cstr(), args, env })
}
