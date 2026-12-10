/-
  Mechanized semantic preservation & security proofs for `@alloykit/drizzle`
  (`packages/alloykit-drizzle/src/ir.ts` and `codegen.ts`).

  Proves (Lean 4.36.0, zero `sorry`):
    1. `where_staging_preserves_sql_and_params` & `select_staging_preserves_sql_and_params`:
       Bundle-time partial evaluation of static Drizzle query trees into a
       constant SQL template + slot list, followed by runtime binding, yields
       the EXACT same SQL token stream and left-to-right parameter list as
       dynamic Drizzle query-builder evaluation.
    2. `pg_placeholder_numbering_bijection`:
       Numbering Postgres placeholders starting at `$1` emits the exact strict
       sequence `[1, 2, ..., params.length]` matching bound parameter count.
    3. `sql_injection_noninterference`:
       The compiled SQL template is 100% invariant to all runtime parameter
       environments `env₁, env₂` — arbitrary adversarial strings can never
       alter SQL syntax.
    4. `static_projection_equiv`:
       Monomorphic positional row hydration (`hydrateMonomorphic`) produces
       the exact same hydrated record as Drizzle's generic `mapResultRow`.
-/

namespace AlloyKit.DrizzleSql

abbrev Ident := String
abbrev SlotId := Nat
abbrev Val := String

inductive Dialect where
  | sqlite
  | pg
  deriving DecidableEq, Repr

inductive BinOp where
  | eq | ne | gt | gte | lt | lte | like
  deriving DecidableEq, Repr

def BinOp.toSql : BinOp → String
  | .eq => "="
  | .ne => "<>"
  | .gt => ">"
  | .gte => ">="
  | .lt => "<"
  | .lte => "<="
  | .like => "like"

structure ColRef where
  table : Ident
  column : Ident
  deriving DecidableEq, Repr

/-- Static Drizzle WHERE AST with symbolic runtime parameter slots. -/
inductive WhereExpr where
  | cmpParam (op : BinOp) (col : ColRef) (slot : SlotId)
  | cmpCol (op : BinOp) (lhs rhs : ColRef)
  | isNull (col : ColRef)
  | isNotNull (col : ColRef)
  | between (col : ColRef) (lo hi : SlotId)
  | inList (col : ColRef) (slots : List SlotId)
  | andE (lhs rhs : WhereExpr)
  | orE (lhs rhs : WhereExpr)
  | notE (inner : WhereExpr)
  deriving DecidableEq, Repr

/-- Token in a parameterized SQL template (strict separation of syntax vs placeholders). -/
inductive SqlToken where
  | lit (text : String)
  | param
  deriving DecidableEq, Repr

/-- Dynamic Drizzle runtime query-builder result: SQL token stream + concrete bound params. -/
structure DynamicQuery where
  tokens : List SqlToken
  params : List Val
  deriving DecidableEq, Repr

/-- Bundle-time staged query: constant SQL token template + ordered slot extraction list. -/
structure StagedQuery where
  tokens : List SqlToken
  slots : List SlotId
  deriving DecidableEq, Repr

def DynamicQuery.append (a b : DynamicQuery) : DynamicQuery :=
  { tokens := a.tokens ++ b.tokens, params := a.params ++ b.params }

def StagedQuery.append (a b : StagedQuery) : StagedQuery :=
  { tokens := a.tokens ++ b.tokens, slots := a.slots ++ b.slots }

def qualColTok (c : ColRef) : SqlToken :=
  .lit s!"\"{c.table}\".\"{c.column}\""

/-- Dynamic runtime evaluation of `inArray` parameter list. -/
def evalInList (env : SlotId → Val) : List SlotId → DynamicQuery
  | [] => { tokens := [], params := [] }
  | [s] => { tokens := [.param], params := [env s] }
  | s :: rest =>
    let tail := evalInList env rest
    { tokens := .param :: .lit ", " :: tail.tokens, params := env s :: tail.params }

/-- Bundle-time staging of `inArray` parameter list. -/
def stageInList : List SlotId → StagedQuery
  | [] => { tokens := [], slots := [] }
  | [s] => { tokens := [.param], slots := [s] }
  | s :: rest =>
    let tail := stageInList rest
    { tokens := .param :: .lit ", " :: tail.tokens, slots := s :: tail.slots }

