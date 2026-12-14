pub mod cross_chunk;
pub mod diagnostic;
pub mod provenance;

use alloyc_air::TargetProfile;
use alloyc_mir::TextEdit;
use oxc_ast::ast::Program;
use provenance::BundleProvenanceIndex;
use rustc_hash::FxHashSet;

pub use cross_chunk::{
    extract_chunk_module_info, extract_package_from_bare_specifier,
    find_bare_empty_import_specifiers, module_export_name_str,
    normalize_chunk_path, resolve_relative_specifier, scan_chunk_import_usage, ChunkExport,
    ChunkImport, ChunkImportProvenance, ChunkModuleInfo, ChunkUsageSnapshot, CrossChunkGraph,
    DiscoveredSymbol, ExportOrigin, NamespaceOrigin,
};
pub use diagnostic::{Diagnostic, DiagnosticKind, LineCol, SourceLineIndex};
pub use provenance::{
    classify_source_path, js_line_starts, BundleProvenanceIndex as ProvenanceIndex, ProvenanceError,
};

/// Output produced by a single post-bundle framework adapter pass.
#[derive(Debug, Default)]
pub struct AdapterResult {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
    pub erased_packages: FxHashSet<String>,
    /// Framework-specific top-level init statement substrings safe to drop when the package
    /// is erased (e.g. `"__zod_global"`, `"SmartRouter"`). Declared by each adapter so
    /// `alloyc-opt` remains 100% framework-agnostic.
    pub erasure_init_markers: Vec<&'static str>,
    /// Framework-specific declaration substrings identifying library code when SourceMap V3
    /// provenance is unavailable (e.g. `"$Zod"`, `"HonoBase"`, `"~run"`).
    pub erasure_decl_markers: Vec<&'static str>,
    /// Structured compile/fallback/warning diagnostics for `--explain` and bundler UX.
    pub diagnostics: Vec<Diagnostic>,
}

/// Shared read-only context passed to every `BundleAdapter`.
#[derive(Debug)]
pub struct AdapterContext<'a> {
    pub source: &'a str,
    pub program: &'a Program<'a>,
    pub provenance: Option<&'a BundleProvenanceIndex>,
    pub target: &'a TargetProfile,
}

/// Reports a copied fragment in a zero-width insertion. Both the insertion
/// point and the original span are input byte offsets. The second argument
/// is the byte offset within the inserted text.
pub type RecordInsertion<'a> = dyn FnMut(usize, usize, alloyc_mir::ByteSpan) + 'a;

/// Pluggable post-bundle framework adapter contract (mirrors `@alloykit/core`'s `AlloyKitAdapter`).
pub trait BundleAdapter: Send + Sync {
    /// Human-readable adapter identifier (e.g. `"hono"`, `"schema"`, `"trpc"`).
    fn name(&self) -> &'static str;

    /// Optional Pass 1 cross-chunk export discovery hook: identify top-level local
    /// declarations belonging to a library package and their canonical symbol names
    /// so multi-chunk ESM provenance works even without SourceMap V3 files.
    fn discover_exports(&self, _ctx: &AdapterContext<'_>) -> Vec<DiscoveredSymbol> {
        Vec::new()
    }

    /// Optional source normalization pass before main analysis (e.g., unfolding
    /// minified comma-chained route registrations or multi-declarator `var`s).
    fn pre_normalize(&self, _ctx: &AdapterContext<'_>) -> Vec<TextEdit> {
        Vec::new()
    }

    /// Analyze the parsed Oxc `Program` and return exact byte-offset `TextEdit`s
    /// replacing framework constructs with lowered AIR codegen.
    fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult;

    /// Adapters that move code into new declarations can preserve the
    /// original locations without changing the edit or analysis API.
    fn transform_with_origins(
        &self,
        ctx: &AdapterContext<'_>,
        _record: Option<&mut RecordInsertion<'_>>,
    ) -> AdapterResult {
        self.transform(ctx)
    }
}
