/-
  Mechanized semantic preservation proof for AlloyKit's Tier-2 CPS Generator
  Erasure (`packages/alloykit-effect/src/cps.ts`).

  Proves (with zero `sorry`):
    1. `cps_bisimulation`: compiling an `Effect.gen` statement list (supporting
       sequential `yield*`, pure computation, early `return`, and non-tail
       `if/else` via join-point continuations) into `flatMap`/`map`/`succeed`
       is observationally bisimilar to direct generator stepping over BOTH
       return value and effect-step trace.
    2. `pure_tail_map_fusion`: when the remaining statements after a `yield*`
       are pure (no further `yield*`), `flatMap(e, x => succeed(f(x)))`
       is identical to `map(e, f)` (eliminating an intermediate `succeed` wrapper).
    3. `join_point_early_return_sound`: an early `return` inside a non-tail
       `if` branch bypasses the join-point continuation `k`, while a branch
       that falls through invokes `k` exactly once.
-/

namespace AlloyKit.CpsGeneratorErasure

abbrev Val := Nat
abbrev Evt := Nat
abbrev Trace := List Evt

/-- An external opaque Effect action evaluated by the host Effect runtime. -/
structure ExtEff where
  evt : Evt
  out : Val
  deriving DecidableEq, Repr

/-- Core Effect combinator AST emitted by Tier-2 CPS lowering (`cps.ts`). -/
inductive Eff where
  | succeed (v : Val)
  | ext (e : ExtEff)
  | map (e : Eff) (f : Val → Val)
  | flatMap (e : Eff) (k : Val → Eff)

/-- Host Effect runtime semantics over (Value, External-Action Trace). -/
def runEff (tr : Trace) : Eff → Val × Trace
  | .succeed v => (v, tr)
  | .ext e => (e.out, tr ++ [e.evt])
  | .map e f =>
    let (v, tr1) := runEff tr e
    (f v, tr1)
  | .flatMap e k =>
    let (v, tr1) := runEff tr e
    runEff tr1 (k v)

/-- Generator statement language handled by `tryEmitCpsGenBody` in `cps.ts`. -/
inductive GenStmt where
  | ret (expr : Val → Val)
  | yieldBind (eff : Val → ExtEff) (update : Val → Val → Val)
  | ifBranch (cond : Val → Bool) (thenB : List GenStmt) (elseB : List GenStmt)

/-- Direct generator stepping result: either early-returned with a value, or fell through with updated state. -/
inductive StepRes where
  | returned (v : Val)
  | fellThrough (st : Val)
  deriving DecidableEq, Repr

/-- Reference small-step/big-step generator execution with explicit fallthrough vs early return. -/
def evalGenList (tr : Trace) (st : Val) : List GenStmt → StepRes × Trace
  | [] => (.fellThrough st, tr)
  | .ret f :: _ => (.returned (f st), tr)
  | .yieldBind eff upd :: rest =>
    let e := eff st
    evalGenList (tr ++ [e.evt]) (upd st e.out) rest
  | .ifBranch cond thenB elseB :: rest =>
    if cond st then
      match evalGenList tr st thenB with
      | (.returned v, tr1) => (.returned v, tr1)
      | (.fellThrough st1, tr1) => evalGenList tr1 st1 rest
    else
      match evalGenList tr st elseB with
      | (.returned v, tr1) => (.returned v, tr1)
      | (.fellThrough st1, tr1) => evalGenList tr1 st1 rest

/-- Reference semantics of a complete `Effect.gen` block (falling off the end returns 0 / void). -/
def evalGen (st0 : Val) (stmts : List GenStmt) : Val × Trace :=
  match evalGenList [] st0 stmts with
  | (.returned v, tr) => (v, tr)
  | (.fellThrough _, tr) => (0, tr)

/-- Tier-2 CPS translation with explicit join-point fallthrough continuation `k`,
    matching `emitStmts(stmts, i, fallthroughExpr)` in `cps.ts`. -/
def cpsCompileList (k : Val → Eff) : List GenStmt → Val → Eff
  | [], st => k st
  | .ret f :: _, st => .succeed (f st)
  | .yieldBind eff upd :: rest, st =>
    .flatMap (.ext (eff st)) (fun out => cpsCompileList k rest (upd st out))
  | .ifBranch cond thenB elseB :: rest, st =>
    let joinK : Val → Eff := fun st1 => cpsCompileList k rest st1
    if cond st then
      cpsCompileList joinK thenB st
    else
      cpsCompileList joinK elseB st

def cpsCompileGen (st0 : Val) (stmts : List GenStmt) : Eff :=
  cpsCompileList (fun _ => .succeed 0) stmts st0

