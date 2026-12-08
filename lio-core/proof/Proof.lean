module
prelude
import Spec
public import Expected
import Anneal.MirWp.V2ReturnMem
import Anneal.MirWp.V2StepShield

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp

private theorem asNanos_correct (q : Query)
    (hValid : ValidEntryArgsV2 Captured.body_0 q) :
    WellFormedV2 (entryProgForBody Captured.program 0) q ∧
      match q.args with
      | [.struct_ [.scalar sv]] =>
        BehaviorV2 (entryProgForBody Captured.program 0) q
          (TerminalOut.returned ⟨.scalar sv, q.callerMem⟩)
      | _ => False := by
  match q, hValid with
  | ⟨args, cm⟩, ⟨hCallerValid, hArgsMatch, hRefs, hDisj⟩ =>
    match args, hArgsMatch with
    | [.struct_ [.scalar sv]], hMatch =>
      have hScalarWf : checkValV2 (.scalar sv) (.int .i64 false) = true := by
        simpa [checkArgsV2, checkValV2, Captured.body_0] using hMatch
      have hStep0 :
          initStateV2 (entryProgForBody Captured.program 0) ⟨[.struct_ [.scalar sv]], cm⟩ =
            .ok (stateV2
              (frameV2 0 0 0 [.immediate none, .immediate (some (.struct_ [.scalar sv]))])
              cm (entryMemoryWithCaller cm)) := by
        have hEntryEq :
            entryMemoryForArgsV2 cm
              ((Captured.body_0.locals.drop 1).take Captured.body_0.argumentCount)
              [.struct_ [.scalar sv]] = entryMemoryWithCaller cm := rfl
        rw [← hEntryEq]
        exact initStateV2_ok_of (p := entryProgForBody Captured.program 0)
          (q := ⟨[.struct_ [.scalar sv]], cm⟩) (body := Captured.body_0)
          rfl rfl hCallerValid rfl rfl rfl rfl rfl rfl rfl rfl
          hMatch hRefs hDisj
      have hStep1 : evalStepV2 (entryProgForBody Captured.program 0)
          (stateV2
            (frameV2 0 0 0 [.immediate none, .immediate (some (.struct_ [.scalar sv]))])
            cm (entryMemoryWithCaller cm)) =
          .step (stateV2
            (frameV2 0 0 1
              [.immediate (some (.scalar sv)), .immediate (some (.struct_ [.scalar sv]))])
            cm (entryMemoryWithCaller cm)) := by
        refine evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok
            (locals := [.immediate none, .immediate (some (.struct_ [.scalar sv]))])
            hScalarWf rfl rfl)
      have hStep2 : evalStepV2 (entryProgForBody Captured.program 0)
          (stateV2
            (frameV2 0 0 1
              [.immediate (some (.scalar sv)), .immediate (some (.struct_ [.scalar sv]))])
            cm (entryMemoryWithCaller cm)) =
          .done (.returned ⟨.scalar sv, cm⟩) := by
        change StepResult.done
          (TerminalOut.returned
            ⟨.scalar sv,
              extractReturnMemoryV2 cm (entryMemoryWithCaller cm) _⟩) = _
        rw [extractReturnMemoryV2_entry_eq _ hCallerValid]
      exact wellFormed_and_behaviorV2_of_runsV2 hStep0
        (runsV2_step hStep1 (runsV2_done hStep2 rfl))

public theorem verify : Expected.claim := by
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro defId body hFound
    cases defId with
    | zero =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst hEq
      refine ⟨hFound, rfl, fun q hValid _ => ?_⟩
      exact (asNanos_correct q hValid).1
    | succ _ => cases hFound
  · intro q hValid
    exact (asNanos_correct q hValid).2

end Proof
