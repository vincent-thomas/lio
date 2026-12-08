module
prelude
public import Expected
import Anneal.MirWp

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp

public theorem verify : Expected.claim := by
  exact ?_

end Proof
