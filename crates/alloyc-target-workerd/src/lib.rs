use alloyc_air::{StringDispatchMode, TargetEngine, TargetProfile};

/// Cloudflare Workers (`cloudflare-workerd-v8`) target profile.
///
/// Mirrors `@alloykit/core`'s `CLOUDFLARE_WORKERD_V8` profile:
/// - Fast static-header `Response` construction (`use_fast_json_response = true`)
/// - Null-prototype integer jump-table dispatch above 8 routes
/// - 4 KB minimum threshold for deterministic `ArrayBuffer.prototype.transfer(0)` reclamation
/// - Pre-await dead heap local dropping enabled for low isolate memory footprint
pub const CLOUDFLARE_WORKERD_V8: TargetProfile = TargetProfile {
    triple: "cloudflare-workerd-v8",
    engine: TargetEngine::V8,
    string_dispatch_mode: StringDispatchMode::NullProtoIntSwitch,
    string_dispatch_threshold: 8,
    auto_free_min_bytes: 4096,
    pre_await_drop: true,
    use_fast_json_response: true,
};

pub fn resolve_workerd_target(name: &str) -> Option<TargetProfile> {
    match name {
        "cloudflare-workerd-v8" | "workerd" | "cloudflare" | "cf" => Some(CLOUDFLARE_WORKERD_V8),
        _ => None,
    }
}
