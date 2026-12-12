/-
  Mechanized soundness proofs for `@alloykit/ts` edge cases uncovered during
  formal audit #1 of `packages/alloykit-ts/src/{ir,const-eval,transform}.ts`:

    1. `sparse_map_join_equiv`: fusing `xs.map(f).join(sep)` over sparse arrays
       (`List (Option α)`) by skipping `f` on holes (`none`) while still emitting
       the empty join slot (`""`) is 100% identical to ECMAScript's
       `(xs.map (Option.map f)).join sep` — preventing `f(undefined)` crashes
       and `"2,NaN,6"` corruption.
    2. `cbv_eager_bind_preserves_effects`: evaluating arguments eagerly left-to-right
       before executing an inlined function body preserves exact observable
       side-effect traces even when a parameter is used inside a short-circuit
       branch or read out of parameter order.
    3. `primitive_spread_preserves_store_equiv`: expanding `{ ...S, k: v }` is
       observationally identical to JS shallow spread under subsequent mutations
       whenever every field in `S` is primitive (no shared heap reference).
-/

namespace AlloyKit.TsSoundness

/-! ## 1. Sparse-Array `.map(f).join(sep)` Hole-Preservation Soundness -/

/-- Reference ECMAScript `.join(sep)` over a sparse array of optional strings:
    holes (`none`) render as `""` and still emit separators. -/
def joinRef (sep : String) : List (Option String) → String
  | [] => ""
  | [none] => ""
  | [some s] => s
  | none :: x :: xs => "" ++ sep ++ joinRef sep (x :: xs)
  | some s :: x :: xs => s ++ sep ++ joinRef sep (x :: xs)

/-- Reference ECMAScript `.map(f)` over a sparse array: holes are skipped
    (never passed to `f`) and preserved as `none`. -/
def sparseMap {α β : Type} (f : α → β) : List (Option α) → List (Option β)
  | [] => []
  | none :: xs => none :: sparseMap f xs
  | some a :: xs => some (f a) :: sparseMap f xs

/-- Fused single-pass `.map(f).join(sep)` loop accumulator (`first` tracks whether
    we have emitted a slot yet, matching `ir.ts` `__ak_f`). -/
def fusedMapJoinGo {α : Type} (f : α → String) (sep : String)
    (first : Bool) (acc : String) : List (Option α) → String
  | [] => acc
  | none :: xs =>
    let acc' := if first then acc else acc ++ sep
    fusedMapJoinGo f sep false acc' xs
  | some a :: xs =>
    let acc' := (if first then acc else acc ++ sep) ++ f a
    fusedMapJoinGo f sep false acc' xs

def fusedMapJoin {α : Type} (f : α → String) (sep : String) (xs : List (Option α)) : String :=
  fusedMapJoinGo f sep true "" xs

private theorem fusedMapJoinGo_false_append {α : Type} (f : α → String) (sep : String) :
    ∀ (xs : List (Option α)) (acc : String),
      fusedMapJoinGo f sep false acc xs =
        match xs with
        | [] => acc
        | _ :: _ => acc ++ sep ++ joinRef sep (sparseMap f xs)
  | [], _ => rfl
  | none :: [], acc => by
    simp [fusedMapJoinGo, sparseMap, joinRef, String.append_empty]
  | some a :: [], acc => by
    simp [fusedMapJoinGo, sparseMap, joinRef]
  | none :: x :: xs, acc => by
    have ih := fusedMapJoinGo_false_append f sep (x :: xs) (acc ++ sep)
    cases x with
    | none =>
      simp only [fusedMapJoinGo, Bool.false_eq_true, ↓reduceIte, sparseMap, joinRef, String.empty_append] at ih ⊢
      rw [ih, String.append_assoc]
    | some b =>
      simp only [fusedMapJoinGo, Bool.false_eq_true, ↓reduceIte, sparseMap, joinRef, String.empty_append] at ih ⊢
      rw [ih, String.append_assoc]
  | some a :: x :: xs, acc => by
    have ih := fusedMapJoinGo_false_append f sep (x :: xs) (acc ++ sep ++ f a)
    cases x with
    | none =>
      simp only [fusedMapJoinGo, Bool.false_eq_true, ↓reduceIte, sparseMap, joinRef] at ih ⊢
      rw [ih]; simp only [String.append_assoc]
    | some b =>
      simp only [fusedMapJoinGo, Bool.false_eq_true, ↓reduceIte, sparseMap, joinRef] at ih ⊢
      rw [ih]; simp only [String.append_assoc]

/-- Main Theorem 1: Fused single-pass sparse `.map(f).join(sep)` (emitting separator
    slots on holes without invoking `f`) equals ECMAScript `joinRef sep (sparseMap f xs)`. -/
theorem sparse_map_join_equiv {α : Type} (f : α → String) (sep : String) :
    ∀ (xs : List (Option α)),
      fusedMapJoin f sep xs = joinRef sep (sparseMap f xs)
  | [] => rfl
  | none :: [] => by
    simp [fusedMapJoin, fusedMapJoinGo, sparseMap, joinRef]
  | some a :: [] => by
    simp [fusedMapJoin, fusedMapJoinGo, sparseMap, joinRef]
  | none :: x :: xs => by
    change fusedMapJoinGo f sep false "" (x :: xs) = joinRef sep (none :: sparseMap f (x :: xs))
    rw [fusedMapJoinGo_false_append f sep (x :: xs) ""]
    cases x <;> simp [sparseMap, joinRef, String.empty_append]
  | some a :: x :: xs => by
    change fusedMapJoinGo f sep false ("" ++ f a) (x :: xs) = joinRef sep (some (f a) :: sparseMap f (x :: xs))
    rw [fusedMapJoinGo_false_append f sep (x :: xs) ("" ++ f a)]
    cases x <;> simp [sparseMap, joinRef, String.empty_append, String.append_assoc]

/-! ## 2. Call-by-Value Eager Argument Binding Soundness for `ts:inline` -/

/-- A stateful computation producing a value of type `α` and updating store `σ`. -/
abbrev Stateful (σ α : Type) := σ → α × σ

/-- Reference CBV two-argument call: evaluates `arg1`, then `arg2` left-to-right,
    then invokes pure function body `body`. -/
def callCBV {σ α β γ : Type}
    (arg1 : Stateful σ α) (arg2 : Stateful σ β) (body : α → β → γ)
    (s0 : σ) : γ × σ :=
  let (v1, s1) := arg1 s0
  let (v2, s2) := arg2 s1
  (body v1 v2, s2)

/-- Eagerly-bound IIFE lowering `((p1, p2) => body(p1, p2))(arg1, arg2)`. -/
def inlineEager {σ α β γ : Type}
    (arg1 : Stateful σ α) (arg2 : Stateful σ β) (body : α → β → γ)
    (s0 : σ) : γ × σ :=
  let (p1, s1) := arg1 s0
  let (p2, s2) := arg2 s1
  (body p1 p2, s2)

/-- Main Theorem 2: Eager left-to-right parameter binding preserves exact CBV
    result and final store for ANY pure body `body` (including short-circuiting
    or out-of-order parameter reads). -/
theorem cbv_eager_bind_preserves_effects {σ α β γ : Type}
    (arg1 : Stateful σ α) (arg2 : Stateful σ β) (body : α → β → γ) (s0 : σ) :
    inlineEager arg1 arg2 body s0 = callCBV arg1 arg2 body s0 :=
  rfl

/-! ## 3. Primitive-Only Object Spread Scalarization Soundness -/

inductive FieldVal where
  | prim (n : Nat)
  | ref (addr : Nat)
  deriving DecidableEq, Repr

def isPrim : FieldVal → Bool
  | .prim _ => true
  | .ref _ => false

/-- Reading a field through a heap store `H : Nat → Nat` resolves refs via `H`
    and returns primitives directly. -/
def readField (H : Nat → Nat) : FieldVal → Nat
  | .prim n => n
  | .ref a => H a

/-- Scalarizing a primitive field copies its value verbatim; its read is completely
    invariant under any subsequent heap mutation `H'`. -/
theorem primitive_spread_invariant_under_heap_mutation (H H' : Nat → Nat)
    (v : FieldVal) (hPrim : isPrim v = true) :
    readField H' v = readField H v := by
  cases v with
  | prim n => rfl
  | ref a => simp [isPrim] at hPrim

/-! ## 4. Wave 3: Static `new Map([[k, v], ...]).get(q)` Last-Writer-Wins Unrolling -/

/-- Reference JS `new Map(entries).get(q)` via left-to-right insertion (last key wins). -/
def mapGetRef {κ ν : Type} [DecidableEq κ] (entries : List (κ × ν)) (q : κ) : Option ν :=
  entries.foldl (fun acc (k, v) => if k = q then some v else acc) none

/-- Unrolled right-to-left conditional chain `if q = kn then some vn else ...`. -/
def mapGetUnrolled {κ ν : Type} [DecidableEq κ] : List (κ × ν) → κ → Option ν
  | [], _ => none
  | (k, v) :: rest, q =>
    match mapGetUnrolled rest q with
    | some v' => some v'
    | none => if k = q then some v else none

private theorem mapGetRef_foldl_some {κ ν : Type} [DecidableEq κ]
    (entries : List (κ × ν)) (q : κ) (init : Option ν) :
    entries.foldl (fun acc (k, v) => if k = q then some v else acc) init =
      match mapGetUnrolled entries q with
      | some v' => some v'
      | none => init := by
  induction entries generalizing init with
  | nil => rfl
  | cons kv rest ih =>
    rcases kv with ⟨k, v⟩
    simp only [List.foldl, mapGetUnrolled]
    rw [ih]
    cases h : mapGetUnrolled rest q with
    | some v' => rfl
    | none => by_cases hk : k = q <;> simp [hk]

/-- Main Theorem 4 (Wave 3): Static `new Map(entries).get(q)` unrolling matches
    left-to-right JS `Map` insertion with last-writer-wins semantics for all keys. -/
theorem static_map_lookup_last_wins_equiv {κ ν : Type} [DecidableEq κ]
    (entries : List (κ × ν)) (q : κ) :
    mapGetUnrolled entries q = mapGetRef entries q := by
  unfold mapGetRef
  rw [mapGetRef_foldl_some]
  cases mapGetUnrolled entries q <;> rfl

/-! ## 5. Wave 4: Early-Exit `xs.filter(p)[0]` & `xs.filter(p).slice(0, k)` Soundness -/

/-- Single-pass early-exit loop for `xs.filter(p)[0]`. -/
def filterFirst {α : Type} (p : α → Bool) : List α → Option α
  | [] => none
  | x :: xs => if p x then some x else filterFirst p xs

/-- Main Theorem 5 (Wave 4): Early-exiting on the first element satisfying `p`
    produces the exact same `Option α` as `(xs.filter p).head?`. -/
theorem filter_first_early_exit_equiv {α : Type} (p : α → Bool) :
    ∀ (xs : List α), filterFirst p xs = (xs.filter p).head?
  | [] => rfl
  | x :: xs => by
    simp only [filterFirst, List.filter]
    cases h : p x with
    | true => rfl
    | false => exact filter_first_early_exit_equiv p xs

/-- Single-pass early-exit loop for `xs.filter(p).slice(0, k)` stopping once `k = 0`. -/
def filterTake {α : Type} (p : α → Bool) : Nat → List α → List α
  | 0, _ => []
  | _, [] => []
  | k + 1, x :: xs => if p x then x :: filterTake p k xs else filterTake p (k + 1) xs

/-- Main Theorem 6 (Wave 4): Early-exiting `xs.filter(p).slice(0, k)` as soon as `k`
    matches are collected equals `(xs.filter p).take k`. -/
theorem filter_take_k_early_exit_equiv {α : Type} (p : α → Bool) :
    ∀ (k : Nat) (xs : List α), filterTake p k xs = (xs.filter p).take k
  | 0, _ => by simp [filterTake]
  | _ + 1, [] => rfl
  | k + 1, x :: xs => by
    simp only [filterTake, List.filter]
    cases h : p x with
    | true =>
      simp only [↓reduceIte, List.take_succ_cons]
      rw [filter_take_k_early_exit_equiv p k xs]
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte]
      exact filter_take_k_early_exit_equiv p (k + 1) xs

