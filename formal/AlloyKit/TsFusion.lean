/-
  Mechanized deforestation / pipeline-fusion proofs for `@alloykit/ts`
  (`packages/alloykit-ts/src/ir.ts`).

  Proves (with zero `sorry`):
    1. `map_filter_reduce_fusion`: fusing `xs.map(f).filter(p).reduce(g, init)`
       into a single left-to-right loop with zero intermediate list allocations
       yields the exact same value for every input list `xs`.
    2. `filter_map_collect_fusion`: fusing `xs.filter(p).map(f)` into a single
       pass yields the identical output list.
    3. `map_filter_some_fusion`: fusing `xs.map(f).filter(p).some(q)` into a
       single short-circuiting loop is exact.
    4. `map_filter_every_fusion`: fusing `xs.map(f).filter(p).every(q)` into a
       single short-circuiting loop is exact.
-/

namespace AlloyKit.TsFusion

/-- Single-pass fused `map(f) |> filter(p) |> reduce(g, acc)` loop. -/
def fusedMapFilterReduce {α β γ : Type} (f : α → β) (p : β → Bool) (g : γ → β → γ)
    (acc : γ) : List α → γ
  | [] => acc
  | x :: xs =>
    let y := f x
    let acc' := if p y then g acc y else acc
    fusedMapFilterReduce f p g acc' xs

theorem map_filter_reduce_fusion {α β γ : Type}
    (f : α → β) (p : β → Bool) (g : γ → β → γ) (xs : List α) :
    ∀ (acc : γ),
      fusedMapFilterReduce f p g acc xs = ((xs.map f).filter p).foldl g acc := by
  induction xs with
  | nil => intro acc; rfl
  | cons x xs ih =>
    intro acc
    simp only [fusedMapFilterReduce, List.map_cons, List.filter_cons]
    cases hp : p (f x) with
    | false => simpa using ih acc
    | true => simpa [List.foldl_cons] using ih (g acc (f x))

/-- Single-pass fused `filter(p) |> map(f)` collection loop. -/
def fusedFilterMap {α β : Type} (p : α → Bool) (f : α → β) : List α → List β
  | [] => []
  | x :: xs =>
    if p x then f x :: fusedFilterMap p f xs else fusedFilterMap p f xs

theorem filter_map_collect_fusion {α β : Type}
    (p : α → Bool) (f : α → β) (xs : List α) :
    fusedFilterMap p f xs = (xs.filter p).map f := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp only [fusedFilterMap, List.filter_cons]
    cases hp : p x with
    | false => simpa using ih
    | true => simp [List.map_cons, ih]

/-- Single-pass fused `map(f) |> filter(p) |> some(q)` short-circuiting loop. -/
def fusedMapFilterSome {α β : Type} (f : α → β) (p : β → Bool) (q : β → Bool) : List α → Bool
  | [] => false
  | x :: xs =>
    let y := f x
    if p y then
      if q y then true else fusedMapFilterSome f p q xs
    else
      fusedMapFilterSome f p q xs

theorem map_filter_some_fusion {α β : Type}
    (f : α → β) (p : β → Bool) (q : β → Bool) (xs : List α) :
    fusedMapFilterSome f p q xs = ((xs.map f).filter p).any q := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp only [fusedMapFilterSome, List.map_cons, List.filter_cons]
    cases hp : p (f x) with
    | false => simpa using ih
    | true =>
      cases hq : q (f x) with
      | true => simp [hq]
      | false => simp [hq, ih]

/-- Single-pass fused `map(f) |> filter(p) |> every(q)` short-circuiting loop. -/
def fusedMapFilterEvery {α β : Type} (f : α → β) (p : β → Bool) (q : β → Bool) : List α → Bool
  | [] => true
  | x :: xs =>
    let y := f x
    if p y then
      if q y then fusedMapFilterEvery f p q xs else false
    else
      fusedMapFilterEvery f p q xs

theorem map_filter_every_fusion {α β : Type}
    (f : α → β) (p : β → Bool) (q : β → Bool) (xs : List α) :
    fusedMapFilterEvery f p q xs = ((xs.map f).filter p).all q := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp only [fusedMapFilterEvery, List.map_cons, List.filter_cons]
    cases hp : p (f x) with
    | false => simpa using ih
    | true =>
      cases hq : q (f x) with
      | false => simp [hq]
      | true => simp [hq, ih]

/-! ## Adversarial Non-Vacuity Witnesses & Necessity Counterexamples -/

/-- Non-vacuity witness: fused single-pass `map (*2) |> filter (>4) |> reduce (+) 0` on
    `[1, 2, 3, 4]` produces `14` (skipping intermediate array allocations) identically to
    the multi-stage reference pipeline. -/
example :
    fusedMapFilterReduce (· * 2) (· > 4) (· + ·) 0 [1, 2, 3, 4] = 14 ∧
    fusedMapFilterReduce (· * 2) (· > 4) (· + ·) 0 [1, 2, 3, 4] =
      (([1, 2, 3, 4].map (· * 2)).filter (· > 4)).foldl (· + ·) 0 := by
  decide

/-- Necessity counterexample: for STATEFUL callbacks (`f : α → List String → β × List String`),
    executing native staged `map` then `filter` logs all map steps before any filter step,
    whereas fused single-pass execution interleaves map and filter steps — proving callback
    purity is strictly necessary! -/
def stagedStatefulMapFilter {α β : Type}
    (f : α → List String → β × List String)
    (p : β → List String → Bool × List String)
    (xs : List α) (log0 : List String) : List β × List String :=
  let rec doMap (l : List α) (log : List String) : List β × List String :=
    match l with
    | [] => ([], log)
    | x :: rest =>
      let (y, log1) := f x log
      let (ys, log2) := doMap rest log1
      (y :: ys, log2)
  let rec doFilter (l : List β) (log : List String) : List β × List String :=
    match l with
    | [] => ([], log)
    | y :: rest =>
      let (keep, log1) := p y log
      let (ys, log2) := doFilter rest log1
      (if keep then y :: ys else ys, log2)
  let (mapped, log1) := doMap xs log0
  doFilter mapped log1

def fusedStatefulMapFilter {α β : Type}
    (f : α → List String → β × List String)
    (p : β → List String → Bool × List String)
    (xs : List α) (log0 : List String) : List β × List String :=
  match xs with
  | [] => ([], log0)
  | x :: rest =>
    let (y, log1) := f x log0
    let (keep, log2) := p y log1
    let (ys, log3) := fusedStatefulMapFilter f p rest log2
    (if keep then y :: ys else ys, log3)

theorem impure_callback_fusion_reorders_side_effects :
    ∃ (xs : List Nat),
      let f := fun (n : Nat) (log : List String) => (n, log ++ [s!"M{n}"])
      let p := fun (n : Nat) (log : List String) => (decide (n > 0), log ++ [s!"F{n}"])
      (fusedStatefulMapFilter f p xs []).2 ≠ (stagedStatefulMapFilter f p xs []).2 := by
  refine ⟨[1, 2], ?_⟩
  decide

end AlloyKit.TsFusion
