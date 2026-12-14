use alloyc_opt::CompileError;
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error("failed to read {path}: {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write {path}: {source}")]
    WriteFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to copy asset {from} -> {to}: {source}")]
    CopyAsset {
        from: PathBuf,
        to: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("no .js/.mjs/.cjs bundle chunks found in directory: {0}")]
    NoChunksFound(PathBuf),
    #[error("compile error in {path}: {source}")]
    Compile {
        path: PathBuf,
        #[source]
        source: CompileError,
    },
    #[error("failed to process JSON: {0}")]
    Json(#[from] serde_json::Error),
}
