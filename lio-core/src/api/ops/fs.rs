use super::lazy::LazyLeaf;
#[allow(clippy::wildcard_imports)]
use super::*;

macro_rules! impl_lazy_op {
  (
    pub struct $name:ident < $($T:ident $(: $bound:ident + 'static)? $(= $def:ty)?),+ > (
      $init:ty,
      $state:ty,
      $out:ty,
      $mask:expr $(,)?
    );
  ) => {
    #[must_use = "an operation does nothing until it is run or polled"]
    pub struct $name<$($T $(: $bound + 'static)? $(= $def)?),+>(
      LazyLeaf<$init, $state, $out>,
    );

    impl<$($T $(: $bound + 'static)?),+> OpModel for $name<$($T),+> {
      type Item = $out;

      #[inline]
      fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
        self.0.poll(cx)
      }
    }

    impl<$($T $(: $bound + 'static)?),+> crate::model::sealed::Sealed
      for $name<$($T),+>
    {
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
        self.0.poll_timed_with_mask(cx, duration, timed, $mask)
      }
    }

    impl<$($T: $($bound +)? 'static),+> IntoLeaf for $name<$($T),+> {
      type State = LazyChainState<$init, $state, $out>;
      type Out = $out;

      #[inline]
      fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
        self.0.into_leaf()
      }
    }

    impl<$($T: $($bound +)? 'static),+> ChainOp for $name<$($T),+> {
      const MASK: OpMask = $mask;
    }
  };
}

type OpenAtInit<P> = (Result<DirHandle>, P, Result<OpenFlags>, FileMode);

impl_lazy_op!(
  pub struct OpenAt<P = CPath>(
    OpenAtInit<P>,
    OpenAtState,
    Result<Handle>,
    OpMask::OPEN_AT,
  );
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
      (dir, path, flags, mode),
      |(dir, path, flags, mode), alloc| OpenAtState {
        dir,
        path: path.into_cpath_in(alloc),
        flags,
        mode,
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
    Self(LazyLeaf::from_ready(
      OpenAtState { dir, path, flags, mode },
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
    TargetSpec::Path {
      dir: self.dir,
      path: self.path.into_cpath_in(alloc),
      follow_symlinks: self.follow_symlinks,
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
      TargetInit { dir, path, follow_symlinks },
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
    Self(LazyLeaf::from_ready(
      StatState { target: TargetSpec::Fd(fd), out: FileStat::zeroed() },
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

type ReadlinkInit<B, P> = (Result<DirHandle>, B, P);

impl_lazy_op!(
  pub struct ReadlinkAt<B: IoBytesMut + 'static, P = CPath>(
    ReadlinkInit<B, P>,
    ReadlinkAtState<B>,
    BufResult<usize, B>,
    OpMask::READLINK_AT,
  );
);

fn build_readlinkat<'a, B: IoBytesMut>(
  s: &'a mut ReadlinkAtState<B>,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  // SAFETY: `BufSliceMut` only exposes safe initialized writes.
  let buf = BufSliceMut::from_uninit(unsafe { s.buf.as_uninit_mut() });
  Ok(SysOp::ReadlinkAt { dir, path, buf })
}

impl<B: IoBytesMut + 'static, P: IntoPath> ReadlinkAt<B, P> {
  pub(crate) fn new_lazy(dir: Result<DirHandle>, path: P, buf: B) -> Self {
    Self(LazyLeaf::new(
      (dir, buf, path),
      |(dir, buf, path), alloc| ReadlinkAtState {
        dir,
        path: path.into_cpath_in(alloc),
        buf,
      },
      build_readlinkat::<B>,
      |cqe, s, _, _| finish_bytes_mut(cqe, s.buf),
      HandleMode::None,
    ))
  }
}

impl<B: IoBytesMut + 'static> ReadlinkAt<B, CPath> {
  pub fn new(dir: Result<DirHandle>, path: Result<CPath>, buf: B) -> Self {
    Self(LazyLeaf::from_ready(
      ReadlinkAtState { dir, path, buf },
      build_readlinkat::<B>,
      |cqe, s, _, _| finish_bytes_mut(cqe, s.buf),
      HandleMode::None,
    ))
  }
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
        // SAFETY: `BufSliceMut` only exposes safe initialized writes.
        let buf = BufSliceMut::from_uninit(unsafe { s.buf.as_uninit_mut() });
        Ok(SysOp::GetCwd { buf })
      },
      |cqe, s, _, _| finish_bytes_mut(cqe, s.buf),
      HandleMode::None,
    ))
  }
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

type UnlinkInit<P> = (Result<DirHandle>, P, UnlinkKind);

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
      (dir, path, kind),
      |(dir, path, kind), alloc| UnlinkAtState {
        dir,
        path: path.into_cpath_in(alloc),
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
    Self(LazyLeaf::from_ready(
      UnlinkAtState { dir, path, kind },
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

fn resolve_path_pair<P1: IntoPath, P2: IntoPath>(
  first_dir: Result<DirHandle>,
  first_path: P1,
  second_dir: Result<DirHandle>,
  second_path: P2,
  alloc: AllocHandle,
) -> Result<(DirHandle, CPath, DirHandle, CPath)> {
  let d1 = first_dir?;
  let p1 = first_path.into_cpath_in(alloc.clone())?;
  let d2 = second_dir?;
  let p2 = second_path.into_cpath_in(alloc)?;
  Ok((d1, p1, d2, p2))
}

fn build_renameat<'a>(
  s: &'a mut RenameAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let (old_dir, old_path, new_dir, new_path) =
    s.args.as_ref().map_err(|e| *e)?;
  Ok(SysOp::RenameAt {
    old_dir: old_dir.raw(),
    old_path: old_path.as_cstr(),
    new_dir: new_dir.raw(),
    new_path: new_path.as_cstr(),
  })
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
        args: resolve_path_pair(old_dir, old_path, new_dir, new_path, alloc),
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
  let (source_dir, source_path, new_dir, new_path) =
    s.args.as_ref().map_err(|e| *e)?;
  Ok(SysOp::LinkAt {
    kind: s.kind,
    source_dir: source_dir.raw(),
    source_path: source_path.as_cstr(),
    new_dir: new_dir.raw(),
    new_path: new_path.as_cstr(),
  })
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
        args: resolve_path_pair(
          source_dir,
          source_path,
          new_dir,
          new_path,
          alloc,
        ),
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
    Self(LazyLeaf::from_ready(
      SetTimesState { target: TargetSpec::Fd(fd), accessed, modified },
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
      (TargetInit { dir, path, follow_symlinks }, accessed, modified),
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
) -> Result<FlatSpawnSpec>
where
  P: IntoPath,
  I: IntoIterator<Item = P>,
  E: IntoIterator<Item = P>,
{
  let prog = path.into_cpath_in(alloc.clone())?;
  let prog_bytes = prog.as_cstr().to_bytes_with_nul();
  let argv_iter = argv.into_iter();
  let env_iter = envp.map(IntoIterator::into_iter);
  let arg_hint = argv_iter.size_hint().0;
  let env_hint = env_iter.as_ref().map_or(0, |it| it.size_hint().0);
  let cap = prog_bytes
    .len()
    .saturating_add(arg_hint.saturating_add(env_hint).saturating_mul(16));
  let mut bytes = CoreVec::with_capacity_in(cap, alloc.clone());
  bytes.extend_from_slice(prog_bytes);
  drop(prog);
  let mut arg_count = 0usize;
  for arg in argv_iter {
    let cpath = arg.into_cpath_in(alloc.clone())?;
    bytes.extend_from_slice(cpath.as_cstr().to_bytes_with_nul());
    arg_count += 1;
  }
  let env_count = match env_iter {
    Some(iter) => {
      let mut count = 0usize;
      for item in iter {
        let cpath = item.into_cpath_in(alloc.clone())?;
        bytes.extend_from_slice(cpath.as_cstr().to_bytes_with_nul());
        count += 1;
      }
      Some(count)
    }
    None => None,
  };
  Ok(FlatSpawnSpec { bytes, arg_count, env_count })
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
        ptrs: None,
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
  const EMPTY: &[&CStr] = &[];
  let spec = s.spec.as_ref().map_err(|e| *e)?;
  let Ok(program) = CStr::from_bytes_until_nul(&spec.bytes) else {
    unreachable!()
  };
  let total = spec.arg_count + spec.env_count.unwrap_or(0);
  if total == 0 {
    return Ok(SysOp::Spawn {
      program,
      args: EMPTY,
      env: spec.env_count.map(|_| EMPTY),
    });
  }
  let ptrs = s
    .ptrs
    .get_or_insert_with(|| CoreVec::with_capacity_in(total, bctx.alloc()));
  ptrs.clear();
  let mut rest = &spec.bytes[program.count_bytes() + 1..];
  for _ in 0..total {
    let Ok(cstr) = CStr::from_bytes_until_nul(rest) else { unreachable!() };
    ptrs.push(core::ptr::from_ref(cstr));
    rest = &rest[cstr.count_bytes() + 1..];
  }
  // SAFETY: every `*const CStr` in `ptrs` points to a valid `CStr` inside
  // `spec.bytes`, whose heap buffer is not mutated or reallocated while `s`
  // is borrowed for `'a`, and `&CStr` has the same layout as `*const CStr`.
  let all: &'a [&'a CStr] =
    unsafe { core::slice::from_raw_parts(ptrs.as_ptr().cast(), ptrs.len()) };
  let (args, env_slice) = all.split_at(spec.arg_count);
  let env = spec.env_count.map(|_| env_slice);
  Ok(SysOp::Spawn { program, args, env })
}
