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

pub const CLOUDFLARE_WORKERD_V8: TargetProfile = TargetProfile {
    triple: "cloudflare-workerd-v8",
    engine: TargetEngine::V8,
    string_dispatch_mode: StringDispatchMode::NullProtoIntSwitch,
    string_dispatch_threshold: 8,
    auto_free_min_bytes: 4096,
    pre_await_drop: true,
    use_fast_json_response: true,
};

pub const GOOGLE_CHROMIUM_V8: TargetProfile = TargetProfile {
    triple: "google-chromium-v8",
    engine: TargetEngine::V8,
    string_dispatch_mode: StringDispatchMode::NullProtoIntSwitch,
    string_dispatch_threshold: 8,
    auto_free_min_bytes: 4096,
    pre_await_drop: true,
    use_fast_json_response: false,
};

pub const NODEJS_NODE_V8: TargetProfile = TargetProfile {
    triple: "nodejs-node-v8",
    engine: TargetEngine::V8,
    string_dispatch_mode: StringDispatchMode::NullProtoIntSwitch,
    string_dispatch_threshold: 8,
    auto_free_min_bytes: 4096,
    pre_await_drop: true,
    use_fast_json_response: false,
};

pub const OVEN_BUN_JSC: TargetProfile = TargetProfile {
    triple: "oven-bun-jsc",
    engine: TargetEngine::Jsc,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 8192,
    pre_await_drop: false,
    use_fast_json_response: false,
};

pub const APPLE_WEBKIT_JSC: TargetProfile = TargetProfile {
    triple: "apple-webkit-jsc",
    engine: TargetEngine::Jsc,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 16,
    auto_free_min_bytes: 8192,
    pre_await_drop: false,
    use_fast_json_response: false,
};

pub const MOZILLA_FIREFOX_SPIDERMONKEY: TargetProfile = TargetProfile {
    triple: "mozilla-firefox-spidermonkey",
    engine: TargetEngine::SpiderMonkey,
    string_dispatch_mode: StringDispatchMode::MapIntSwitch,
    string_dispatch_threshold: 12,
    auto_free_min_bytes: 8192,
    pre_await_drop: false,
    use_fast_json_response: false,
};

pub const ORACLE_GRAALJS: TargetProfile = TargetProfile {
    triple: "oracle-graaljs",
    engine: TargetEngine::GraalJs,
    string_dispatch_mode: StringDispatchMode::NullProtoIntSwitch,
    string_dispatch_threshold: 8,
    auto_free_min_bytes: 8192,
    pre_await_drop: false,
    use_fast_json_response: false,
};

pub const GENERIC_ES_ANY: TargetProfile = TargetProfile {
    triple: "generic-es-any",
    engine: TargetEngine::Any,
    string_dispatch_mode: StringDispatchMode::NullProtoIntSwitch,
    string_dispatch_threshold: 8,
    auto_free_min_bytes: 4096,
    pre_await_drop: false,
    use_fast_json_response: false,
};

/// Resolve any canonical `<vendor>-<runtime>-<engine>` AIR target triple or short alias.
pub fn resolve_target_profile(input: &str) -> Option<TargetProfile> {
    match input.trim().to_ascii_lowercase().as_str() {
        "cloudflare-workerd-v8" | "workerd" | "cloudflare" | "cf" => Some(CLOUDFLARE_WORKERD_V8),
        "google-chromium-v8" | "chromium" | "chrome" | "v8" => Some(GOOGLE_CHROMIUM_V8),
        "nodejs-node-v8" | "node" | "nodejs" => Some(NODEJS_NODE_V8),
        "oven-bun-jsc" | "bun" | "jsc" => Some(OVEN_BUN_JSC),
        "apple-webkit-jsc" | "webkit" | "safari" => Some(APPLE_WEBKIT_JSC),
        "mozilla-firefox-spidermonkey" | "firefox" | "spidermonkey" | "sm" => {
            Some(MOZILLA_FIREFOX_SPIDERMONKEY)
        }
        "oracle-graaljs" | "graaljs" | "graal" => Some(ORACLE_GRAALJS),
        "generic-es-any" | "generic" | "any" => Some(GENERIC_ES_ANY),
        _ => None,
    }
}
