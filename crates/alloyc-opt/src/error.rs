use alloyc_adapter::ProvenanceError;
use thiserror::Error;

/// Typed error enum for all `alloyc-opt` compilation, provenance, and minification passes.
#[derive(Debug, Error)]
pub enum CompileError {
    #[error("source map provenance error: {0}")]
    Provenance(#[from] ProvenanceError),
    #[error("oxc parse error during {stage}: {message}")]
    Parse {
        stage: &'static str,
        message: String,
    },
    #[error("failed to parse input source map: {0}")]
    SourceMapParse(#[from] oxc_sourcemap::Error),
}
