module
prelude
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def generationPost (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 0 with
  | none => False
  | some body =>
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      match q.args with
      | [.tuple [.scalar _slot, .scalar gen]] =>
        BehaviorV2 (entryProgForBody p 0) q
          (TerminalOut.returned ⟨.scalar gen, q.callerMem⟩)
      | _ => False

def specs : SpecsV2 := ⟨fun _ _ => True, generationPost⟩

end Spec

end
