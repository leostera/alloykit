use alloyc_air::{TargetProfile, CLOUDFLARE_WORKERD_V8};
use alloyc_codegen_js::TargetCodegen;

/// Cloudflare Workers (`cloudflare-workerd-v8`) target lowering backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct WorkerdTarget;

impl TargetCodegen for WorkerdTarget {
    fn profile(&self) -> TargetProfile {
        CLOUDFLARE_WORKERD_V8
    }
}
