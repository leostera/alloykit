pub mod buffer_reclaim;
pub mod const_fold;
pub mod deforest;
pub mod dispatch;
pub mod erase;
pub mod error;
pub mod fuel_eval;
pub mod inline;
pub mod licm;
pub mod minify;
pub mod pipeline;
pub mod sourcemap;
pub mod sroa;
pub mod trmc;

pub use error::{CompileError, CompileStage};
pub use minify::{minify_js, minify_js_with_chain, minify_js_with_map, MinifyOptions, MinifyOutput};
pub use pipeline::{compile_bundle, CompileOptions, CompileResult, CompileStats, CompileTimings};
pub use sourcemap::{compose_source_maps, ChainedSourceContext, EditOffsetChain, EditOffsetPass};
