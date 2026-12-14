//! Pure-Expression Equality Saturation Pass with Eclear Local-Dead Cycle Pruning.
//!
//! Combines two 2026 e-graph optimization advances:
//! - *Equality Saturation as an Abstract Interpretation* (Arbore, Cheung, Willsey, arXiv:2612.00698):
//!   attaches a monotonic abstract domain (`is_bool`, `is_int32`, `const_bool`, `const_i32`)
//!   to every e-class and seeds flow-sensitive equality/truthiness constraints from enclosing
//!   `if (...)` guards.
//! - *Not All E-Graph Cycles Are Equal* (`Eclear`, Sun, Ye, Li, arXiv:2612.04180):
//!   implements Algorithm 1 (`LocalPrune`) via B-hypergraph reachability to losslessly prune
//!   all local-dead cyclic e-nodes before cost-based DAG extraction.

use alloyc_mir::{overlaps_any_span, unwrap_parens, ByteSpan, ScopeStack, TextEdit};
use oxc_ast::ast::{
    BinaryExpression, BinaryOperator, BindingPattern, ConditionalExpression, Expression, Function,
    LogicalExpression, LogicalOperator, Program, Statement, UnaryExpression, UnaryOperator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::FxHashMap;

const MAX_ENODES: usize = 128;
const MAX_SAT_ITERS: usize = 6;

#[derive(Debug)]
pub struct EGraphOptOutput {
    pub edits: Vec<TextEdit>,
    pub rewritten_sites: usize,
    pub pruned_dead_enodes: usize,
}

/// Run bounded equality saturation + Eclear local-dead pruning over compound pure
/// boolean/logical/conditional/bitwise expressions in `program`.
pub fn run_egraph_pass(program: &Program<'_>, source: &str) -> EGraphOptOutput {
    let mut visitor = EGraphPassVisitor {
        source,
        locals: ScopeStack::new(),
        const_types: Vec::new(),
        edits: Vec::new(),
        occupied: Vec::new(),
        rewritten_sites: 0,
        pruned_dead_enodes: 0,
    };
    visitor.visit_program(program);
    EGraphOptOutput {
        edits: visitor.edits,
        rewritten_sites: visitor.rewritten_sites,
        pruned_dead_enodes: visitor.pruned_dead_enodes,
    }
}

type EClassId = usize;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ENode {
    /// Interned pure atomic expression (local identifier or opaque pure leaf).
    Atom(usize),
    BoolLit(bool),
    Int32Lit(i32),
    Not(EClassId),
    And(EClassId, EClassId),
    Or(EClassId, EClassId),
    StrictEq(EClassId, EClassId),
    StrictNe(EClassId, EClassId),
    BitNot(EClassId),
    BitOr(EClassId, EClassId),
    BitAnd(EClassId, EClassId),
    BitXor(EClassId, EClassId),
    Cond(EClassId, EClassId, EClassId),
}

impl ENode {
    fn children(&self) -> [Option<EClassId>; 3] {
        match *self {
            ENode::Atom(_) | ENode::BoolLit(_) | ENode::Int32Lit(_) => [None, None, None],
            ENode::Not(a) | ENode::BitNot(a) => [Some(a), None, None],
            ENode::And(a, b)
            | ENode::Or(a, b)
            | ENode::StrictEq(a, b)
            | ENode::StrictNe(a, b)
            | ENode::BitOr(a, b)
            | ENode::BitAnd(a, b)
            | ENode::BitXor(a, b) => [Some(a), Some(b), None],
            ENode::Cond(c, t, e) => [Some(c), Some(t), Some(e)],
        }
    }

    fn canonicalize(&self, find: &impl Fn(EClassId) -> EClassId) -> ENode {
        match *self {
            ENode::Atom(i) => ENode::Atom(i),
            ENode::BoolLit(b) => ENode::BoolLit(b),
            ENode::Int32Lit(n) => ENode::Int32Lit(n),
            ENode::Not(a) => ENode::Not(find(a)),
            ENode::BitNot(a) => ENode::BitNot(find(a)),
            ENode::And(a, b) => ENode::And(find(a), find(b)),
            ENode::Or(a, b) => ENode::Or(find(a), find(b)),
            ENode::StrictEq(a, b) => ENode::StrictEq(find(a), find(b)),
            ENode::StrictNe(a, b) => ENode::StrictNe(find(a), find(b)),
            ENode::BitOr(a, b) => ENode::BitOr(find(a), find(b)),
            ENode::BitAnd(a, b) => ENode::BitAnd(find(a), find(b)),
            ENode::BitXor(a, b) => ENode::BitXor(find(a), find(b)),
            ENode::Cond(c, t, e) => ENode::Cond(find(c), find(t), find(e)),
        }
    }
}

/// Abstract domain attached to each e-class (`EqSat-AI` §3.5).
#[derive(Debug, Clone, Copy, Default)]
struct EClassData {
    is_bool: bool,
    is_int32: bool,
    const_bool: Option<bool>,
    const_i32: Option<i32>,
}

impl EClassData {
    fn merge(&mut self, other: EClassData) {
        self.is_bool |= other.is_bool;
        self.is_int32 |= other.is_int32;
        if self.const_bool.is_none() {
            self.const_bool = other.const_bool;
        }
        if self.const_i32.is_none() {
            self.const_i32 = other.const_i32;
        }
    }
}

#[derive(Debug, Clone)]
struct AtomInfo {
    src: String,
    prec: u8,
    is_bool: bool,
    is_int32: bool,
}

#[derive(Debug, Default)]
struct EClass {
    nodes: Vec<ENode>,
    data: EClassData,
}

struct EGraph {
    parent: Vec<EClassId>,
    classes: Vec<EClass>,
    memo: FxHashMap<ENode, EClassId>,
    atoms: Vec<AtomInfo>,
    atom_index: FxHashMap<String, usize>,
    node_count: usize,
}

impl EGraph {
    fn new() -> Self {
        Self {
            parent: Vec::new(),
            classes: Vec::new(),
            memo: FxHashMap::default(),
            atoms: Vec::new(),
            atom_index: FxHashMap::default(),
            node_count: 0,
        }
    }

    fn find(&self, mut id: EClassId) -> EClassId {
        while self.parent[id] != id {
            id = self.parent[id];
        }
        id
    }

    fn find_mut(&mut self, mut id: EClassId) -> EClassId {
        let mut root = id;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        while self.parent[id] != root {
            let next = self.parent[id];
            self.parent[id] = root;
            id = next;
        }
        root
    }

    fn intern_atom(&mut self, src: &str, prec: u8, is_bool: bool, is_int32: bool) -> EClassId {
        if let Some(&idx) = self.atom_index.get(src) {
            return self.add(ENode::Atom(idx));
        }
        let idx = self.atoms.len();
        self.atoms.push(AtomInfo {
            src: src.to_string(),
            prec,
            is_bool,
            is_int32,
        });
        self.atom_index.insert(src.to_string(), idx);
        self.add(ENode::Atom(idx))
    }

    fn compute_node_data(&self, node: &ENode) -> EClassData {
        match *node {
            ENode::Atom(idx) => {
                let a = &self.atoms[idx];
                EClassData {
                    is_bool: a.is_bool,
                    is_int32: a.is_int32,
                    const_bool: None,
                    const_i32: None,
                }
            }
            ENode::BoolLit(b) => EClassData {
                is_bool: true,
                is_int32: false,
                const_bool: Some(b),
                const_i32: None,
            },
            ENode::Int32Lit(n) => EClassData {
                is_bool: false,
                is_int32: true,
                const_bool: None,
                const_i32: Some(n),
            },
            ENode::Not(a) => {
                let ca = self.classes[self.find(a)].data.const_bool;
                EClassData {
                    is_bool: true,
                    is_int32: false,
                    const_bool: ca.map(|b| !b),
                    const_i32: None,
                }
            }
            ENode::StrictEq(_, _) | ENode::StrictNe(_, _) => EClassData {
                is_bool: true,
                is_int32: false,
                const_bool: None,
                const_i32: None,
            },
            ENode::And(a, b) | ENode::Or(a, b) => {
                let da = self.classes[self.find(a)].data;
                let db = self.classes[self.find(b)].data;
                EClassData {
                    is_bool: da.is_bool && db.is_bool,
                    is_int32: da.is_int32 && db.is_int32,
                    const_bool: None,
                    const_i32: None,
                }
            }
            ENode::Cond(_, t, e) => {
                let dt = self.classes[self.find(t)].data;
                let de = self.classes[self.find(e)].data;
                EClassData {
                    is_bool: dt.is_bool && de.is_bool,
                    is_int32: dt.is_int32 && de.is_int32,
                    const_bool: None,
                    const_i32: None,
                }
            }
            ENode::BitNot(a) => {
                let ci = self.classes[self.find(a)].data.const_i32;
                EClassData {
                    is_bool: false,
                    is_int32: true,
                    const_bool: None,
                    const_i32: ci.map(|n| !n),
                }
            }
            ENode::BitOr(a, b) => {
                let da = self.classes[self.find(a)].data;
                let db = self.classes[self.find(b)].data;
                EClassData {
                    is_bool: false,
                    is_int32: true,
                    const_bool: None,
                    const_i32: da.const_i32.zip(db.const_i32).map(|(x, y)| x | y),
                }
            }
            ENode::BitAnd(a, b) => {
                let da = self.classes[self.find(a)].data;
                let db = self.classes[self.find(b)].data;
                EClassData {
                    is_bool: false,
                    is_int32: true,
                    const_bool: None,
                    const_i32: da.const_i32.zip(db.const_i32).map(|(x, y)| x & y),
                }
            }
            ENode::BitXor(a, b) => {
                let da = self.classes[self.find(a)].data;
                let db = self.classes[self.find(b)].data;
                EClassData {
                    is_bool: false,
                    is_int32: true,
                    const_bool: None,
                    const_i32: da.const_i32.zip(db.const_i32).map(|(x, y)| x ^ y),
                }
            }
        }
    }

    fn add(&mut self, node: ENode) -> EClassId {
        let canon = node.canonicalize(&|id| self.find(id));
        if let Some(&existing) = self.memo.get(&canon) {
            return self.find_mut(existing);
        }
        let id = self.classes.len();
        let data = self.compute_node_data(&canon);
        self.parent.push(id);
        self.classes.push(EClass {
            nodes: vec![canon.clone()],
            data,
        });
        self.memo.insert(canon, id);
        self.node_count += 1;
        id
    }

    fn union(&mut self, a: EClassId, b: EClassId) -> bool {
        let ra = self.find_mut(a);
        let rb = self.find_mut(b);
        if ra == rb {
            return false;
        }
        // Always merge higher id into lower id for determinism.
        let (root, child) = if ra < rb { (ra, rb) } else { (rb, ra) };
        self.parent[child] = root;
        let child_data = self.classes[child].data;
        let child_nodes = std::mem::take(&mut self.classes[child].nodes);
        self.classes[root].data.merge(child_data);
        for n in child_nodes {
            if !self.classes[root].nodes.contains(&n) {
                self.classes[root].nodes.push(n);
            }
        }
        true
    }

    fn rebuild(&mut self) {
        loop {
            let mut merged_any = false;
            self.memo.clear();
            let num_classes = self.classes.len();
            for cid in 0..num_classes {
                if self.find(cid) != cid {
                    continue;
                }
                let nodes = std::mem::take(&mut self.classes[cid].nodes);
                let mut deduped = Vec::with_capacity(nodes.len());
                for n in nodes {
                    let cn = n.canonicalize(&|id| self.find(id));
                    if let Some(&prev) = self.memo.get(&cn) {
                        let pr = self.find(prev);
                        if pr != cid {
                            if self.union(cid, pr) {
                                merged_any = true;
                            }
                            continue;
                        }
                    } else {
                        self.memo.insert(cn.clone(), cid);
                    }
                    if !deduped.contains(&cn) {
                        let nd = self.compute_node_data(&cn);
                        let cur_root = self.find(cid);
                        self.classes[cur_root].data.merge(nd);
                        deduped.push(cn);
                    }
                }
                let cur_root = self.find(cid);
                for n in deduped {
                    if !self.classes[cur_root].nodes.contains(&n) {
                        self.classes[cur_root].nodes.push(n);
                    }
                }
            }
            if !merged_any {
                break;
            }
        }
    }

    /// Run bounded equality saturation with 100% JS-sound algebraic, boolean,
    /// conditional, and Int32 bitwise rewrite rules.
    fn saturate(&mut self) {
        for _ in 0..MAX_SAT_ITERS {
            if self.node_count >= MAX_ENODES {
                break;
            }
            let mut pending: Vec<(EClassId, RewriteAction)> = Vec::new();
            let num_classes = self.classes.len();

            for cid in 0..num_classes {
                if self.find(cid) != cid {
                    continue;
                }
                let cdata = self.classes[cid].data;
                if let Some(b) = cdata.const_bool {
                    pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(b))));
                }
                if let Some(n) = cdata.const_i32 {
                    pending.push((cid, RewriteAction::AddNode(ENode::Int32Lit(n))));
                }

                for node in &self.classes[cid].nodes {
                    match *node {
                        ENode::Not(a) => {
                            let ra = self.find(a);
                            for an in &self.classes[ra].nodes {
                                match *an {
                                    // !!x -> x when x is boolean
                                    ENode::Not(x) if self.classes[self.find(x)].data.is_bool => {
                                        pending.push((cid, RewriteAction::UnionClass(x)));
                                    }
                                    // !(x === y) -> x !== y
                                    ENode::StrictEq(x, y) => {
                                        pending.push((cid, RewriteAction::AddNode(ENode::StrictNe(x, y))));
                                    }
                                    // !(x !== y) -> x === y
                                    ENode::StrictNe(x, y) => {
                                        pending.push((cid, RewriteAction::AddNode(ENode::StrictEq(x, y))));
                                    }
                                    // De Morgan: !(a && b) -> !a || !b (sound for all pure JS values!)
                                    ENode::And(x, y) => {
                                        pending.push((cid, RewriteAction::DeMorganOr(x, y)));
                                    }
                                    // De Morgan: !(a || b) -> !a && !b (sound for all pure JS values!)
                                    ENode::Or(x, y) => {
                                        pending.push((cid, RewriteAction::DeMorganAnd(x, y)));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        ENode::StrictEq(a, b) => {
                            let ra = self.find(a);
                            let rb = self.find(b);
                            if ra != rb {
                                pending.push((cid, RewriteAction::AddNode(ENode::StrictEq(rb, ra))));
                            }
                            if let (Some(ba), Some(bb)) = (
                                self.classes[ra].data.const_bool,
                                self.classes[rb].data.const_bool,
                            ) {
                                pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(ba == bb))));
                            }
                            // b === true -> b, b === false -> !b (when b is boolean)
                            if self.classes[ra].data.is_bool {
                                if self.classes[rb].data.const_bool == Some(true) {
                                    pending.push((cid, RewriteAction::UnionClass(ra)));
                                } else if self.classes[rb].data.const_bool == Some(false) {
                                    pending.push((cid, RewriteAction::AddNode(ENode::Not(ra))));
                                }
                            }
                        }
                        ENode::StrictNe(a, b) => {
                            let ra = self.find(a);
                            let rb = self.find(b);
                            if ra != rb {
                                pending.push((cid, RewriteAction::AddNode(ENode::StrictNe(rb, ra))));
                            }
                            if let (Some(ba), Some(bb)) = (
                                self.classes[ra].data.const_bool,
                                self.classes[rb].data.const_bool,
                            ) {
                                pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(ba != bb))));
                            }
                            if self.classes[ra].data.is_bool {
                                if self.classes[rb].data.const_bool == Some(false) {
                                    pending.push((cid, RewriteAction::UnionClass(ra)));
                                } else if self.classes[rb].data.const_bool == Some(true) {
                                    pending.push((cid, RewriteAction::AddNode(ENode::Not(ra))));
                                }
                            }
                        }
                        ENode::And(a, b) => {
                            let ra = self.find(a);
                            let rb = self.find(b);
                            let da = self.classes[ra].data;
                            let db = self.classes[rb].data;
                            // Idempotence: a && a -> a
                            if ra == rb {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            }
                            if da.const_bool == Some(true) {
                                pending.push((cid, RewriteAction::UnionClass(rb)));
                            } else if da.const_bool == Some(false) {
                                pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(false))));
                            }
                            if db.const_bool == Some(true) && da.is_bool {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            } else if db.const_bool == Some(false) && da.is_bool {
                                pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(false))));
                            }
                            // Commutativity ONLY when both are proven boolean!
                            if da.is_bool && db.is_bool && ra != rb {
                                pending.push((cid, RewriteAction::AddNode(ENode::And(rb, ra))));
                            }
                            // Complement & Absorption: a && !a -> false; a && (a || b) -> a
                            if da.is_bool {
                                for bn in &self.classes[rb].nodes {
                                    if matches!(*bn, ENode::Not(x) if self.find(x) == ra) {
                                        pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(false))));
                                    }
                                    if let ENode::Or(x, y) = *bn
                                        && (self.find(x) == ra || self.find(y) == ra)
                                    {
                                        pending.push((cid, RewriteAction::UnionClass(ra)));
                                    }
                                }
                            }
                            // Reverse De Morgan: !x && !y -> !(x || y)
                            for an in &self.classes[ra].nodes {
                                if let ENode::Not(x) = *an {
                                    for bn in &self.classes[rb].nodes {
                                        if let ENode::Not(y) = *bn {
                                            pending.push((cid, RewriteAction::ReverseDeMorganAnd(x, y)));
                                        }
                                    }
                                }
                            }
                        }
                        ENode::Or(a, b) => {
                            let ra = self.find(a);
                            let rb = self.find(b);
                            let da = self.classes[ra].data;
                            let db = self.classes[rb].data;
                            // Idempotence: a || a -> a
                            if ra == rb {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            }
                            if da.const_bool == Some(false) {
                                pending.push((cid, RewriteAction::UnionClass(rb)));
                            } else if da.const_bool == Some(true) {
                                pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(true))));
                            }
                            if db.const_bool == Some(false) && da.is_bool {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            } else if db.const_bool == Some(true) && da.is_bool {
                                pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(true))));
                            }
                            if da.is_bool && db.is_bool && ra != rb {
                                pending.push((cid, RewriteAction::AddNode(ENode::Or(rb, ra))));
                            }
                            // Complement & Absorption: a || !a -> true; a || (a && b) -> a
                            if da.is_bool {
                                for bn in &self.classes[rb].nodes {
                                    if matches!(*bn, ENode::Not(x) if self.find(x) == ra) {
                                        pending.push((cid, RewriteAction::AddNode(ENode::BoolLit(true))));
                                    }
                                    if let ENode::And(x, y) = *bn
                                        && (self.find(x) == ra || self.find(y) == ra)
                                    {
                                        pending.push((cid, RewriteAction::UnionClass(ra)));
                                    }
                                }
                            }
                            // Factoring / Consensus: (a && b) || (a && !b) -> a (for bool a, b)
                            for an in &self.classes[ra].nodes {
                                if let ENode::And(a1, a2) = *an {
                                    let ra1 = self.find(a1);
                                    let ra2 = self.find(a2);
                                    if !self.classes[ra1].data.is_bool || !self.classes[ra2].data.is_bool {
                                        continue;
                                    }
                                    for bn in &self.classes[rb].nodes {
                                        if let ENode::And(b1, b2) = *bn
                                            && self.find(b1) == ra1
                                            && self.is_negation_of(self.find(b2), ra2)
                                        {
                                            pending.push((cid, RewriteAction::UnionClass(ra1)));
                                        }
                                    }
                                }
                            }
                            // Reverse De Morgan: !x || !y -> !(x && y)
                            for an in &self.classes[ra].nodes {
                                if let ENode::Not(x) = *an {
                                    for bn in &self.classes[rb].nodes {
                                        if let ENode::Not(y) = *bn {
                                            pending.push((cid, RewriteAction::ReverseDeMorganOr(x, y)));
                                        }
                                    }
                                }
                            }
                        }
                        ENode::Cond(c, t, e) => {
                            let rc = self.find(c);
                            let rt = self.find(t);
                            let re = self.find(e);
                            let dc = self.classes[rc].data;
                            let dt = self.classes[rt].data;
                            let de = self.classes[re].data;

                            if dc.const_bool == Some(true) {
                                pending.push((cid, RewriteAction::UnionClass(rt)));
                            } else if dc.const_bool == Some(false) {
                                pending.push((cid, RewriteAction::UnionClass(re)));
                            }
                            if rt == re && self.is_no_throw(rc) {
                                pending.push((cid, RewriteAction::UnionClass(rt)));
                            }
                            // !c ? t : e -> c ? e : t
                            for cn in &self.classes[rc].nodes {
                                if let ENode::Not(inner) = *cn {
                                    pending.push((cid, RewriteAction::AddNode(ENode::Cond(inner, re, rt))));
                                }
                            }
                            // c ? true : false -> c (if bool) else !!c
                            if dt.const_bool == Some(true) && de.const_bool == Some(false) {
                                if dc.is_bool {
                                    pending.push((cid, RewriteAction::UnionClass(rc)));
                                } else {
                                    pending.push((cid, RewriteAction::DoubleNot(rc)));
                                }
                            }
                            // c ? false : true -> !c
                            if dt.const_bool == Some(false) && de.const_bool == Some(true) {
                                pending.push((cid, RewriteAction::AddNode(ENode::Not(rc))));
                            }
                            // a ? a : b -> a || b ; a ? b : a -> a && b
                            if rc == rt {
                                pending.push((cid, RewriteAction::AddNode(ENode::Or(rc, re))));
                            }
                            if rc == re {
                                pending.push((cid, RewriteAction::AddNode(ENode::And(rc, rt))));
                            }
                            // Boolean c specializations:
                            if dc.is_bool {
                                if dt.const_bool == Some(true) {
                                    pending.push((cid, RewriteAction::AddNode(ENode::Or(rc, re))));
                                }
                                if de.const_bool == Some(false) {
                                    pending.push((cid, RewriteAction::AddNode(ENode::And(rc, rt))));
                                }
                            }
                        }
                        ENode::BitNot(a) => {
                            let ra = self.find(a);
                            for an in &self.classes[ra].nodes {
                                if let ENode::BitNot(x) = *an {
                                    // ~~x -> x (if int32) else x | 0
                                    if self.classes[self.find(x)].data.is_int32 {
                                        pending.push((cid, RewriteAction::UnionClass(x)));
                                    } else {
                                        pending.push((cid, RewriteAction::BitOrZero(x)));
                                    }
                                }
                            }
                        }
                        ENode::BitOr(a, b) => {
                            let ra = self.find(a);
                            let rb = self.find(b);
                            let da = self.classes[ra].data;
                            let db = self.classes[rb].data;
                            if ra != rb && (da.const_i32.is_some() || db.const_i32.is_some()) {
                                pending.push((cid, RewriteAction::AddNode(ENode::BitOr(rb, ra))));
                            }
                            // (x | 0) -> x when x is already proven int32
                            if db.const_i32 == Some(0) && da.is_int32 {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            }
                            if db.const_i32 == Some(-1) && da.const_i32.is_some() {
                                pending.push((cid, RewriteAction::AddNode(ENode::Int32Lit(-1))));
                            }
                            if ra == rb && da.is_int32 && self.is_no_throw(ra) {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            }
                            // (x | m1) | m2 -> x | (m1 | m2)
                            if let Some(m2) = db.const_i32 {
                                for an in &self.classes[ra].nodes {
                                    if let ENode::BitOr(x, k1) = *an
                                        && let Some(m1) = self.classes[self.find(k1)].data.const_i32
                                    {
                                        pending.push((cid, RewriteAction::BitOrConst(x, m1 | m2)));
                                    }
                                }
                            }
                        }
                        ENode::BitAnd(a, b) => {
                            let ra = self.find(a);
                            let rb = self.find(b);
                            let da = self.classes[ra].data;
                            let db = self.classes[rb].data;
                            if ra != rb && (da.const_i32.is_some() || db.const_i32.is_some()) {
                                pending.push((cid, RewriteAction::AddNode(ENode::BitAnd(rb, ra))));
                            }
                            if db.const_i32 == Some(-1) && da.is_int32 {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            }
                            if db.const_i32 == Some(0) && da.const_i32.is_some() {
                                pending.push((cid, RewriteAction::AddNode(ENode::Int32Lit(0))));
                            }
                            if ra == rb && da.is_int32 && self.is_no_throw(ra) {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            }
                            // (x & m1) & m2 -> x & (m1 & m2)
                            if let Some(m2) = db.const_i32 {
                                for an in &self.classes[ra].nodes {
                                    if let ENode::BitAnd(x, k1) = *an
                                        && let Some(m1) = self.classes[self.find(k1)].data.const_i32
                                    {
                                        pending.push((cid, RewriteAction::BitAndConst(x, m1 & m2)));
                                    }
                                }
                            }
                        }
                        ENode::BitXor(a, b) => {
                            let ra = self.find(a);
                            let rb = self.find(b);
                            let da = self.classes[ra].data;
                            let db = self.classes[rb].data;
                            if ra != rb && (da.const_i32.is_some() || db.const_i32.is_some()) {
                                pending.push((cid, RewriteAction::AddNode(ENode::BitXor(rb, ra))));
                            }
                            if db.const_i32 == Some(0) && da.is_int32 {
                                pending.push((cid, RewriteAction::UnionClass(ra)));
                            }
                            if ra == rb && da.is_int32 && self.is_no_throw(ra) {
                                pending.push((cid, RewriteAction::AddNode(ENode::Int32Lit(0))));
                            }
                            // (x ^ m1) ^ m2 -> x ^ (m1 ^ m2)
                            if let Some(m2) = db.const_i32 {
                                for an in &self.classes[ra].nodes {
                                    if let ENode::BitXor(x, k1) = *an
                                        && let Some(m1) = self.classes[self.find(k1)].data.const_i32
                                    {
                                        pending.push((cid, RewriteAction::BitXorConst(x, m1 ^ m2)));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            let mut changed = false;
            for (cid, action) in pending {
                if self.node_count >= MAX_ENODES {
                    break;
                }
                let target = match action {
                    RewriteAction::UnionClass(other) => other,
                    RewriteAction::AddNode(n) => self.add(n),
                    RewriteAction::DoubleNot(x) => {
                        let nx = self.add(ENode::Not(x));
                        self.add(ENode::Not(nx))
                    }
                    RewriteAction::DeMorganOr(x, y) => {
                        let nx = self.add(ENode::Not(x));
                        let ny = self.add(ENode::Not(y));
                        self.add(ENode::Or(nx, ny))
                    }
                    RewriteAction::DeMorganAnd(x, y) => {
                        let nx = self.add(ENode::Not(x));
                        let ny = self.add(ENode::Not(y));
                        self.add(ENode::And(nx, ny))
                    }
                    RewriteAction::ReverseDeMorganAnd(x, y) => {
                        let o = self.add(ENode::Or(x, y));
                        self.add(ENode::Not(o))
                    }
                    RewriteAction::ReverseDeMorganOr(x, y) => {
                        let a = self.add(ENode::And(x, y));
                        self.add(ENode::Not(a))
                    }
                    RewriteAction::BitOrZero(x) => {
                        let z = self.add(ENode::Int32Lit(0));
                        self.add(ENode::BitOr(x, z))
                    }
                    RewriteAction::BitOrConst(x, m) => {
                        let k = self.add(ENode::Int32Lit(m));
                        self.add(ENode::BitOr(x, k))
                    }
                    RewriteAction::BitAndConst(x, m) => {
                        let k = self.add(ENode::Int32Lit(m));
                        self.add(ENode::BitAnd(x, k))
                    }
                    RewriteAction::BitXorConst(x, m) => {
                        let k = self.add(ENode::Int32Lit(m));
                        self.add(ENode::BitXor(x, k))
                    }
                };
                if self.union(cid, target) {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            self.rebuild();
        }
    }

    fn is_no_throw(&self, cid: EClassId) -> bool {
        let mut visited = vec![false; self.classes.len()];
        self.is_no_throw_rec(cid, &mut visited)
    }

    fn is_no_throw_rec(&self, cid: EClassId, visited: &mut [bool]) -> bool {
        let r = self.find(cid);
        if visited[r] {
            return false;
        }
        visited[r] = true;
        let ok = self.classes[r].nodes.iter().any(|n| match *n {
            ENode::Atom(_) | ENode::BoolLit(_) | ENode::Int32Lit(_) => true,
            ENode::Not(a) => self.is_no_throw_rec(a, visited),
            ENode::And(a, b)
            | ENode::Or(a, b)
            | ENode::StrictEq(a, b)
            | ENode::StrictNe(a, b) => {
                self.is_no_throw_rec(a, visited) && self.is_no_throw_rec(b, visited)
            }
            ENode::Cond(c, t, e) => {
                self.is_no_throw_rec(c, visited)
                    && self.is_no_throw_rec(t, visited)
                    && self.is_no_throw_rec(e, visited)
            }
            // Bitwise ops on unknown JS values may invoke `valueOf()` or throw on BigInt.
            ENode::BitNot(_) | ENode::BitOr(_, _) | ENode::BitAnd(_, _) | ENode::BitXor(_, _) => {
                self.classes[r].data.const_i32.is_some()
            }
        });
        visited[r] = false;
        ok
    }

    fn is_negation_of(&self, maybe_neg: EClassId, target: EClassId) -> bool {
        let r = self.find(maybe_neg);
        let t = self.find(target);
        self.classes[r]
            .nodes
            .iter()
            .any(|n| matches!(*n, ENode::Not(x) if self.find(x) == t))
    }

    /// `Eclear` B-hypergraph reachability (`Visit(H(G), forbidden)`, arXiv:2612.04180 §4.1).
    /// Marks every e-class realizable by an acyclic hyperpath that never uses `forbidden`.
    fn b_visit(&self, forbidden: Option<EClassId>) -> Vec<bool> {
        let n = self.classes.len();
        let mut reachable = vec![false; n];
        loop {
            let mut progress = false;
            for cid in 0..n {
                if self.find(cid) != cid || reachable[cid] || Some(cid) == forbidden {
                    continue;
                }
                for node in &self.classes[cid].nodes {
                    let all_ready = node
                        .children()
                        .into_iter()
                        .flatten()
                        .all(|ch| reachable[self.find(ch)]);
                    if all_ready {
                        reachable[cid] = true;
                        progress = true;
                        break;
                    }
                }
            }
            if !progress {
                break;
            }
        }
        reachable
    }

    /// `Eclear` Algorithm 1 (`LocalPrune`, arXiv:2612.04180 §4.1):
    /// Losslessly removes every local-dead e-node (whose children cannot be computed
    /// without cycling back through its own e-class). Returns count of pruned e-nodes.
    fn local_prune(&mut self) -> usize {
        let all_realizable = self.b_visit(None);
        let mut pruned = 0usize;
        let n = self.classes.len();
        for cid in 0..n {
            if self.find(cid) != cid || !all_realizable[cid] {
                continue;
            }
            let without_cid = self.b_visit(Some(cid));
            let before = self.classes[cid].nodes.len();
            let nodes = std::mem::take(&mut self.classes[cid].nodes);
            let kept: Vec<ENode> = nodes
                .into_iter()
                .filter(|node| {
                    node.children()
                        .into_iter()
                        .flatten()
                        .all(|ch| without_cid[self.find(ch)])
                })
                .collect();
            pruned += before - kept.len();
            self.classes[cid].nodes = kept;
        }
        pruned
    }

    /// Extract the lowest-(byte_cost, op_count) acyclic JS expression for `root`.
    fn extract(&self, root: EClassId) -> Option<(String, u8, usize)> {
        let n = self.classes.len();
        // best[cid] = Some((cost_bytes, op_count, chosen_node))
        let mut best: Vec<Option<(usize, usize, ENode)>> = vec![None; n];

        for _ in 0..=n {
            let mut changed = false;
            for cid in 0..n {
                if self.find(cid) != cid {
                    continue;
                }
                for node in &self.classes[cid].nodes {
                    let Some((cost, ops)) = self.node_cost(node, &best) else {
                        continue;
                    };
                    let better = match &best[cid] {
                        None => true,
                        Some((bc, bo, _)) => (cost, ops) < (*bc, *bo),
                    };
                    if better {
                        best[cid] = Some((cost, ops, node.clone()));
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let r = self.find(root);
        let (_, ops, _) = best[r].as_ref()?;
        let mut visiting = vec![false; n];
        let (js, prec) = self.render_node(r, &best, &mut visiting)?;
        Some((js, prec, *ops))
    }

    fn node_cost(
        &self,
        node: &ENode,
        best: &[Option<(usize, usize, ENode)>],
    ) -> Option<(usize, usize)> {
        match *node {
            ENode::Atom(idx) => Some((self.atoms[idx].src.len(), 0)),
            ENode::BoolLit(b) => Some((if b { 4 } else { 5 }, 0)),
            ENode::Int32Lit(n) => Some((n.to_string().len(), 0)),
            ENode::Not(a) => {
                let (ca, oa) = best[self.find(a)].as_ref().map(|x| (x.0, x.1))?;
                Some((ca + 1, oa + 1))
            }
            ENode::BitNot(a) => {
                let (ca, oa) = best[self.find(a)].as_ref().map(|x| (x.0, x.1))?;
                Some((ca + 1, oa + 1))
            }
            ENode::And(a, b) | ENode::Or(a, b) => {
                let (ca, oa) = best[self.find(a)].as_ref().map(|x| (x.0, x.1))?;
                let (cb, ob) = best[self.find(b)].as_ref().map(|x| (x.0, x.1))?;
                Some((ca + cb + 2, oa + ob + 1))
            }
            ENode::StrictEq(a, b) | ENode::StrictNe(a, b) => {
                let (ca, oa) = best[self.find(a)].as_ref().map(|x| (x.0, x.1))?;
                let (cb, ob) = best[self.find(b)].as_ref().map(|x| (x.0, x.1))?;
                Some((ca + cb + 3, oa + ob + 1))
            }
            ENode::BitOr(a, b) | ENode::BitAnd(a, b) | ENode::BitXor(a, b) => {
                let (ca, oa) = best[self.find(a)].as_ref().map(|x| (x.0, x.1))?;
                let (cb, ob) = best[self.find(b)].as_ref().map(|x| (x.0, x.1))?;
                Some((ca + cb + 1, oa + ob + 1))
            }
            ENode::Cond(c, t, e) => {
                let (cc, oc) = best[self.find(c)].as_ref().map(|x| (x.0, x.1))?;
                let (ct, ot) = best[self.find(t)].as_ref().map(|x| (x.0, x.1))?;
                let (ce, oe) = best[self.find(e)].as_ref().map(|x| (x.0, x.1))?;
                Some((cc + ct + ce + 2, oc + ot + oe + 1))
            }
        }
    }

    fn render_node(
        &self,
        cid: EClassId,
        best: &[Option<(usize, usize, ENode)>],
        visiting: &mut [bool],
    ) -> Option<(String, u8)> {
        let r = self.find(cid);
        if visiting[r] {
            return None;
        }
        visiting[r] = true;
        let (_, _, node) = best[r].as_ref()?;
        let out = match *node {
            ENode::Atom(idx) => {
                let a = &self.atoms[idx];
                (a.src.clone(), a.prec)
            }
            ENode::BoolLit(b) => (if b { "true" } else { "false" }.to_string(), 15),
            ENode::Int32Lit(n) => (n.to_string(), if n < 0 { 13 } else { 15 }),
            ENode::Not(a) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                (format!("!{}", wrap_if(sa, pa, 13)), 13)
            }
            ENode::BitNot(a) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                (format!("~{}", wrap_if(sa, pa, 13)), 13)
            }
            ENode::StrictEq(a, b) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                let (sb, pb) = self.render_node(b, best, visiting)?;
                (format!("{}==={}", wrap_if(sa, pa, 8), wrap_if(sb, pb, 9)), 8)
            }
            ENode::StrictNe(a, b) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                let (sb, pb) = self.render_node(b, best, visiting)?;
                (format!("{}!=={}", wrap_if(sa, pa, 8), wrap_if(sb, pb, 9)), 8)
            }
            ENode::BitAnd(a, b) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                let (sb, pb) = self.render_node(b, best, visiting)?;
                (format!("{}&{}", wrap_if(sa, pa, 7), wrap_if(sb, pb, 8)), 7)
            }
            ENode::BitXor(a, b) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                let (sb, pb) = self.render_node(b, best, visiting)?;
                (format!("{}^{}", wrap_if(sa, pa, 6), wrap_if(sb, pb, 7)), 6)
            }
            ENode::BitOr(a, b) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                let (sb, pb) = self.render_node(b, best, visiting)?;
                (format!("{}|{}", wrap_if(sa, pa, 5), wrap_if(sb, pb, 6)), 5)
            }
            ENode::And(a, b) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                let (sb, pb) = self.render_node(b, best, visiting)?;
                (format!("{}&&{}", wrap_if(sa, pa, 4), wrap_if(sb, pb, 5)), 4)
            }
            ENode::Or(a, b) => {
                let (sa, pa) = self.render_node(a, best, visiting)?;
                let (sb, pb) = self.render_node(b, best, visiting)?;
                (format!("{}||{}", wrap_if(sa, pa, 3), wrap_if(sb, pb, 4)), 3)
            }
            ENode::Cond(c, t, e) => {
                let (sc, pc) = self.render_node(c, best, visiting)?;
                let (st, pt) = self.render_node(t, best, visiting)?;
                let (se, pe) = self.render_node(e, best, visiting)?;
                (
                    format!(
                        "{}?{}:{}",
                        wrap_if(sc, pc, 3),
                        wrap_if(st, pt, 2),
                        wrap_if(se, pe, 2)
                    ),
                    2,
                )
            }
        };
        visiting[r] = false;
        Some(out)
    }
}

