use rustc_hash::FxHashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum ConstPrim {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Undefined,
}

impl ConstPrim {
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Str(s) => !s.is_empty(),
            Self::Num(n) => *n != 0.0 && !n.is_nan(),
            Self::Bool(b) => *b,
            Self::Null | Self::Undefined => false,
        }
    }

    pub fn to_js_literal(&self) -> String {
        match self {
            Self::Str(s) => serde_json::to_string(s).unwrap(),
            Self::Num(n) => {
                if n.is_nan() {
                    "NaN".to_string()
                } else if n.is_infinite() {
                    if *n > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
                } else if *n == 0.0 && n.is_sign_negative() {
                    "-0".to_string()
                } else {
                    format!("{n}")
                }
            }
            Self::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Self::Null => "null".to_string(),
            Self::Undefined => "(void 0)".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConstValue {
    Prim(ConstPrim),
    Obj(FxHashMap<String, ConstValue>),
    Arr(Vec<ConstValue>),
}