/-- Reference dynamic Drizzle evaluation of a WHERE tree given runtime environment `env`. -/
def evalDynamicWhere (env : SlotId → Val) : WhereExpr → DynamicQuery
  | .cmpParam op col s =>
    { tokens := [qualColTok col, .lit op.toSql, .param], params := [env s] }
  | .cmpCol op lhs rhs =>
    { tokens := [qualColTok lhs, .lit op.toSql, qualColTok rhs], params := [] }
  | .isNull col =>
    { tokens := [qualColTok col, .lit "is null"], params := [] }
  | .isNotNull col =>
    { tokens := [qualColTok col, .lit "is not null"], params := [] }
  | .between col lo hi =>
    { tokens := [qualColTok col, .lit "between", .param, .lit "and", .param]
      params := [env lo, env hi] }
  | .inList col slots =>
    match slots with
    | [] => { tokens := [.lit "false"], params := [] }
    | _ :: _ =>
      let inner := evalInList env slots
      { tokens := [qualColTok col, .lit "in ("] ++ inner.tokens ++ [.lit ")"]
        params := inner.params }
  | .andE l r =>
    let dl := evalDynamicWhere env l
    let dr := evalDynamicWhere env r
    { tokens := [.lit "("] ++ dl.tokens ++ [.lit " and "] ++ dr.tokens ++ [.lit ")"]
      params := dl.params ++ dr.params }
  | .orE l r =>
    let dl := evalDynamicWhere env l
    let dr := evalDynamicWhere env r
    { tokens := [.lit "("] ++ dl.tokens ++ [.lit " or "] ++ dr.tokens ++ [.lit ")"]
      params := dl.params ++ dr.params }
  | .notE inner =>
    let di := evalDynamicWhere env inner
    { tokens := [.lit "not "] ++ di.tokens, params := di.params }

/-- Bundle-time partial evaluation of a WHERE tree (no runtime `env` required!). -/
def stageWhere : WhereExpr → StagedQuery
  | .cmpParam op col s =>
    { tokens := [qualColTok col, .lit op.toSql, .param], slots := [s] }
  | .cmpCol op lhs rhs =>
    { tokens := [qualColTok lhs, .lit op.toSql, qualColTok rhs], slots := [] }
  | .isNull col =>
    { tokens := [qualColTok col, .lit "is null"], slots := [] }
  | .isNotNull col =>
    { tokens := [qualColTok col, .lit "is not null"], slots := [] }
  | .between col lo hi =>
    { tokens := [qualColTok col, .lit "between", .param, .lit "and", .param]
      slots := [lo, hi] }
  | .inList col slots =>
    match slots with
    | [] => { tokens := [.lit "false"], slots := [] }
    | _ :: _ =>
      let inner := stageInList slots
      { tokens := [qualColTok col, .lit "in ("] ++ inner.tokens ++ [.lit ")"]
        slots := inner.slots }
  | .andE l r =>
    let sl := stageWhere l
    let sr := stageWhere r
    { tokens := [.lit "("] ++ sl.tokens ++ [.lit " and "] ++ sr.tokens ++ [.lit ")"]
      slots := sl.slots ++ sr.slots }
  | .orE l r =>
    let sl := stageWhere l
    let sr := stageWhere r
    { tokens := [.lit "("] ++ sl.tokens ++ [.lit " or "] ++ sr.tokens ++ [.lit ")"]
      slots := sl.slots ++ sr.slots }
  | .notE inner =>
    let si := stageWhere inner
    { tokens := [.lit "not "] ++ si.tokens, slots := si.slots }

/-- Runtime parameter binding for a bundle-time staged query. -/
def bindStaged (sq : StagedQuery) (env : SlotId → Val) : DynamicQuery :=
  { tokens := sq.tokens, params := sq.slots.map env }

