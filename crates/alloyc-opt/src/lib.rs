pub mod const_fold;
pub mod erase;
pub mod error;
pub mod minify;
pub mod pipeline;
pub mod sourcemap;

pub use error::{CompileError, CompileStage};
pub use minify::{minify_js, minify_js_with_chain, minify_js_with_map, MinifyOptions, MinifyOutput};
pub use pipeline::{compile_bundle, CompileOptions, CompileResult, CompileStats, CompileTimings};
pub use sourcemap::{compose_source_maps, ChainedSourceContext, EditOffsetChain, EditOffsetPass};
