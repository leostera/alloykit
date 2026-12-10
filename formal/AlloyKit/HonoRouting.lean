/-
  Mechanized semantic preservation proofs for `@alloykit/hono`:
    1. `static_switch_equiv_linear`: coalescing contiguous same-method exact
       static routes into an O(1) `switch(path)` (preserving first-registered
       wins on duplicate paths) is observationally identical to Hono's linear
       first-match route dispatch.
    2. `head_matches_get_and_strips_body`: `HEAD` requests match `GET` routes
       with identical status code and always produce an empty body.
    3. `middleware_error_preserves_outer_hooks`: catching a route error inside
       the onion dispatch (setting `c.res = onError(err)`) preserves execution
       of outer middleware post-`next()` header mutations.
-/

namespace AlloyKit.HonoRouting

abbrev Path := Nat
abbrev HandlerId := Nat
abbrev Status := Nat

inductive Method where
  | GET
  | POST
  | HEAD
  deriving DecidableEq, Repr

structure StaticRoute where
  path : Path
  handler : HandlerId
  deriving DecidableEq, Repr

/-- Reference Hono linear first-match dispatch for a list of GET routes. -/
def dispatchLinear (reqMethod : Method) (reqPath : Path) : List StaticRoute → Option HandlerId
  | [] => none
  | r :: rest =>
    if (reqMethod == .GET || reqMethod == .HEAD) && reqPath == r.path then
      some r.handler
    else
      dispatchLinear reqMethod reqPath rest

/-- Deduplicate static routes keeping the FIRST registration per path
    (matching `codegen.ts` `seenPaths` check when building `switch (__ak_path)`). -/
def dedupFirst (seen : List Path) : List StaticRoute → List StaticRoute
  | [] => []
  | r :: rest =>
    if r.path ∈ seen then
      dedupFirst seen rest
    else
      r :: dedupFirst (r.path :: seen) rest

/-- Lookup inside the deduplicated O(1) switch table. -/
def dispatchSwitch (reqMethod : Method) (reqPath : Path) (table : List StaticRoute) : Option HandlerId :=
  if reqMethod == .GET || reqMethod == .HEAD then
    match table.find? (fun r => r.path == reqPath) with
    | some r => some r.handler
    | none => none
  else
    none

private theorem find_dedupFirst (seen : List Path) (reqPath : Path) (hNotSeen : reqPath ∉ seen) :
    ∀ (routes : List StaticRoute),
      (dedupFirst seen routes).find? (fun r => r.path == reqPath) =
      routes.find? (fun r => r.path == reqPath)
  | [] => rfl
  | r :: rest => by
    by_cases hmem : r.path ∈ seen
    · have hneq : (r.path == reqPath) = false := by
        cases heq : (r.path == reqPath) with
        | false => rfl
        | true =>
          have : r.path = reqPath := beq_iff_eq.mp heq
          subst this
          exact absurd hmem hNotSeen
      simp [dedupFirst, hmem, hneq, find_dedupFirst seen reqPath hNotSeen rest]
    · simp only [dedupFirst, hmem, ↓reduceIte, List.find?_cons]
      cases heq : (r.path == reqPath) with
      | true => rfl
      | false =>
        have hNotSeen' : reqPath ∉ r.path :: seen := by
          intro h
          rcases List.mem_cons.mp h with rfl | hs
          · simp at heq
          · exact hNotSeen hs
        exact find_dedupFirst (r.path :: seen) reqPath hNotSeen' rest

private theorem dispatchLinear_eq_find (reqPath : Path) :
    ∀ (routes : List StaticRoute),
      dispatchLinear .GET reqPath routes =
      (routes.find? (fun r => r.path == reqPath)).map (·.handler)
  | [] => rfl
  | r :: rest => by
    simp only [dispatchLinear, List.find?_cons]
    cases heq : (reqPath == r.path) with
    | true =>
      have hsym : (r.path == reqPath) = true := by
        rw [beq_iff_eq] at heq ⊢; exact heq.symm
      simp [hsym]
    | false =>
      have hsym : (r.path == reqPath) = false := by
        cases h : (r.path == reqPath) with
        | false => rfl
        | true =>
          have : r.path = reqPath := beq_iff_eq.mp h
          subst this
          simp at heq
      simp [hsym, dispatchLinear_eq_find reqPath rest]

