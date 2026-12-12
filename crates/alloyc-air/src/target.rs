use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetEngine {
    V8,
    Jsc,
    SpiderMonkey,
    GraalJs,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StringDispatchMode {
    NullProtoIntSwitch,
    MapIntSwitch,
}

/// Target profile mirroring `@alloykit/core`'s AIR Target Triples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TargetProfile {
    pub triple: &'static str,
    pub engine: TargetEngine,
    pub string_dispatch_mode: StringDispatchMode,
    pub string_dispatch_threshold: usize,
    pub auto_free_min_bytes: usize,
    pub pre_await_drop: bool,
    pub use_fast_json_response: bool,
}

pub const GENERIC_ES_ANY: TargetProfile = TargetProfile {
    triple: "generic-es-any",
    engine: TargetEngine::Any,
    string_dispatch_mode: StringDispatchMode::NullProtoIntSwitch,
    string_dispatch_threshold: 8,
    auto_free_min_bytes: 4096,
    pre_await_drop: false,
    use_fast_json_response: false,
};
