use serde::{Deserialize, Serialize};

/// A single key -> action arm in a framework-agnostic string dispatch table.
/// Lowered into optimal engine-specific JS (`Object.create(null)` + `switch` on V8,
/// `Map` + `switch` on JSC/Bun, or direct `if`/`===` chain below threshold) by `alloyc-codegen-js`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StringDispatchArm {
    pub key: String,
    pub body_js: String,
}

/// Framework-agnostic string-keyed dispatch table shared across HTTP routers, RPC procedure
/// tables, state-machine event dispatchers, and enum validators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StringDispatchTable {
    /// JS expression evaluating to the string key (e.g. `path`, `evt.type`, `procName`).
    pub scrutinee_js: String,
    pub arms: Vec<StringDispatchArm>,
    pub default_js: Option<String>,
}
