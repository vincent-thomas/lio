#[allow(clippy::wildcard_imports)]
use super::*;

pub struct Join<J: Joinable> {
  arms: J::State,
}

#[inline]
pub fn join<J: Joinable>(arms: J) -> Io<Join<J>> {
  Io::new(Join { arms: arms.into_state() })
}

impl<J: Joinable> OpModel for Join<J> {
  type Item = J::Output;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.arms.poll_join(cx)
  }
}

impl<M: OpModel> JoinArm<M> {
  fn new(model: M) -> Self {
    Self::Running(model)
  }

  fn poll_arm(&mut self, cx: &mut Cx<'_>) -> bool {
    match self {
      Self::Running(m) => match m.poll(cx.reborrow()) {
        Step::Pending(_) => false,
        Step::Done(val, _) => {
          *self = Self::Done(Some(val));
          true
        }
      },
      Self::Done(_) => true,
    }
  }

  fn take_done(&mut self) -> M::Item {
    let Self::Done(slot) = self else {
      unreachable!("JoinArm::take_done before completion");
    };
    slot.take().unwrap_or_else(|| unreachable!("JoinArm output already taken"))
  }
}

macro_rules! impl_join_tuple {
  ($(($idx:tt, $M:ident)),+) => {
    impl<$($M: OpModel),+> Joinable for ($($M,)+) {
      type State = ($(JoinArm<$M>,)+);
      type Output = ($($M::Item,)+);

      #[inline]
      fn into_state(self) -> Self::State {
        ($(JoinArm::new(self.$idx),)+)
      }
    }

    impl<$($M: OpModel),+> JoinPoll for ($(JoinArm<$M>,)+) {
      type Output = ($($M::Item,)+);

      fn poll_join<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
        let mut all_done = true;
        $(
          all_done &= self.$idx.poll_arm(&mut cx);
        )+
        if all_done {
          Step::Done(($(self.$idx.take_done(),)+), cx)
        } else {
          Step::Pending(cx.park())
        }
      }
    }
  };
}

impl_join_tuple!((0, M0), (1, M1));
impl_join_tuple!((0, M0), (1, M1), (2, M2));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3), (4, M4));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3), (4, M4), (5, M5));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3), (4, M4), (5, M5), (6, M6));
impl_join_tuple!(
  (0, M0),
  (1, M1),
  (2, M2),
  (3, M3),
  (4, M4),
  (5, M5),
  (6, M6),
  (7, M7)
);
