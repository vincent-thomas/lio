#[allow(clippy::wildcard_imports)]
use super::*;

macro_rules! define_select_branch {
  ($Out:ident, $(($idx:tt, $A:ident, $Var:ident)),+) => {
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub enum $Out<$($A),+> { $($Var($A)),+ }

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

define_select_branch!(Either, (0, A, Left), (1, B, Right));
define_select_branch!(Branch3, (0, A0, B0), (1, A1, B1), (2, A2, B2));
define_select_branch!(
  Branch4,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3)
);
define_select_branch!(
  Branch5,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4)
);
define_select_branch!(
  Branch6,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5)
);
define_select_branch!(
  Branch7,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5),
  (6, A6, B6)
);
define_select_branch!(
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
