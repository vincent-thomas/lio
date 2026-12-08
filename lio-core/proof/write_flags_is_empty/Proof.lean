module
prelude
import Spec
public import Expected
import Anneal.MirWp.V2ReturnMem
import Anneal.MirWp.V2StepShield

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp

private theorem writeFlagsIsEmpty_correct (q : Query)
    (hValid : ValidEntryArgsV2 Captured.body_0 q) :
    WellFormedV2 (entryProgForBody Captured.program 0) q ∧
      match q.args with
      | [.tuple [.scalar sv]] =>
        BehaviorV2 (entryProgForBody Captured.program 0) q
          (TerminalOut.returned ⟨.bool (decodeScalar sv == 0), q.callerMem⟩)
      | _ => False := by
  match q, hValid with
  | ⟨args, cm⟩, ⟨hCallerValid, hArgsMatch, hRefs, hDisj⟩ =>
    match args, hArgsMatch with
    | [.tuple [.scalar sv]], hMatch =>
      have hScalarWf : checkValV2 (.scalar sv) (.int .i32 false) = true := by
        simpa [checkArgsMatchV2, checkValV2, checkValV2List, Captured.body_0] using hMatch
      cases sv with
      | mk w s b =>
        have hWS : w = .i32 ∧ s = false := by
          cases hWf : ({ width := w, signed := s, bits := b } : ScalarVal).wf with
          | false =>
            simp [checkValV2, checkVal, Val.ty?, hWf] at hScalarWf
          | true =>
            cases w <;> cases s <;>
              simp [checkValV2, checkVal, Val.ty?, hWf, MirTy.beq, IntWidth.beq] at hScalarWf ⊢
        have hW := hWS.1; have hS := hWS.2; subst hW; subst hS
        have hStep0 :
            initStateV2 (entryProgForBody Captured.program 0)
              ⟨[.tuple [.scalar ⟨.i32, false, b⟩]], cm⟩ =
              .ok (stateV2
                (frameV2 0 0 0
                  [.immediate none, .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                   .dead])
                cm (entryMemoryWithCaller cm)) := by
          have hEntryEq :
              entryMemoryForArgsV2 cm
                ((Captured.body_0.locals.drop 1).take Captured.body_0.argumentCount)
                [.tuple [.scalar ⟨.i32, false, b⟩]] = entryMemoryWithCaller cm := rfl
          rw [← hEntryEq]
          exact initStateV2_ok_of (p := entryProgForBody Captured.program 0)
            (q := ⟨[.tuple [.scalar ⟨.i32, false, b⟩]], cm⟩) (body := Captured.body_0)
            rfl rfl hCallerValid rfl rfl rfl rfl rfl rfl rfl rfl
            hMatch hRefs hDisj
        have hStep1 : evalStepV2 (entryProgForBody Captured.program 0)
            (stateV2
              (frameV2 0 0 0
                [.immediate none, .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .dead])
              cm (entryMemoryWithCaller cm)) =
            .step (stateV2
              (frameV2 0 0 1
                [.immediate none, .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .immediate none])
              cm (entryMemoryWithCaller cm)) := rfl
        have hStep2 : evalStepV2 (entryProgForBody Captured.program 0)
            (stateV2
              (frameV2 0 0 1
                [.immediate none, .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .immediate none])
              cm (entryMemoryWithCaller cm)) =
            .step (stateV2
              (frameV2 0 0 2
                [.immediate none, .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .immediate (some (.scalar ⟨.i32, false, b⟩))])
              cm (entryMemoryWithCaller cm)) := by
          refine evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok
              (locals := [.immediate none,
                .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])), .immediate none])
              hScalarWf rfl rfl)
        have hStep3 : evalStepV2 (entryProgForBody Captured.program 0)
            (stateV2
              (frameV2 0 0 2
                [.immediate none, .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .immediate (some (.scalar ⟨.i32, false, b⟩))])
              cm (entryMemoryWithCaller cm)) =
            .step (stateV2
              (frameV2 0 0 3
                [.immediate (some (.bool (decodeScalar ⟨.i32, false, b⟩ == 0))),
                 .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .immediate none])
              cm (entryMemoryWithCaller cm)) := by
          refine evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok
              (locals := [.immediate none,
                .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                .immediate none])
              rfl rfl rfl)
        have hStep4 : evalStepV2 (entryProgForBody Captured.program 0)
            (stateV2
              (frameV2 0 0 3
                [.immediate (some (.bool (decodeScalar ⟨.i32, false, b⟩ == 0))),
                 .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .immediate none])
              cm (entryMemoryWithCaller cm)) =
            .step (stateV2
              (frameV2 0 0 4
                [.immediate (some (.bool (decodeScalar ⟨.i32, false, b⟩ == 0))),
                 .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .dead])
              cm (entryMemoryWithCaller cm)) := rfl
        have hStep5 : evalStepV2 (entryProgForBody Captured.program 0)
            (stateV2
              (frameV2 0 0 4
                [.immediate (some (.bool (decodeScalar ⟨.i32, false, b⟩ == 0))),
                 .immediate (some (.tuple [.scalar ⟨.i32, false, b⟩])),
                 .dead])
              cm (entryMemoryWithCaller cm)) =
            .done (.returned ⟨.bool (decodeScalar ⟨.i32, false, b⟩ == 0), cm⟩) := by
          change StepResult.done
            (TerminalOut.returned
              ⟨.bool (decodeScalar ⟨.i32, false, b⟩ == 0),
                extractReturnMemoryV2 cm (entryMemoryWithCaller cm) _⟩) = _
          rw [extractReturnMemoryV2_entry_eq _ hCallerValid]
        exact wellFormed_and_behaviorV2_of_runsV2 hStep0
          (runsV2_step hStep1 (runsV2_step hStep2 (runsV2_step hStep3
            (runsV2_step hStep4 (runsV2_done hStep5 rfl)))))

public theorem verify : Expected.claim := by
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro defId body hFound
    cases defId with
    | zero =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst hEq
      refine ⟨hFound, rfl, fun q hValid _ => ?_⟩
      exact (writeFlagsIsEmpty_correct q hValid).1
    | succ _ => cases hFound
  · intro q hValid
    exact (writeFlagsIsEmpty_correct q hValid).2

end Proof