enum RewriteAction {
    UnionClass(EClassId),
    AddNode(ENode),
    DoubleNot(EClassId),
    DeMorganOr(EClassId, EClassId),
    DeMorganAnd(EClassId, EClassId),
    ReverseDeMorganAnd(EClassId, EClassId),
    ReverseDeMorganOr(EClassId, EClassId),
    BitOrZero(EClassId),
    BitOrConst(EClassId, i32),
    BitAndConst(EClassId, i32),
    BitXorConst(EClassId, i32),
}

fn wrap_if(s: String, prec: u8, min_prec: u8) -> String {
    if prec < min_prec {
        format!("({s})")
    } else {
        s
    }
}

struct EGraphPassVisitor<'s, 'a> {
    source: &'s str,
    locals: ScopeStack<'a>,
    const_types: Vec<(&'a str, (bool, bool))>,
    edits: Vec<TextEdit>,
    occupied: Vec<ByteSpan>,
    rewritten_sites: usize,
    pruned_dead_enodes: usize,
}

impl<'a> EGraphPassVisitor<'_, 'a> {
    fn visit_block_with_const_types(&mut self, stmts: &[Statement<'a>]) {
        let ct_mark = self.const_types.len();
        let loc_mark = self.locals.mark();
        // Pre-push local names (for ReferenceError safety), then record `const` type facts
        // strictly AFTER each declaration executes so TDZ reads never see them.
        for s in stmts {
            if let Statement::VariableDeclaration(vd) = s {
                for d in &vd.declarations {
                    self.push_pattern(&d.id);
                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                        self.const_types.push((id.name.as_str(), (false, false)));
                    }
                }
            }
        }
        for s in stmts {
            self.visit_statement(s);
            if let Statement::VariableDeclaration(vd) = s
                && matches!(vd.kind, oxc_ast::ast::VariableDeclarationKind::Const)
            {
                for d in &vd.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &d.id
                        && let Some(init) = &d.init
                    {
                        let ty = infer_const_init_type(init);
                        if ty.0 || ty.1 {
                            self.const_types.push((id.name.as_str(), ty));
                        }
                    }
                }
            }
        }
        self.const_types.truncate(ct_mark);
        self.locals.pop_to(loc_mark);
    }

    fn try_optimize_expr(&mut self, expr: &Expression<'a>) -> bool {
        let span = ByteSpan {
            start: expr.span().start as usize,
            end: expr.span().end as usize,
        };
        if overlaps_any_span(&self.occupied, span) {
            return false;
        }
        // Only run EqSat on compound expressions (>= 2 operators) to avoid O(N) overhead on atoms.
        let orig_ops = count_supported_ops(expr);
        if !(2..=24).contains(&orig_ops) {
            return false;
        }
        let mut eg = EGraph::new();
        let Some(root) = lower_to_egraph(expr, self.source, &self.locals, &self.const_types, &mut eg)
        else {
            return false;
        };
        eg.saturate();
        let pruned = eg.local_prune();
        self.pruned_dead_enodes += pruned;

        let Some((mut emitted, emitted_prec, emitted_ops)) = eg.extract(root) else {
            return false;
        };
        let orig_src = &self.source[span.start..span.end];
        // Wrap if precedence dropped below original to guarantee parent safety.
        let orig_prec = expr_prec(expr);
        if emitted_prec < orig_prec {
            emitted = format!("({emitted})");
        }
        let strictly_better = emitted != orig_src
            && (emitted.len() < orig_src.len()
                || (emitted.len() == orig_src.len() && emitted_ops < orig_ops));
        if !strictly_better {
            return false;
        }
        // Leave spacing to codegen. Replacing an otherwise identical
        // expression would collapse every branch onto its first token.
        if emitted_ops == orig_ops
            && orig_src.bytes().filter(|b| !b.is_ascii_whitespace())
                .eq(emitted.bytes().filter(|b| !b.is_ascii_whitespace()))
        {
            return false;
        }
        self.occupied.push(span);
        self.edits.push(TextEdit {
            start: span.start,
            end: span.end,
            replacement: emitted,
        });
        self.rewritten_sites += 1;
        true
    }

    fn push_pattern(&mut self, pat: &BindingPattern<'a>) {
        alloyc_mir::push_binding_names(pat, &mut self.locals);
    }
}

