use alloyc_air::{TargetProfile, APPLE_WEBKIT_JSC};
use alloyc_codegen_js::TargetCodegen;

/// Apple WebKit / JavaScriptCore (`apple-webkit-jsc`) target lowering backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct JscTarget;

impl TargetCodegen for JscTarget {
    fn profile(&self) -> TargetProfile {
        APPLE_WEBKIT_JSC
    }
}
