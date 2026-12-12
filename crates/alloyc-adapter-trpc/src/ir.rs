//! Pure intermediate representation for `alloyc-adapter-trpc`.
//! Zero dependency on Oxc, `@trpc/server`, or any bundler.

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Source byte span `(start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub fn as_tuple(self) -> (usize, usize) {
        (self.start, self.end)
    }
}

/// Structured unsupported-construct error emitted during static tRPC analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrpcUnsupportedError {
    pub code: &'static str,
    pub message: String,
    pub span: Option<ByteSpan>,
}

impl TrpcUnsupportedError {
    pub fn new(code: &'static str, message: impl Into<String>, span: Option<ByteSpan>) -> Self {
        Self {
            code,
            message: message.into(),
            span,
        }
    }
}

impl fmt::Display for TrpcUnsupportedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TrpcUnsupportedError {}

/// Procedure kind (`query` vs `mutation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcedureKind {
    Query,
    Mutation,
}

impl ProcedureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
        }
    }

    pub fn expected_http_method(self) -> &'static str {
        match self {
            Self::Query => "GET",
            Self::Mutation => "POST",
        }
    }
}

/// A single middleware, input-validation, or output-validation stage in registration order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcedureStageIr {
    Middleware { fn_expr_src: String },
    Input { schema_expr_src: String },
    Output { schema_expr_src: String },
}

/// A flattened procedure inside a tRPC router.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcedureIr {
    /// Flattened dot-delimited procedure path, e.g. `"users.byId"`.
    pub path: String,
    /// Segment list for constructing nested caller objects, e.g. `["users", "byId"]`.
    pub path_segments: Vec<String>,
    pub kind: ProcedureKind,
    /// Interleaved middleware, input, and output stages in exact registration order.
    pub stages: Vec<ProcedureStageIr>,
    /// Source expression of the resolver function passed to `.query(fn)` or `.mutation(fn)`.
    pub resolver_expr_src: String,
    pub has_middleware: bool,
    pub has_input: bool,
    pub has_output: bool,
}

/// A named child entry inside a `RouterTreeNode::Router`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterEntry {
    pub key: String,
    pub node: RouterTreeNode,
}

/// Hierarchical router AST before flattening.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouterTreeNode {
    Procedure {
        proc_kind: ProcedureKind,
        stages: Vec<ProcedureStageIr>,
        resolver_expr_src: String,
    },
    Router {
        entries: Vec<RouterEntry>,
    },
    Merge {
        routers: Vec<RouterTreeNode>,
    },
}

/// Static `isDev` setting from `initTRPC.create({ isDev })`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IsDevSetting {
    Bool(bool),
    Env,
}

/// Compiled router IR ready for JS lowering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrpcRouterIr {
    pub var_name: String,
    pub is_dev: IsDevSetting,
    pub procedures: Vec<ProcedureIr>,
}

/// Collision-free identifiers for inline tRPC runtime helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrpcRuntimeRefs {
    pub trpc_error: String,
    pub to_trpc_error: String,
    pub method_error: String,
    pub not_found_error: String,
    pub parse_input: String,
    pub parse_output: String,
    pub run_stages: String,
    pub handle_fetch: String,
    pub make_caller_factory: String,
}

impl TrpcRuntimeRefs {
    pub fn with_prefix(prefix: &str) -> Self {
        Self {
            trpc_error: format!("{prefix}_Err"),
            to_trpc_error: format!("{prefix}_toErr"),
            method_error: format!("{prefix}_methodErr"),
            not_found_error: format!("{prefix}_notFound"),
            parse_input: format!("{prefix}_parseInput"),
            parse_output: format!("{prefix}_parseOutput"),
            run_stages: format!("{prefix}_runStages"),
            handle_fetch: format!("{prefix}_handleFetch"),
            make_caller_factory: format!("{prefix}_makeCaller"),
        }
    }
}