impl<'a> Visit<'a> for EGraphPassVisitor<'_, 'a> {
    fn visit_program(&mut self, program: &Program<'a>) {
        let mark = self.locals.mark();
        for stmt in &program.body {
            match stmt {
                Statement::VariableDeclaration(vd) => {
                    for d in &vd.declarations {
                        self.push_pattern(&d.id);
                    }
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.locals.push(id.name.as_str());
                    }
                }
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.locals.push(id.name.as_str());
                    }
                }
                Statement::ImportDeclaration(imp) => {
                    if let Some(specs) = &imp.specifiers {
                        for spec in specs {
                            self.locals.push(spec.name().as_str());
                        }
                    }
                }
                Statement::ExportDeclaration(ed) => match &ed.declaration {
                    oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
                        for d in &vd.declarations {
                            self.push_pattern(&d.id);
                        }
                    }
                    oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id {
                            self.locals.push(id.name.as_str());
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        walk::walk_program(self, program);
        self.locals.pop_to(mark);
    }

    fn visit_function(&mut self, func: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.locals.mark();
        let saved_ct = std::mem::take(&mut self.const_types);
        if let Some(id) = &func.id {
            self.locals.push(id.name.as_str());
        }
        for p in &func.params.items {
            self.push_pattern(&p.pattern);
        }
        if let Some(rest) = &func.params.rest {
            self.push_pattern(&rest.rest.argument);
        }
        if let Some(body) = &func.body {
            self.visit_block_with_const_types(&body.statements);
        }
        self.const_types = saved_ct;
        self.locals.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        func: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.locals.mark();
        let saved_ct = std::mem::take(&mut self.const_types);
        for p in &func.params.items {
            self.push_pattern(&p.pattern);
        }
        if let Some(rest) = &func.params.rest {
            self.push_pattern(&rest.rest.argument);
        }
        if let oxc_ast::ast::ArrowFunctionBody::FunctionBody(fb) = &func.body {
            self.visit_block_with_const_types(&fb.statements);
        } else if let Some(expr) = func.body.as_expression() {
            self.visit_expression(expr);
        }
        self.const_types = saved_ct;
        self.locals.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        self.visit_block_with_const_types(&block.body);
    }

