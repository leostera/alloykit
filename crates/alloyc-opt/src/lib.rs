pub mod arg_promote;
pub mod bag_specialize;
pub mod buffer_reclaim;
pub mod capture_project;
pub mod collapse_ns;
pub mod const_fold;
pub mod const_pool;
pub mod context_split;
pub mod contify;
pub mod cse;
pub mod deforest;
pub mod devirt;
pub mod dispatch;
pub mod egraph;
pub mod erase;
pub mod error;
pub mod esm_sweep;
pub mod fn_merge;
pub mod for_of;
pub mod fuel_eval;
pub mod guard_merge;
pub mod inline;
pub mod ipsccp;
pub mod lambda_lift;
pub mod lazy_rodata;
pub mod let_float;
pub mod licm;
pub mod loop_unswitch;
pub mod minify;
pub mod object_spread;
pub mod pipeline;
pub mod regexp_specialize;
pub mod rodata;
pub mod sccp;
pub mod shape_opt;
pub mod sourcemap;
pub mod specialize;
pub mod sroa;
pub mod trmc;
pub mod typed_array;
pub mod uncurry;

pub use error::{CompileError, CompileStage};
pub use minify::{minify_js, minify_js_with_chain, minify_js_with_map, MinifyOptions, MinifyOutput};
pub use pipeline::{
    compile_bundle, compile_bundle_with_hints, CompileOptions, CompileResult, CompileStats,
    CompileTimings, CrossChunkCompileHints,
};
pub use sourcemap::{compose_source_maps, ChainedSourceContext, EditOffsetChain, EditOffsetPass};