private theorem stageInList_sound (env : SlotId → Val) :
    ∀ (slots : List SlotId), bindStaged (stageInList slots) env = evalInList env slots
  | [] => rfl
  | [_] => rfl
  | s :: s2 :: rest => by
    have ih := stageInList_sound env (s2 :: rest)
    have htok : (stageInList (s2 :: rest)).tokens = (evalInList env (s2 :: rest)).tokens :=
      congrArg DynamicQuery.tokens ih
    have hpar : (stageInList (s2 :: rest)).slots.map env = (evalInList env (s2 :: rest)).params :=
      congrArg DynamicQuery.params ih
    simp [bindStaged, stageInList, evalInList, htok, hpar]

/-- Theorem 1a: Bundle-time staging of any WHERE expression preserves BOTH
    the exact SQL token stream and exact left-to-right parameter binding order. -/
theorem where_staging_preserves_sql_and_params (env : SlotId → Val) (w : WhereExpr) :
    bindStaged (stageWhere w) env = evalDynamicWhere env w := by
  induction w with
  | cmpParam op col s => rfl
  | cmpCol op lhs rhs => rfl
  | isNull col => rfl
  | isNotNull col => rfl
  | between col lo hi => rfl
  | inList col slots =>
    cases slots with
    | nil => rfl
    | cons s rest =>
      have hin := stageInList_sound env (s :: rest)
      have htok : (stageInList (s :: rest)).tokens = (evalInList env (s :: rest)).tokens :=
        congrArg DynamicQuery.tokens hin
      have hpar : (stageInList (s :: rest)).slots.map env = (evalInList env (s :: rest)).params :=
        congrArg DynamicQuery.params hin
      simp [bindStaged, stageWhere, evalDynamicWhere, htok, hpar]
  | andE l r ihl ihr =>
    have hl1 := congrArg DynamicQuery.tokens ihl
    have hl2 := congrArg DynamicQuery.params ihl
    have hr1 := congrArg DynamicQuery.tokens ihr
    have hr2 := congrArg DynamicQuery.params ihr
    simp [bindStaged, stageWhere, evalDynamicWhere, List.map_append] at hl1 hl2 hr1 hr2 ⊢
    exact ⟨by simp [hl1, hr1], by simp [hl2, hr2]⟩
  | orE l r ihl ihr =>
    have hl1 := congrArg DynamicQuery.tokens ihl
    have hl2 := congrArg DynamicQuery.params ihl
    have hr1 := congrArg DynamicQuery.tokens ihr
    have hr2 := congrArg DynamicQuery.params ihr
    simp [bindStaged, stageWhere, evalDynamicWhere, List.map_append] at hl1 hl2 hr1 hr2 ⊢
    exact ⟨by simp [hl1, hr1], by simp [hl2, hr2]⟩
  | notE inner ih =>
    have h1 := congrArg DynamicQuery.tokens ih
    have h2 := congrArg DynamicQuery.params ih
    simp [bindStaged, stageWhere, evalDynamicWhere] at h1 h2 ⊢
    exact ⟨h1, h2⟩

/-- Full static SELECT query IR (mirrors `SelectQueryIR` in `ir.ts`). -/
structure SelectQuery where
  table : Ident
  projection : List (Ident × Ident) -- (jsKey, sqlCol)
  whereClause : Option WhereExpr
  limitSlot : Option SlotId
  offsetSlot : Option SlotId
  deriving DecidableEq, Repr

def evalDynamicSelect (env : SlotId → Val) (q : SelectQuery) : DynamicQuery :=
  let head : DynamicQuery :=
    { tokens := [.lit "select", .lit q.table], params := [] }
  let wq : DynamicQuery :=
    match q.whereClause with
    | none => { tokens := [], params := [] }
    | some w =>
      let dw := evalDynamicWhere env w
      { tokens := .lit " where " :: dw.tokens, params := dw.params }
  let lq : DynamicQuery :=
    match q.limitSlot with
    | none => { tokens := [], params := [] }
    | some s => { tokens := [.lit " limit ", .param], params := [env s] }
  let oq : DynamicQuery :=
    match q.offsetSlot with
    | none => { tokens := [], params := [] }
    | some s => { tokens := [.lit " offset ", .param], params := [env s] }
  head.append (wq.append (lq.append oq))

