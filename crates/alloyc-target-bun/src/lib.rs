use alloyc_air::{TargetProfile, OVEN_BUN_JSC};
use alloyc_codegen_js::TargetCodegen;

/// Oven Bun (`oven-bun-jsc`) target lowering backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct BunTarget;

impl TargetCodegen for BunTarget {
    fn profile(&self) -> TargetProfile {
        OVEN_BUN_JSC
    }
}
