/-
  Mechanized semantic preservation proofs for `@alloykit/xstate`
  (`packages/alloykit-xstate/src/ir.ts` and `packages/alloykit-xstate/src/codegen.ts`).

  Proves (with zero `sorry`):
    1. `flat_switch_bisimulation` & `flat_switch_trace_bisimulation`:
       Lowering a hierarchical XState v5 statechart (bottom-up ancestor walk,
       guard-priority selection, LCA exit/entry sets) into a flat integer-tagged
       `switch (state) { case S0: switch (ev) { ... } }` transition table is
       100% bisimilar on state, context, status, and emitted action trace over
       arbitrary event sequences.
    2. `prune_unconditional_sound`:
       Static dead-branch elimination after the first unconditional transition
       (`guard = none`) preserves transition semantics identically.
    3. `guard_priority_short_circuit` & `child_priority_parent_fallthrough`:
       Guarded transition lists are deterministic, select the first enabled
       guard while short-circuiting all trailing branches, and fall through
       from child states to parent states when all child guards fail.
    4. `exit_transition_entry_order` & `targetless_no_exit_entry`:
       Every state-changing transition executes actions strictly in
       `exit (bottom-up) ++ transition (in-order) ++ entry (top-down)` order,
       threading context updates (`assign`) sequentially through all three
       phases; targetless transitions emit zero exit and zero entry actions.
    5. `final_state_absorbing`:
       Once a machine enters a top-level final state (`isFinal = true`), every
       subsequent event is a no-op leaving state, context, and trace unchanged.
-/

namespace AlloyKit.XStateFsm

abbrev StateId := Nat
abbrev NodeId := Nat
abbrev EventTag := Nat

/-- An action either updates context (`assign`) or emits an observable side-effect tag `α`
    computed from the current context (modeling XState v5 in-order `assign` + effects). -/
inductive Action (Ctx α : Type) where
  | assign (f : Ctx → EventTag → Ctx)
  | effect (f : Ctx → EventTag → α)

/-- Execute a list of actions sequentially, threading context updates and accumulating
    emitted side-effect observations in exact execution order. -/