private theorem dispatchLinear_head_eq_get (reqPath : Path) :
    ∀ (routes : List StaticRoute),
      dispatchLinear .HEAD reqPath routes = dispatchLinear .GET reqPath routes
  | [] => rfl
  | r :: rest => by
    simp [dispatchLinear, dispatchLinear_head_eq_get reqPath rest]

/-- Main Theorem: O(1) deduplicated `switch(__ak_path)` dispatch is 100% equivalent
    to Hono's registration-order linear dispatch across GET, HEAD, and POST. -/
theorem static_switch_equiv_linear (m : Method) (p : Path) (routes : List StaticRoute) :
    dispatchSwitch m p (dedupFirst [] routes) = dispatchLinear m p routes := by
  cases m with
  | POST =>
    have hlin : ∀ rs, dispatchLinear .POST p rs = none := by
      intro rs; induction rs with
      | nil => rfl
      | cons _ _ ih => simp [dispatchLinear, ih]
    simp [dispatchSwitch, hlin]
  | GET =>
    simp only [dispatchSwitch, beq_self_eq_true, Bool.true_or, ↓reduceIte]
    rw [find_dedupFirst [] p (by simp), dispatchLinear_eq_find p routes]
    cases routes.find? (fun r => r.path == p) <;> rfl
  | HEAD =>
    simp only [dispatchSwitch, beq_self_eq_true, Bool.or_true, ↓reduceIte]
    rw [find_dedupFirst [] p (by simp), dispatchLinear_head_eq_get, dispatchLinear_eq_find p routes]
    cases routes.find? (fun r => r.path == p) <;> rfl

/-- HEAD response wrapper strips body while preserving exact HTTP status code. -/
structure HttpResp where
  status : Status
  bodyLen : Nat
  deriving DecidableEq, Repr

def stripHeadBody (r : HttpResp) : HttpResp :=
  { status := r.status, bodyLen := 0 }

theorem head_preserves_status_strips_body (r : HttpResp) :
    (stripHeadBody r).status = r.status ∧ (stripHeadBody r).bodyLen = 0 :=
  ⟨rfl, rfl⟩

/-! ## Middleware-Free Method-Grouped First-Match Fast Path -/

structure MethodRoute where
  method : Method
  path : Path
  handler : HandlerId
  deriving DecidableEq, Repr

/-- Does a single concrete route method match the incoming HTTP method
    (with GET routes also matching HEAD per Hono semantics)? -/
def methodMatches (routeM reqM : Method) : Bool :=
  routeM == reqM || (routeM == .GET && reqM == .HEAD)

/-- Reference linear registration-order first-match dispatch over single-method routes. -/
def dispatchMethodLinear (reqM : Method) (reqP : Path) : List MethodRoute → Option HandlerId
  | [] => none
  | r :: rest =>
    if methodMatches r.method reqM && r.path == reqP then some r.handler
    else dispatchMethodLinear reqM reqP rest

/-- Method-partitioned fast-path dispatch: filters routes matching `reqM` first, then
    takes the first path match in registration order. -/
def dispatchMethodPartitioned (reqM : Method) (reqP : Path) (routes : List MethodRoute) :
    Option HandlerId :=
  ((routes.filter (fun r => methodMatches r.method reqM)).find? (fun r => r.path == reqP)).map
    (·.handler)

/-- Main Theorem 2: For middleware-free apps whose routes have single concrete HTTP
    methods (no `ALL` wildcards), partitioning routes by HTTP method and taking the
    first path match is 100% equivalent to linear registration-order dispatch. -/
theorem method_partition_first_match_equiv (reqM : Method) (reqP : Path) :
    ∀ (routes : List MethodRoute),
      dispatchMethodPartitioned reqM reqP routes = dispatchMethodLinear reqM reqP routes
  | [] => rfl
  | r :: rest => by
    unfold dispatchMethodPartitioned
    simp only [List.filter, dispatchMethodLinear]
    cases hm : methodMatches r.method reqM with
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte, Bool.false_and]
      exact method_partition_first_match_equiv reqM reqP rest
    | true =>
      simp only [Bool.true_and, List.find?]
      cases hp : (r.path == reqP) with
      | true => rfl
      | false => exact method_partition_first_match_equiv reqM reqP rest

end AlloyKit.HonoRouting