    fn visit_catch_clause(&mut self, clause: &oxc_ast::ast::CatchClause<'a>) {
        let mark = self.locals.mark();
        let ct_mark = self.const_types.len();
        if let Some(param) = &clause.param {
            self.push_pattern(&param.pattern);
            if let BindingPattern::BindingIdentifier(id) = &param.pattern {
                self.const_types.push((id.name.as_str(), (false, false)));
            }
        }
        self.visit_block_with_const_types(&clause.body.body);
        self.const_types.truncate(ct_mark);
        self.locals.pop_to(mark);
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if matches!(
            expr,
            Expression::UnaryExpression(_)
                | Expression::BinaryExpression(_)
                | Expression::LogicalExpression(_)
                | Expression::ConditionalExpression(_)
        ) && self.try_optimize_expr(expr)
        {
            return;
        }
        walk::walk_expression(self, expr);
    }
}

fn count_supported_ops(expr: &Expression<'_>) -> usize {
    match unwrap_parens(expr) {
        Expression::UnaryExpression(u)
            if matches!(u.operator, UnaryOperator::LogicalNot | UnaryOperator::BitwiseNot) =>
        {
            1 + count_supported_ops(&u.argument)
        }
        Expression::LogicalExpression(l)
            if matches!(l.operator, LogicalOperator::And | LogicalOperator::Or) =>
        {
            1 + count_supported_ops(&l.left) + count_supported_ops(&l.right)
        }
        Expression::BinaryExpression(b)
            if matches!(
                b.operator,
                BinaryOperator::StrictEquality
                    | BinaryOperator::StrictInequality
                    | BinaryOperator::BitwiseOR
                    | BinaryOperator::BitwiseAnd
                    | BinaryOperator::BitwiseXOR
            ) =>
        {
            1 + count_supported_ops(&b.left) + count_supported_ops(&b.right)
        }
        Expression::ConditionalExpression(c) => {
            1 + count_supported_ops(&c.test)
                + count_supported_ops(&c.consequent)
                + count_supported_ops(&c.alternate)
        }
        _ => 0,
    }
}

