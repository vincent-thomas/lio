#[allow(clippy::wildcard_imports)]
use super::*;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Either<A, B> {
  Left(A),
  Right(B),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch3<A, B, C> {
  B0(A),
  B1(B),
  B2(C),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch4<A, B, C, D> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch5<A, B, C, D, E> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch6<A, B, C, D, E, F> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
  B5(F),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch7<A, B, C, D, E, F, G> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
  B5(F),
  B6(G),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch8<A, B, C, D, E, F, G, H> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
  B5(F),
  B6(G),
  B7(H),
}

impl<M: OpModel> SelectArm for &mut Option<M> {
  type Output = M::Item;

  fn poll_select(&mut self, cx: &mut Cx<'_>) -> ArmPoll<Self::Output> {
    let Some(model) = self.as_mut() else {
      return ArmPoll::Disabled;
    };
    match model.poll(cx.reborrow()) {
      Step::Pending(_) => ArmPoll::Pending,
      Step::Done(val, _) => {
        **self = None;
        ArmPoll::Ready(val)
      }
    }
  }
}

pub struct StreamSelect<'a, S: ?Sized>(pub &'a mut S);

#[inline]
pub fn select_stream<S: OpStream + ?Sized>(
  stream: &mut S,
) -> StreamSelect<'_, S> {
  StreamSelect(stream)
}

impl<S: OpStream + ?Sized> SelectArm for StreamSelect<'_, S> {
  type Output = Option<S::Item>;

  fn poll_select(&mut self, cx: &mut Cx<'_>) -> ArmPoll<Self::Output> {
    match self.0.poll_next(cx.reborrow()) {
      Next::Pending(_) => ArmPoll::Pending,
      Next::Item(item, _) => ArmPoll::Ready(Some(item)),
      Next::End(_) => ArmPoll::Ready(None),
    }
  }
}

pub struct Select<T> {
  arms: T,
}

#[inline]
pub fn select<T: SelectPoll>(arms: T) -> Select<T> {
  Select { arms }
}

impl<T: SelectPoll> OpModel for Select<T> {
  type Item = T::Output;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.arms.poll_arms(cx)
  }
}

impl<A0: SelectArm, A1: SelectArm> SelectPoll for (A0, A1) {
  type Output = Either<A0::Output, A1::Output>;

  fn poll_arms<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
    let mut active = false;
    match self.0.poll_select(&mut cx) {
      ArmPoll::Ready(v) => return Step::Done(Either::Left(v), cx),
      ArmPoll::Pending => active = true,
      ArmPoll::Disabled => {}
    }
    match self.1.poll_select(&mut cx) {
      ArmPoll::Ready(v) => return Step::Done(Either::Right(v), cx),
      ArmPoll::Pending => active = true,
      ArmPoll::Disabled => {}
    }
    assert!(active, "lio::select polled with no active arms");
    Step::Pending(cx.park())
  }
}

macro_rules! impl_select_tuple {
  ($Out:ident, $(($idx:tt, $A:ident, $Var:ident)),+) => {
    impl<$($A: SelectArm),+> SelectPoll for ($($A,)+) {
      type Output = $Out<$($A::Output),+>;

      fn poll_arms<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
        let mut active = false;
        $(
          match self.$idx.poll_select(&mut cx) {
            ArmPoll::Ready(v) => return Step::Done($Out::$Var(v), cx),
            ArmPoll::Pending => active = true,
            ArmPoll::Disabled => {}
          }
        )+
        assert!(active, "lio::select polled with no active arms");
        Step::Pending(cx.park())
      }
    }
  };
}

impl_select_tuple!(Branch3, (0, A0, B0), (1, A1, B1), (2, A2, B2));
impl_select_tuple!(Branch4, (0, A0, B0), (1, A1, B1), (2, A2, B2), (3, A3, B3));
impl_select_tuple!(
  Branch5,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4)
);
impl_select_tuple!(
  Branch6,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5)
);
impl_select_tuple!(
  Branch7,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5),
  (6, A6, B6)
);
impl_select_tuple!(
  Branch8,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5),
  (6, A6, B6),
  (7, A7, B7)
);