def stageSelect (q : SelectQuery) : StagedQuery :=
  let head : StagedQuery :=
    { tokens := [.lit "select", .lit q.table], slots := [] }
  let wq : StagedQuery :=
    match q.whereClause with
    | none => { tokens := [], slots := [] }
    | some w =>
      let sw := stageWhere w
      { tokens := .lit " where " :: sw.tokens, slots := sw.slots }
  let lq : StagedQuery :=
    match q.limitSlot with
    | none => { tokens := [], slots := [] }
    | some s => { tokens := [.lit " limit ", .param], slots := [s] }
  let oq : StagedQuery :=
    match q.offsetSlot with
    | none => { tokens := [], slots := [] }
    | some s => { tokens := [.lit " offset ", .param], slots := [s] }
  head.append (wq.append (lq.append oq))

/-- Theorem 1b: Full SELECT partial evaluation preserves SQL tokens and exact parameter order
    across WHERE + LIMIT + OFFSET. -/
theorem select_staging_preserves_sql_and_params (env : SlotId → Val) (q : SelectQuery) :
    bindStaged (stageSelect q) env = evalDynamicSelect env q := by
  rcases q with ⟨tbl, proj, whereClause, limitSlot, offsetSlot⟩
  cases whereClause with
  | none =>
    cases limitSlot <;> cases offsetSlot <;>
      simp [bindStaged, stageSelect, evalDynamicSelect, StagedQuery.append, DynamicQuery.append]
  | some w =>
    have hweq := where_staging_preserves_sql_and_params env w
    have ht : (stageWhere w).tokens = (evalDynamicWhere env w).tokens :=
      congrArg DynamicQuery.tokens hweq
    have hp : (stageWhere w).slots.map env = (evalDynamicWhere env w).params :=
      congrArg DynamicQuery.params hweq
    cases limitSlot <;> cases offsetSlot <;>
      simp [bindStaged, stageSelect, evalDynamicSelect, StagedQuery.append, DynamicQuery.append, ht, hp]

/-- Count parameter placeholder tokens in a SQL token stream. -/
def countParamTokens : List SqlToken → Nat
  | [] => 0
  | .param :: rest => 1 + countParamTokens rest
  | .lit _ :: rest => countParamTokens rest

private theorem countParamTokens_append (a b : List SqlToken) :
    countParamTokens (a ++ b) = countParamTokens a + countParamTokens b := by
  induction a with
  | nil => simp [countParamTokens]
  | cons t ts ih =>
    cases t with
    | lit _ => simp [countParamTokens, ih]
    | param => simp [countParamTokens, ih, Nat.add_assoc]

private theorem stageInList_param_count :
    ∀ (slots : List SlotId), countParamTokens (stageInList slots).tokens = (stageInList slots).slots.length
  | [] => rfl
  | [_] => rfl
  | _ :: s2 :: rest => by
    have ih := stageInList_param_count (s2 :: rest)
    simp [stageInList, countParamTokens, ih]
    omega

/-- Theorem 2a: Every staged WHERE expression emits the exact same number of
    parameter placeholders as bound slots. -/
theorem stageWhere_placeholder_count (w : WhereExpr) :
    countParamTokens (stageWhere w).tokens = (stageWhere w).slots.length := by
  induction w with
  | cmpParam op col s => rfl
  | cmpCol op lhs rhs => rfl
  | isNull col => rfl
  | isNotNull col => rfl
  | between col lo hi => rfl
  | inList col slots =>
    cases slots with
    | nil => rfl
    | cons s rest =>
      simp [stageWhere, qualColTok, countParamTokens_append, countParamTokens, stageInList_param_count]
  | andE l r ihl ihr =>
    simp [stageWhere, countParamTokens_append, countParamTokens, ihl, ihr]
  | orE l r ihl ihr =>
    simp [stageWhere, countParamTokens_append, countParamTokens, ihl, ihr]
  | notE inner ih =>
    simp [stageWhere, countParamTokens, ih]