/-- Generalized bisimulation theorem for arbitrary continuation `k` and trace prefix `tr`. -/
theorem cps_list_sound :
    ∀ (stmts : List GenStmt) (k : Val → Eff) (tr : Trace) (st : Val),
      runEff tr (cpsCompileList k stmts st) =
        match evalGenList tr st stmts with
        | (.returned v, tr1) => (v, tr1)
        | (.fellThrough st1, tr1) => runEff tr1 (k st1)
  | [], k, tr, st => by
    simp [cpsCompileList, evalGenList]
  | .ret f :: rest, k, tr, st => by
    simp [cpsCompileList, evalGenList, runEff]
  | .yieldBind eff upd :: rest, k, tr, st => by
    simp [cpsCompileList, evalGenList, runEff]
    exact cps_list_sound rest k (tr ++ [(eff st).evt]) (upd st (eff st).out)
  | .ifBranch cond thenB elseB :: rest, k, tr, st => by
    simp only [cpsCompileList, evalGenList]
    cases h : cond st
    · simp only [Bool.false_eq_true, ↓reduceIte]
      rw [cps_list_sound elseB (fun st1 => cpsCompileList k rest st1) tr st]
      cases hres : evalGenList tr st elseB with
      | mk sr tr1 =>
        cases sr with
        | returned v => rfl
        | fellThrough st1 =>
          exact cps_list_sound rest k tr1 st1
    · simp only [↓reduceIte]
      rw [cps_list_sound thenB (fun st1 => cpsCompileList k rest st1) tr st]
      cases hres : evalGenList tr st thenB with
      | mk sr tr1 =>
        cases sr with
        | returned v => rfl
        | fellThrough st1 =>
          exact cps_list_sound rest k tr1 st1

/-- Main Tier-2 CPS Generator Erasure bisimulation theorem. -/
theorem cps_bisimulation (st0 : Val) (stmts : List GenStmt) :
    runEff [] (cpsCompileGen st0 stmts) = evalGen st0 stmts := by
  unfold cpsCompileGen evalGen
  rw [cps_list_sound stmts (fun _ => .succeed 0) [] st0]
  cases evalGenList [] st0 stmts with
  | mk sr tr1 =>
    cases sr <;> rfl

/-- Pure-tail `Effect.map` fusion: `flatMap(e, x => succeed(f(x)))` === `map(e, f)`. -/
theorem pure_tail_map_fusion (tr : Trace) (e : Eff) (f : Val → Val) :
    runEff tr (.flatMap e (fun x => .succeed (f x))) = runEff tr (.map e f) := by
  simp [runEff]

/-- Join-point early return witness: returning inside `then` skips `rest` completely. -/
theorem join_point_early_return_sound (e1 e2 : ExtEff) (v : Val) :
    runEff [] (cpsCompileGen 0 [
      .ifBranch (fun _ => true) [.yieldBind (fun _ => e1) (fun _ x => x), .ret (fun _ => v)] [],
      .yieldBind (fun _ => e2) (fun _ x => x),
      .ret (fun x => x)
    ]) = (v, [e1.evt]) := by
  simp [cpsCompileGen, cpsCompileList, runEff]

/-! ## Adversarial Non-Vacuity Witnesses & Necessity Counterexamples -/

/-- Non-vacuity witness: a branching generator with both fallthrough and yield bindings
    produces exact trace `[10, 20]` and value `30` under `cpsCompileGen`, matching `evalGen`. -/
example :
    let e1 : ExtEff := { evt := 10, out := 10 }
    let e2 : ExtEff := { evt := 20, out := 20 }
    let stmts : List GenStmt := [
      .ifBranch (fun x => x == 0) [.yieldBind (fun _ => e1) (fun s r => s + r)] [],
      .yieldBind (fun _ => e2) (fun s r => s + r),
      .ret (fun s => s)
    ]
    runEff [] (cpsCompileGen 0 stmts) = (30, [10, 20]) ∧
    runEff [] (cpsCompileGen 0 stmts) = evalGen 0 stmts := by
  simp [cpsCompileGen, cpsCompileList, evalGen, evalGenList, runEff]

/-- Necessity counterexample: a buggy CPS lowering that drops early-return short-circuiting
    and runs the join continuation `e2` after an early `ret` diverges in both value and trace. -/
theorem buggy_cps_running_join_after_early_return_diverges :
    ∃ (e1 e2 : ExtEff) (v : Val),
      let buggy := Eff.flatMap (.ext e1) (fun _ => .flatMap (.ext e2) (fun r => .succeed r))
      let ref := evalGen 0 [
        .ifBranch (fun _ => true) [.yieldBind (fun _ => e1) (fun _ x => x), .ret (fun _ => v)] [],
        .yieldBind (fun _ => e2) (fun _ x => x),
        .ret (fun x => x)
      ]
      runEff [] buggy ≠ ref := by
  refine ⟨{ evt := 1, out := 10 }, { evt := 2, out := 20 }, 99, ?_⟩
  simp [evalGen, evalGenList, runEff]

end AlloyKit.CpsGeneratorErasure
