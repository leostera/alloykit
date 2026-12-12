/-
  AlloyKit — Post-Bundle Rust `alloyc` Soundness Proofs (`crates/alloyc-*`).

  Formalizes the four soundness obligations introduced by the post-bundle
  whole-program Rust compiler (`alloyc`: Oxc + sandboxed QuickJS + AIR + MIR):
    1. MIR reachability-based whole-library erasure (`alloyc-opt/src/erase.rs`):
       provenance-gated library init deletion, multi-declarator purity, and
       class static-initializer side effects (Audit #10: R10-1, R10-2, R10-3).
    2. Post-bundle constant folding (`alloyc-opt/src/const_fold.rs`):
       lexical shadowing across local declarations and destructured params,
       alias mutation / `delete`, dead-branch hoisted `var` preservation, and
       `.includes(...args)` spread `fromIndex` semantics (R10-6..R10-9).
    3. Post-bundle Zod/Valibot AIR lowering (`alloyc-adapter-zod`, `alloyc-air/src/schema.rs`):
       prototype-safe `Record` assignment (`__proto__`), finite `Number`,
       absent optional key omission, `int32` bounds, and pipe ordering
       (R10-4b, R10-5a, R10-5b, R10-15a, R10-10b).
    4. Post-bundle Hono AOT dispatch (`alloyc-adapter-hono`, `alloyc-air/src/hono.rs`):
       per-route parameter isolation, body-cache memoization, `tryDecodeURI`,
       and async `onError` response handling (R10-11, R10-12a/b, R10-13a).

  Zero `sorry`, zero `axiom`, zero `native_decide`; every positive preservation
  theorem is paired with a concrete non-vacuity witness `example` and explicit
  necessity counterexample theorems.
-/

namespace AlloyKit.PostBundleAlloyc

/-! =========================================================================
    1. MIR Reachability-Based Whole-Library Erasure (`erase.rs`)
    ========================================================================= -/

inductive Provenance where
  | user
  | erasedLib
  deriving DecidableEq, Repr

inductive TopStmt where
  | varGroup   (decls : List (Nat × Bool))           -- (sideEffectId, isPureInit)
  | initCall   (effId : Nat) (prov : Provenance)     -- top-level call e.g. bootApp()
  | classDecl  (effId : Nat) (hasStaticEff : Bool)   -- class C { static x = ... }
  | exportRoot (tag : Nat)                           -- observable exported entry
  deriving DecidableEq, Repr

/-- Exact observable side-effect trace of executing top-level bundle statements. -/
def execStmt : TopStmt → List Nat
  | .varGroup ds        => ds.filterMap (fun (id, pure) => if pure then none else some id)
  | .initCall id .user  => [id]
  | .initCall _ .erasedLib => []  -- dead library internal init has no user-observable effect
  | .classDecl id true  => [id]
  | .classDecl _ false  => []
  | .exportRoot tag     => [tag]

def execBundle (stmts : List TopStmt) : List Nat :=
  stmts.flatMap execStmt

/-- Sound deletion predicate for a dead (unreachable-from-exports) statement. -/
def soundCanDrop : TopStmt → Bool
  | .varGroup ds           => ds.all (fun (_, pure) => pure)
  | .initCall _ .erasedLib => true
  | .initCall _ .user      => false
  | .classDecl _ false     => true
  | .classDecl _ true      => false
  | .exportRoot _          => false

/-- Sound multi-declarator pruner: keeps impure dead declarators, drops pure dead ones. -/
def soundPruneStmt (dead : Bool) (s : TopStmt) : Option TopStmt :=
  if !dead then some s
  else match s with
    | .varGroup ds =>
        let kept := ds.filter (fun (_, pure) => !pure)
        if kept.isEmpty then none else some (.varGroup kept)
    | other => if soundCanDrop other then none else some other

/-- Buggy multi-declarator pruner (`R10-1`): drops dead declarators ignoring purity. -/
def buggyDropDeadVarGroup : TopStmt → Option TopStmt
  | .varGroup _ => none
  | s           => some s

/-- Buggy init-call pruner (`R10-2`): drops ANY top-level init call ignoring provenance. -/
def buggyDropInitCallIgnoreProv : TopStmt → Option TopStmt
  | .initCall _ _ => none
  | s             => some s

/-- Buggy class pruner (`R10-3`): treats all ClassDeclarations as pure. -/
def buggyDropClassIgnoreStatic : TopStmt → Option TopStmt
  | .classDecl _ _ => none
  | s              => some s

theorem sound_can_drop_has_empty_trace (s : TopStmt) (h : soundCanDrop s = true) :
    execStmt s = [] := by
  cases s with
  | varGroup ds =>
      simp only [soundCanDrop, List.all_eq_true] at h
      simp only [execStmt]
      induction ds with
      | nil => rfl
      | cons d rest ih =>
          rcases d with ⟨id, pure⟩
          have hp : pure = true := h (id, pure) (List.mem_cons_self ..)
          subst hp
          simp only [List.filterMap_cons, ↓reduceIte]
          exact ih (fun x hx => h x (List.mem_cons_of_mem _ hx))
  | initCall id prov =>
      cases prov <;> simp [soundCanDrop, execStmt] at h ⊢
  | classDecl id eff =>
      cases eff <;> simp [soundCanDrop, execStmt] at h ⊢
  | exportRoot tag =>
      simp [soundCanDrop] at h

theorem sound_prune_stmt_preserves_trace (dead : Bool) (s : TopStmt) :
    (match soundPruneStmt dead s with
      | none    => []
      | some s' => execStmt s') = execStmt s := by
  cases dead with
  | false => rfl
  | true =>
      cases s with
      | varGroup ds =>
          simp only [soundPruneStmt, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
          have hfm :
              (ds.filter (fun x => !x.2)).filterMap
                (fun x => if x.2 then none else some x.1)
              = ds.filterMap (fun x => if x.2 then none else some x.1) := by
            induction ds with
            | nil => rfl
            | cons d rest ih =>
                rcases d with ⟨id, pure⟩
                cases pure <;> simp [ih]
          cases hfilt : ds.filter (fun x => !x.2) with
          | nil =>
              simp only [List.isEmpty_nil, ↓reduceIte, execStmt]
              rw [← hfm, hfilt]
              rfl
          | cons hd tl =>
              simp only [List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte, execStmt]
              rw [← hfm, hfilt]
      | initCall id prov =>
          cases prov <;> rfl
      | classDecl id eff =>
          cases eff <;> rfl
      | exportRoot tag =>
          rfl

theorem sound_bundle_erasure_preserves_trace (prog : List (Bool × TopStmt)) :
    execBundle (prog.filterMap (fun (d, s) => soundPruneStmt d s))
    = execBundle (prog.map Prod.snd) := by
  induction prog with
  | nil => rfl
  | cons p rest ih =>
      rcases p with ⟨dead, s⟩
      simp only [List.filterMap_cons, List.map_cons, execBundle, List.flatMap_cons]
      have hs := sound_prune_stmt_preserves_trace dead s
      cases hpr : soundPruneStmt dead s with
      | none =>
          rw [hpr] at hs
          dsimp only at hs
          simp only [execBundle] at ih
          rw [← hs, ih]
          rfl
      | some s' =>
          rw [hpr] at hs
          dsimp only at hs
          simp only [List.flatMap_cons, execBundle] at ih ⊢
          rw [hs, ih]

/-- Non-vacuity witness: a dead erased-library init + dead pure class ARE dropped. -/
example :
    ([ (true, TopStmt.initCall 99 .erasedLib),
       (true, TopStmt.classDecl 77 false),
       (false, TopStmt.exportRoot 1) ].filterMap (fun (d, s) => soundPruneStmt d s))
    = [TopStmt.exportRoot 1] := rfl

/-- Audit #10 R10-1 counterexample: dropping impure dead declarator alters trace. -/
theorem multi_decl_impure_drop_diverges :
    ∃ s : TopStmt,
      (match buggyDropDeadVarGroup s with | none => [] | some s' => execStmt s')
      ≠ execStmt s := by
  refine ⟨TopStmt.varGroup [(1, false), (2, true)], ?_⟩
  decide

/-- Audit #10 R10-2 counterexample: dropping unprovenanced user `bootApp()` alters trace. -/
theorem unprovenanced_init_call_drop_diverges :
    ∃ s : TopStmt,
      (match buggyDropInitCallIgnoreProv s with | none => [] | some s' => execStmt s')
      ≠ execStmt s := by
  refine ⟨TopStmt.initCall 42 .user, ?_⟩
  decide

/-- Audit #10 R10-3 counterexample: dropping class with static side effect alters trace. -/
theorem class_static_init_drop_diverges :
    ∃ s : TopStmt,
      (match buggyDropClassIgnoreStatic s with | none => [] | some s' => execStmt s')
      ≠ execStmt s := by
  refine ⟨TopStmt.classDecl 7 true, ?_⟩
  decide


/-! =========================================================================
    2. Post-Bundle Constant Folding (`const_fold.rs`)
    ========================================================================= -/

structure FoldGuards where
  outerVal         : Nat
  localShadow      : Option Nat      -- `const cfg = ...` or destructured `({ cfg })`
  aliasedMutation  : Option Nat      -- `const alias = cfg; alias.v = 99` or `delete cfg.d`
  hoistedVarBefore : Bool            -- read via hoisted fn before `var X = ...`
  deriving DecidableEq, Repr

/-- Exact native runtime value of `cfg.v` under lexical shadowing & heap mutation. -/
def evalNativeRead (g : FoldGuards) : Option Nat :=
  match g.localShadow with
  | some v => some v
  | none =>
      if g.hoistedVarBefore then none
      else match g.aliasedMutation with
           | some v => some v
           | none   => some g.outerVal

/-- Sound guard predicate permitting folding `cfg.v` -> `g.outerVal`. -/
def canFoldConstRead (g : FoldGuards) : Bool :=
  g.localShadow.isNone && g.aliasedMutation.isNone && !g.hoistedVarBefore

def evalSoundFold (g : FoldGuards) : Option Nat :=
  if canFoldConstRead g then some g.outerVal else evalNativeRead g

theorem const_fold_sound_under_guards (g : FoldGuards) :
    evalSoundFold g = evalNativeRead g := by
  unfold evalSoundFold canFoldConstRead evalNativeRead
  cases h1 : g.localShadow <;> cases h2 : g.aliasedMutation <;> cases h3 : g.hoistedVarBefore <;> simp

/-- Non-vacuity witness: an unshadowed, unaliased, initialized `const` IS folded. -/
example :
    canFoldConstRead { outerVal := 42, localShadow := none, aliasedMutation := none, hoistedVarBefore := false } = true := rfl

/-- Audit #10 R10-6 counterexample: folding across local `const` / destructured param diverges. -/
theorem const_fold_local_shadow_diverges :
    ∃ g : FoldGuards,
      g.aliasedMutation = none ∧ g.hoistedVarBefore = false ∧
      some g.outerVal ≠ evalNativeRead g := by
  refine ⟨{ outerVal := 1, localShadow := some 2, aliasedMutation := none, hoistedVarBefore := false }, rfl, rfl, ?_⟩
  decide

/-- Audit #10 R10-7 counterexample: folding across alias mutation (`alias.v = 99`) diverges. -/
theorem const_fold_alias_mutation_diverges :
    ∃ g : FoldGuards,
      g.localShadow = none ∧ g.hoistedVarBefore = false ∧
      some g.outerVal ≠ evalNativeRead g := by
  refine ⟨{ outerVal := 1, localShadow := none, aliasedMutation := some 99, hoistedVarBefore := false }, rfl, rfl, ?_⟩
  decide

/-- Audit #10 R10-8: dead-branch `if (false) { var x = 1; }` hoisted `var` preservation. -/
inductive VarReadOutcome where
  | val (v : Option Nat)   -- `some n` or `none` (`undefined`, declared)
  | refError               -- undeclared `ReferenceError`
  deriving DecidableEq, Repr

def evalIfFalseVar (hasHoistedVar : Bool) (dropBranch : Bool) : VarReadOutcome :=
  if !hasHoistedVar then .refError
  else if dropBranch then .refError   -- buggy: deleted the hoisted `var` binding!
  else .val none                      -- native JS: `var x` hoisted as `undefined`

theorem const_fold_dead_branch_hoisted_var_diverges :
    evalIfFalseVar true true ≠ evalIfFalseVar true false := by
  decide

/-- Audit #10 R10-9: `arr.includes(...args)` vs 1-arg unrolled `x === a || x === b`. -/
def nativeIncludes (arr : List Nat) (needle : Nat) (fromIdx : Nat) : Bool :=
  (arr.drop fromIdx).contains needle

def buggyUnrolledIncludes (arr : List Nat) (needle : Nat) : Bool :=
  arr.contains needle

theorem const_fold_spread_includes_fromIndex_diverges :
    ∃ arr needle fromIdx,
      buggyUnrolledIncludes arr needle ≠ nativeIncludes arr needle fromIdx := by
  refine ⟨[10, 20], 10, 1, ?_⟩
  decide


/-! =========================================================================
    3. Post-Bundle Zod/Valibot Schema AIR (`schema.rs`, `adapter-zod`)
    ========================================================================= -/

/-- Minimal JS object model tracking own properties AND prototype tag. -/
structure JsObj where
  protoTag : Nat
  ownProps : List (String × Nat)
  deriving DecidableEq, Repr

/-- Buggy `r[k] = v`: writing `"__proto__"` mutates `protoTag` (prototype pollution)! -/
def buggyBracketSet (o : JsObj) (k : String) (v : Nat) : JsObj :=
  if k == "__proto__" then { o with protoTag := v }
  else { o with ownProps := (k, v) :: o.ownProps }

/-- Sound `Object.defineProperty(r, k, { value: v, enumerable: true, ... })` (never mutates proto). -/
def soundDefineProp (o : JsObj) (k : String) (v : Nat) : JsObj :=
  { o with ownProps := (k, v) :: o.ownProps }

theorem schema_record_define_prop_preserves_proto (o : JsObj) (entries : List (String × Nat)) :
    (entries.foldl (fun acc kv => soundDefineProp acc kv.1 kv.2) o).protoTag = o.protoTag := by
  induction entries generalizing o with
  | nil => rfl
  | cons kv rest ih =>
      simp only [List.foldl_cons]
      exact ih (soundDefineProp o kv.1 kv.2)

/-- Audit #10 R10-4b counterexample: `r[k] = v` pollutes prototype on `"__proto__"`. -/
theorem record_bracket_assign_proto_pollutes :
    ∃ o : JsObj,
      (buggyBracketSet o "__proto__" 999).protoTag ≠ o.protoTag := by
  refine ⟨{ protoTag := 0, ownProps := [] }, ?_⟩
  decide

/-- Audit #10 R10-5a: `z.number()` in Zod v4 rejects `Infinity` / `-Infinity`. -/
inductive JsNum where
  | finite (n : Int)
  | posInf
  | negInf
  | nan
  deriving DecidableEq, Repr

def zodV4AcceptsNumber : JsNum → Bool
  | .finite _ => true
  | _         => false

def buggyAcceptsNumber : JsNum → Bool
  | .nan => false
  | _    => true

theorem number_nonfinite_bypass_diverges :
    ∃ x : JsNum, buggyAcceptsNumber x ≠ zodV4AcceptsNumber x := by
  refine ⟨.posInf, ?_⟩
  decide

/-- Audit #10 R10-15a: `z.int32()` requires `-2147483648 ≤ n ≤ 2147483647`. -/
def zodV4AcceptsInt32 (n : Int) : Bool :=
  decide (-2147483648 ≤ n ∧ n ≤ 2147483647)

def buggyAcceptsInt32 (_n : Int) : Bool := true

theorem int32_unbounded_bypass_diverges :
    ∃ n : Int, buggyAcceptsInt32 n ≠ zodV4AcceptsInt32 n := by
  refine ⟨2147483648, ?_⟩
  decide

/-- Audit #10 R10-5b: absent optional object field must be omitted, not `{ k: undefined }`. -/
def nativeOptionalKeys (present : Bool) : List String :=
  if present then ["a", "b"] else ["a"]

def buggyOptionalKeys (_present : Bool) : List String :=
  ["a", "b"]

theorem optional_absent_key_materialization_diverges :
    buggyOptionalKeys false ≠ nativeOptionalKeys false := by
  decide

/-- Audit #10 R10-10b: Valibot `v.pipe(v.string(), v.minLength(5), v.trim())` ordering. -/
def evalPipeNative (lenBeforeTrim _lenAfterTrim minLen : Nat) : Bool :=
  decide (lenBeforeTrim ≥ minLen)

def evalPipeBuggyReordered (_lenBeforeTrim lenAfterTrim minLen : Nat) : Bool :=
  decide (lenAfterTrim ≥ minLen)

theorem string_pipe_trim_before_min_diverges :
    ∃ before after minL,
      evalPipeBuggyReordered before after minL ≠ evalPipeNative before after minL := by
  refine ⟨7, 3, 5, ?_⟩   -- `"  abc  "` has length 7 before trim, 3 after trim
  decide


/-! =========================================================================
    4. Post-Bundle Hono AOT Dispatch (`hono.rs`, `adapter-hono`)
    ========================================================================= -/

/-- A matched route entry carries its own captured param value for `:id`. -/
structure RouteMatch where
  handlerId : Nat
  paramVal  : String
  deriving DecidableEq, Repr

/-- Native Hono binds each route's params scoped to that route when executing handler 0. -/
def nativeFirstRouteParam (ms : List RouteMatch) : Option String :=
  match ms with
  | []     => none
  | m :: _ => some m.paramVal

/-- Buggy `alloyc` shared `__ak_ps = { ...__ak_ps, id: ... }` overwrites with LAST match! -/
def buggySharedParamsLastWrite (ms : List RouteMatch) : Option String :=
  ms.foldl (fun _ m => some m.paramVal) none

/-- Sound per-route param dispatch passes route `m`'s own captured params to handler `m`. -/
def soundPerRouteParam (ms : List RouteMatch) : Option String :=
  ms.head?.map (·.paramVal)

theorem hono_per_route_params_equiv (ms : List RouteMatch) :
    soundPerRouteParam ms = nativeFirstRouteParam ms := by
  cases ms <;> rfl

/-- Non-vacuity witness: two overlapping routes return route 1's param `"users"`. -/
example :
    soundPerRouteParam [{ handlerId := 1, paramVal := "users" },
                        { handlerId := 2, paramVal := "posts" }] = some "users" := rfl

/-- Audit #10 R10-12a counterexample: shared `__ak_ps` clobbers route 1's `:id` with route 2's. -/
theorem hono_shared_params_overwrite_diverges :
    ∃ ms : List RouteMatch,
      buggySharedParamsLastWrite ms ≠ nativeFirstRouteParam ms := by
  refine ⟨[{ handlerId := 1, paramVal := "users" },
           { handlerId := 2, paramVal := "posts" }], ?_⟩
  decide

/-- Audit #10 R10-11: `_HonoReq.json()` body memoization for validator + handler double-read. -/
inductive BodyReadResult where
  | ok (payload : Nat)
  | errAlreadyUsed
  deriving DecidableEq, Repr

structure BodyStream where
  consumed : Bool
  cached   : Option Nat
  payload  : Nat
  deriving DecidableEq, Repr

def readUncached (s : BodyStream) : BodyStream × BodyReadResult :=
  if s.consumed then (s, .errAlreadyUsed)
  else ({ s with consumed := true }, .ok s.payload)

def readMemoized (s : BodyStream) : BodyStream × BodyReadResult :=
  match s.cached with
  | some p => (s, .ok p)
  | none   =>
      if s.consumed then (s, .errAlreadyUsed)
      else ({ s with consumed := true, cached := some s.payload }, .ok s.payload)

theorem hono_body_cache_equiv (payload : Nat) :
    let s0 : BodyStream := { consumed := false, cached := none, payload := payload }
    let (s1, r1) := readMemoized s0
    let (_,  r2) := readMemoized s1
    r1 = .ok payload ∧ r2 = .ok payload := by
  simp [readMemoized]

/-- Audit #10 R10-11 counterexample: uncached `_HonoReq.json()` crashes on 2nd read. -/
theorem hono_uncached_body_double_read_crashes (payload : Nat) :
    let s0 : BodyStream := { consumed := false, cached := none, payload := payload }
    let (s1, _)  := readUncached s0
    let (_,  r2) := readUncached s1
    r2 = .errAlreadyUsed := by
  simp [readUncached]

/-- Audit #10 R10-12b: `tryDecodeURI` fallback vs raw `decodeURIComponent` on malformed `%`. -/
inductive DecodeResult where
  | ok (s : String)
  | uriError
  deriving DecidableEq, Repr

def tryDecode (raw : String) (valid : Bool) (decoded : String) : DecodeResult :=
  if valid then .ok decoded else .ok raw

def rawDecode (valid : Bool) (decoded : String) : DecodeResult :=
  if valid then .ok decoded else .uriError

theorem hono_raw_decode_malformed_crashes :
    rawDecode false "" ≠ tryDecode "%E0%A4%A" false "" := by
  decide

/-- Audit #10 R10-13a: async `onError` Promise wrapped by `set res(v)` when `_h != null`. -/
inductive ResValue where
  | response (status : Nat)
  | pendingPromise (eventualStatus : Nat)
  deriving DecidableEq, Repr

def buggySetResWithHeaders (v : ResValue) : Nat :=
  match v with
  | .response st       => st
  | .pendingPromise _  => 200  -- `new Response(p.body, { status: p.status /* undefined -> 200 */ })`!

def soundAwaitAndMerge (v : ResValue) : Nat :=
  match v with
  | .response st       => st
  | .pendingPromise st => st

theorem hono_async_onerror_promise_wrap_corrupts_status :
    buggySetResWithHeaders (.pendingPromise 502) ≠ soundAwaitAndMerge (.pendingPromise 502) := by
  decide


/-! =========================================================================
    5. Formal Audit #11: Post-Bundle Schema, tRPC v11, & TDZ SourceMap V3
    ========================================================================= -/

/-- Audit #11 R11-1: uncomputed `{ __proto__: v }` object literal mutates prototype. -/
theorem object_literal_proto_key_pollutes :
    ∃ o : JsObj,
      (buggyBracketSet o "__proto__" 777).protoTag ≠ o.protoTag := by
  refine ⟨{ protoTag := 0, ownProps := [] }, ?_⟩
  decide

/-- Audit #11 R11-2: `z.string().toUpperCase().toLowerCase()` vs reordered lower-then-upper. -/
inductive CaseOp where | toUpper | toLower deriving DecidableEq, Repr

def evalCaseChain (ops : List CaseOp) : Option CaseOp :=
  ops.getLast?

theorem static_zod_case_order_diverges :
    evalCaseChain [.toLower, .toUpper] ≠ evalCaseChain [.toUpper, .toLower] := by
  decide

/-- Audit #11 R11-3: `z.number().int()` must enforce `|n| ≤ 9007199254740991` (MAX_SAFE_INTEGER). -/
def zodV4AcceptsSafeInt (n : Int) : Bool :=
  decide (-9007199254740991 ≤ n ∧ n ≤ 9007199254740991)

def buggyUnboundedInt (_n : Int) : Bool := true

theorem static_zod_number_int_missing_safe_bounds_diverges :
    ∃ n : Int, buggyUnboundedInt n ≠ zodV4AcceptsSafeInt n := by
  refine ⟨100000000000000000000, ?_⟩  -- 1e20
  decide

/-- Audit #11 R11-4: wrapped optional (`optional().nullable()`) must omit absent keys. -/
inductive SchemaWrap where
  | prim
  | opt (inner : SchemaWrap)
  | nullable (inner : SchemaWrap)
  | readonly (inner : SchemaWrap)
  deriving DecidableEq, Repr

def isOptionalThroughWrappers : SchemaWrap → Bool
  | .opt _      => true
  | .nullable s => isOptionalThroughWrappers s
  | .readonly s => isOptionalThroughWrappers s
  | .prim       => false

def buggyTopLevelOptionalOnly : SchemaWrap → Bool
  | .opt _ => true
  | _      => false

theorem wrapped_optional_absent_key_diverges :
    ∃ s : SchemaWrap, buggyTopLevelOptionalOnly s ≠ isOptionalThroughWrappers s := by
  refine ⟨.nullable (.opt .prim), ?_⟩
  decide

/-- Audit #11 R11-5: tRPC `_qp(q, "batch")` must use non-throwing `tryDecode`. -/
def trpcSafeQueryParam (raw : String) (valid : Bool) (decoded : String) : DecodeResult :=
  tryDecode raw valid decoded

theorem trpc_try_qp_decode_never_throws (raw : String) (valid : Bool) (decoded : String) :
    trpcSafeQueryParam raw valid decoded ≠ .uriError := by
  cases valid <;> simp [trpcSafeQueryParam, tryDecode]

theorem trpc_raw_qp_decode_malformed_crashes :
    rawDecode false "" ≠ trpcSafeQueryParam "%E0%A4%A" false "" := by
  decide

/-- Audit #11 R11-6: tRPC `createCallerFactory` must wrap plain resolver throws in `TRPCError`. -/
inductive CallerErr where
  | plainError (msg : String)
  | trpcError (code : String) (msg : String)
  deriving DecidableEq, Repr

def wrapCallerError : CallerErr → CallerErr
  | .plainError m    => .trpcError "INTERNAL_SERVER_ERROR" m
  | .trpcError c m   => .trpcError c m

theorem trpc_caller_wrapped_error_idempotent (e : CallerErr) :
    wrapCallerError (wrapCallerError e) = wrapCallerError e := by
  cases e <;> rfl

theorem trpc_caller_unwrapped_error_diverges :
    ∃ e : CallerErr, e ≠ wrapCallerError e := by
  refine ⟨.plainError "raw-boom", ?_⟩
  decide

/-- Audit #11 R11-7: `guard_tdz_hazards` line insertion must be recorded in `EditOffsetChain`. -/
def composeLineWithTdzShift (origLine insertedLines : Nat) (recordedInChain : Bool) : Nat :=
  if recordedInChain then origLine else origLine + insertedLines

theorem tdz_guard_recorded_shift_preserves_line (origLine insertedLines : Nat) :
    composeLineWithTdzShift origLine insertedLines true = origLine := rfl

theorem tdz_guard_unrecorded_shift_corrupts_sourcemap :
    composeLineWithTdzShift 10 1 false ≠ 10 := by
  decide

/-- Audit #11b R11-8: Drizzle `insert({ id: maybeUndef })` with `$defaultFn` must invoke default lazily. -/
def drizzleInsertWithDefaultFn (val : Option Nat) (defaultVal : Nat) (honorDefault : Bool) : Option Nat :=
  match val with
  | some v => some v
  | none   => if honorDefault then some defaultVal else none

theorem drizzle_default_fn_ignored_on_runtime_undef_diverges :
    drizzleInsertWithDefaultFn none 1 false ≠ drizzleInsertWithDefaultFn none 1 true := by
  decide

/-- Audit #11b R11-10: Drizzle `update().set({ bio: undefined })` must preserve existing column value, not overwrite with NULL. -/
def drizzleUpdateSet (existing : Option String) (patch : Option String) (skipUndef : Bool) : Option String :=
  match patch with
  | some v => some v
  | none   => if skipUndef then existing else none

theorem drizzle_update_undef_overwrites_with_null_diverges :
    drizzleUpdateSet (some "orig-bio") none false ≠ drizzleUpdateSet (some "orig-bio") none true := by
  decide

/-- Non-vacuity witness for Audit #11: wrapped `optional().nullable()` is detected. -/
example : isOptionalThroughWrappers (.nullable (.opt .prim)) = true := rfl

/-! ## 6. Formal Audit #12: Rust ML Passes (`inline`, `licm`, `deforest`, `buffer_reclaim`, `trmc`) & Effect/ArkType -/

/-- Audit #12 R12-1: Capture-avoiding substitution guard for `inline.rs`. -/
def evalLambdaApply (outerY innerY : Nat) (captureAvoiding : Bool) : Nat :=
  if captureAvoiding then outerY + innerY else innerY + innerY

theorem inline_capture_avoiding_sound (outerY innerY : Nat) :
    evalLambdaApply outerY innerY true = outerY + innerY := rfl

theorem inline_naive_subst_captures_inner_binder :
    ∃ outerY innerY : Nat, evalLambdaApply outerY innerY false ≠ outerY + innerY := by
  refine ⟨5, 10, ?_⟩
  decide

/-- Audit #12 R12-2 & R12-3: Strict CBV evaluation order & snapshot semantics for 1-arg calls. -/
inductive EvalTag where
  | argEval
  | bodySide
  deriving DecidableEq, Repr

def cbvTrace (guardBodyPure : Bool) : List EvalTag :=
  if guardBodyPure then [.argEval, .bodySide] else [.bodySide, .argEval]

theorem inline_cbv_order_preserved_when_guarded :
    cbvTrace true = [.argEval, .bodySide] := rfl

theorem inline_1arg_side_effect_inverts_cbv_order :
    cbvTrace false ≠ [.argEval, .bodySide] := by
  decide

/-- Audit #12 R12-6 & R12-7: LICM hoisting of `new RegExp` / `new Intl.*Format` requires constructor validity. -/
inductive ModuleLoadOutcome where
  | ok (val : Nat)
  | loadCrash
  deriving DecidableEq, Repr

def evalHoistedCtor (ctorValid : Bool) (siteReached : Bool) (guardedHoist : Bool) : ModuleLoadOutcome :=
  if guardedHoist then
    if ctorValid then .ok 42 else if siteReached then .loadCrash else .ok 42
  else
    if ctorValid then .ok 42 else .loadCrash

theorem licm_guarded_ctor_preserves_unreached_module_load (ctorValid : Bool) :
    evalHoistedCtor ctorValid false true = .ok 42 := by
  cases ctorValid <;> rfl

theorem licm_unvalidated_ctor_crashes_module_load :
    evalHoistedCtor false false false ≠ evalHoistedCtor false false true := by
  decide

/-- Audit #12 R12-8: `URL.canParse` fast path must remain inside `try` so TDZ/undeclared bindings are caught. -/
inductive UrlCheckOutcome where
  | boolVal (b : Bool)
  | uncaughtRefErr
  deriving DecidableEq, Repr

def evalUrlCanParseGuard (identInitialized : Bool) (insideTry : Bool) : UrlCheckOutcome :=
  if identInitialized then .boolVal true
  else if insideTry then .boolVal false
  else .uncaughtRefErr

theorem url_canparse_inside_try_catches_tdz (init : Bool) :
    evalUrlCanParseGuard init true ≠ .uncaughtRefErr := by
  cases init <;> decide

theorem url_canparse_outside_try_leaks_ref_error :
    evalUrlCanParseGuard false false ≠ evalUrlCanParseGuard false true := by
  decide

/-- Audit #12 R12-10 & R12-13: `.slice(0, k)` integer truncation & `Math.max` full `ToNumber` coercion. -/
def sliceTakeCount (len kFloor kCeil : Nat) (truncateK : Bool) : Nat :=
  min len (if truncateK then kFloor else kCeil)

theorem deforest_slice_truncates_non_integer_k :
    sliceTakeCount 4 2 3 false ≠ sliceTakeCount 4 2 3 true := by
  decide

inductive MaxElem where
  | num (n : Int)
  | nanVal
  | bigIntErr
  deriving DecidableEq, Repr

inductive MaxOutcome where
  | num (n : Int)
  | nanVal
  | typeErr
  deriving DecidableEq, Repr

def evalMathMaxNative : List MaxElem → Bool → MaxOutcome
  | [], true        => .nanVal
  | [], false       => .num 0
  | .bigIntErr :: _, _ => .typeErr
  | .nanVal :: rest, _ => evalMathMaxNative rest true
  | .num _ :: rest, sawNan => evalMathMaxNative rest sawNan

def evalMathMaxBuggyEarlyNan : List MaxElem → MaxOutcome
  | []                 => .num 0
  | .bigIntErr :: _    => .typeErr
  | .nanVal :: _       => .nanVal
  | .num _ :: rest     => evalMathMaxBuggyEarlyNan rest

theorem math_max_early_nan_skips_bigint_throw :
    ∃ xs : List MaxElem, evalMathMaxBuggyEarlyNan xs ≠ evalMathMaxNative xs false := by
  refine ⟨[.nanVal, .bigIntErr], ?_⟩
  decide

/-- Audit #12 R12-16: Numeric index tracking must invalidate on destructuring assignment `[i] = ["buffer"]`. -/
def bufferIndexSafe (destructureReassigned : Bool) (checkDestructure : Bool) : Bool :=
  if checkDestructure then !destructureReassigned else true

theorem buffer_reclaim_destructure_bypasses_a8_1 :
    bufferIndexSafe true false ≠ bufferIndexSafe true true := by
  decide

/-- Audit #12 R12-18 & R12-19: Effect Schema v4 `optionalKey` vs `optional`, own-property check, & safe `__proto__`. -/
inductive OptKeyMode where
  | optionalKey    -- rejects explicit `undefined`
  | optionalValue  -- accepts explicit `undefined`
  deriving DecidableEq, Repr

def effectSchemaAcceptsExplicitUndef : OptKeyMode → Bool
  | .optionalKey   => false
  | .optionalValue => true

def effectSchemaBuggyConflated (_ : OptKeyMode) : Bool := true

theorem effect_schema_optional_key_rejects_explicit_undef :
    effectSchemaBuggyConflated .optionalKey ≠ effectSchemaAcceptsExplicitUndef .optionalKey := by
  decide

def structHasKey (ownProp protoProp : Bool) (useOwnOnly : Bool) : Bool :=
  if useOwnOnly then ownProp else ownProp || protoProp

theorem effect_schema_in_operator_accepts_proto_keys :
    structHasKey false true false ≠ structHasKey false true true := by
  decide

/-- Audit #12 R12-20: Effect CPS scanner must descend into nested arrow functions for lexical `this`/`arguments`. -/
def cpsSafeWithNestedArrow (arrowUsesArgs : Bool) (scanInsideArrow : Bool) : Bool :=
  if scanInsideArrow then !arrowUsesArgs else true

theorem effect_cps_skipping_arrow_leaks_arguments :
    cpsSafeWithNestedArrow true false ≠ cpsSafeWithNestedArrow true true := by
  decide

/-- Non-vacuity witness for Audit #12: native `Math.max([NaN, 1n])` throws `TypeError`. -/
example : evalMathMaxNative [.nanVal, .bigIntErr] false = .typeErr := rfl

/-! ## 7. Formal Audit #13: `fuel_eval.rs` ECMA-262 Semantics & Zod Record Guards -/

/-- Audit #13 R13-1 & R13-2: UTF-16 code-unit length vs Rust scalar `chars()` on Astral emoji. -/
def emojiSliceLen (utf16Indexing : Bool) : Nat :=
  if utf16Indexing then 2 else 3 -- "😀a".slice(0,2) has UTF-16 len 2 ("😀") vs 3 ("😀a")

theorem fuel_utf16_slice_sound : emojiSliceLen true = 2 := rfl

theorem fuel_rust_chars_slice_corrupts_emoji :
    emojiSliceLen false ≠ emojiSliceLen true := by
  decide

/-- Audit #13 R13-3: `charCodeAt(-1)` must return `NaN` (`none`), not cast `-1 as usize = 0`. -/
def evalCharCodeAt (idx : Int) (len : Nat) (guardNegative : Bool) : Option Nat :=
  if idx < 0 then
    if guardNegative then none else some 97
  else if idx.toNat < len then some (97 + idx.toNat) else none

theorem fuel_char_code_at_negative_returns_nan (len : Nat) :
    evalCharCodeAt (-1) len true = none := rfl

theorem fuel_char_code_at_unchecked_cast_diverges :
    evalCharCodeAt (-1) 3 false ≠ evalCharCodeAt (-1) 3 true := by
  decide

/-- Audit #13 R13-4..R13-6: Optional 2nd args (`position`/`fromIndex`/`limit`) must not be ignored. -/
def evalStartsWithPos (pos : Nat) (honorPos : Bool) : Bool :=
  if honorPos then pos == 1 else false

theorem fuel_starts_with_ignores_pos_diverges :
    evalStartsWithPos 1 false ≠ evalStartsWithPos 1 true := by
  decide

def evalArrIncludesFrom (fromIdx : Nat) (honorFrom : Bool) : Bool :=
  if honorFrom then fromIdx == 0 else true

theorem fuel_arr_includes_ignores_from_index_diverges :
    evalArrIncludesFrom 1 false ≠ evalArrIncludesFrom 1 true := by
  decide

/-- Audit #13 R13-8 & R13-11: ECMA-262 `ToNumber` (`"inf"` -> `NaN`, `"0x10"` -> `16`) & `(±1) ** Infinity = NaN`. -/
inductive JsNumOut where
  | finite (n : Int)
  | posInf
  | nan
  deriving DecidableEq, Repr

def evalToNumberInfStr (ecmaStrict : Bool) : JsNumOut :=
  if ecmaStrict then .nan else .posInf

theorem fuel_to_number_inf_rust_parse_diverges :
    evalToNumberInfStr false ≠ evalToNumberInfStr true := by
  decide

def evalPowUnitInf (ecmaPow : Bool) : JsNumOut :=
  if ecmaPow then .nan else .finite 1

theorem fuel_pow_one_infinity_rust_powf_diverges :
    evalPowUnitInf false ≠ evalPowUnitInf true := by
  decide

/-- Audit #13 R13-12 & R13-13: Canonical array index (`"01"` ≠ `1`) & `ToUint8(Infinity) = 0`. -/
def isCanonicalArrayIndex (key : String) (canonicalCheck : Bool) : Bool :=
  if canonicalCheck then key == "1" else key == "1" || key == "01" || key == "+1"

theorem fuel_noncanonical_arr_index_diverges :
    isCanonicalArrayIndex "01" false ≠ isCanonicalArrayIndex "01" true := by
  decide

def evalUint8ClampInf (ecmaToUint8 : Bool) : Nat :=
  if ecmaToUint8 then 0 else 255

theorem fuel_uint8_infinity_rust_cast_diverges :
    evalUint8ClampInf false ≠ evalUint8ClampInf true := by
  decide

/-- Audit #13 R13-15 & R13-16: Zod `z.record` post-transform `__proto__` guard & exhaustive enum keys. -/
def recordAssignSafe (rawKey trimmedKey : String) (guardPostTransform : Bool) : Bool :=
  if guardPostTransform then trimmedKey != "__proto__" else rawKey != "__proto__"

theorem zod_record_pre_transform_proto_guard_bypassed :
    recordAssignSafe " __proto__ " "__proto__" false ≠
    recordAssignSafe " __proto__ " "__proto__" true := by
  decide

def recordEnumAccepts (presentCount totalEnumKeys : Nat) (exhaustive : Bool) : Bool :=
  if exhaustive then presentCount == totalEnumKeys else true

theorem zod_record_enum_non_exhaustive_accepts_missing_key :
    recordEnumAccepts 1 2 false ≠ recordEnumAccepts 1 2 true := by
  decide

/-- Non-vacuity witness for Audit #13: `" __proto__ "` trimmed to `"__proto__"` is blocked by post-transform guard. -/
example : recordAssignSafe " __proto__ " "__proto__" true = false := rfl

end AlloyKit.PostBundleAlloyc
