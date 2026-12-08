module
prelude
import Spec
public import Expected
import Anneal.MirWp.V2ReturnMem
import Anneal.MirWp.V2StepShield

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp

private theorem generation_correct (q : Query)
    (hValid : ValidEntryArgsV2 Captured.body_0 q) :
    WellFormedV2 (entryProgForBody Captured.program 0) q ∧
      match q.args with
      | [.tuple [.scalar _slot, .scalar gen]] =>
        BehaviorV2 (entryProgForBody Captured.program 0) q
          (TerminalOut.returned ⟨.scalar gen, q.callerMem⟩)
      | _ => False := by
  match q, hValid with
  | ⟨args, cm⟩, ⟨hCallerValid, hArgsMatch, hRefs, hDisj⟩ =>
    cases args with
    | nil => simp [checkArgsMatchV2, Captured.body_0] at hArgsMatch
    | cons a rest =>
      cases rest with
      | cons _ _ => simp [checkArgsMatchV2, Captured.body_0] at hArgsMatch
      | nil =>
        cases a with
        | tuple fs =>
          cases fs with
          | nil => simp [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0] at hArgsMatch
          | cons f0 fs1 =>
            cases fs1 with
            | nil => simp [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0] at hArgsMatch
            | cons f1 fs2 =>
              cases fs2 with
              | cons _ _ => simp [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0] at hArgsMatch
              | nil =>
                cases f0 with
                | scalar slot =>
                  cases f1 with
                  | scalar gen =>
                    have hGenWf : checkValV2 (.scalar gen) (.int .i32 false) = true := by
                      have h := hArgsMatch
                      simp [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0, Bool.and_eq_true] at h
                      exact h.2
                    have hStep0 :
                        initStateV2 (entryProgForBody Captured.program 0)
                          ⟨[.tuple [.scalar slot, .scalar gen]], cm⟩ =
                          .ok (stateV2
                            (frameV2 0 0 0
                              [.immediate none, .immediate (some (.tuple [.scalar slot, .scalar gen]))])
                            cm (entryMemoryWithCaller cm)) := by
                      have hEntryEq :
                          entryMemoryForArgsV2 cm
                            ((Captured.body_0.locals.drop 1).take Captured.body_0.argumentCount)
                            [.tuple [.scalar slot, .scalar gen]] = entryMemoryWithCaller cm := rfl
                      rw [← hEntryEq]
                      exact initStateV2_ok_of (p := entryProgForBody Captured.program 0)
                        (q := ⟨[.tuple [.scalar slot, .scalar gen]], cm⟩) (body := Captured.body_0)
                        rfl rfl hCallerValid rfl rfl rfl rfl rfl rfl rfl rfl
                        hArgsMatch hRefs hDisj
                    have hStep1 : evalStepV2 (entryProgForBody Captured.program 0)
                        (stateV2
                          (frameV2 0 0 0
                            [.immediate none, .immediate (some (.tuple [.scalar slot, .scalar gen]))])
                          cm (entryMemoryWithCaller cm)) =
                        .step (stateV2
                          (frameV2 0 0 1
                            [.immediate (some (.scalar gen)),
                             .immediate (some (.tuple [.scalar slot, .scalar gen]))])
                          cm (entryMemoryWithCaller cm)) := by
                      refine evalStepV2_assign_local rfl rfl rfl rfl rfl
                        (writePlaceDestV2_immediate_ok
                          (locals := [.immediate none, .immediate (some (.tuple [.scalar slot, .scalar gen]))])
                          hGenWf rfl rfl)
                    have hStep2 : evalStepV2 (entryProgForBody Captured.program 0)
                        (stateV2
                          (frameV2 0 0 1
                            [.immediate (some (.scalar gen)),
                             .immediate (some (.tuple [.scalar slot, .scalar gen]))])
                          cm (entryMemoryWithCaller cm)) =
                        .done (.returned ⟨.scalar gen, cm⟩) := by
                      change StepResult.done
                        (TerminalOut.returned
                          ⟨.scalar gen,
                            extractReturnMemoryV2 cm (entryMemoryWithCaller cm) _⟩) = _
                      rw [extractReturnMemoryV2_entry_eq _ hCallerValid]
                    exact wellFormed_and_behaviorV2_of_runsV2 hStep0
                      (runsV2_step hStep1 (runsV2_done hStep2 rfl))
                  | _ => simp [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0] at hArgsMatch
                | _ => simp [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0] at hArgsMatch
        | _ => simp [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0] at hArgsMatch

public theorem verify : Expected.claim := by
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro defId body hFound
    cases defId with
    | zero =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst hEq
      refine ⟨hFound, rfl, fun q hValid _ => ?_⟩
      exact (generation_correct q hValid).1
    | succ _ => cases hFound
  · intro q hValid
    exact (generation_correct q hValid).2

end Proof