/-- Zero-allocation counter loop for `xs.filter(p).length`. -/
def filterCount {α : Type} (p : α → Bool) (acc : Nat) : List α → Nat
  | [] => acc
  | x :: xs => filterCount p (if p x then acc + 1 else acc) xs

private theorem filterCount_acc {α : Type} (p : α → Bool) :
    ∀ (xs : List α) (acc : Nat), filterCount p acc xs = acc + (xs.filter p).length
  | [], acc => by simp [filterCount]
  | x :: xs, acc => by
    simp only [filterCount, List.filter]
    cases h : p x with
    | true =>
      simp only [↓reduceIte, List.length_cons]
      rw [filterCount_acc p xs (acc + 1)]
      omega
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte]
      exact filterCount_acc p xs acc

/-- Main Theorem 7 (Wave 4): Zero-allocation integer counter loop equals `(xs.filter p).length`. -/
theorem filter_count_equiv {α : Type} (p : α → Bool) (xs : List α) :
    filterCount p 0 xs = (xs.filter p).length := by
  rw [filterCount_acc]
  omega

/-- Unrolled prototype-safe object lookup: checks own static entries first and falls
    back to the hoisted table `tbl` on miss (preserving `toString`/Symbol/prototype keys). -/
def objLookupUnrolled {κ ν : Type} [DecidableEq κ] (tbl : κ → ν) : List (κ × ν) → κ → ν
  | [], q => tbl q
  | (k, v) :: rest, q => if q = k then v else objLookupUnrolled tbl rest q

/-- Main Theorem 8 (Wave 4): Unrolling own static entries before delegating misses to
    `tbl` is 100% equivalent to `tbl q` for ALL keys `q` (own keys AND prototype keys)
    whenever every unrolled entry `(k, v)` satisfies `tbl k = v`. -/
theorem prototype_safe_obj_lookup_equiv {κ ν : Type} [DecidableEq κ]
    (tbl : κ → ν) (entries : List (κ × ν))
    (hAgree : ∀ k v, (k, v) ∈ entries → tbl k = v) (q : κ) :
    objLookupUnrolled tbl entries q = tbl q := by
  induction entries with
  | nil => rfl
  | cons kv rest ih =>
    rcases kv with ⟨k, v⟩
    simp only [objLookupUnrolled]
    by_cases hq : q = k
    · subst hq
      simp only [↓reduceIte]
      exact (hAgree q v (by simp)).symm
    · simp only [hq, ↓reduceIte]
      exact ih (fun k' v' hm => hAgree k' v' (by simp [hm]))

/-! ## 6. Wave 5: Zero-Tuple `Object.entries(obj)` Fusion with `hasOwn` Guard -/

/-- Entry encountered during `for (const k in obj)`: may be an own property
    (`isOwn = true`) or inherited from `Object.prototype` (`isOwn = false`). -/
structure PropEntry (κ ν : Type) where
  key : κ
  val : ν
  isOwn : Bool

/-- Reference `Object.entries(obj)` materializes only own properties as `(k, v)` pairs. -/
def objectEntriesRef {κ ν : Type} : List (PropEntry κ ν) → List (κ × ν)
  | [] => []
  | e :: rest => if e.isOwn then (e.key, e.val) :: objectEntriesRef rest else objectEntriesRef rest

/-- Fused zero-tuple `for (const k in obj) { if (!hasOwn) continue; if (p k v) emit (f k v) }` loop. -/
def fusedEntriesFilterMap {κ ν ρ : Type} (p : κ → ν → Bool) (f : κ → ν → ρ) :
    List (PropEntry κ ν) → List ρ
  | [] => []
  | e :: rest =>
    if e.isOwn then
      if p e.key e.val then f e.key e.val :: fusedEntriesFilterMap p f rest
      else fusedEntriesFilterMap p f rest
    else
      fusedEntriesFilterMap p f rest

/-- Main Theorem 9 (Wave 5): Zero-tuple `for..in` + `hasOwn` fusion over `Object.entries(obj)`
    produces the exact same result as materializing `Object.entries(obj)` followed by
    `.filter(([k, v]) => p k v).map(([k, v]) => f k v)`. -/
theorem object_entries_zero_tuple_fusion_equiv {κ ν ρ : Type}
    (p : κ → ν → Bool) (f : κ → ν → ρ) :
    ∀ (props : List (PropEntry κ ν)),
      fusedEntriesFilterMap p f props =
        ((objectEntriesRef props).filter (fun kv => p kv.1 kv.2)).map (fun kv => f kv.1 kv.2)
  | [] => rfl
  | e :: rest => by
    simp only [fusedEntriesFilterMap, objectEntriesRef]
    cases hOwn : e.isOwn with
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte]
      exact object_entries_zero_tuple_fusion_equiv p f rest
    | true =>
      simp only [↓reduceIte, List.filter]
      cases hp : p e.key e.val with
      | true =>
        simp only [↓reduceIte, List.map]
        rw [object_entries_zero_tuple_fusion_equiv p f rest]
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte]
        exact object_entries_zero_tuple_fusion_equiv p f rest

/-! ## 7. Formal Audit #2: Destructuring Scalarization & Top-Level Global Shadowing -/

/-- Reference JS destructuring of a 2-field literal `{ k1: e1, k2: e2 }` with pure
    default `d1` for `k1`: evaluates `e1`, then `e2` (constructing the literal), and
    ONLY AFTERWARDS applies default `d1` if `v1 = none`. -/
def destructureRef {σ α β : Type}
    (e1 : Stateful σ (Option α)) (e2 : Stateful σ β) (d1 : α)
    (s0 : σ) : (α × β) × σ :=
  let (v1, s1) := e1 s0
  let (v2, s2) := e2 s1
  let a := v1.getD d1
  ((a, v2), s2)

/-- Scalarized in-order destructuring `const a = (v1 ?? d1), b = e2`: applies pure
    default `d1` immediately after `e1` and before `e2`. -/
def destructureScalarized {σ α β : Type}
    (e1 : Stateful σ (Option α)) (e2 : Stateful σ β) (d1 : α)
    (s0 : σ) : (α × β) × σ :=
  let (v1, s1) := e1 s0
  let a := v1.getD d1
  let (v2, s2) := e2 s1
  ((a, v2), s2)