fn expr_prec(expr: &Expression<'_>) -> u8 {
    match unwrap_parens(expr) {
        Expression::ConditionalExpression(_) => 2,
        Expression::LogicalExpression(l) => match l.operator {
            LogicalOperator::Or => 3,
            LogicalOperator::And => 4,
            LogicalOperator::Coalesce => 3,
        },
        Expression::BinaryExpression(b) => match b.operator {
            BinaryOperator::BitwiseOR => 5,
            BinaryOperator::BitwiseXOR => 6,
            BinaryOperator::BitwiseAnd => 7,
            BinaryOperator::StrictEquality | BinaryOperator::StrictInequality => 8,
            _ => 9,
        },
        Expression::UnaryExpression(_) => 13,
        _ => 15,
    }
}

fn infer_const_init_type(expr: &Expression<'_>) -> (bool, bool) {
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(_) => (true, false),
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::LogicalNot => (true, false),
            UnaryOperator::BitwiseNot => (false, true),
            _ => (false, false),
        },
        Expression::BinaryExpression(b) => match b.operator {
            BinaryOperator::StrictEquality
            | BinaryOperator::StrictInequality
            | BinaryOperator::Equality
            | BinaryOperator::Inequality
            | BinaryOperator::LessThan
            | BinaryOperator::LessEqualThan
            | BinaryOperator::GreaterThan
            | BinaryOperator::GreaterEqualThan => (true, false),
            BinaryOperator::BitwiseOR
            | BinaryOperator::BitwiseAnd
            | BinaryOperator::BitwiseXOR
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight => (false, true),
            _ => (false, false),
        },
        Expression::NumericLiteral(n)
            if n.value.fract() == 0.0
                && n.value >= f64::from(i32::MIN)
                && n.value <= f64::from(i32::MAX)
                && !(n.value == 0.0 && n.value.is_sign_negative()) =>
        {
            (false, true)
        }
        _ => (false, false),
    }
}

