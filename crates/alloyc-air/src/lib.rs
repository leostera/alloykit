pub mod hono;
pub mod schema;
pub mod target;

pub use hono::{
    emit_hono_fetch, join_hono_paths, parse_hono_path, CompiledHandlerIr, EmitHonoResult,
    HonoAppIr, HonoRuntimeRefs, HttpMethod, ParsedPath, RouteEntryIr,
};
pub use schema::{emit_valibot_parser, emit_zod_compile_fn, emit_zod_parser, ObjectFieldIr, SchemaIr};
pub use target::{resolve_target_profile, StringDispatchMode, TargetEngine, TargetProfile};