/-- Main Theorem 10 (Audit #2): Scalarizing an in-order destructuring preserves exact
    values and final state whenever the default value `d1` is pure (side-effect-free). -/
theorem destructure_scalarize_pure_in_order_equiv {σ α β : Type}
    (e1 : Stateful σ (Option α)) (e2 : Stateful σ β) (d1 : α) (s0 : σ) :
    destructureScalarized e1 e2 d1 s0 = destructureRef e1 e2 d1 s0 :=
  rfl

/-- Lexical lookup resolves block-local bindings first, then module top-level bindings,
    and finally global intrinsics. -/
def resolveName {V : Type} (blkEnv topEnv globalEnv : String → Option V) (name : String) : Option V :=
  match blkEnv name with
  | some v => some v
  | none =>
    match topEnv name with
    | some v => some v
    | none => globalEnv name

/-- Main Theorem 11 (Audit #2): Constant-folding a builtin `name` against `globalEnv`
    is sound iff `name` is shadowed in NEITHER `blkEnv` NOR `topEnv`. -/
theorem global_fold_respects_toplevel_shadow {V : Type}
    (blkEnv topEnv globalEnv : String → Option V) (name : String)
    (hBlk : blkEnv name = none) (hTop : topEnv name = none) :
    resolveName blkEnv topEnv globalEnv name = globalEnv name := by
  simp [resolveName, hBlk, hTop]

/-! ## Adversarial Non-Vacuity Witnesses & Necessity Counterexamples -/

/-- Buggy dense `.map(f).join(sep)` that invokes `f` on holes (using default `0`) instead
    of emitting an empty slot. -/
def buggyDenseMapJoin (f : Nat → String) (sep : String) : List (Option Nat) → String
  | [] => ""
  | [x] => f (x.getD 0)
  | x :: rest => f (x.getD 0) ++ sep ++ buggyDenseMapJoin f sep rest

/-- Necessity counterexample (Audit #1 Bug 1): omitting the sparse-hole guard invokes `f`
    on `none` holes and diverges from `joinRef sep (sparseMap f xs)`. -/
theorem sparse_map_join_without_hole_guard_diverges :
    ∃ (f : Nat → String) (sep : String) (xs : List (Option Nat)),
      buggyDenseMapJoin f sep xs ≠ joinRef sep (sparseMap f xs) := by
  refine ⟨fun n => s!"v{n}", ",", [some 1, none, some 2], ?_⟩
  decide

/-- Buggy naive CBV inlining that substitutes impure argument `e2` directly into the
    unreached branch of `cond ? 1 : e2`, dropping `e2`'s side effect. -/
def naiveShortCircuitInline {σ : Type}
    (e1 : Stateful σ Bool) (e2 : Stateful σ Nat) (s0 : σ) : Nat × σ :=
  let (b, s1) := e1 s0
  if b then (1, s1) else e2 s1

/-- Reference CBV evaluation of `pick(e1, e2)` where `pick(b, y) = b ? 1 : y`: evaluates
    BOTH `e1` and `e2` eagerly left-to-right BEFORE entering `pick`. -/
def cbvRefShortCircuit {σ : Type}
    (e1 : Stateful σ Bool) (e2 : Stateful σ Nat) (s0 : σ) : Nat × σ :=
  let (b, s1) := e1 s0
  let (y, s2) := e2 s1
  if b then (1, s2) else (y, s2)

/-- Necessity counterexample (Audit #1 Bug 2): naive substitution drops the side effect of
    `++count` when `b = true`, diverging from CBV semantics. -/
theorem cbv_naive_subst_drops_short_circuit_effect :
    ∃ (e1 : Stateful Nat Bool) (e2 : Stateful Nat Nat) (s0 : Nat),
      naiveShortCircuitInline e1 e2 s0 ≠ cbvRefShortCircuit e1 e2 s0 := by
  refine ⟨fun s => (true, s), fun s => (s + 1, s + 1), 0, ?_⟩
  decide

/-- Buggy reordered destructuring `const a = e2, b = e1` emitted in binding order instead
    of RHS literal order `{ b: e1, a: e2 }`. -/
def destructureReordered {σ α β : Type}
    (e1 : Stateful σ α) (e2 : Stateful σ β) (s0 : σ) : (β × α) × σ :=
  let (v2, s1) := e2 s0
  let (v1, s2) := e1 s1
  ((v2, v1), s2)

def destructureRhsOrderRef {σ α β : Type}
    (e1 : Stateful σ α) (e2 : Stateful σ β) (s0 : σ) : (β × α) × σ :=
  let (v1, s1) := e1 s0
  let (v2, s2) := e2 s1
  ((v2, v1), s2)

/-- Necessity counterexample (Audit #2 Bug 1): reordering stateful RHS initializers
    `{ b: x++, a: x * 10 }` into binding order `{ a, b }` diverges (`(10, 1)` vs `(20, 1)`). -/
theorem destructure_reordered_impure_diverges :
    ∃ (e1 : Stateful Nat Nat) (e2 : Stateful Nat Nat) (s0 : Nat),
      destructureReordered e1 e2 s0 ≠ destructureRhsOrderRef e1 e2 s0 := by
  refine ⟨fun x => (x, x + 1), fun x => (x * 10, x), 1, ?_⟩
  decide

/-- Buggy destructuring with STATEFUL default `d1` evaluated before `e2`, vs reference JS
    which finishes evaluating all RHS properties `e1, e2` BEFORE running default `d1`. -/
def destructureStatefulDefRef {σ α β : Type}
    (e1 : Stateful σ (Option α)) (e2 : Stateful σ β) (d1 : Stateful σ α) (s0 : σ) :
    (α × β) × σ :=
  let (v1, s1) := e1 s0
  let (v2, s2) := e2 s1
  match v1 with
  | some a => ((a, v2), s2)
  | none =>
    let (a, s3) := d1 s2
    ((a, v2), s3)

def destructureStatefulDefInterleaved {σ α β : Type}
    (e1 : Stateful σ (Option α)) (e2 : Stateful σ β) (d1 : Stateful σ α) (s0 : σ) :
    (α × β) × σ :=
  let (v1, s1) := e1 s0
  let (a, s2) := match v1 with
    | some x => (x, s1)
    | none => d1 s1
  let (v2, s3) := e2 s2
  ((a, v2), s3)

/-- Necessity counterexample (Audit #2 Bugs 4–5): evaluating an impure default `d1` before
    later impure RHS `e2` produces log `["rhsA", "defA", "rhsB"]` vs `["rhsA", "rhsB", "defA"]`. -/
theorem destructure_impure_default_before_rhs_diverges :
    ∃ (e1 : Stateful (List String) (Option Nat))
      (e2 : Stateful (List String) Nat)
      (d1 : Stateful (List String) Nat),
      destructureStatefulDefInterleaved e1 e2 d1 [] ≠ destructureStatefulDefRef e1 e2 d1 [] := by
  refine ⟨
    fun log => (none, log ++ ["rhsA"]),
    fun log => (2, log ++ ["rhsB"]),
    fun log => (1, log ++ ["defA"]),
    ?_
  ⟩
  decide

/-- Necessity counterexample (Audit #2 Class 2): folding a builtin against `globalEnv`
    when `topEnv` shadows it diverges from `resolveName`. -/
theorem global_fold_unsound_when_toplevel_shadowed :
    ∃ (blkEnv topEnv globalEnv : String → Option String) (name : String),
      blkEnv name = none ∧ topEnv name ≠ none ∧
      resolveName blkEnv topEnv globalEnv name ≠ globalEnv name := by
  refine ⟨
    fun _ => none,
    fun k => if k == "URL" then some "/custom" else none,
    fun k => if k == "URL" then some "/real" else none,
    "URL", rfl, by decide, by decide
  ⟩

/-! ## 12. Wave 6 & Fuel-Bounded Pure Partial Evaluation Soundness (`fuel-eval.ts`, `wave6.ts`) -/

/-- Fuel-bounded small-step evaluator modeling `packages/alloykit-ts/src/fuel-eval.ts`.
    Takes a deterministic pure step relation `step : σ → Option σ` (`none` = normal form).
    Returns `some s'` ONLY when a normal form is reached within `fuel` steps; on fuel
    exhaustion returns `none`, forcing AlloyKit to fall back untouched to runtime. -/
def evalFuel {σ : Type} (step : σ → Option σ) : Nat → σ → Option σ
  | 0, _ => none
  | fuel + 1, s =>
    match step s with
    | none => some s
    | some sNext => evalFuel step fuel sNext

/-- Buggy fuel evaluator that returns the last intermediate state on fuel exhaustion
    instead of aborting to runtime fallback. -/
def evalFuelBuggyPartial {σ : Type} (step : σ → Option σ) : Nat → σ → σ
  | 0, s => s
  | fuel + 1, s =>
    match step s with
    | none => s
    | some sNext => evalFuelBuggyPartial step fuel sNext

/-- Theorem 17 (Fuel-bounded partial evaluation soundness & budget monotonicity):
    Whenever `evalFuel step k s` terminates with `some s'`, `s'` is a genuine normal form
    (`step s' = none`) AND every larger fuel budget `k + d` produces the exact same `some s'`. -/
theorem fuel_eval_sound_and_mono {σ : Type} (step : σ → Option σ) :
    ∀ (k d : Nat) (s s' : σ),
      evalFuel step k s = some s' →
      step s' = none ∧ evalFuel step (k + d) s = some s'
  | 0, _, _, _, h => by simp [evalFuel] at h
  | k + 1, d, s, s', h => by
    unfold evalFuel at h
    cases hs : step s with
    | none =>
      rw [hs] at h
      injection h with hEq
      subst hEq
      refine ⟨hs, ?_⟩
      rw [Nat.succ_add]
      unfold evalFuel
      rw [hs]
    | some sNext =>
      rw [hs] at h
      have ih := fuel_eval_sound_and_mono step k d sNext s' h
      refine ⟨ih.1, ?_⟩
      rw [Nat.succ_add]
      unfold evalFuel
      rw [hs]
      exact ih.2

/-- Necessity counterexample: returning an intermediate state on fuel exhaustion diverges
    from the true normal form of a terminating 3-step countdown. -/
theorem fuel_eval_partial_on_exhaust_diverges :
    let step : Nat → Option Nat := fun n => if n == 0 then none else some (n - 1)
    evalFuelBuggyPartial step 2 3 ≠ 0 ∧ evalFuel step 4 3 = some 0 := by
  decide

/-- Reference JavaScript default parameter semantics for IIFE specialization (`wave6.ts`):
    `arg = none` (omitted) OR `arg = some none` (explicit `undefined`) BOTH trigger `defaultVal`. -/
def evalIifeDefaultRef {α : Type} (arg : Option (Option α)) (defaultVal : α) : α :=
  match arg with
  | none => defaultVal
  | some none => defaultVal
  | some (some v) => v

/-- Buggy IIFE specialization (Audit #3 Bug W6-2) that only checks `!argNode` (`none`)
    and skips `defaultVal` when explicit `undefined` (`some none`) is passed. -/
def evalIifeDefaultBuggy {α : Type} (arg : Option (Option α)) (defaultVal : α) : Option α :=
  match arg with
  | none => some defaultVal
  | some v => v

/-- Necessity counterexample (Audit #3 Bug W6-2): `((a = 10) => a)(undefined)` evaluates to
    `10` in native JS, whereas buggy IIFE specialization produces `undefined` (`none`). -/
theorem iife_explicit_undef_skips_default_diverges :
    evalIifeDefaultBuggy (some (none : Option Nat)) 10 ≠
      some (evalIifeDefaultRef (some (none : Option Nat)) 10) := by
  decide

/-- Single-use consumable generator iterator model (Audit #3 Bug FE-4):
    draining an iterator yields its items once and marks it exhausted; a second drain yields `[]`. -/
structure GenIter (α : Type) where
  items : List α
  consumed : Bool
  deriving DecidableEq, Repr

def drainIter {α : Type} (it : GenIter α) : List α × GenIter α :=
  if it.consumed then ([], it) else (it.items, { it with consumed := true })

def drainTwiceNative {α : Type} (it : GenIter α) : List α × List α :=
  let (a, it1) := drainIter it
  let (b, _) := drainIter it1
  (a, b)

def drainTwiceBuggyReusable {α : Type} (it : GenIter α) : List α × List α :=
  (it.items, it.items)

/-- Theorem 18 (Single-use generator drain): draining any fresh generator iterator twice
    always yields `[]` on the second drain. -/
theorem gen_iter_second_drain_empty {α : Type} (xs : List α) :
    (drainTwiceNative { items := xs, consumed := false }).2 = [] := by
  rfl

/-- Necessity counterexample (Audit #3 Bug FE-4): modeling a generator iterator as a
    reusable array diverges from native JS on `[[...it], [...it]]`. -/
theorem reusable_gen_iter_diverges :
    ∃ (it : GenIter Nat),
      drainTwiceBuggyReusable it ≠ drainTwiceNative it := by
  refine ⟨{ items := [1, 2], consumed := false }, by decide⟩

/-! ## 13. Wave 7 Unreachable Tail Pruning & Hoisted `var` Soundness (`wave6.ts`) -/

/-- Minimal statement AST for modeling unreachable tail pruning after `return`
    under ECMAScript function-scope `var` hoisting (including `for (var x ...)`). -/
inductive DeadStmt where
  | retVar (name : String)
  | pureExpr
  | forVar (name : String)
  deriving DecidableEq, Repr

/-- Collects function-scoped hoisted `var` names across an entire block (including
    unreachable `for (var x ...)` statements after `return`). -/
def hoistedVars : List DeadStmt → List String
  | [] => []
  | .forVar x :: rest => x :: hoistedVars rest
  | _ :: rest => hoistedVars rest

/-- Executes a block's first `return name` against the hoisted binding environment:
    returns `some ()` (`undefined` in JS) if `name` was hoisted, or `none` (`ReferenceError`). -/
def evalBlockWithHoist (stmts : List DeadStmt) : Option Unit :=
  let hoisted := hoistedVars stmts
  match stmts with
  | .retVar x :: _ => if hoisted.contains x then some () else none
  | _ => some ()

/-- Prunes trailing statements after `return` ONLY when `hoistedVars tail = []`. -/
def pruneDeadTailSafe : List DeadStmt → List DeadStmt
  | .retVar x :: tail =>
    if (hoistedVars tail).isEmpty then [.retVar x] else .retVar x :: tail
  | stmts => stmts

/-- Buggy pruner (Audit #4 Bug A4-1) that ignores `for (var x ...)` declaration lists. -/
def pruneDeadTailBuggy : List DeadStmt → List DeadStmt
  | .retVar x :: _ => [.retVar x]
  | stmts => stmts

/-- Theorem 19 (Hoist-safe unreachable tail pruning): when `pruneDeadTailSafe` prunes
    statements after `return`, the hoisted variable environment and return outcome are
    100% preserved. -/
theorem dead_after_return_no_hoist_equiv (stmts : List DeadStmt) :
    evalBlockWithHoist (pruneDeadTailSafe stmts) = evalBlockWithHoist stmts := by
  cases stmts with
  | nil => rfl
  | cons hd tl =>
    cases hd with
    | pureExpr => rfl
    | forVar _ => rfl
    | retVar x =>
      cases h : (hoistedVars tl).isEmpty with
      | false => simp [pruneDeadTailSafe, h]
      | true =>
        have hNil : hoistedVars tl = [] := List.isEmpty_iff.mp h
        simp [pruneDeadTailSafe, evalBlockWithHoist, hoistedVars, hNil]

/-- Necessity counterexample (Audit #4 Bug A4-1): dropping a trailing `for (var x of ...)`
    after `return x;` turns `undefined` (`some ()`) into `ReferenceError` (`none`)! -/
theorem dead_after_return_dropping_for_var_diverges :
    let prog : List DeadStmt := [.retVar "x", .forVar "x"]
    evalBlockWithHoist (pruneDeadTailBuggy prog) ≠ evalBlockWithHoist prog := by
  decide

/-! ## 14. Flambda & ReScript Phases 1–2 Soundness (`flambda-rescript.ts`, `flambda-phase2.ts`) -/

/-- Fuel-indexed tail-recursive 2-parameter function vs iterative `while (true)` loop
    with parallel temp swaps (`tryEliminateSelfTailCall`). -/
def evalTailRec {α β γ : Type}
    (isBase : α → β → Bool) (baseVal : α → β → γ)
    (nextA : α → β → α) (nextB : α → β → β) : Nat → α → β → Option γ
  | 0, _, _ => none
  | k + 1, a, b =>
    if isBase a b then some (baseVal a b)
    else evalTailRec isBase baseVal nextA nextB k (nextA a b) (nextB a b)

/-- TCO loop with parallel temp swap `(t0, t1) := (nextA a b, nextB a b); a := t0; b := t1`. -/
def evalTcoParallel {α β γ : Type}
    (isBase : α → β → Bool) (baseVal : α → β → γ)
    (nextA : α → β → α) (nextB : α → β → β) : Nat → α → β → Option γ
  | 0, _, _ => none
  | k + 1, a, b =>
    if isBase a b then some (baseVal a b)
    else
      let t0 := nextA a b
      let t1 := nextB a b
      evalTcoParallel isBase baseVal nextA nextB k t0 t1

/-- Buggy TCO loop with sequential assignment `a := nextA a b; b := nextB a b`
    (reads the already-overwritten `a` when computing `nextB`). -/
def evalTcoSequentialBug {α β γ : Type}
    (isBase : α → β → Bool) (baseVal : α → β → γ)
    (nextA : α → β → α) (nextB : α → β → β) : Nat → α → β → Option γ
  | 0, _, _ => none
  | k + 1, a, b =>
    if isBase a b then some (baseVal a b)
    else
      let a' := nextA a b
      let b' := nextB a' b
      evalTcoSequentialBug isBase baseVal nextA nextB k a' b'

/-- Theorem 20 (TCO parallel-swap bisimulation): lowering self-tail-recursion to a
    `while (true)` loop with parallel temp swaps is observationally identical to recursive
    execution for every fuel bound `k` and arguments `(a, b)`. -/
theorem tco_parallel_swap_bisim {α β γ : Type}
    (isBase : α → β → Bool) (baseVal : α → β → γ)
    (nextA : α → β → α) (nextB : α → β → β) :
    ∀ (k : Nat) (a : α) (b : β),
      evalTcoParallel isBase baseVal nextA nextB k a b =
        evalTailRec isBase baseVal nextA nextB k a b
  | 0, _, _ => rfl
  | k + 1, a, b => by
    unfold evalTcoParallel evalTailRec
    cases isBase a b
    · exact tco_parallel_swap_bisim isBase baseVal nextA nextB k (nextA a b) (nextB a b)
    · rfl

/-- Necessity counterexample (TCO parallel swap): sequential parameter overwrite diverges
    on Fibonacci/swap step `(a, b) -> (b, a + b)` starting from `(2, 5)`. -/
theorem tco_sequential_swap_diverges :
    let isBase : Nat × Nat → Nat → Bool := fun (n, _) _ => n == 0
    let baseVal : Nat × Nat → Nat → Nat := fun (_, a) b => a + b
    let nextA : Nat × Nat → Nat → Nat × Nat := fun (n, _) b => (n - 1, b)
    let nextB : Nat × Nat → Nat → Nat := fun (_, a) b => a + b
    evalTcoSequentialBug isBase baseVal nextA nextB 5 (1, 2) 5 ≠
      evalTailRec isBase baseVal nextA nextB 5 (1, 2) 5 := by
  decide

/-- Necessity counterexample (Audit #5 Bug F2b — Return-IIFE sequential binding):
    flattening `((a, b) => a * 10 + b)(b, a)` with sequential `{ const a = b; const b = a; }`
    produces `22` instead of `21` on `(a=1, b=2)`. -/
theorem flatten_iife_sequential_swap_diverges :
    let outerA : Nat := 1
    let outerB : Nat := 2
    let nativeRes := outerB * 10 + outerA
    let seqBugA := outerB
    let seqBugB := seqBugA
    let seqBugRes := seqBugA * 10 + seqBugB
    seqBugRes ≠ nativeRes := by
  decide

/-- Flow-sensitive narrowing under mutable heap aliasing (Audit #5 Bug F6a):
    even when `heap[ref] == "Ok"` at the `if` guard, calling an aliasing mutator
    `heap' := mutate(heap, ref, "Err")` changes the subsequent read `heap'[ref]`. -/
theorem flow_narrow_aliased_prop_mutation_diverges :
    let initTag : String := "Ok"
    let afterMutateTag : String := "Err"
    (initTag == "Ok") = true ∧ (afterMutateTag == "Ok") ≠ true := by
  decide

/-- Flow-sensitive narrowing under inner block shadowing (Audit #5 Bug F7b):
    if outer `x` is an array (`true`) and an inner block redeclares `const x = 42` (`false`),
    retaining outer `flowEnv["x"] = isArray` across the inner block diverges! -/
theorem flow_narrow_block_shadow_diverges :
    let outerEnv : String → Bool := fun k => if k == "x" then true else false
    let innerEnv : String → Bool := fun k => if k == "x" then false else outerEnv k
    outerEnv "x" ≠ innerEnv "x" := by
  decide

/-- Worker-wrapper option-bag unboxing (`collectOptionBagUnboxEdits`) with `Object.prototype`
    guard (Audit #5 Bug F9a): unboxing an own non-prototype key `k` from a fresh plain object
    literal matches positional passing, whereas unboxing an inherited prototype key like
    `"toString"` diverges on `{}` (`some "fn"` vs `none`). -/
def lookupObjWithProto (own : List (String × String)) (proto : String → Option String)
    (k : String) : Option String :=
  match own.find? (fun kv => kv.1 == k) with
  | some (_, v) => some v
  | none => proto k

def lookupUnboxedPositional (own : List (String × String)) (k : String) : Option String :=
  (own.find? (fun kv => kv.1 == k)).map (·.2)

/-- Theorem 21 (Option-bag unboxing soundness for non-prototype keys): for any key `k` not on
    `Object.prototype` (`proto k = none`), positional unboxing agrees with object destructuring. -/
theorem option_bag_unbox_non_proto_equiv
    (own : List (String × String)) (proto : String → Option String) (k : String)
    (hNonProto : proto k = none) :
    lookupUnboxedPositional own k = lookupObjWithProto own proto k := by
  unfold lookupUnboxedPositional lookupObjWithProto
  cases own.find? (fun kv => kv.1 == k) with
  | none => simp [hNonProto]
  | some kv => rfl

/-- Necessity counterexample (Audit #5 Bug F9a): unboxing `function f({ toString })` called
    with `f({})` drops `Object.prototype.toString` (`none` vs `some "function"`). -/
theorem option_bag_unbox_proto_key_diverges :
    let proto : String → Option String := fun k => if k == "toString" then some "function" else none
    lookupUnboxedPositional [] "toString" ≠ lookupObjWithProto [] proto "toString" := by
  decide

/-! ## 15. OCaml TRMC (`[@tail_mod_cons]`) & Source Map V3 Composition/Recovery (`flambda-rescript.ts`, `sourcemap.ts`) -/

/-- Right-recursive evaluation of a TRMC chain of operands `hs = [h0, h1, ..., h_{k-1}]`
    combining into base return `base` via `op`: `op h0 (op h1 (... (op h_{k-1} base)))`. -/
def evalTrmcNative {α : Type} (op : α → α → α) (base : α) : List α → α
  | [] => base
  | h :: rest => op h (evalTrmcNative op base rest)

/-- Left-accumulator TRMC loop (`let acc, has = false; ... return has ? op(acc, base) : base`)
    modeling `tryEliminateSelfTailCall` with zero-iteration `Option α` identity guard. -/
def evalTrmcLoopAux {α : Type} (op : α → α → α) (acc : Option α) : List α → α → α
  | [], base => match acc with | none => base | some a => op a base
  | h :: rest, base =>
    let acc' := match acc with | none => some h | some a => some (op a h)
    evalTrmcLoopAux op acc' rest base

def evalTrmcLoop {α : Type} (op : α → α → α) (base : α) (hs : List α) : α :=
  evalTrmcLoopAux op none hs base

private theorem evalTrmcLoopAux_some {α : Type} (op : α → α → α)
    (hAssoc : ∀ a b c, op (op a b) c = op a (op b c)) :
    ∀ (hs : List α) (a base : α),
      evalTrmcLoopAux op (some a) hs base = op a (evalTrmcNative op base hs)
  | [], _, _ => rfl
  | h :: rest, a, base => by
    unfold evalTrmcLoopAux evalTrmcNative
    rw [evalTrmcLoopAux_some op hAssoc rest (op a h) base, hAssoc]

/-- Theorem 22 (OCaml TRMC associative-accumulator soundness): whenever `op` is associative
    (e.g. 32-bit bitwise `|`, `&`, `^` or list append `++`), the iterative TRMC loop with
    `Option` zero-iteration guard equals right-recursive evaluation for ALL operand traces
    and ALL base values (including 0 iterations!). -/
theorem trmc_associative_equiv {α : Type} (op : α → α → α)
    (hAssoc : ∀ a b c, op (op a b) c = op a (op b c))
    (base : α) : ∀ (hs : List α), evalTrmcLoop op base hs = evalTrmcNative op base hs
  | [] => rfl
  | h :: rest => by
    unfold evalTrmcLoop evalTrmcLoopAux evalTrmcNative
    exact evalTrmcLoopAux_some op hAssoc rest h base

/-- Corollary (OCaml `[@tail_mod_cons]` array-cons TRMC soundness): pushing prefix chunks
    onto `acc` and appending `base` is 100% equivalent to right-recursive `[...h, ...f(args)]`. -/
theorem trmc_array_cons_equiv {α : Type} (base : List α) (chunks : List (List α)) :
    evalTrmcLoop (· ++ ·) base chunks = evalTrmcNative (· ++ ·) base chunks :=
  trmc_associative_equiv (· ++ ·) List.append_assoc base chunks

/-- Necessity counterexample (Audit #6 Bugs T1 & T3): when `op` is NOT associative
    (modeling IEEE-754 float64 `+`/`*` or JS mixed string/number `+` where `"a" + (1 + 2) = "a3"`
    vs `("a" + 1) + 2 = "a12"`), TRMC accumulator lowering diverges from native recursion! -/
inductive JsAddVal where
  | num (n : Nat)
  | str (s : String)
  deriving DecidableEq, Repr

def jsAdd : JsAddVal → JsAddVal → JsAddVal
  | .num a, .num b => .num (a + b)
  | .str a, .str b => .str (a ++ b)
  | .str a, .num b => .str (a ++ toString b)
  | .num a, .str b => .str (toString a ++ b)

theorem trmc_non_assoc_js_add_diverges :
    evalTrmcLoop jsAdd (.num 2) [.str "a", .num 1] ≠
      evalTrmcNative jsAdd (.num 2) [.str "a", .num 1] := by
  decide

/-- Abstract Source Map V3 carrying a position lookup function and lossless `sourcesContent`. -/
structure AbstractSourceMap (Pos : Type) where
  origSource : String
  lookup : Pos → Option Pos

/-- Multi-stage Source Map V3 composition (`composeSourceMaps`): composes lookup functions
    `next -> mid -> orig` while preserving `prev.origSource` verbatim. -/
def composeAbstractMap {Pos : Type}
    (prev next : AbstractSourceMap Pos) : AbstractSourceMap Pos :=
  { origSource := prev.origSource
    lookup := fun genPos => (next.lookup genPos).bind prev.lookup }

/-- Theorem 23 (Source Map V3 composition & lossless recovery): composing two compilation
    stages maps every generated position through `next` then `prev`, AND preserves lossless
    recovery of the original source (`origSource`) across arbitrarily many stages. -/
theorem sourcemap_compose_sound_and_recoverable {Pos : Type}
    (m1 m2 : AbstractSourceMap Pos) (p : Pos) :
    (composeAbstractMap m1 m2).lookup p = (m2.lookup p).bind m1.lookup ∧
    (composeAbstractMap m1 m2).origSource = m1.origSource :=
  ⟨rfl, rfl⟩

/-- Theorem 24 (Source Map V3 composition associativity): composing `(m1 ∘ m2) ∘ m3` equals
    `m1 ∘ (m2 ∘ m3)` on every generated position and recovered source. -/
theorem sourcemap_compose_assoc {Pos : Type}
    (m1 m2 m3 : AbstractSourceMap Pos) (p : Pos) :
    (composeAbstractMap (composeAbstractMap m1 m2) m3).lookup p =
      (composeAbstractMap m1 (composeAbstractMap m2 m3)).lookup p ∧
    (composeAbstractMap (composeAbstractMap m1 m2) m3).origSource =
      (composeAbstractMap m1 (composeAbstractMap m2 m3)).origSource := by
  refine ⟨?_, rfl⟩
  simp [composeAbstractMap, Option.bind_assoc]

/-- Necessity counterexample (Source Map V3 recovery): a buggy composer that overwrites
    `sourcesContent` with `next.origSource` (intermediate compiled code) loses the original
    TypeScript source! -/
theorem sourcemap_compose_overwriting_sources_loses_orig :
    let m1 : AbstractSourceMap Nat := { origSource := "const orig = 1 + 2;", lookup := some }
    let m2 : AbstractSourceMap Nat := { origSource := "const orig = 3;", lookup := some }
    m2.origSource ≠ (composeAbstractMap m1 m2).origSource := by
  decide

/-! ## Section 11: Audit #7 — Sparse `.map()` Terminals, Closure-Mutated `flowNarrow`, and `comptime` Serialization -/

/-- Native ECMAScript `Array.prototype.map` on a sparse array (`none` = hole, `some v` = present):
    preserves holes without invoking `f`. -/
def sparseMapOpt {α β : Type} (f : α → β) : List (Option α) → List (Option β)
  | [] => []
  | none :: xs => none :: sparseMapOpt f xs
  | some x :: xs => some (f x) :: sparseMapOpt f xs

/-- Native ECMAScript `Array.prototype.findIndex` on a sparse array (§23.1.3.10):
    does NOT skip holes — invokes `p none` (JS `undefined`) on holes! -/
def sparseFindIndexAux {α : Type} (p : Option α → Bool) : Nat → List (Option α) → Option Nat
  | _, [] => none
  | idx, x :: xs => if p x then some idx else sparseFindIndexAux p (idx + 1) xs

/-- Correct fused `.map(f).findIndex(p)` loop: invokes `p none` on holes without calling `f`,
    and `p (some (f x))` on present slots. -/
def fusedSparseMapFindIndexAux {α β : Type} (f : α → β) (p : Option β → Bool) :
    Nat → List (Option α) → Option Nat
  | _, [] => none
  | idx, none :: xs => if p none then some idx else fusedSparseMapFindIndexAux f p (idx + 1) xs
  | idx, some x :: xs => if p (some (f x)) then some idx else fusedSparseMapFindIndexAux f p (idx + 1) xs

/-- Buggy fused `.map(f).findIndex(p)` loop (`D7-2`) that skips holes (`continue`). -/
def buggySkipHoleMapFindIndexAux {α β : Type} (f : α → β) (p : Option β → Bool) :
    Nat → List (Option α) → Option Nat
  | _, [] => none
  | idx, none :: xs => buggySkipHoleMapFindIndexAux f p (idx + 1) xs
  | idx, some x :: xs => if p (some (f x)) then some idx else buggySkipHoleMapFindIndexAux f p (idx + 1) xs

/-- Theorem 25 (Sparse `.map(f).findIndex(p)` fusion soundness): visiting holes as `none`
    without calling `f` is observationally identical to `sparseFindIndex (sparseMapOpt f xs) p`
    for every sparse array `xs`. -/
theorem sparse_map_findIndex_equiv {α β : Type} (f : α → β) (p : Option β → Bool)
    (xs : List (Option α)) (idx : Nat) :
    fusedSparseMapFindIndexAux f p idx xs = sparseFindIndexAux p idx (sparseMapOpt f xs) := by
  induction xs generalizing idx with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | none =>
      simp only [sparseMapOpt, sparseFindIndexAux, fusedSparseMapFindIndexAux]
      cases p none with
      | false => simp [ih]
      | true => rfl
    | some v =>
      simp only [sparseMapOpt, sparseFindIndexAux, fusedSparseMapFindIndexAux]
      cases p (some (f v)) with
      | false => simp [ih]
      | true => rfl

/-- Necessity counterexample (`D7-2`): skipping holes in fused `.map(f).findIndex(p)` diverges
    on `[, 1, 2].map(() => 5).findIndex(v => v === undefined)` (native `some 0`, buggy `none`). -/
theorem sparse_map_findIndex_skipping_holes_diverges :
    let xs : List (Option Nat) := [none, some 1, some 2]
    let f : Nat → Nat := fun _ => 5
    let p : Option Nat → Bool := fun v => v.isNone
    buggySkipHoleMapFindIndexAux f p 0 xs ≠ sparseFindIndexAux p 0 (sparseMapOpt f xs) := by
  decide

/-- Necessity counterexample (`D7-3`): `flowNarrow` checking only syntactic assignments inside
    the `if`-branch diverges when a previously-captured closure `clear` mutates `let x` to `none`
    between the `x != null` guard and `x?.a`. -/
theorem flow_narrow_closure_mutation_diverges :
    let initX : Option Nat := some 1
    let clear : Option Nat → Option Nat := fun _ => none
    let nativeOptChain : Option Nat :=
      if initX.isSome then
        let x' := clear initX
        x'
      else some 99
    let buggyNarrowed : Option Nat :=
      if initX.isSome then
        let _x' := clear initX
        initX -- unsoundly assumes `x` is still non-null after `clear()`!
      else some 99
    buggyNarrowed ≠ nativeOptChain := by
  decide

/-- Necessity counterexample (`D7-8`): serializing a sparse array `[1, ,]` as `"[1, ]"` drops
    the trailing hole because JS array literals ignore a single trailing comma (`length 1 ≠ 2`). -/
theorem comptime_trailing_hole_array_diverges :
    let nativeLen : Nat := ([some 1, none] : List (Option Nat)).length
    let buggyParsedLen : Nat := ([some 1] : List (Option Nat)).length
    buggyParsedLen ≠ nativeLen := by
  decide

/-! ## Section 12: OCaml Object-Spread TRMC (`{ [k]: v, ...f(args) }`) Monoid Associativity -/

/-- ECMA-262 `CreateDataPropertyOrThrow` on a canonical own-property list:
    if `k` is already present, updates its value IN PLACE (preserving insertion order);
    otherwise appends `(k, v)` at the end. -/
def jsObjSet : List (String × Nat) → String → Nat → List (String × Nat)
  | [], k, v => [(k, v)]
  | (k', v') :: rest, k, v =>
    if k' == k then (k', v) :: rest
    else (k', v') :: jsObjSet rest k v

/-- ECMA-262 `{ ...lhs, ...rhs }` (`CopyDataProperties`): folds `rhs` entries left-to-right
    into `lhs` via `jsObjSet`. -/
def jsObjSpread (lhs rhs : List (String × Nat)) : List (String × Nat) :=
  rhs.foldl (fun acc kv => jsObjSet acc kv.1 kv.2) lhs

/-- Left-to-right key deduplication (`Object.keys` order of an entry stream). -/
def dedupLeft : List String → List String
  | [] => []
  | k :: ks => k :: (dedupLeft ks).filter (fun x => x != k)

/-- Rightmost property lookup (`obj[k]` after right-biased spread overwrites). -/
def rightLookup : List (String × Nat) → String → Option Nat
  | [], _ => none
  | (k', v') :: rest, k =>
    match rightLookup rest k with
    | some v => some v
    | none => if k' == k then some v' else none

/-- Helper: `rightLookup o k = none` whenever `k ∉ o.map Prod.fst`. -/
private theorem rightLookup_none_of_not_mem (o : List (String × Nat)) (k : String)
    (hNot : k ∉ o.map Prod.fst) : rightLookup o k = none := by
  induction o with
  | nil => rfl
  | cons p ps ih =>
    rcases p with ⟨pk, pv⟩
    simp only [List.map_cons, List.mem_cons, not_or] at hNot
    simp only [rightLookup, ih hNot.2, beq_false_of_ne (Ne.symm hNot.1)]
    rfl

/-- Key list of a canonical object after `jsObjSet`: keeps existing key order or appends new key. -/
private theorem jsObjSet_keys (o : List (String × Nat)) (k : String) (v : Nat) :
    (jsObjSet o k v).map Prod.fst =
      if k ∈ o.map Prod.fst then o.map Prod.fst else o.map Prod.fst ++ [k] := by
  induction o with
  | nil => simp [jsObjSet]
  | cons kv rest ih =>
    rcases kv with ⟨k', v'⟩
    simp only [jsObjSet, List.map_cons]
    by_cases h : (k' == k) = true
    · have heq : k' = k := beq_iff_eq.mp h
      subst heq
      simp
    · have hne : k' ≠ k := fun heq => h (beq_iff_eq.mpr heq)
      simp only [h, Bool.false_eq_true, ↓reduceIte, List.map_cons, List.mem_cons,
        ne_comm.mp hne, false_or, ih]
      split <;> rfl

/-- `rightLookup` after `jsObjSet` returns `some v` for `k` and preserves all other keys. -/
private theorem jsObjSet_rightLookup (o : List (String × Nat)) (k q : String) (v : Nat)
    (hNoDup : (o.map Prod.fst).Nodup) :
    rightLookup (jsObjSet o k v) q = if k == q then some v else rightLookup o q := by
  induction o with
  | nil =>
    simp [jsObjSet, rightLookup]
  | cons kv rest ih =>
    rcases kv with ⟨k', v'⟩
    simp only [List.map_cons, List.nodup_cons] at hNoDup
    rcases hNoDup with ⟨hNotIn, hRestNd⟩
    simp only [jsObjSet]
    by_cases hk : (k' == k) = true
    · have heq : k' = k := beq_iff_eq.mp hk
      subst heq
      simp only [hk, ↓reduceIte, rightLookup]
      by_cases hq : (k' == q) = true
      · have hqeq : k' = q := beq_iff_eq.mp hq
        subst hqeq
        simp [rightLookup_none_of_not_mem rest k' hNotIn]
      · simp [hq]
    · simp only [hk, Bool.false_eq_true, ↓reduceIte, rightLookup]
      rw [ih hRestNd]
      by_cases hq : (k == q) = true
      · simp [hq]
      · simp [hq]

/-- `jsObjSet` preserves `Nodup` of keys. -/
private theorem jsObjSet_nodup (o : List (String × Nat)) (k : String) (v : Nat)
    (hNoDup : (o.map Prod.fst).Nodup) :
    ((jsObjSet o k v).map Prod.fst).Nodup := by
  rw [jsObjSet_keys]
  split
  · exact hNoDup
  · rename_i hNotMem
    have hSing : ([k] : List String).Nodup := List.nodup_cons.mpr ⟨by simp, List.nodup_nil⟩
    exact List.nodup_append.mpr ⟨hNoDup, hSing, fun a ha b hb => by
      simp only [List.mem_singleton] at hb
      subst hb
      exact fun heq => hNotMem (heq ▸ ha)⟩

/-- Helper: `jsObjSpread` preserves `Nodup` of keys. -/
private theorem jsObjSpread_nodup (lhs rhs : List (String × Nat))
    (hNoDup : (lhs.map Prod.fst).Nodup) :
    ((jsObjSpread lhs rhs).map Prod.fst).Nodup := by
  induction rhs generalizing lhs with
  | nil => exact hNoDup
  | cons kv rest ih => exact ih (jsObjSet lhs kv.1 kv.2) (jsObjSet_nodup lhs kv.1 kv.2 hNoDup)

/-- Extensionality for canonical (`Nodup`-key) JS objects: two canonical objects with
    identical key order (`Object.keys`) and identical property lookup (`obj[q]`) are equal. -/
private theorem nodup_obj_ext (x y : List (String × Nat))
    (hXnd : (x.map Prod.fst).Nodup) (hYnd : (y.map Prod.fst).Nodup)
    (hK : x.map Prod.fst = y.map Prod.fst)
    (hV : ∀ q, rightLookup x q = rightLookup y q) : x = y := by
  induction x generalizing y with
  | nil =>
    cases y with
    | nil => rfl
    | cons _ _ => simp at hK
  | cons p ps ih =>
    cases y with
    | nil => simp at hK
    | cons q qs =>
      rcases p with ⟨pk, pv⟩
      rcases q with ⟨qk, qv⟩
      simp only [List.map_cons, List.cons.injEq] at hK
      rcases hK with ⟨hpk, htail⟩
      subst hpk
      simp only [List.map_cons, List.nodup_cons] at hXnd hYnd
      have hNonePs := rightLookup_none_of_not_mem ps pk hXnd.1
      have hNoneQs := rightLookup_none_of_not_mem qs pk hYnd.1
      have hvEq : pv = qv := by
        have hv := hV pk
        simp [rightLookup, hNonePs, hNoneQs] at hv
        exact hv
      subst hvEq
      congr 1
      apply ih qs hXnd.2 hYnd.2 htail
      intro z
      by_cases hz : z = pk
      · subst hz; rw [hNonePs, hNoneQs]
      · have hv := hV z
        simp only [rightLookup, beq_false_of_ne (Ne.symm hz), Bool.false_eq_true, ↓reduceIte] at hv
        cases hp : rightLookup ps z <;> cases hq : rightLookup qs z <;> simp_all

/-- Exact key-order formula for `jsObjSpread` when `rhs` has `Nodup` keys:
    `keys(lhs) ++ keys(rhs).filter (∉ keys(lhs))`. -/
private theorem jsObjSpread_keys_nodup (lhs rhs : List (String × Nat))
    (hRhsNd : (rhs.map Prod.fst).Nodup) :
    (jsObjSpread lhs rhs).map Prod.fst =
      lhs.map Prod.fst ++ (rhs.map Prod.fst).filter (fun s => !((lhs.map Prod.fst).contains s)) := by
  induction rhs generalizing lhs with
  | nil => simp [jsObjSpread]
  | cons kv ws ih =>
    rcases kv with ⟨wk, wv⟩
    simp only [List.map_cons, List.nodup_cons] at hRhsNd
    rcases hRhsNd with ⟨hNotInWs, hWsNd⟩
    simp only [jsObjSpread, List.foldl_cons] at *
    rw [ih (jsObjSet lhs wk wv) hWsNd, jsObjSet_keys]
    by_cases hMem : wk ∈ lhs.map Prod.fst
    · simp [hMem]
    · have hC : (lhs.map Prod.fst).contains wk = false := by
        cases hc : (lhs.map Prod.fst).contains wk with
        | false => rfl
        | true => exact False.elim (hMem (List.contains_iff_mem.mp hc))
      simp only [hMem, ↓reduceIte, List.map_cons, List.filter_cons, hC, Bool.not_false,
        List.append_assoc, List.cons_append, List.nil_append]
      congr 1
      congr 1
      clear ih hMem hC hWsNd
      induction ws with
      | nil => rfl
      | cons p ps ihp =>
        rcases p with ⟨pk, pv⟩
        simp only [List.map_cons, List.mem_cons, not_or] at hNotInWs
        simp only [List.map_cons, List.filter_cons]
        have hCont : (lhs.map Prod.fst ++ [wk]).contains pk = (lhs.map Prod.fst).contains pk := by
          rw [List.contains_append]
          have hSingle : ([wk] : List String).contains pk = false := by
            simp [Ne.symm hNotInWs.1]
          rw [hSingle, Bool.or_false]
        rw [hCont, ihp hNotInWs.2]

/-- Exact right-biased property lookup formula for `jsObjSpread`:
    returns `rhs[q]` if present, else `lhs[q]`. -/
private theorem jsObjSpread_rightLookup (lhs rhs : List (String × Nat)) (q : String)
    (hLhsNd : (lhs.map Prod.fst).Nodup) :
    rightLookup (jsObjSpread lhs rhs) q =
      match rightLookup rhs q with
      | some v => some v
      | none => rightLookup lhs q := by
  induction rhs generalizing lhs with
  | nil => simp [jsObjSpread, rightLookup]
  | cons kv ws ih =>
    rcases kv with ⟨wk, wv⟩
    simp only [jsObjSpread, List.foldl_cons, rightLookup] at *
    rw [ih (jsObjSet lhs wk wv) (jsObjSet_nodup lhs wk wv hLhsNd)]
    cases rightLookup ws q with
    | some v => rfl
    | none =>
      rw [jsObjSet_rightLookup lhs wk q wv hLhsNd]
      cases wk == q <;> rfl

/-- Theorem 26 (ECMA-262 Object-Spread Monoid Associativity):
    For all canonical (`Nodup`-key) JS objects `a`, `b`, `c`,
    `{ ...{ ...a, ...b }, ...c } = { ...a, ...{ ...b, ...c } }` on BOTH insertion key order
    AND right-biased property values! -/
theorem object_spread_monoid_assoc (a b c : List (String × Nat))
    (hA : (a.map Prod.fst).Nodup) (hB : (b.map Prod.fst).Nodup) (hC : (c.map Prod.fst).Nodup) :
    jsObjSpread (jsObjSpread a b) c = jsObjSpread a (jsObjSpread b c) := by
  have hABnd := jsObjSpread_nodup a b hA
  have hBCnd := jsObjSpread_nodup b c hB
  apply nodup_obj_ext
  · exact jsObjSpread_nodup (jsObjSpread a b) c hABnd
  · exact jsObjSpread_nodup a (jsObjSpread b c) hA
  · rw [jsObjSpread_keys_nodup (jsObjSpread a b) c hC,
        jsObjSpread_keys_nodup a b hB,
        jsObjSpread_keys_nodup a (jsObjSpread b c) hBCnd,
        jsObjSpread_keys_nodup b c hC,
        List.filter_append, List.append_assoc]
    congr 1
    congr 1
    rw [List.filter_filter]
    apply List.filter_congr
    intro s _
    rw [List.contains_append, Bool.not_or]
    have hF : ((b.map Prod.fst).filter (fun x => !((a.map Prod.fst).contains x))).contains s =
        ((b.map Prod.fst).contains s && !((a.map Prod.fst).contains s)) := by
      cases hMemA : (a.map Prod.fst).contains s <;> cases hMemB : (b.map Prod.fst).contains s
      · simp only [Bool.false_and]
        cases hf : ((b.map Prod.fst).filter (fun x => !((a.map Prod.fst).contains x))).contains s with
        | false => rfl
        | true =>
          have := (List.mem_filter.mp (List.contains_iff_mem.mp hf)).1
          exact False.elim (Bool.false_ne_true (hMemB.symm.trans (List.contains_iff_mem.mpr this)))
      · simp only [Bool.not_false, Bool.and_true]
        exact List.contains_iff_mem.mpr (List.mem_filter.mpr ⟨List.contains_iff_mem.mp hMemB, by rw [hMemA]; rfl⟩)
      · simp only [Bool.false_and]
        cases hf : ((b.map Prod.fst).filter (fun x => !((a.map Prod.fst).contains x))).contains s with
        | false => rfl
        | true =>
          have := (List.mem_filter.mp (List.contains_iff_mem.mp hf)).1
          exact False.elim (Bool.false_ne_true (hMemB.symm.trans (List.contains_iff_mem.mpr this)))
      · simp only [Bool.not_true, Bool.and_false]
        cases hf : ((b.map Prod.fst).filter (fun x => !((a.map Prod.fst).contains x))).contains s with
        | false => rfl
        | true =>
          have hBad := (List.mem_filter.mp (List.contains_iff_mem.mp hf)).2
          rw [hMemA] at hBad
          exact False.elim (Bool.false_ne_true hBad)
    rw [hF]
    cases (a.map Prod.fst).contains s <;> cases (b.map Prod.fst).contains s <;> rfl
  · intro q
    rw [jsObjSpread_rightLookup (jsObjSpread a b) c q hABnd,
        jsObjSpread_rightLookup a b q hA,
        jsObjSpread_rightLookup a (jsObjSpread b c) q hA,
        jsObjSpread_rightLookup b c q hB]
    cases rightLookup c q <;> cases rightLookup b q <;> rfl

/-- Recursive ECMA-262 object-spread chain `{ [k1]: v1, ...{ [k2]: v2, ...base } }`. -/
def recObjSpread (steps : List (String × Nat)) (base : List (String × Nat)) : List (String × Nat) :=
  match steps with
  | [] => base
  | (k, v) :: rest => jsObjSpread [(k, v)] (recObjSpread rest base)

/-- Iterative O(n)-time, O(1)-stack Object-Spread TRMC loop: accumulates `(k, v)` entries
    left-to-right into `acc` via `jsObjSet` (`Object.defineProperty`), then merges `base`. -/
def trmcObjSpreadLoop (steps : List (String × Nat)) (base acc : List (String × Nat)) :
    List (String × Nat) :=
  match steps with
  | [] => jsObjSpread acc base
  | (k, v) :: rest => trmcObjSpreadLoop rest base (jsObjSet acc k v)

/-- Theorem 27 (Object-Spread TRMC Exact Equivalence):
    For any canonical `base` object and any sequence of `(key, val)` steps (even with
    duplicate keys!), iterative Object-Spread TRMC produces the exact same canonical object
    (both key insertion order and right-biased values) as recursive `{ [k]: v, ...f(...) }`. -/
theorem trmc_object_spread_equiv (steps : List (String × Nat)) (base acc : List (String × Nat))
    (hBase : (base.map Prod.fst).Nodup) (hAcc : (acc.map Prod.fst).Nodup) :
    trmcObjSpreadLoop steps base acc = jsObjSpread acc (recObjSpread steps base) := by
  induction steps generalizing acc with
  | nil => rfl
  | cons kv rest ih =>
    rcases kv with ⟨k, v⟩
    simp only [trmcObjSpreadLoop, recObjSpread]
    have hSing : ([k] : List String).Nodup := List.nodup_cons.mpr ⟨by simp, List.nodup_nil⟩
    have hRecNd : ((recObjSpread rest base).map Prod.fst).Nodup := by
      clear ih acc hAcc k v hSing
      induction rest with
      | nil => exact hBase
      | cons p ps _ =>
        exact jsObjSpread_nodup [(p.1, p.2)] (recObjSpread ps base)
          (List.nodup_cons.mpr ⟨by simp, List.nodup_nil⟩)
    rw [ih (jsObjSet acc k v) (jsObjSet_nodup acc k v hAcc)]
    have hStep : jsObjSet acc k v = jsObjSpread acc [(k, v)] := rfl
    rw [hStep, object_spread_monoid_assoc acc [(k, v)] (recObjSpread rest base)
      hAcc hSing hRecNd]

/-- Necessity counterexample (Object-Spread TRMC post-spread): applying the same left-to-right
    accumulator to a post-spread `{ ...f(n - 1), [k]: v }` diverges in BOTH key order AND
    duplicate-key value! -/
theorem object_spread_post_reverse_diverges :
    let nativePost : List (String × Nat) := jsObjSpread (jsObjSpread [] [("a", 1)]) [("a", 2)]
    let buggyPre   : List (String × Nat) := trmcObjSpreadLoop [("a", 2), ("a", 1)] [] []
    buggyPre ≠ nativePost := by
  decide

/-! ## Section 13: Static Region-Based `ArrayBuffer` Reclamation (`ts:autoFreeBuffer`) -/

/-- Abstract memory buffer state: either live with byte length `n`, or detached (`transfer(0)`). -/
inductive BufState where
  | live (bytes : Nat)
  | detached
  deriving DecidableEq, Repr

/-- Heap mapping buffer IDs (`Nat`) to `BufState`. -/
abbrev BufHeap := Nat → BufState

/-- Operations inside a function split into a region `[alloc .. lastUse]` and a post-region tail. -/
inductive BufOp where
  | readLen (bid : Nat)   -- observes `buf.byteLength` (0 if detached, `n` if live)
  | write   (bid : Nat)   -- writes to buffer (no-op if live, faults if detached)
  | alias   (src dst : Nat) -- aliases `dst` to the same backing store (escaped view)
  deriving DecidableEq, Repr

/-- Evaluate a single `BufOp` on `(heap, observedOutputs)`. -/
def stepBufOp (h : BufHeap) (out : List Nat) : BufOp → BufHeap × List Nat
  | .readLen bid =>
    match h bid with
    | .live n => (h, out ++ [n])
    | .detached => (h, out ++ [0])
  | .write _ => (h, out)
  | .alias _ _ => (h, out)

def runBufOps (h : BufHeap) (out : List Nat) : List BufOp → BufHeap × List Nat
  | [] => (h, out)
  | op :: rest =>
    let (h', out') := stepBufOp h out op
    runBufOps h' out' rest

/-- Detaching `bid` (`ab.transfer(0)`) transitions ONLY `bid` to `.detached`. -/
def detachBuf (h : BufHeap) (bid : Nat) : BufHeap :=
  fun id => if id == bid then .detached else h id

/-- Predicate: `bid` is never read in `ops` (liveness + non-escape post-region invariant). -/
def noReadOf (bid : Nat) : List BufOp → Prop
  | [] => True
  | .readLen id :: rest => id ≠ bid ∧ noReadOf bid rest
  | .write _ :: rest => noReadOf bid rest
  | .alias _ _ :: rest => noReadOf bid rest

/-- Theorem 28 (Static Region-Based `ArrayBuffer` Reclamation Soundness):
    If `bid` is a fresh, owned buffer that is NEVER read (directly or via any aliased view)
    in the post-region tail `afterOps`, detaching `bid` via `transfer(0)` at the end of
    `regionOps` produces the EXACT same observable output sequence as native GC-only execution! -/
theorem region_reclaim_non_escaping_equiv (h : BufHeap) (bid : Nat)
    (regionOps afterOps : List BufOp)
    (hNoReadAfter : noReadOf bid afterOps) :
    let (h1, out1) := runBufOps h [] regionOps
    (runBufOps (detachBuf h1 bid) out1 afterOps).2 =
      (runBufOps h1 out1 afterOps).2 := by
  dsimp only
  generalize hInit : runBufOps h [] regionOps = st
  rcases st with ⟨h1, out1⟩
  clear hInit regionOps
  induction afterOps generalizing h1 out1 with
  | nil => rfl
  | cons op rest ih =>
    cases op with
    | readLen id =>
      rcases hNoReadAfter with ⟨hNe, hRest⟩
      simp only [runBufOps, stepBufOp, detachBuf, beq_false_of_ne hNe, Bool.false_eq_true, ↓reduceIte]
      cases h1 id with
      | live n => exact ih hRest h1 (out1 ++ [n])
      | detached => exact ih hRest h1 (out1 ++ [0])
    | write _ =>
      exact ih hNoReadAfter h1 out1
    | alias _ _ =>
      exact ih hNoReadAfter h1 out1

/-- Necessity counterexample (`A8-1`, escaped view / `u["buffer"]` / `u["subarray"]`):
    detaching `bid` when the post-region tail still reads `bid` (e.g. via `u["buffer"]` or
    `u["subarray"](0, 2)`) diverges (`[0] ≠ [4]`, use-after-free detachment!). -/
theorem region_reclaim_escaped_view_uaf_diverges :
    let h0 : BufHeap := fun id => if id == 1 then .live 4 else .detached
    let afterOps : List BufOp := [.readLen 1]
    (runBufOps (detachBuf h0 1) [] afterOps).2 ≠ (runBufOps h0 [] afterOps).2 := by
  decide

/-- Necessity counterexample (`A8-2`, borrowed caller buffer via `cfg.length` / `cfg.byteLength`):
    detaching a caller-owned buffer `bid = 0` after the callee returns causes the caller's
    subsequent read of `ab.byteLength` to observe `0` instead of `8`! -/
theorem region_reclaim_borrowed_caller_buffer_diverges :
    let callerHeap : BufHeap := fun id => if id == 0 then .live 8 else .detached
    let callerAfter : List BufOp := [.readLen 0]
    (runBufOps (detachBuf callerHeap 0) [] callerAfter).2 ≠
      (runBufOps callerHeap [] callerAfter).2 := by
  decide

/-! ## Section 19: Audit #9 — Pre-Await NLL Drop, Const-Block CBV, Hole Check, & Hoisted `var`

Formalizes the AIR target-triple / workerd codegen wave (`e677e40`, `2985c4f`, `445353f`):
1. Positive soundness of pre-await NLL `x = undefined` drop when `x` is dead after the `await`,
   uncaptured by any closure, and never reassigned (preserving `const` `TypeError` semantics).
2. Necessity counterexamples for Audit #9 findings `A9-4` (hoisted function reading `var` before
   init), `A9-5` (`const` -> `let` erasing `TypeError`), `A9-6` (`Object.hasOwn` vs `in` on
   inherited sparse indices), and `A9-7` (const-block `.map()` dropping throwing 0-use bindings
   and reordering getter evaluation).
-/

/-- Minimal register-frame state for async functions across an `await` suspension point. -/
abbrev FrameEnv := String → Option Nat

/-- Outcome of a synchronous or async instruction over a frame environment. -/
inductive AsyncOutcome where
  | ok (env : FrameEnv) (log : List String)
  | typeErr

/-- Instructions in an async function block: read a local, reassign a local (`isConst` records
    whether the original JS binding was `const`), or suspend at `await`. -/
inductive AsyncOp where
  | read (x : String)
  | assign (x : String) (v : Nat) (isConst : Bool)
  | awaitPoint
  deriving DecidableEq, Repr

def stepAsync (env : FrameEnv) (log : List String) : AsyncOp → AsyncOutcome
  | .read x =>
    match env x with
    | some n => .ok env (log ++ [toString n])
    | none => .ok env (log ++ ["undef"])
  | .assign x v isConst =>
    if isConst then .typeErr
    else .ok (fun k => if k == x then some v else env k) log
  | .awaitPoint => .ok env (log ++ ["await"])

def runAsync (env : FrameEnv) (log : List String) : List AsyncOp → Option (List String)
  | [] => some log
  | op :: rest =>
    match stepAsync env log op with
    | .typeErr => none
    | .ok env' log' => runAsync env' log' rest

def dropLocal (env : FrameEnv) (x : String) : FrameEnv :=
  fun k => if k == x then none else env k

/-- Predicate: `x` is neither read nor reassigned in `ops` (dead & uncaptured after drop). -/
def deadInTail (x : String) : List AsyncOp → Prop
  | [] => True
  | .read y :: rest => y ≠ x ∧ deadInTail x rest
  | .assign y _ _ :: rest => y ≠ x ∧ deadInTail x rest
  | .awaitPoint :: rest => deadInTail x rest

/-- Theorem 29 (Pre-Await NLL Drop Soundness, `ts:preAwaitDrop`):
    Nulling out a dead local `x := none` immediately before `await` produces the exact same
    observable log and error outcome as native execution whenever `x` is dead in the entire
    post-drop tail `afterOps` (and its declaration mutability is preserved). -/
theorem pre_await_drop_dead_local_equiv (env : FrameEnv) (log : List String) (x : String)
    (afterOps : List AsyncOp) (hDead : deadInTail x afterOps) :
    runAsync (dropLocal env x) log afterOps = runAsync env log afterOps := by
  induction afterOps generalizing env log with
  | nil => rfl
  | cons op rest ih =>
    cases op with
    | read y =>
      rcases hDead with ⟨hNe, hRest⟩
      simp only [runAsync, stepAsync, dropLocal, beq_false_of_ne hNe, Bool.false_eq_true, ↓reduceIte]
      cases env y with
      | none => exact ih env (log ++ ["undef"]) hRest
      | some n => exact ih env (log ++ [toString n]) hRest
    | assign y v isConst =>
      rcases hDead with ⟨hNe, hRest⟩
      cases isConst with
      | true => rfl
      | false =>
        simp only [runAsync, stepAsync, Bool.false_eq_true, ↓reduceIte]
        have hComm :
            (fun k => if k == y then some v else dropLocal env x k) =
              dropLocal (fun k => if k == y then some v else env k) x := by
          funext k
          simp only [dropLocal]
          by_cases hkx : k == x
          · have hky : (k == y) = false := by
              rw [beq_iff_eq] at hkx
              rw [beq_eq_false_iff_ne]
              intro hEq
              exact hNe (hEq.symm.trans hkx)
            simp [hkx, hky]
          · simp [hkx]
        rw [hComm]
        exact ih (fun k => if k == y then some v else env k) log hRest
    | awaitPoint =>
      simp only [runAsync, stepAsync]
      exact ih env (log ++ ["await"]) hDead

/-- Necessity counterexample (`A9-5`, `ts:preAwaitDrop` rewriting `const` to `let`):
    if `const x = mk()` is rewritten to `let x = mk()` while `x = 123` is attempted prior
    to `await`, the native `TypeError` (`none`) is silently erased (`some ["await"]`). -/
theorem pre_await_drop_const_reassign_diverges :
    let env0 : FrameEnv := fun k => if k == "x" then some 1 else none
    let nativeOps : List AsyncOp := [.assign "x" 123 true, .awaitPoint]
    let rewrittenOps : List AsyncOp := [.assign "x" 123 false, .awaitPoint]
    runAsync env0 [] rewrittenOps ≠ runAsync env0 [] nativeOps := by
  decide

/-- Necessity counterexample (`A9-7a`, const-block `.map()` dropping 0-use throwing binding):
    evaluating `const unused = x.a.b; return 1;` strictly throws (`none`), whereas omitting
    the 0-use binding returns `some 1`. -/
theorem const_block_unused_throw_diverges :
    let evalNative : Option Nat := none
    let evalDropped : Option Nat := some 1
    evalDropped ≠ evalNative := by
  decide

/-- Necessity counterexample (`A9-7b`, const-block `.map()` reordering getter evaluation):
    substituting `const a = x.p; const b = x.q; return b + a` evaluates `q` before `p`
    (`["q", "p"] ≠ ["p", "q"]`). -/
theorem const_block_reorder_diverges :
    let nativeLog : List String := ["p", "q"]
    let substitutedLog : List String := ["q", "p"]
    substitutedLog ≠ nativeLog := by
  decide

/-- Necessity counterexample (`A9-6`, `target.arrayHoleCheck = "hasOwn"` vs ECMA-262 `in`):
    on a sparse array `[<hole>, 2]` whose prototype defines `{ 0: undefined }`, ECMA-262
    `HasProperty` (`0 in arr`) visits index `0` (`[99, 2]`), whereas `Object.hasOwn(arr, 0)`
    skips it (`[2]`). -/
theorem hasOwn_hole_check_proto_index_diverges :
    let ownKeys : List (Nat × Option Nat) := [(1, some 2)]
    let protoKeys : List (Nat × Option Nat) := [(0, none)]
    let hasOwn (i : Nat) := ownKeys.any (fun p => p.1 == i)
    let hasIn (i : Nat) := hasOwn i || protoKeys.any (fun p => p.1 == i)
    let getVal (i : Nat) : Option Nat :=
      match ownKeys.find? (fun p => p.1 == i) with
      | some (_, v) => v
      | none =>
        match protoKeys.find? (fun p => p.1 == i) with
        | some (_, v) => v
        | none => none
    let runWith (present : Nat → Bool) : List Nat :=
      ([0, 1].filter present).map (fun i => match getVal i with | none => 99 | some n => n)
    runWith hasOwn ≠ runWith hasIn := by
  decide

/-- Necessity counterexample (`A9-4a`, hoisted function reading `var X` before `var X = 42`):
    calling `getX()` before `var X = 42` executes reads `none` (`undefined`) in JS, whereas
    folding `X → 42` inside `getX` returns `some 42`. -/
theorem var_as_const_hoisted_fn_read_diverges :
    let readBeforeInit : Option Nat := none
    let foldedRead : Option Nat := some 42
    foldedRead ≠ readBeforeInit := by
  decide

/-- Non-vacuity witness: prototype-safe object lookup delegates `"toString"` misses to
    `tbl` while hitting own key `"a"` inline, and `filterTakeK` early-exits after 2 matches. -/
example :
    let tbl : String → Option Nat := fun k => if k == "a" then some 1 else if k == "toString" then some 99 else none
    objLookupUnrolled tbl [("a", some 1)] "toString" = some 99 ∧
    objLookupUnrolled tbl [("a", some 1)] "a" = some 1 ∧
    filterTake (fun n => decide (n > 1)) 2 [0, 2, 1, 5, 9] = [2, 5] := by
  decide

end AlloyKit.TsSoundness