/-- Extract the sequential 1-indexed Postgres `$k` placeholder numbers emitted for a token list. -/
def collectPgIndices (nextIdx : Nat) : List SqlToken → List Nat
  | [] => []
  | .lit _ :: rest => collectPgIndices nextIdx rest
  | .param :: rest => nextIdx :: collectPgIndices (nextIdx + 1) rest

/-- Build the canonical consecutive list `[start, start+1, ..., start+n-1]`. -/
def seqFrom (start : Nat) : Nat → List Nat
  | 0 => []
  | n + 1 => start :: seqFrom (start + 1) n

private theorem collectPgIndices_eq_seqFrom (toks : List SqlToken) :
    ∀ (start : Nat), collectPgIndices start toks = seqFrom start (countParamTokens toks) := by
  induction toks with
  | nil => intro start; rfl
  | cons t ts ih =>
    intro start
    cases t with
    | lit _ =>
      simp only [collectPgIndices, countParamTokens]
      exact ih start
    | param =>
      simp only [collectPgIndices, countParamTokens]
      rw [Nat.add_comm 1 (countParamTokens ts)]
      simp only [seqFrom, ih (start + 1)]

/-- Theorem 2b: Postgres placeholder numbering on any staged WHERE expression
    produces the exact bijection `[1, 2, ..., slots.length]`. -/
theorem pg_placeholder_numbering_bijection (w : WhereExpr) :
    collectPgIndices 1 (stageWhere w).tokens = seqFrom 1 (stageWhere w).slots.length := by
  rw [collectPgIndices_eq_seqFrom, stageWhere_placeholder_count]

/-- Render a SQL token stream to a concrete constant SQL string for the chosen dialect. -/
def renderSqlAux (d : Dialect) (nextIdx : Nat) : List SqlToken → String
  | [] => ""
  | .lit s :: rest => s ++ renderSqlAux d nextIdx rest
  | .param :: rest =>
    let ph := match d with
      | .sqlite => "?"
      | .pg => "$" ++ toString nextIdx
    ph ++ renderSqlAux d (nextIdx + 1) rest

def renderCompiledSql (d : Dialect) (q : SelectQuery) : String :=
  renderSqlAux d 1 (stageSelect q).tokens

/-- Theorem 3 (SQL Injection Non-Interference):
    For any query `q` and ANY two runtime environments `env₁, env₂`
    (including adversarial SQL injection strings), the compiled SQL string
    is strictly invariant — runtime values can NEVER enter SQL syntax. -/
theorem sql_injection_noninterference (d : Dialect) (q : SelectQuery)
    (env₁ env₂ : SlotId → Val) :
    (bindStaged (stageSelect q) env₁).tokens = (bindStaged (stageSelect q) env₂).tokens ∧
    renderSqlAux d 1 (bindStaged (stageSelect q) env₁).tokens = renderCompiledSql d q :=
  ⟨rfl, rfl⟩

/-- Monomorphic positional row hydration (as emitted by `codegen.ts`):
    walks projected `(jsKey, codec)` pairs alongside positional driver row values. -/
def hydrateMonomorphic (proj : List (Ident × (Val → Val))) (row : List Val) :
    List (Ident × Val) :=
  match proj, row with
  | [], _ => []
  | _, [] => []
  | (k, decode) :: ps, v :: vs => (k, decode v) :: hydrateMonomorphic ps vs

/-- Reference Drizzle generic `mapResultRow`: indexes into `row` by field index `idx`. -/
def mapResultRowDynamic (proj : List (Ident × (Val → Val))) (row : List Val) (idx : Nat) :
    List (Ident × Val) :=
  match proj with
  | [] => []
  | (k, decode) :: ps =>
    match row[idx]? with
    | none => []
    | some v => (k, decode v) :: mapResultRowDynamic ps row (idx + 1)