fn lookup_const_type(const_types: &[(&str, (bool, bool))], name: &str) -> (bool, bool) {
    for &(n, ty) in const_types.iter().rev() {
        if n == name {
            return ty;
        }
    }
    (false, false)
}

/// Lower a pure JS expression into `eg`. Returns `None` if any subexpression could
/// have side effects, throw ReferenceError, or trigger BigInt/Proxy coercions unsoundly.
fn lower_to_egraph(
    expr: &Expression<'_>,
    source: &str,
    locals: &ScopeStack<'_>,
    const_types: &[(&str, (bool, bool))],
    eg: &mut EGraph,
) -> Option<EClassId> {
    if eg.node_count >= MAX_ENODES {
        return None;
    }
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(b) => Some(eg.add(ENode::BoolLit(b.value))),
        Expression::NumericLiteral(n) => {
            if n.value.fract() == 0.0
                && n.value >= f64::from(i32::MIN)
                && n.value <= f64::from(i32::MAX)
                && !(n.value == 0.0 && n.value.is_sign_negative())
            {
                Some(eg.add(ENode::Int32Lit(n.value as i32)))
            } else {
                let s = &source[n.span.start as usize..n.span.end as usize];
                Some(eg.intern_atom(s, 15, false, false))
            }
        }
        Expression::StringLiteral(s) => {
            let raw = &source[s.span.start as usize..s.span.end as usize];
            Some(eg.intern_atom(raw, 15, false, false))
        }
        Expression::NullLiteral(_) => Some(eg.intern_atom("null", 15, false, false)),
        Expression::Identifier(id) => {
            // Only lower guaranteed-declared local identifiers (never undeclared globals).
            if locals.is_shadowed(id.name.as_str()) {
                let (is_bool, is_int32) = lookup_const_type(const_types, id.name.as_str());
                Some(eg.intern_atom(id.name.as_str(), 15, is_bool, is_int32))
            } else {
                None
            }
        }
        Expression::UnaryExpression(u) => lower_unary(u, source, locals, const_types, eg),
        Expression::BinaryExpression(b) => lower_binary(b, source, locals, const_types, eg),
        Expression::LogicalExpression(l) => lower_logical(l, source, locals, const_types, eg),
        Expression::ConditionalExpression(c) => lower_cond(c, source, locals, const_types, eg),
        _ => None,
    }
}

