use alloyc_air::{TargetProfile, GOOGLE_CHROMIUM_V8, NODEJS_NODE_V8};
use alloyc_codegen_js::TargetCodegen;

/// Node.js / Chromium V8 target lowering backend.
#[derive(Debug, Clone, Copy)]
pub struct V8Target {
    pub profile: TargetProfile,
}

impl V8Target {
    pub const fn node() -> Self {
        Self {
            profile: NODEJS_NODE_V8,
        }
    }

    pub const fn chromium() -> Self {
        Self {
            profile: GOOGLE_CHROMIUM_V8,
        }
    }
}

impl Default for V8Target {
    fn default() -> Self {
        Self::node()
    }
}

impl TargetCodegen for V8Target {
    fn profile(&self) -> TargetProfile {
        self.profile
    }
}
