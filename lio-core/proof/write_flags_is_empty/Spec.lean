module
prelude
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

noncomputable def writeFlagsIsEmptyPost (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 0 with
  | none => False
  | some body =>
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      match q.args with
      | [.tuple [.scalar sv]] =>
        BehaviorV2 (entryProgForBody p 0) q
          (TerminalOut.returned ⟨.bool (decodeScalar sv == 0), q.callerMem⟩)
      | _ => False

noncomputable def specs : SpecsV2 := ⟨fun _ _ => True, writeFlagsIsEmptyPost⟩

end Spec

end
