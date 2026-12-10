/-
  Mechanized soundness proofs for AlloyKit's Zero-eval Effect Schema v4
  optimizations (`packages/alloykit-effect/src/schema-v4.ts`):
    1. `rejectsUndefined_sound`: if `rejectsUndefined s = true`, then
       `evalSchema s .undef = false`.
    2. `key_check_elision_sound`: for any required object property `k` whose
       field schema satisfies `rejectsUndefined s = true`, omitting the
       JavaScript `"k" in obj` property-presence check is observationally
       equivalent to checking `("k" in obj) && evalSchema s (lookup obj k)`.
    3. `discriminated_union_hints_sound`: for a discriminated union switched
       on literal tag key `d`, checking the outer object guard and `obj[d]`
       once in the `switch` dispatch is equivalent to checking every branch
       sequentially (justifying `ObjectEmitHints { skipObjectCheck, knownDisc }`).
-/

namespace AlloyKit.SchemaElision

abbrev Key := Nat
abbrev Tag := Nat

/-- Core JavaScript value universe modeled by `schema-v4.ts`. -/
inductive JsVal where
  | undef
  | nul
  | bool (b : Bool)
  | num (n : Nat)
  | str (s : Tag)
  | obj (fields : List (Key × JsVal))
  | arr (items : List JsVal)
  deriving Repr

/-- JavaScript property lookup `o[k]`: missing key yields `undefined`. -/
def lookupKey (fields : List (Key × JsVal)) (k : Key) : JsVal :=
  match fields.find? (fun p => p.1 == k) with
  | some (_, v) => v
  | none => .undef

/-- JavaScript `k in o` presence check. -/
def hasKey (fields : List (Key × JsVal)) (k : Key) : Bool :=
  fields.any (fun p => p.1 == k)

theorem lookupKey_of_not_hasKey (fields : List (Key × JsVal)) (k : Key)
    (h : hasKey fields k = false) :
    lookupKey fields k = .undef := by
  induction fields with
  | nil => rfl
  | cons hd tl ih =>
    simp only [hasKey, List.any_cons, Bool.or_eq_false_iff] at h
    simp only [lookupKey, List.find?_cons, h.1]
    exact ih h.2

/-- Core Effect Schema v4 AST modeled by `schema-v4.ts`. -/
inductive SchemaAst where
  | string
  | number
  | boolean
  | litStr (t : Tag)
  | undef
  | any
  | union (left right : SchemaAst)
  | struct (fields : List (Key × SchemaAst))
  deriving Repr

/-- Conservative static predicate matching `rejectsUndefined(ast)` in `schema-v4.ts`. -/
def rejectsUndefined : SchemaAst → Bool
  | .string => true
  | .number => true
  | .boolean => true
  | .litStr _ => true
  | .undef => false
  | .any => false
  | .union l r => rejectsUndefined l && rejectsUndefined r
  | .struct _ => true

mutual
  /-- Reference semantics of a Schema validator (with explicit `hasKey` on every struct field). -/
  def checkFieldsRef (objFields : List (Key × JsVal)) : List (Key × SchemaAst) → Bool
    | [] => true
    | (k, s) :: rest =>
      hasKey objFields k && checkRef s (lookupKey objFields k) && checkFieldsRef objFields rest

  def checkRef : SchemaAst → JsVal → Bool
    | .string, .str _ => true
    | .string, _ => false
    | .number, .num _ => true
    | .number, _ => false
    | .boolean, .bool _ => true
    | .boolean, _ => false
    | .litStr t, .str t' => t == t'
    | .litStr _, _ => false
    | .undef, .undef => true
    | .undef, _ => false
    | .any, _ => true
    | .union l r, v => checkRef l v || checkRef r v
    | .struct reqFields, .obj objFields => checkFieldsRef objFields reqFields
    | .struct _, _ => false
end

/-- Optimized field check matching `schema-v4.ts`: elides `hasKey` whenever `rejectsUndefined s`. -/
def checkFieldOpt (objFields : List (Key × JsVal)) (k : Key) (s : SchemaAst) : Bool :=
  if rejectsUndefined s then
    checkRef s (lookupKey objFields k)
  else
    hasKey objFields k && checkRef s (lookupKey objFields k)

/-- Theorem 1: `rejectsUndefined` soundly guarantees `checkRef s .undef = false`. -/
theorem rejectsUndefined_sound :
    ∀ (s : SchemaAst), rejectsUndefined s = true → checkRef s .undef = false
  | .string, _ => rfl
  | .number, _ => rfl
  | .boolean, _ => rfl
  | .litStr _, _ => rfl
  | .undef, h => by cases h
  | .any, h => by cases h
  | .struct _, _ => rfl
  | .union l r, h => by
    simp only [rejectsUndefined, Bool.and_eq_true] at h
    simp [checkRef, rejectsUndefined_sound l h.1, rejectsUndefined_sound r h.2]

/-- Theorem 2: Eliding `k in obj` when `rejectsUndefined s = true` is 100% equivalent. -/
theorem key_check_elision_sound (objFields : List (Key × JsVal)) (k : Key) (s : SchemaAst) :
    checkFieldOpt objFields k s = (hasKey objFields k && checkRef s (lookupKey objFields k)) := by
  unfold checkFieldOpt
  cases hrej : rejectsUndefined s with
  | false => rfl
  | true =>
    cases hhas : hasKey objFields k with
    | true => simp
    | false =>
      have hundef := lookupKey_of_not_hasKey objFields k hhas
      rw [hundef, rejectsUndefined_sound s hrej]
      rfl

/-- Theorem 3: Discriminated union dispatch with `ObjectEmitHints`.
    If an object has discriminator key `discKey` equal to literal `tag`,
    then checking the remaining fields (skipping outer object check & `discKey` check)
    is equivalent to checking the full struct schema. -/
theorem discriminated_union_hints_sound
    (objFields : List (Key × JsVal)) (discKey : Key) (tag : Tag)
    (restFields : List (Key × SchemaAst))
    (hDisc : lookupKey objFields discKey = .str tag) :
    checkRef (.struct ((discKey, .litStr tag) :: restFields)) (.obj objFields)
      = checkFieldsRef objFields restFields := by
  have hhas : hasKey objFields discKey = true := by
    cases hh : hasKey objFields discKey with
    | true => rfl
    | false =>
      have hu := lookupKey_of_not_hasKey objFields discKey hh
      rw [hu] at hDisc
      cases hDisc
  simp [checkRef, checkFieldsRef, hhas, hDisc]

/-! ## Adversarial Non-Vacuity Witnesses & Necessity Counterexamples -/

/-- Non-vacuity witness: `rejectsUndefined .string = true`, so `checkFieldOpt` elides the
    `hasKey` check on a missing `"name"` field while still rejecting `[]` identically to
    `hasKey && checkRef`. -/
example :
    rejectsUndefined .string = true ∧
    checkFieldOpt [] 1 .string = false ∧
    checkFieldOpt [(1, .str 7)] 1 .string = true := by
  decide

/-- Necessity counterexample: eliding the `hasKey` check on a field whose schema accepts
    `undefined` (`.undef` or `.any`) unsoundly accepts an object missing key `2`! -/
theorem buggy_key_elision_on_undef_accepting_schema_diverges :
    ∃ (objFields : List (Key × JsVal)) (k : Key) (s : SchemaAst),
      rejectsUndefined s = false ∧
      checkRef s (lookupKey objFields k) ≠ (hasKey objFields k && checkRef s (lookupKey objFields k)) := by
  refine ⟨[], 2, .undef, rfl, ?_⟩
  decide

end AlloyKit.SchemaElision