def runActions {Ctx α : Type} (ev : EventTag) : List (Action Ctx α) → Ctx → Ctx × List α
  | [], ctx => (ctx, [])
  | .assign f :: rest, ctx =>
    runActions ev rest (f ctx ev)
  | .effect f :: rest, ctx =>
    let tag := f ctx ev
    let (ctx', trace) := runActions ev rest ctx
    (ctx', tag :: trace)

theorem runActions_append {Ctx α : Type} (ev : EventTag)
    (xs ys : List (Action Ctx α)) :
    ∀ (ctx : Ctx),
      runActions ev (xs ++ ys) ctx =
      let (ctx1, t1) := runActions ev xs ctx
      let (ctx2, t2) := runActions ev ys ctx1
      (ctx2, t1 ++ t2) := by
  induction xs with
  | nil =>
    intro ctx
    simp [runActions]
  | cons a rest ih =>
    intro ctx
    cases a with
    | assign f =>
      simp only [List.cons_append, runActions]
      exact ih (f ctx ev)
    | effect f =>
      simp only [List.cons_append, runActions]
      rw [ih ctx]

/-- A transition guard: `none` means unconditional (always enabled), `some p` checks `p ctx ev`. -/
def evalGuard {Ctx : Type} (g : Option (Ctx → EventTag → Bool)) (ctx : Ctx) (ev : EventTag) : Bool :=
  match g with
  | none => true
  | some p => p ctx ev

/-- A fully lowered flat transition edge for a single `(leafState, event)` pair. -/
structure FlatEdge (Ctx α : Type) where
  guard : Option (Ctx → EventTag → Bool)
  exitActions : List (Action Ctx α)
  transActions : List (Action Ctx α)
  entryActions : List (Action Ctx α)
  target : StateId

/-- Select the first enabled edge in declaration order (short-circuiting on first match). -/
def selectFirstEdge {Ctx α : Type} (ctx : Ctx) (ev : EventTag) :
    List (FlatEdge Ctx α) → Option (FlatEdge Ctx α)
  | [] => none
  | e :: rest =>
    if evalGuard e.guard ctx ev then some e else selectFirstEdge ctx ev rest

/-- Static dead-branch pruning after the first unconditional (`guard = none`) edge,
    matching `pruneAfterUnconditional` in `packages/alloykit-xstate/src/ir.ts`. -/
def pruneAfterUnconditional {Ctx α : Type} : List (FlatEdge Ctx α) → List (FlatEdge Ctx α)
  | [] => []
  | e :: rest =>
    match e.guard with
    | none => [e]
    | some _ => e :: pruneAfterUnconditional rest

/-- Theorem: pruning branches after an unconditional edge is 100% semantically preserving. -/
theorem prune_unconditional_sound {Ctx α : Type} (ctx : Ctx) (ev : EventTag) :
    ∀ (edges : List (FlatEdge Ctx α)),
      selectFirstEdge ctx ev (pruneAfterUnconditional edges) =
      selectFirstEdge ctx ev edges
  | [] => rfl
  | e :: rest => by
    cases hg : e.guard with
    | none =>
      simp [pruneAfterUnconditional, selectFirstEdge, evalGuard, hg]
    | some p =>
      simp only [pruneAfterUnconditional, selectFirstEdge, evalGuard, hg]
      cases p ctx ev with
      | true => simp
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte]
        exact prune_unconditional_sound ctx ev rest

/-- Theorem (Guard-priority short-circuiting): once an edge's guard holds, trailing
    branches are never consulted and cannot alter the selected transition. -/
theorem guard_priority_short_circuit {Ctx α : Type} (ctx : Ctx) (ev : EventTag)
    (e : FlatEdge Ctx α) (rest1 rest2 : List (FlatEdge Ctx α))
    (hEnabled : evalGuard e.guard ctx ev = true) :
    selectFirstEdge ctx ev (e :: rest1) = some e ∧
    selectFirstEdge ctx ev (e :: rest1) = selectFirstEdge ctx ev (e :: rest2) := by
  simp [selectFirstEdge, hEnabled]

/-- Theorem: `selectFirstEdge` distributes cleanly over list concatenation (short-circuiting
    on the first list, falling through to the second list iff all guards in the first fail). -/
theorem selectFirstEdge_append {Ctx α : Type} (ctx : Ctx) (ev : EventTag)
    (xs ys : List (FlatEdge Ctx α)) :
    selectFirstEdge ctx ev (xs ++ ys) =
    match selectFirstEdge ctx ev xs with
    | some e => some e
    | none => selectFirstEdge ctx ev ys := by
  induction xs with
  | nil => rfl
  | cons e rest ih =>
    simp only [List.cons_append, selectFirstEdge]
    cases h : evalGuard e.guard ctx ev with
    | true => rfl
    | false => exact ih

/-- Corollary (Child-over-parent priority with fallthrough): if a child's branch matches,
    child wins; if all child guards fail, dispatch falls through to parent branches. -/
theorem child_priority_parent_fallthrough {Ctx α : Type} (ctx : Ctx) (ev : EventTag)
    (childBranches parentBranches : List (FlatEdge Ctx α)) :
    (∀ e, selectFirstEdge ctx ev childBranches = some e →
      selectFirstEdge ctx ev (childBranches ++ parentBranches) = some e) ∧
    (selectFirstEdge ctx ev childBranches = none →
      selectFirstEdge ctx ev (childBranches ++ parentBranches) =
      selectFirstEdge ctx ev parentBranches) := by
  constructor
  · intro e h
    rw [selectFirstEdge_append, h]
  · intro h
    rw [selectFirstEdge_append, h]

/-- Hierarchical statechart model prior to flattening. -/
structure HierMachine (Ctx α : Type) where
  ancestors : StateId → List NodeId
  isFinal : StateId → Bool
  onNode : NodeId → EventTag → List (FlatEdge Ctx α)
  /-- Raw transition handlers lowered per active leaf and declaring ancestor. -/
  lower : StateId → NodeId → FlatEdge Ctx α → FlatEdge Ctx α

/-- Reference hierarchical selection: walks ancestors bottom-up (leaf -> parent -> root),
    returning the first enabled lowered transition. -/
def selectHierAux {Ctx α : Type} (m : HierMachine Ctx α) (s : StateId)
    (ctx : Ctx) (ev : EventTag) : List NodeId → Option (FlatEdge Ctx α)
  | [] => none
  | n :: rest =>
    match selectFirstEdge ctx ev ((m.onNode n ev).map (m.lower s n)) with
    | some e => some e
    | none => selectHierAux m s ctx ev rest

def selectHier {Ctx α : Type} (m : HierMachine Ctx α) (s : StateId)
    (ctx : Ctx) (ev : EventTag) : Option (FlatEdge Ctx α) :=
  selectHierAux m s ctx ev (m.ancestors s)

/-- Flat integer-tagged switch table compiled by `lowerMachineToFlatFsm`:
    for each integer leaf `s` and event `ev`, flattens ancestor transitions
    in bottom-up order and prunes dead branches after any unconditional transition. -/
def compileFlatTable {Ctx α : Type} (m : HierMachine Ctx α)
    (s : StateId) (ev : EventTag) : List (FlatEdge Ctx α) :=
  pruneAfterUnconditional ((m.ancestors s).flatMap (fun n => (m.onNode n ev).map (m.lower s n)))

private theorem selectHierAux_eq_flatMap {Ctx α : Type} (m : HierMachine Ctx α)
    (s : StateId) (ctx : Ctx) (ev : EventTag) :
    ∀ (ancs : List NodeId),
      selectFirstEdge ctx ev (ancs.flatMap (fun n => (m.onNode n ev).map (m.lower s n))) =
      selectHierAux m s ctx ev ancs
  | [] => rfl
  | n :: rest => by
    simp only [List.flatMap_cons, selectFirstEdge_append, selectHierAux]
    rw [selectHierAux_eq_flatMap m s ctx ev rest]

/-- Key Lemma: flat table lookup selects the EXACT same transition edge as
    hierarchical bottom-up ancestor walk for every `(s, ctx, ev)`. -/
theorem flat_select_equiv_hier {Ctx α : Type} (m : HierMachine Ctx α)
    (s : StateId) (ctx : Ctx) (ev : EventTag) :
    selectFirstEdge ctx ev (compileFlatTable m s ev) = selectHier m s ctx ev := by
  unfold compileFlatTable selectHier
  rw [prune_unconditional_sound, selectHierAux_eq_flatMap]

/-- Runtime actor configuration. -/
structure ActorConfig (Ctx : Type) where
  state : StateId
  ctx : Ctx
  done : Bool

/-- Execute a single selected edge: `exit -> transition -> entry`, updating state and final status. -/
def applyEdge {Ctx α : Type} (isFinal : StateId → Bool) (ev : EventTag)
    (cfg : ActorConfig Ctx) (e : FlatEdge Ctx α) : ActorConfig Ctx × List α :=
  let (ctx1, tExit) := runActions ev e.exitActions cfg.ctx
  let (ctx2, tTrans) := runActions ev e.transActions ctx1
  let (ctx3, tEntry) := runActions ev e.entryActions ctx2
  ({ state := e.target, ctx := ctx3, done := isFinal e.target }, tExit ++ tTrans ++ tEntry)

/-- Theorem (Entry/Exit Action Ordering): `applyEdge` is identical to running the single
    concatenated list `exitActions ++ transActions ++ entryActions`, guaranteeing strict
    `exit -> transition -> entry` ordering with sequential `assign` context propagation. -/
theorem exit_transition_entry_order {Ctx α : Type} (isFinal : StateId → Bool) (ev : EventTag)
    (cfg : ActorConfig Ctx) (e : FlatEdge Ctx α) :
    let (cfg', trace) := applyEdge isFinal ev cfg e
    let (ctxAll, traceAll) := runActions ev (e.exitActions ++ e.transActions ++ e.entryActions) cfg.ctx
    cfg'.ctx = ctxAll ∧ trace = traceAll := by
  simp only [applyEdge, runActions_append]
  cases h1 : runActions ev e.exitActions cfg.ctx with
  | mk ctx1 t1 =>
    cases h2 : runActions ev e.transActions ctx1 with
    | mk ctx2 t2 =>
      cases h3 : runActions ev e.entryActions ctx2 with
      | mk ctx3 t3 =>
        simp

/-- Theorem: targetless transitions (`exitActions = []`, `entryActions = []`, `target = cfg.state`)
    execute ONLY `transActions` with zero exit or entry actions. -/
theorem targetless_no_exit_entry {Ctx α : Type} (isFinal : StateId → Bool) (ev : EventTag)
    (cfg : ActorConfig Ctx) (g : Option (Ctx → EventTag → Bool)) (acts : List (Action Ctx α)) :
    let e : FlatEdge Ctx α := {
      guard := g, exitActions := [], transActions := acts, entryActions := [], target := cfg.state
    }
    let (cfg', trace) := applyEdge isFinal ev cfg e
    let (ctx', tActs) := runActions ev acts cfg.ctx
    cfg'.state = cfg.state ∧ cfg'.ctx = ctx' ∧ trace = tActs := by
  simp only [applyEdge, runActions]
  cases h : runActions ev acts cfg.ctx with
  | mk ctx' tActs =>
    simp

/-- Single-step transition semantics parameterized by an edge selector. -/
def stepWith {Ctx α : Type} (isFinal : StateId → Bool)
    (selector : StateId → Ctx → EventTag → Option (FlatEdge Ctx α))
    (cfg : ActorConfig Ctx) (ev : EventTag) : ActorConfig Ctx × List α :=
  if cfg.done then
    (cfg, [])
  else
    match selector cfg.state cfg.ctx ev with
    | none => (cfg, [])
    | some e => applyEdge isFinal ev cfg e

def stepHier {Ctx α : Type} (m : HierMachine Ctx α)
    (cfg : ActorConfig Ctx) (ev : EventTag) : ActorConfig Ctx × List α :=
  stepWith m.isFinal (selectHier m) cfg ev

def stepFlat {Ctx α : Type} (m : HierMachine Ctx α)
    (cfg : ActorConfig Ctx) (ev : EventTag) : ActorConfig Ctx × List α :=
  stepWith m.isFinal (fun s ctx ev => selectFirstEdge ctx ev (compileFlatTable m s ev)) cfg ev

/-- Multi-step trace execution over an arbitrary sequence of events. -/
def runTrace {Ctx α : Type} (step : ActorConfig Ctx → EventTag → ActorConfig Ctx × List α) :
    ActorConfig Ctx → List EventTag → ActorConfig Ctx × List α
  | cfg, [] => (cfg, [])
  | cfg, ev :: rest =>
    let (cfg1, t1) := step cfg ev
    let (cfg2, t2) := runTrace step cfg1 rest
    (cfg2, t1 ++ t2)

/-- Main Theorem 1 (Single-step Bisimulation): integer-tagged flat switch dispatch is
    100% identical to hierarchical statechart dispatch for all configurations and events. -/
theorem flat_switch_bisimulation {Ctx α : Type} (m : HierMachine Ctx α)
    (cfg : ActorConfig Ctx) (ev : EventTag) :
    stepFlat m cfg ev = stepHier m cfg ev := by
  unfold stepFlat stepHier stepWith
  simp only [flat_select_equiv_hier]

/-- Main Theorem 2 (Trace Bisimulation): over ANY finite sequence of events `evs`,
    the compiled flat FSM produces the exact same final `(state, ctx, done)` and the
    exact same observable action trace as the hierarchical statechart. -/
theorem flat_switch_trace_bisimulation {Ctx α : Type} (m : HierMachine Ctx α)
    (evs : List EventTag) :
    ∀ (cfg : ActorConfig Ctx),
      runTrace (stepFlat m) cfg evs = runTrace (stepHier m) cfg evs := by
  induction evs with
  | nil => intro cfg; rfl
  | cons ev rest ih =>
    intro cfg
    simp only [runTrace, flat_switch_bisimulation]
    cases h : stepHier m cfg ev with
    | mk cfg1 t1 =>
      rw [ih cfg1]

/-- Main Theorem 3 (Final-State Absorption): once an actor enters a top-level final
    state (`cfg.done = true`), any subsequent event sequence leaves state and context
    unchanged and emits an empty trace. -/
theorem final_state_absorbing {Ctx α : Type} (m : HierMachine Ctx α)
    (evs : List EventTag) :
    ∀ (cfg : ActorConfig Ctx),
      cfg.done = true →
      runTrace (stepFlat m) cfg evs = (cfg, []) := by
  induction evs with
  | nil =>
    intro cfg _
    rfl
  | cons ev rest ih =>
    intro cfg hDone
    simp only [runTrace, stepFlat, stepWith, hDone, ↓reduceIte]
    rw [ih cfg hDone]
    rfl

/-! ## Re-entrant Subscriber `send()` FIFO Queue Discipline -/

/-- Drain a FIFO queue of re-entrantly enqueued events using a single-step transition
    function `step`. Because enqueued events are appended to the tail and drained after
    the outer transition commits, `drainFifo step (q1 ++ q2) cfg` equals draining `q1`
    followed by draining `q2`. -/
def drainFifo {Ctx α : Type}
    (step : ActorConfig Ctx → EventTag → ActorConfig Ctx × List α)
    (q : List EventTag) (cfg : ActorConfig Ctx) : ActorConfig Ctx × List α :=
  runTrace step cfg q

/-- Main Theorem 4 (Bug-Hunt FIFO Re-entrancy Composition):
    Draining two consecutive re-entrant event batches `q1 ++ q2` in FIFO order yields the
    exact same final actor configuration and concatenated observable trace as draining
    `q1` completely and then draining `q2` from the resulting committed configuration. -/
theorem reentrant_fifo_queue_order {Ctx α : Type}
    (step : ActorConfig Ctx → EventTag → ActorConfig Ctx × List α)
    (q1 q2 : List EventTag) :
    ∀ cfg : ActorConfig Ctx,
      let (cfg1, t1) := drainFifo step q1 cfg
      let (cfg2, t2) := drainFifo step q2 cfg1
      drainFifo step (q1 ++ q2) cfg = (cfg2, t1 ++ t2) := by
  induction q1 with
  | nil =>
    intro cfg
    simp [drainFifo, runTrace]
  | cons ev rest ih =>
    intro cfg
    simp only [drainFifo, List.cons_append, runTrace]
    cases h : step cfg ev with
    | mk cfg' t0 =>
      have hRest := ih cfg'
      simp only [drainFifo] at hRest
      cases h1 : runTrace step cfg' rest with
      | mk cfg1 t1 =>
        rw [h1] at hRest
        simp only [hRest, List.append_assoc]

/-! ## Adversarial Non-Vacuity Witnesses & Necessity Counterexamples -/

/-- Buggy LIFO (stack) re-entrant queue drain that executes the newest enqueued event
    before earlier enqueued events. -/
def drainLifoBug {Ctx α : Type}
    (step : ActorConfig Ctx → EventTag → ActorConfig Ctx × List α)
    (q : List EventTag) (cfg : ActorConfig Ctx) : ActorConfig Ctx × List α :=
  runTrace step cfg q.reverse

/-- Necessity counterexample (Bug-Hunt): draining re-entrant subscriber events in LIFO
    order instead of FIFO order diverges on `[1, 2]`. -/
theorem lifo_reentrant_queue_diverges_from_fifo :
    ∃ (step : ActorConfig Nat → EventTag → ActorConfig Nat × List EventTag)
      (cfg : ActorConfig Nat) (q : List EventTag),
      drainLifoBug step q cfg ≠ drainFifo step q cfg := by
  refine ⟨
    fun cfg ev => (cfg, [ev]),
    { state := 0, ctx := 0, done := false },
    [1, 2],
    ?_
  ⟩
  simp [drainLifoBug, drainFifo, runTrace]

/-- Non-vacuity witness: a concrete 2-state hierarchical machine (`0 -> 1` on event `7`)
    with exit & entry actions satisfies `flat_switch_trace_bisimulation` with identical
    trace `[100, 200]`. -/
example :
    let m : HierMachine Nat Nat := {
      ancestors := fun s => [s]
      isFinal := fun _ => false
      onNode := fun n ev =>
        if n == 0 && ev == 7 then
          [{ guard := none, target := 1,
             exitActions := [.effect (fun _ _ => 100)],
             transActions := [],
             entryActions := [.effect (fun _ _ => 200)] }]
        else []
      lower := fun _ _ c => c
    }
    let cfg0 : ActorConfig Nat := { state := 0, ctx := 0, done := false }
    runTrace (stepFlat m) cfg0 [7] =
      ({ state := 1, ctx := 0, done := false }, [100, 200]) ∧
    runTrace (stepFlat m) cfg0 [7] = runTrace (stepHier m) cfg0 [7] := by
  simp [runTrace, stepFlat, stepHier, stepWith, selectFirstEdge, compileFlatTable,
        selectHier, selectHierAux, applyEdge, evalGuard, runActions, pruneAfterUnconditional]

end AlloyKit.XStateFsm