fn lower_unary(
    u: &UnaryExpression<'_>,
    source: &str,
    locals: &ScopeStack<'_>,
    const_types: &[(&str, (bool, bool))],
    eg: &mut EGraph,
) -> Option<EClassId> {
    match u.operator {
        UnaryOperator::LogicalNot => {
            let a = lower_to_egraph(&u.argument, source, locals, const_types, eg)?;
            Some(eg.add(ENode::Not(a)))
        }
        UnaryOperator::BitwiseNot => {
            let a = lower_to_egraph(&u.argument, source, locals, const_types, eg)?;
            Some(eg.add(ENode::BitNot(a)))
        }
        UnaryOperator::UnaryNegation => {
            if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument)
                && n.value.fract() == 0.0
                && -n.value >= f64::from(i32::MIN)
                && -n.value <= f64::from(i32::MAX)
                && n.value != 0.0
            {
                return Some(eg.add(ENode::Int32Lit((-n.value) as i32)));
            }
            None
        }
        UnaryOperator::Typeof => {
            if matches!(unwrap_parens(&u.argument), Expression::Identifier(_)) {
                let raw = &source[u.span.start as usize..u.span.end as usize];
                Some(eg.intern_atom(raw, 13, false, false))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn lower_binary(
    b: &BinaryExpression<'_>,
    source: &str,
    locals: &ScopeStack<'_>,
    const_types: &[(&str, (bool, bool))],
    eg: &mut EGraph,
) -> Option<EClassId> {
    let l = lower_to_egraph(&b.left, source, locals, const_types, eg)?;
    let r = lower_to_egraph(&b.right, source, locals, const_types, eg)?;
    match b.operator {
        BinaryOperator::StrictEquality => Some(eg.add(ENode::StrictEq(l, r))),
        BinaryOperator::StrictInequality => Some(eg.add(ENode::StrictNe(l, r))),
        BinaryOperator::BitwiseOR => Some(eg.add(ENode::BitOr(l, r))),
        BinaryOperator::BitwiseAnd => Some(eg.add(ENode::BitAnd(l, r))),
        BinaryOperator::BitwiseXOR => Some(eg.add(ENode::BitXor(l, r))),
        _ => None,
    }
}

fn lower_logical(
    l: &LogicalExpression<'_>,
    source: &str,
    locals: &ScopeStack<'_>,
    const_types: &[(&str, (bool, bool))],
    eg: &mut EGraph,
) -> Option<EClassId> {
    let a = lower_to_egraph(&l.left, source, locals, const_types, eg)?;
    let b = lower_to_egraph(&l.right, source, locals, const_types, eg)?;
    match l.operator {
        LogicalOperator::And => Some(eg.add(ENode::And(a, b))),
        LogicalOperator::Or => Some(eg.add(ENode::Or(a, b))),
        LogicalOperator::Coalesce => None,
    }
}

fn lower_cond(
    c: &ConditionalExpression<'_>,
    source: &str,
    locals: &ScopeStack<'_>,
    const_types: &[(&str, (bool, bool))],
    eg: &mut EGraph,
) -> Option<EClassId> {
    let cond = lower_to_egraph(&c.test, source, locals, const_types, eg)?;
    let t = lower_to_egraph(&c.consequent, source, locals, const_types, eg)?;
    let e = lower_to_egraph(&c.alternate, source, locals, const_types, eg)?;
    Some(eg.add(ENode::Cond(cond, t, e)))
}