/// Join a router prefix path and child segment using tRPC's dot separator.
pub fn join_trpc_path(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_string()
    } else {
        format!("{prefix}.{segment}")
    }
}

/// Concatenate middleware/schema stage lists when deriving procedures via `.use()`/`.input()`/`.output()`.
pub fn compose_procedure_stages(
    base: &[ProcedureStageIr],
    extra: &[ProcedureStageIr],
) -> Vec<ProcedureStageIr> {
    let mut out = Vec::with_capacity(base.len() + extra.len());
    out.extend_from_slice(base);
    out.extend_from_slice(extra);
    out
}

/// Collect top-level keys of a router tree node (used to detect duplicate keys in `mergeRouters`).
pub fn collect_top_level_router_keys(node: &RouterTreeNode, out: &mut FxHashSet<String>) {
    match node {
        RouterTreeNode::Router { entries } => {
            for entry in entries {
                out.insert(entry.key.clone());
            }
        }
        RouterTreeNode::Merge { routers } => {
            for child in routers {
                collect_top_level_router_keys(child, out);
            }
        }
        RouterTreeNode::Procedure { .. } => {}
    }
}

/// Flatten a hierarchical tRPC router tree (nested routers & `mergeRouters`) into a
/// deduplicated list of dotted procedures where later keys override earlier ones.
pub fn flatten_router_tree(root: &RouterTreeNode) -> Result<Vec<ProcedureIr>, TrpcUnsupportedError> {
    let mut ordered_keys: Vec<String> = Vec::new();
    let mut by_path: FxHashMap<String, ProcedureIr> = FxHashMap::default();
    let mut segments: Vec<String> = Vec::new();

    visit_tree(root, "", &mut segments, &mut ordered_keys, &mut by_path)?;

    let mut result = Vec::with_capacity(ordered_keys.len());
    for key in ordered_keys {
        if let Some(proc_ir) = by_path.remove(&key) {
            result.push(proc_ir);
        }
    }
    Ok(result)
}

fn visit_tree(
    node: &RouterTreeNode,
    prefix: &str,
    segments: &mut Vec<String>,
    ordered_keys: &mut Vec<String>,
    by_path: &mut FxHashMap<String, ProcedureIr>,
) -> Result<(), TrpcUnsupportedError> {
    match node {
        RouterTreeNode::Procedure {
            proc_kind,
            stages,
            resolver_expr_src,
        } => {
            if segments.is_empty() {
                return Err(TrpcUnsupportedError::new(
                    "trpc.root_procedure",
                    "Procedure cannot appear at the root of a router",
                    None,
                ));
            }
            let has_middleware = stages
                .iter()
                .any(|s| matches!(s, ProcedureStageIr::Middleware { .. }));
            let has_input = stages
                .iter()
                .any(|s| matches!(s, ProcedureStageIr::Input { .. }));
            let has_output = stages
                .iter()
                .any(|s| matches!(s, ProcedureStageIr::Output { .. }));

            let proc_ir = ProcedureIr {
                path: prefix.to_string(),
                path_segments: segments.clone(),
                kind: *proc_kind,
                stages: stages.clone(),
                resolver_expr_src: resolver_expr_src.clone(),
                has_middleware,
                has_input,
                has_output,
            };
            if !by_path.contains_key(prefix) {
                ordered_keys.push(prefix.to_string());
            }
            by_path.insert(prefix.to_string(), proc_ir);
            Ok(())
        }
        RouterTreeNode::Merge { routers } => {
            for child in routers {
                visit_tree(child, prefix, segments, ordered_keys, by_path)?;
            }
            Ok(())
        }
        RouterTreeNode::Router { entries } => {
            for entry in entries {
                let next_prefix = join_trpc_path(prefix, &entry.key);
                segments.push(entry.key.clone());
                visit_tree(&entry.node, &next_prefix, segments, ordered_keys, by_path)?;
                segments.pop();
            }
            Ok(())
        }
    }
}
