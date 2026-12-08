module
prelude
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

noncomputable def specs : Specs := ⟨fun _ _ => True, fun _ => True⟩

end Spec

end
