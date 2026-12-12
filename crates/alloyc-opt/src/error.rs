use alloyc_adapter::ProvenanceError;
use oxc_diagnostics::OxcDiagnostic;
use std::fmt;
use thiserror::Error;

/// Pipeline stage where an Oxc parse error occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileStage {
    TdzGuard,
    Minify,
}

impl fmt::Display for CompileStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TdzGuard => f.write_str("tdz_guard"),
            Self::Minify => f.write_str("minify"),
        }
    }
}

/// Typed error enum for all `alloyc-opt` compilation, provenance, and minification passes.
#[derive(Debug, Error)]
pub enum CompileError {
    #[error("source map provenance error: {0}")]
    Provenance(#[from] ProvenanceError),
    #[error("oxc parse error during {stage}: {source}")]
    Parse {
        stage: CompileStage,
        #[source]
        source: Box<OxcDiagnostic>,
    },
    #[error("failed to parse input source map: {0}")]
    SourceMapParse(#[from] oxc_sourcemap::Error),
}
