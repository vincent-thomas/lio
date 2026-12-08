module
prelude
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def fromNanosPost (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 0 with
  | none => False
  | some body =>
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      match q.args with
      | [.scalar sv] =>
        BehaviorV2 (entryProgForBody p 0) q
          (TerminalOut.returned ⟨.tuple [.scalar sv], q.callerMem⟩)
      | _ => False

def specs : SpecsV2 := ⟨fun _ _ => True, fromNanosPost⟩

end Spec

end
