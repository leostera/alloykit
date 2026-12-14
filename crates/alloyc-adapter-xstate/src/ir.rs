//! Pure intermediate representation and hierarchical-to-flat FSM lowering
//! for `alloyc-adapter-xstate`.

use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Map as JsonMap, Value as JsonValue};
use thiserror::Error;

/// Error returned when an XState v5 construct cannot be statically lowered.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct XStateUnsupportedError {
    pub message: String,
}

impl XStateUnsupportedError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateNodeKind {
    Atomic,
    Compound,
    Final,
}

/// Scalarized or raw JS function representation extracted by `analyze.rs`.
/// When `Scalar`, codegen emits a direct `(ctx, ev, params?)` call with
/// zero `{ context, event }` wrapper allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledFnExpr {
    Scalar {
        ctx_param: Option<String>,
        ev_param: Option<String>,
        params_param: Option<String>,
        body_js: String,
        is_block: bool,
    },
    Raw {
        fn_js: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamsMode {
    Expr,
    Fn,
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignValueIr {
    Expr(String),
    Fn(CompiledFnExpr),
    Dynamic(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignEntryIr {
    pub key: String,
    pub value: AssignValueIr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionIr {
    AssignObject {
        entries: Vec<AssignEntryIr>,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    AssignFn {
        fn_expr: CompiledFnExpr,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    EffectFn {
        fn_expr: CompiledFnExpr,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    NamedAction {
        name: String,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedActionIr {
    AssignObject {
        entries: Vec<AssignEntryIr>,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    AssignFn {
        fn_expr: CompiledFnExpr,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    EffectFn {
        fn_expr: CompiledFnExpr,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardIr {
    Fn {
        fn_expr: CompiledFnExpr,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    Named {
        name: String,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    Not(Box<GuardIr>),
    And(Vec<GuardIr>),
    Or(Vec<GuardIr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedGuardIr {
    Fn {
        fn_expr: CompiledFnExpr,
        params_js: Option<String>,
        params_mode: Option<ParamsMode>,
    },
    Not(Box<ResolvedGuardIr>),
    And(Vec<ResolvedGuardIr>),
    Or(Vec<ResolvedGuardIr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTransitionIr {
    pub target: Option<String>,
    pub reenter: bool,
    pub guard: Option<GuardIr>,
    pub actions: Vec<ActionIr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventTransitionGroupIr {
    pub event_type: String,
    pub transitions: Vec<RawTransitionIr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputSpecIr {
    Expr(String),
    Fn(CompiledFnExpr),
    Dynamic(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateNodeIr {
    pub key: String,
    pub path: Vec<String>,
    pub custom_id: Option<String>,
    pub kind: StateNodeKind,
    pub initial: Option<String>,
    pub entry: Vec<ActionIr>,
    pub exit: Vec<ActionIr>,
    pub on: Vec<EventTransitionGroupIr>,
    pub always: Vec<RawTransitionIr>,
    pub on_done: Vec<RawTransitionIr>,
    pub tags: Vec<String>,
    pub output: Option<OutputSpecIr>,
    pub states: Vec<StateNodeIr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextInitIr {
    None,
    Expr(String),
    Factory(String),
    Dynamic(String),
}

#[derive(Debug, Clone)]
pub struct MachineIr {
    pub id: String,
    pub var_name: String,
    pub context_init: ContextInitIr,
    pub output: Option<OutputSpecIr>,
    pub named_guards: FxHashMap<String, CompiledFnExpr>,
    pub named_actions: FxHashMap<String, ActionIr>,
    pub root: StateNodeIr,
}

/// A single flattened, fully resolved transition edge in the integer-tagged FSM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatTransitionIr {
    pub guard: Option<ResolvedGuardIr>,
    pub exit_actions: Vec<ResolvedActionIr>,
    pub transition_actions: Vec<ResolvedActionIr>,
    pub entry_actions: Vec<ResolvedActionIr>,
    pub target_state_id: usize,
    pub is_targetless: bool,
    /// True iff the transition actually enters the target leaf state (triggers nested `onDone`).
    pub enters_target_leaf: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatEventCaseIr {
    pub event_type: String,
    pub branches: Vec<FlatTransitionIr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatOnDoneIr {
    pub done_event_type: String,
    pub output: Option<OutputSpecIr>,
    pub branches: Vec<FlatTransitionIr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatStateIr {
    pub id: usize,
    pub path: Vec<String>,
    /// Exact XState v5 snapshot value (e.g. `"idle"` or `{ "parent": "child" }`).
    pub value: JsonValue,
    /// All dot-paths matched by this state (e.g. `["parent", "parent.child"]`).
    pub match_paths: Vec<String>,
    pub tags: Vec<String>,
    pub is_top_level_final: bool,
    pub final_output: Option<OutputSpecIr>,
    /// Exit actions executed bottom-up (final leaf -> root) upon reaching a top-level final state.
    pub final_exit_actions: Vec<ResolvedActionIr>,
    pub event_cases: Vec<FlatEventCaseIr>,
    pub wildcard_branches: Vec<FlatTransitionIr>,
    pub always_branches: Vec<FlatTransitionIr>,
    pub on_done: Option<FlatOnDoneIr>,
}

#[derive(Debug, Clone)]
pub struct FlatFsmIr {
    pub id: String,
    pub context_init: ContextInitIr,
    pub machine_output: Option<OutputSpecIr>,
    pub initial_state_id: usize,
    pub initial_entry_actions: Vec<ResolvedActionIr>,
    pub states: Vec<FlatStateIr>,
    pub has_always_or_nested_done: bool,
}

struct TreeNode<'a> {
    ir: &'a StateNodeIr,
    parent: Option<usize>,
    full_id: String,
    children: FxHashMap<String, usize>,
    ancestors_top_down: Vec<usize>,
    leaf_id: Option<usize>,
}

struct TreeArena<'a> {
    nodes: Vec<TreeNode<'a>>,
    by_id: FxHashMap<String, usize>,
    leaves: Vec<usize>,
    machine_id: &'a str,
}

impl<'a> TreeArena<'a> {
    fn build(machine: &'a MachineIr) -> Result<Self, XStateUnsupportedError> {
        let mut arena = Self {
            nodes: Vec::new(),
            by_id: FxHashMap::default(),
            leaves: Vec::new(),
            machine_id: &machine.id,
        };
        arena.build_node(&machine.root, None)?;
        if arena.leaves.is_empty() {
            return Err(XStateUnsupportedError::new(format!(
                "Machine \"{}\" has no leaf states",
                machine.id
            )));
        }
        Ok(arena)
    }

    fn build_node(
        &mut self,
        node_ir: &'a StateNodeIr,
        parent: Option<usize>,
    ) -> Result<usize, XStateUnsupportedError> {
        if node_ir.key == "__proto__" {
            return Err(XStateUnsupportedError::new(
                "State key \"__proto__\" is unsupported",
            ));
        }
        let full_id = if node_ir.path.is_empty() {
            self.machine_id.to_string()
        } else {
            format!("{}.{}", self.machine_id, node_ir.path.join("."))
        };

        let idx = self.nodes.len();
        let mut ancestors_top_down = match parent {
            Some(p) => self.nodes[p].ancestors_top_down.clone(),
            None => Vec::new(),
        };
        ancestors_top_down.push(idx);

        self.nodes.push(TreeNode {
            ir: node_ir,
            parent,
            full_id: full_id.clone(),
            children: FxHashMap::default(),
            ancestors_top_down,
            leaf_id: None,
        });

        self.by_id.insert(full_id.clone(), idx);
        if let Some(custom) = &node_ir.custom_id {
            self.by_id.insert(custom.clone(), idx);
        }

        for child_ir in &node_ir.states {
            let child_idx = self.build_node(child_ir, Some(idx))?;
            self.nodes[idx]
                .children
                .insert(child_ir.key.clone(), child_idx);
        }

        let num_children = self.nodes[idx].children.len();
        match node_ir.kind {
            StateNodeKind::Atomic | StateNodeKind::Final => {
                if num_children > 0 {
                    return Err(XStateUnsupportedError::new(format!(
                        "Atomic/final state \"{full_id}\" cannot have child states"
                    )));
                }
                let leaf_id = self.leaves.len();
                self.nodes[idx].leaf_id = Some(leaf_id);
                self.leaves.push(idx);
            }
            StateNodeKind::Compound => {
                if num_children == 0 {
                    return Err(XStateUnsupportedError::new(format!(
                        "Compound state \"{full_id}\" has no child states"
                    )));
                }
            }
        }

        Ok(idx)
    }

    fn is_descendant(&self, node: usize, ancestor: usize) -> bool {
        let mut cur = self.nodes[node].parent;
        while let Some(p) = cur {
            if p == ancestor {
                return true;
            }
            cur = self.nodes[p].parent;
        }
        false
    }

    fn find_lca(&self, a: usize, b: usize) -> Option<usize> {
        let mut ca = self.nodes[a].parent;
        while let Some(anc) = ca {
            if self.is_descendant(b, anc) {
                return Some(anc);
            }
            ca = self.nodes[anc].parent;
        }
        None
    }

    fn descend_to_initial_leaf(
        &self,
        start: usize,
    ) -> Result<(usize, Vec<usize>), XStateUnsupportedError> {
        let mut chain = Vec::new();
        let mut cur = start;
        let mut seen = FxHashSet::default();
        while self.nodes[cur].ir.kind == StateNodeKind::Compound {
            if !seen.insert(cur) {
                return Err(XStateUnsupportedError::new(format!(
                    "Cycle in initial states at \"{}\"",
                    self.nodes[cur].full_id
                )));
            }
            let init_key = self.nodes[cur].ir.initial.as_deref().ok_or_else(|| {
                XStateUnsupportedError::new(format!(
                    "Compound state \"{}\" missing initial",
                    self.nodes[cur].full_id
                ))
            })?;
            let next = *self.nodes[cur].children.get(init_key).ok_or_else(|| {
                XStateUnsupportedError::new(format!(
                    "Compound state \"{}\" initial \"{init_key}\" not found",
                    self.nodes[cur].full_id
                ))
            })?;
            chain.push(next);
            cur = next;
        }
        Ok((cur, chain))
    }

    fn resolve_target(
        &self,
        declaring: usize,
        raw_target: &str,
    ) -> Result<usize, XStateUnsupportedError> {
        if let Some(ref_id) = raw_target.strip_prefix('#') {
            return self.by_id.get(ref_id).copied().ok_or_else(|| {
                XStateUnsupportedError::new(format!(
                    "Unresolved absolute target \"{raw_target}\""
                ))
            });
        }
        if let Some(child_path) = raw_target.strip_prefix('.') {
            let mut cur = Some(declaring);
            for part in child_path.split('.') {
                cur = cur.and_then(|idx| self.nodes[idx].children.get(part).copied());
            }
            return cur.ok_or_else(|| {
                XStateUnsupportedError::new(format!(
                    "Unresolved child target \"{raw_target}\" from \"{}\"",
                    self.nodes[declaring].full_id
                ))
            });
        }
        let base = self.nodes[declaring].parent.unwrap_or(0);
        let mut cur = Some(base);
        for part in raw_target.split('.') {
            cur = cur.and_then(|idx| self.nodes[idx].children.get(part).copied());
        }
        cur.ok_or_else(|| {
            XStateUnsupportedError::new(format!(
                "Unresolved target \"{raw_target}\" from \"{}\"",
                self.nodes[declaring].full_id
            ))
        })
    }
}

fn build_state_value(path: &[String]) -> JsonValue {
    if path.is_empty() {
        return JsonValue::Object(JsonMap::new());
    }
    let last = &path[path.len() - 1];
    if path.len() == 1 {
        return JsonValue::String(last.clone());
    }
    let mut cur = JsonValue::String(last.clone());
    for seg in path[..path.len() - 1].iter().rev() {
        let mut map = JsonMap::new();
        map.insert(seg.clone(), cur);
        cur = JsonValue::Object(map);
    }
    cur
}

fn build_match_paths(path: &[String]) -> Vec<String> {
    (1..=path.len()).map(|i| path[..i].join(".")).collect()
}

fn resolve_guard(
    guard: &GuardIr,
    named_guards: &FxHashMap<String, CompiledFnExpr>,
) -> Result<ResolvedGuardIr, XStateUnsupportedError> {
    match guard {
        GuardIr::Fn {
            fn_expr,
            params_js,
            params_mode,
        } => Ok(ResolvedGuardIr::Fn {
            fn_expr: fn_expr.clone(),
            params_js: params_js.clone(),
            params_mode: *params_mode,
        }),
        GuardIr::Named {
            name,
            params_js,
            params_mode,
        } => {
            let fn_expr = named_guards.get(name).ok_or_else(|| {
                XStateUnsupportedError::new(format!("Unresolved named guard \"{name}\""))
            })?;
            Ok(ResolvedGuardIr::Fn {
                fn_expr: fn_expr.clone(),
                params_js: params_js.clone(),
                params_mode: *params_mode,
            })
        }
        GuardIr::Not(inner) => Ok(ResolvedGuardIr::Not(Box::new(resolve_guard(
            inner,
            named_guards,
        )?))),
        GuardIr::And(gs) => {
            let mut out = Vec::with_capacity(gs.len());
            for g in gs {
                out.push(resolve_guard(g, named_guards)?);
            }
            Ok(ResolvedGuardIr::And(out))
        }
        GuardIr::Or(gs) => {
            let mut out = Vec::with_capacity(gs.len());
            for g in gs {
                out.push(resolve_guard(g, named_guards)?);
            }
            Ok(ResolvedGuardIr::Or(out))
        }
    }
}

fn resolve_action(
    action: &ActionIr,
    named_actions: &FxHashMap<String, ActionIr>,
    depth: usize,
) -> Result<ResolvedActionIr, XStateUnsupportedError> {
    if depth > 8 {
        return Err(XStateUnsupportedError::new(
            "Cyclic named action reference",
        ));
    }
    match action {
        ActionIr::AssignObject {
            entries,
            params_js,
            params_mode,
        } => Ok(ResolvedActionIr::AssignObject {
            entries: entries.clone(),
            params_js: params_js.clone(),
            params_mode: *params_mode,
        }),
        ActionIr::AssignFn {
            fn_expr,
            params_js,
            params_mode,
        } => Ok(ResolvedActionIr::AssignFn {
            fn_expr: fn_expr.clone(),
            params_js: params_js.clone(),
            params_mode: *params_mode,
        }),
        ActionIr::EffectFn {
            fn_expr,
            params_js,
            params_mode,
        } => Ok(ResolvedActionIr::EffectFn {
            fn_expr: fn_expr.clone(),
            params_js: params_js.clone(),
            params_mode: *params_mode,
        }),
        ActionIr::NamedAction {
            name,
            params_js,
            params_mode,
        } => {
            let target = named_actions.get(name).ok_or_else(|| {
                XStateUnsupportedError::new(format!("Unresolved named action \"{name}\""))
            })?;
            let mut resolved = resolve_action(target, named_actions, depth + 1)?;
            if params_js.is_some() {
                match &mut resolved {
                    ResolvedActionIr::AssignObject {
                        params_js: pjs,
                        params_mode: pm,
                        ..
                    }
                    | ResolvedActionIr::AssignFn {
                        params_js: pjs,
                        params_mode: pm,
                        ..
                    }
                    | ResolvedActionIr::EffectFn {
                        params_js: pjs,
                        params_mode: pm,
                        ..
                    } => {
                        *pjs = params_js.clone();
                        if params_mode.is_some() {
                            *pm = *params_mode;
                        }
                    }
                }
            }
            Ok(resolved)
        }
    }
}

fn resolve_actions(
    actions: &[ActionIr],
    named_actions: &FxHashMap<String, ActionIr>,
) -> Result<Vec<ResolvedActionIr>, XStateUnsupportedError> {
    let mut out = Vec::with_capacity(actions.len());
    for a in actions {
        out.push(resolve_action(a, named_actions, 0)?);
    }
    Ok(out)
}

fn prune_after_unconditional(branches: Vec<FlatTransitionIr>) -> Vec<FlatTransitionIr> {
    let mut out = Vec::with_capacity(branches.len());
    for b in branches {
        let is_unconditional = b.guard.is_none();
        out.push(b);
        if is_unconditional {
            break;
        }
    }
    out
}

fn lower_transition(
    arena: &TreeArena<'_>,
    machine: &MachineIr,
    active_leaf: usize,
    declaring: usize,
    tr: &RawTransitionIr,
) -> Result<FlatTransitionIr, XStateUnsupportedError> {
    let guard = match &tr.guard {
        Some(g) => Some(resolve_guard(g, &machine.named_guards)?),
        None => None,
    };
    let transition_actions = resolve_actions(&tr.actions, &machine.named_actions)?;

    let Some(raw_target) = tr.target.as_deref() else {
        let active_leaf_id = arena.nodes[active_leaf].leaf_id.unwrap_or(0);
        return Ok(FlatTransitionIr {
            guard,
            exit_actions: Vec::new(),
            transition_actions,
            entry_actions: Vec::new(),
            target_state_id: active_leaf_id,
            is_targetless: true,
            enters_target_leaf: false,
        });
    };

    let target_node = arena.resolve_target(declaring, raw_target)?;
    let (target_leaf, initial_chain) = arena.descend_to_initial_leaf(target_node)?;

    // Exact XState v5 getTransitionDomain
    let domain: Option<usize> =
        if !tr.reenter && (target_node == declaring || arena.is_descendant(target_node, declaring))
        {
            Some(declaring)
        } else if let Some(lca) = arena.find_lca(target_node, declaring) {
            Some(lca)
        } else if tr.reenter {
            None
        } else {
            Some(0) // root
        };

    // Exact XState v5 computeExitSet (ordered bottom-up: deepest active leaf first)
    let mut exit_nodes = Vec::new();
    for &n in arena.nodes[active_leaf].ancestors_top_down.iter().rev() {
        let should_exit = match domain {
            None => true,
            Some(d) => {
                arena.is_descendant(n, d) || (tr.reenter && declaring == d && n == d)
            }
        };
        if should_exit {
            exit_nodes.push(n);
        }
    }

    // Exact XState v5 computeEntrySet (ordered top-down: shallowest first)
    let mut enter_set = FxHashSet::default();
    let enter_target = declaring != target_node || Some(declaring) != domain || tr.reenter;
    if enter_target {
        for &anc in &arena.nodes[target_node].ancestors_top_down {
            if domain.is_none_or(|d| arena.is_descendant(anc, d)) {
                enter_set.insert(anc);
            }
        }
        enter_set.insert(target_node);
    }
    for init_node in initial_chain {
        enter_set.insert(init_node);
    }

    let mut entry_nodes = Vec::new();
    for &anc in &arena.nodes[target_leaf].ancestors_top_down {
        if enter_set.contains(&anc) {
            entry_nodes.push(anc);
        }
    }

    let mut exit_actions = Vec::new();
    for n in exit_nodes {
        exit_actions.extend(resolve_actions(&arena.nodes[n].ir.exit, &machine.named_actions)?);
    }
    let mut entry_actions = Vec::new();
    for n in entry_nodes {
        entry_actions.extend(resolve_actions(&arena.nodes[n].ir.entry, &machine.named_actions)?);
    }

    Ok(FlatTransitionIr {
        guard,
        exit_actions,
        transition_actions,
        entry_actions,
        target_state_id: arena.nodes[target_leaf].leaf_id.unwrap_or(0),
        is_targetless: false,
        enters_target_leaf: enter_set.contains(&target_leaf),
    })
}

/// Lower a hierarchical XState v5 `MachineIr` into a flat integer-tagged `FlatFsmIr`.
///
/// Preserves exact SCXML / XState v5 semantics:
///   - Bottom-up child-before-parent event resolution (specific before `"*"` at each level)
///   - Guard evaluation in declaration order with fallthrough on failure
///   - Exact SCXML transition domain / LCA exit & entry sets
///   - Exit (bottom-up) -> Transition actions (in-order) -> Entry (top-down)
///   - Initial entry + eventless `always` + nested `onDone` microsteps
pub fn lower_machine_to_flat_fsm(machine: &MachineIr) -> Result<FlatFsmIr, XStateUnsupportedError> {
    let arena = TreeArena::build(machine)?;

    // Initial state + initial entry actions (top-down from root to initial leaf)
    let (initial_leaf, _) = arena.descend_to_initial_leaf(0)?;
    let mut initial_entry_actions = Vec::new();
    for &anc in &arena.nodes[initial_leaf].ancestors_top_down {
        initial_entry_actions.extend(resolve_actions(
            &arena.nodes[anc].ir.entry,
            &machine.named_actions,
        )?);
    }

    let mut has_always_or_nested_done = false;
    let mut flat_states = Vec::with_capacity(arena.leaves.len());

    for &leaf in &arena.leaves {
        // Collect all specific event types handled by leaf or any ancestor (child-first order)
        let mut specific_event_order: Vec<&str> = Vec::new();
        let mut seen_events: FxHashSet<&str> = FxHashSet::default();
        for &anc in arena.nodes[leaf].ancestors_top_down.iter().rev() {
            for grp in &arena.nodes[anc].ir.on {
                // Audit #17 Round 3: Partial wildcard event descriptors like `"order.*"` are NOT
                // exact string switch keys in XState v5! Fall back cleanly to native XState.
                if grp.event_type != "*" && grp.event_type.contains('*') {
                    return Err(XStateUnsupportedError::new(format!(
                        "Partial wildcard event descriptor \"{}\" requires native XState matching",
                        grp.event_type
                    )));
                }
                if grp.event_type != "*" && seen_events.insert(grp.event_type.as_str()) {
                    specific_event_order.push(grp.event_type.as_str());
                }
            }
        }

        // For each specific event E: walk bottom-up; at each ancestor check specific E FIRST, then "*"
        let mut event_cases = Vec::new();
        for ev_type in specific_event_order {
            let mut branches = Vec::new();
            for &anc in arena.nodes[leaf].ancestors_top_down.iter().rev() {
                for grp in &arena.nodes[anc].ir.on {
                    if grp.event_type == ev_type {
                        for tr in &grp.transitions {
                            branches.push(lower_transition(&arena, machine, leaf, anc, tr)?);
                        }
                    }
                }
                for grp in &arena.nodes[anc].ir.on {
                    if grp.event_type == "*" {
                        for tr in &grp.transitions {
                            branches.push(lower_transition(&arena, machine, leaf, anc, tr)?);
                        }
                    }
                }
            }
            let pruned = prune_after_unconditional(branches);
            if !pruned.is_empty() {
                event_cases.push(FlatEventCaseIr {
                    event_type: ev_type.to_string(),
                    branches: pruned,
                });
            }
        }

        // Wildcard branches for events NOT in specific_event_order
        let mut wild_raw = Vec::new();
        for &anc in arena.nodes[leaf].ancestors_top_down.iter().rev() {
            for grp in &arena.nodes[anc].ir.on {
                if grp.event_type == "*" {
                    for tr in &grp.transitions {
                        wild_raw.push(lower_transition(&arena, machine, leaf, anc, tr)?);
                    }
                }
            }
        }
        let wildcard_branches = prune_after_unconditional(wild_raw);

        // Eventless `always` branches (bottom-up: child always before parent always)
        let mut always_raw = Vec::new();
        for &anc in arena.nodes[leaf].ancestors_top_down.iter().rev() {
            for tr in &arena.nodes[anc].ir.always {
                always_raw.push(lower_transition(&arena, machine, leaf, anc, tr)?);
            }
        }
        let always_branches = prune_after_unconditional(always_raw);
        if !always_branches.is_empty() {
            has_always_or_nested_done = true;
        }

        // Top-level final exit actions & nested final `onDone`
        let leaf_node = &arena.nodes[leaf];
        let is_top_level_final =
            leaf_node.ir.kind == StateNodeKind::Final && leaf_node.parent == Some(0);
        let mut final_exit_actions = Vec::new();
        if is_top_level_final {
            for &anc in leaf_node.ancestors_top_down.iter().rev() {
                final_exit_actions.extend(resolve_actions(
                    &arena.nodes[anc].ir.exit,
                    &machine.named_actions,
                )?);
            }
        }

        let mut on_done = None;
        if leaf_node.ir.kind == StateNodeKind::Final
            && let Some(parent) = leaf_node.parent
                && parent != 0 && !arena.nodes[parent].ir.on_done.is_empty() {
                    let mut raw_done = Vec::new();
                    for tr in &arena.nodes[parent].ir.on_done {
                        raw_done.push(lower_transition(&arena, machine, leaf, parent, tr)?);
                    }
                    let done_branches = prune_after_unconditional(raw_done);
                    if !done_branches.is_empty() {
                        has_always_or_nested_done = true;
                        on_done = Some(FlatOnDoneIr {
                            done_event_type: format!(
                                "xstate.done.state.{}",
                                arena.nodes[parent].full_id
                            ),
                            output: leaf_node.ir.output.clone(),
                            branches: done_branches,
                        });
                    }
                }

        // Collect deduplicated tags along ancestors_top_down (preserving insertion order)
        let mut tags = Vec::new();
        let mut seen_tags = FxHashSet::default();
        for &anc in &leaf_node.ancestors_top_down {
            for t in &arena.nodes[anc].ir.tags {
                if seen_tags.insert(t.as_str()) {
                    tags.push(t.clone());
                }
            }
        }

        flat_states.push(FlatStateIr {
            id: leaf_node.leaf_id.unwrap_or(0),
            path: leaf_node.ir.path.clone(),
            value: build_state_value(&leaf_node.ir.path),
            match_paths: build_match_paths(&leaf_node.ir.path),
            tags,
            is_top_level_final,
            final_output: leaf_node.ir.output.clone(),
            final_exit_actions,
            event_cases,
            wildcard_branches,
            always_branches,
            on_done,
        });
    }

    Ok(FlatFsmIr {
        id: machine.id.clone(),
        context_init: machine.context_init.clone(),
        machine_output: machine.output.clone(),
        initial_state_id: arena.nodes[initial_leaf].leaf_id.unwrap_or(0),
        initial_entry_actions,
        states: flat_states,
        has_always_or_nested_done,
    })
}