private theorem hydrate_eq_mapResultRow_drop (proj : List (Ident × (Val → Val))) :
    ∀ (row : List Val) (idx : Nat),
      hydrateMonomorphic proj (row.drop idx) = mapResultRowDynamic proj row idx := by
  induction proj with
  | nil =>
    intro row idx
    simp [hydrateMonomorphic, mapResultRowDynamic]
  | cons p ps ih =>
    intro row idx
    rcases p with ⟨k, decode⟩
    unfold mapResultRowDynamic
    cases hget : row[idx]? with
    | none =>
      have hge : row.length ≤ idx := by
        cases Nat.lt_or_ge idx row.length with
        | inl hlt =>
          have hsome : row[idx]? = some (row[idx]'hlt) := List.getElem?_eq_getElem hlt
          rw [hsome] at hget
          contradiction
        | inr hge => exact hge
      have hdrop : row.drop idx = [] := List.drop_eq_nil_of_le hge
      rw [hdrop]
      rfl
    | some v =>
      have hlt : idx < row.length := by
        cases Nat.lt_or_ge idx row.length with
        | inl hlt => exact hlt
        | inr hge =>
          have hnone : row[idx]? = none := List.getElem?_eq_none hge
          rw [hnone] at hget
          contradiction
      have hdrop : row.drop idx = v :: row.drop (idx + 1) := by
        have h1 : row[idx]'hlt = v := by
          have hsome : row[idx]? = some (row[idx]'hlt) := List.getElem?_eq_getElem hlt
          rw [hsome] at hget
          injection hget
        rw [← h1]
        exact List.drop_eq_getElem_cons hlt
      rw [hdrop]
      simp only [hydrateMonomorphic, ih row (idx + 1)]

/-- Theorem 4 (Static SQL Projection Equivalence):
    Monomorphic positional row hydration produces the exact same hydrated
    key-value record as Drizzle's generic runtime `mapResultRow`. -/
theorem static_projection_equiv (proj : List (Ident × (Val → Val))) (row : List Val) :
    hydrateMonomorphic proj row = mapResultRowDynamic proj row 0 := by
  simpa using hydrate_eq_mapResultRow_drop proj row 0

/-! ## Outer-Join (`LEFT JOIN`) All-Null Table Collapse -/

/-- Outer-join table hydration over nullable SQL columns (`Option Val`, where `none`
    is SQL `NULL`): if every projected column of a joined table is `none`, collapse the
    whole joined table record to `none` (`null` in JS); otherwise hydrate the record. -/
def hydrateOuterTable (cols : List (Ident × Option Val)) :
    Option (List (Ident × Option Val)) :=
  if cols.all (fun p => p.2.isNone) then none else some cols

/-- Theorem 5 (Bug-Hunt Outer-Join Null Collapse):
    An outer-joined table collapses to `none` iff every projected column in that table
    slice is SQL `NULL` (`none`). -/
theorem left_join_all_null_collapses (cols : List (Ident × Option Val)) :
    hydrateOuterTable cols = none ↔ cols.all (fun p => p.2.isNone) = true := by
  unfold hydrateOuterTable
  cases h : cols.all (fun p => p.2.isNone) <;> simp

/-! ## Adversarial Non-Vacuity Witnesses & Necessity Counterexamples -/

/-- Non-vacuity witness: `hydrateOuterTable` collapses an all-null LEFT JOIN slice to
    `none` and preserves `some cols` when even a single joined column is non-null. -/
example :
    hydrateOuterTable [("id", none), ("title", none)] = none ∧
    hydrateOuterTable [("id", some "1"), ("title", none)] =
      some [("id", some "1"), ("title", none)] := by
  decide

/-- Buggy naive SQL string interpolation that embeds user input directly into SQL text
    instead of binding it as a placeholder parameter. -/
def buggyInterpolateWhere (col : Ident) (userInput : String) : String :=
  "SELECT * FROM users WHERE " ++ col ++ " = '" ++ userInput ++ "'"

/-- Necessity counterexample: naively interpolating user input into SQL text changes the
    SQL template whenever `userInput` varies (`' OR '1'='1`), violating SQL-injection
    noninterference (whereas staged parameterized SQL keeps the SQL string invariant!). -/
theorem naive_sql_interpolation_violates_noninterference :
    ∃ (u1 u2 : String),
      buggyInterpolateWhere "email" u1 ≠ buggyInterpolateWhere "email" u2 := by
  exact ⟨"alice@example.com", "' OR '1'='1", by decide⟩

end AlloyKit.DrizzleSql
