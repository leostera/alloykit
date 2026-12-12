pub mod provenance;

use alloyc_air::TargetProfile;
use alloyc_mir::TextEdit;
use oxc_ast::ast::Program;
use provenance::BundleProvenanceIndex;
use rustc_hash::FxHashSet;

pub use provenance::{classify_source_path, BundleProvenanceIndex as ProvenanceIndex};

/// Output produced by a single post-bundle framework adapter pass.
#[derive(Debug, Default)]
pub struct AdapterResult {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
    pub erased_packages: FxHashSet<String>,
}

/// Shared read-only context passed to every `BundleAdapter`.
pub struct AdapterContext<'a> {
    pub source: &'a str,
    pub program: &'a Program<'a>,
    pub provenance: Option<&'a BundleProvenanceIndex>,
    pub target: &'a TargetProfile,
}

/// Pluggable post-bundle framework adapter contract (mirrors `@alloykit/core`'s `AlloyKitAdapter`).
pub trait BundleAdapter: Send + Sync {
    /// Human-readable adapter identifier (e.g. `"hono"`, `"zod"`, `"trpc"`).
    fn name(&self) -> &'static str;

    /// Optional source normalization pass before main analysis (e.g., unfolding
    /// minified comma-chained route registrations or multi-declarator `var`s).
    fn pre_normalize(&self, _ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        Vec::new()
    }

    /// Analyze the parsed Oxc `Program` and return exact byte-offset `TextEdit`s
    /// replacing framework constructs with lowered AIR codegen.
    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult;
}
