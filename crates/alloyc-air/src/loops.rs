use serde::{Deserialize, Serialize};

/// Framework-agnostic sparse-array hole check spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrayHoleCheckSpec {
    pub array_js: String,
    pub index_js: String,
}

/// Variable declaration keyword inside a lowered loop body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopDeclKind {
    Const,
    Let,
}

impl LoopDeclKind {
    pub const fn as_keyword(self) -> &'static str {
        match self {
            Self::Const => "const",
            Self::Let => "let",
        }
    }
}

/// Framework-agnostic `for (const [k, v] of Object.entries(obj))` loop lowering spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectEntriesLoopSpec {
    pub object_js: String,
    pub key_var: String,
    pub value_var: String,
    pub decl_kind: LoopDeclKind,
    pub body_js: String,
    pub uid: usize,
}
