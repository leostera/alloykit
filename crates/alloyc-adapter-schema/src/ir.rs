use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

/// Ordered string check or overwrite step (preserves exact transform vs check ordering!).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StringStep {
    Trim,
    TrimStart,
    TrimEnd,
    ToLower,
    ToUpper,
    Min {
        n: usize,
        #[serde(default)]
        msg: Option<String>,
    },
    Max {
        n: usize,
        #[serde(default)]
        msg: Option<String>,
    },
    Length {
        n: usize,
        #[serde(default)]
        msg: Option<String>,
    },
    StartsWith {
        prefix: String,
        #[serde(default)]
        msg: Option<String>,
    },
    EndsWith {
        suffix: String,
        #[serde(default)]
        msg: Option<String>,
    },
    Includes {
        needle: String,
        #[serde(default)]
        msg: Option<String>,
    },
    Email {
        #[serde(default)]
        msg: Option<String>,
    },
    Url {
        #[serde(default)]
        msg: Option<String>,
    },
    Uuid {
        #[serde(default)]
        msg: Option<String>,
    },
    Regex {
        pattern: String,
        #[serde(default)]
        flags: String,
        #[serde(default)]
        msg: Option<String>,
    },
}

/// Object unknown-key handling mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectMode {
    #[default]
    Strip,
    Strict,
    Passthrough,
    /// ArkType v2 `"+": "delete"`: deletes undeclared own string keys while preserving prototype,
    /// symbols, and non-enumerable own descriptors.
    ArkDelete,
    /// ArkType v3 `"+": "delete"`: when any undeclared own key (string or symbol) is present,
    /// clones the object with only declared own keys (promoted to enumerable) and strips undeclared symbols.
    ArkDeleteV3,
    /// ArkType v3 `"+": "reject"`: validates in-place (preserving descriptors) when no default/morph
    /// fires; when any field defaults or changes, shallow-clones enumerable own keys/symbols and
    /// promotes declared own keys to enumerable data properties (matching ArkType 3.0.6).
    ArkStrictV3,
    /// ArkType v3 `"+": "ignore"`: same conditional shallow-clone semantics as `ArkStrictV3` without
    /// rejecting undeclared keys.
    ArkPassthroughV3,
}

/// Non-JSON JavaScript special numeric literals (`Infinity`, `-Infinity`) that cannot be
/// represented natively inside `serde_json::Value` without colliding with `null`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpecialLiteral {
    #[serde(rename = "Infinity")]
    PosInf,
    #[serde(rename = "-Infinity")]
    NegInf,
}

/// Floating-point remainder semantics for `Number.multiple_of`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultipleOfMode {
    /// Zod v4 `floatSafeRemainder`: scaled `4 * Number.EPSILON` ratio check.
    #[default]
    ZodV4,
    /// Valibot `v.multipleOf(step)` & ArkType `number % step`: exact IEEE-754 `v % step === 0`.
    ExactMod,
    /// Zod v3 `floatSafeRemainder`: decimal-place integer scaling.
    ZodV3,
}

/// Canonical schema IR shared across Zod v3/v4, Valibot, Standard Schema, and Hono validators.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SchemaIr {
    String {
        #[serde(default)]
        coerce: bool,
        #[serde(default)]
        steps: Vec<StringStep>,
        #[serde(default)]
        msg: Option<String>,
        // Legacy flat fields accepted during JSON deserialization for backwards compatibility
        #[serde(default)]
        min: Option<usize>,
        #[serde(default)]
        max: Option<usize>,
        #[serde(default)]
        email: bool,
        #[serde(default)]
        url: bool,
        #[serde(default)]
        uuid: bool,
        #[serde(default)]
        trim: bool,
        #[serde(default)]
        to_lower: bool,
        #[serde(default)]
        to_upper: bool,
        #[serde(default)]
        regex: Option<String>,
    },
    Number {
        #[serde(default)]
        coerce: bool,
        #[serde(default)]
        int: bool,
        #[serde(default = "default_true")]
        finite: bool,
        #[serde(default)]
        min: Option<f64>,
        #[serde(default)]
        min_exclusive: bool,
        #[serde(default)]
        max: Option<f64>,
        #[serde(default)]
        max_exclusive: bool,
        #[serde(default)]
        multiple_of: Option<f64>,
        #[serde(default)]
        multiple_of_mode: MultipleOfMode,
        #[serde(default)]
        msg: Option<String>,
    },
    Boolean {
        #[serde(default)]
        coerce: bool,
        #[serde(default)]
        msg: Option<String>,
    },
    Date {
        #[serde(default)]
        coerce: bool,
        #[serde(default)]
        min_ms: Option<f64>,
        #[serde(default)]
        max_ms: Option<f64>,
    },
    Null,
    Undefined,
    Never,
    Enum {
        values: Vec<String>,
        #[serde(default)]
        msg: Option<String>,
    },
    Literal {
        value: serde_json::Value,
        #[serde(default)]
        special: Option<SpecialLiteral>,
        #[serde(default)]
        msg: Option<String>,
    },
    Default {
        inner: Box<SchemaIr>,
        default_value: serde_json::Value,
    },
    Prefault {
        inner: Box<SchemaIr>,
        default_value: serde_json::Value,
    },
    Catch {
        inner: Box<SchemaIr>,
        fallback_value: serde_json::Value,
    },
    Optional {
        inner: Box<SchemaIr>,
    },
    ExactOptional {
        inner: Box<SchemaIr>,
    },
    Nullable {
        inner: Box<SchemaIr>,
    },
    NonOptional {
        inner: Box<SchemaIr>,
    },
    Readonly {
        inner: Box<SchemaIr>,
    },
    Array {
        element: Box<SchemaIr>,
        #[serde(default)]
        min: Option<usize>,
        #[serde(default)]
        max: Option<usize>,
        #[serde(default)]
        exact_len: Option<usize>,
    },
    Tuple {
        items: Vec<SchemaIr>,
        #[serde(default)]
        rest: Option<Box<SchemaIr>>,
    },
    Object {
        fields: Vec<ObjectFieldIr>,
        #[serde(default)]
        strict: bool,
        #[serde(default)]
        mode: ObjectMode,
        #[serde(default)]
        catchall: Option<Box<SchemaIr>>,
        #[serde(default)]
        preserve_descriptors: bool,
    },
    Record {
        value: Box<SchemaIr>,
        #[serde(default)]
        key: Option<Box<SchemaIr>>,
        /// Zod v4 `z.record(z.enum([...]), V)` requires every enumerable key to be present
        /// and rejects any unrecognized own key (unlike Zod v3, Zod v4 `partialRecord`, and Valibot).
        #[serde(default)]
        exhaustive: bool,
    },
    Union {
        options: Vec<SchemaIr>,
        #[serde(default)]
        discriminator: Option<String>,
        #[serde(default)]
        msg: Option<String>,
    },
    Intersection {
        left: Box<SchemaIr>,
        right: Box<SchemaIr>,
        #[serde(default)]
        allow_peer_keys: bool,
    },
    Pipe {
        input: Box<SchemaIr>,
        output: Box<SchemaIr>,
    },
    CustomCheck {
        inner: Box<SchemaIr>,
        predicate_js: String,
        #[serde(default)]
        msg: Option<String>,
    },
    SuperRefine {
        inner: Box<SchemaIr>,
        refine_js: String,
    },
    CustomTransform {
        inner: Box<SchemaIr>,
        transform_js: String,
    },
    NotOneOf {
        inner: Box<SchemaIr>,
        forbidden: Vec<serde_json::Value>,
    },
    YupCoerce {
        target: String,
        inner: Box<SchemaIr>,
    },
    Rec {
        id: usize,
        body: Box<SchemaIr>,
    },
    RecRef {
        id: usize,
    },
    Any,
}

impl SchemaIr {
    pub fn plain_string() -> Self {
        Self::String {
            coerce: false,
            steps: Vec::new(),
            msg: None,
            min: None,
            max: None,
            email: false,
            url: false,
            uuid: false,
            trim: false,
            to_lower: false,
            to_upper: false,
            regex: None,
        }
    }

    pub fn plain_number() -> Self {
        Self::Number {
            coerce: false,
            int: false,
            finite: true,
            min: None,
            min_exclusive: false,
            max: None,
            max_exclusive: false,
            multiple_of: None,
            multiple_of_mode: MultipleOfMode::ZodV4,
            msg: None,
        }
    }

    /// Recursively verify every `CustomCheck` / `CustomTransform` JS source via Oxc closed-fn analysis.
    /// Returns `false` if any embedded function captures free variables or uses forbidden constructs.
    pub fn verify_closed_fns(&mut self) -> bool {
        match self {
            SchemaIr::CustomCheck { inner, predicate_js, .. } => {
                if !inner.verify_closed_fns() {
                    return false;
                }
                match crate::closed_fn::verify_closed_pure_fn(predicate_js) {
                    Some(clean) => {
                        *predicate_js = clean;
                        true
                    }
                    None => false,
                }
            }
            SchemaIr::SuperRefine { inner, refine_js } => {
                if !inner.verify_closed_fns() {
                    return false;
                }
                match crate::closed_fn::verify_closed_pure_fn(refine_js) {
                    Some(clean) => {
                        *refine_js = clean;
                        true
                    }
                    None => false,
                }
            }
            SchemaIr::CustomTransform { inner, transform_js } => {
                if !inner.verify_closed_fns() {
                    return false;
                }
                match crate::closed_fn::verify_closed_pure_fn(transform_js) {
                    Some(clean) => {
                        *transform_js = clean;
                        true
                    }
                    None => false,
                }
            }
            SchemaIr::Default { inner, .. }
            | SchemaIr::Prefault { inner, .. }
            | SchemaIr::Catch { inner, .. }
            | SchemaIr::NotOneOf { inner, .. }
            | SchemaIr::YupCoerce { inner, .. }
            | SchemaIr::Optional { inner }
            | SchemaIr::ExactOptional { inner }
            | SchemaIr::Nullable { inner }
            | SchemaIr::NonOptional { inner }
            | SchemaIr::Readonly { inner } => inner.verify_closed_fns(),
            SchemaIr::Array { element, .. } => element.verify_closed_fns(),
            SchemaIr::Tuple { items, rest } => {
                items.iter_mut().all(SchemaIr::verify_closed_fns)
                    && rest.as_mut().is_none_or(|r| r.verify_closed_fns())
            }
            SchemaIr::Object { fields, catchall, .. } => {
                fields.iter_mut().all(|f| f.schema.verify_closed_fns())
                    && catchall.as_mut().is_none_or(|c| c.verify_closed_fns())
            }
            SchemaIr::Record { value, key, .. } => {
                value.verify_closed_fns() && key.as_mut().is_none_or(|k| k.verify_closed_fns())
            }
            SchemaIr::Union { options, .. } => options.iter_mut().all(SchemaIr::verify_closed_fns),
            SchemaIr::Intersection { left, right, .. } => {
                left.verify_closed_fns() && right.verify_closed_fns()
            }
            SchemaIr::Pipe { input, output } => {
                input.verify_closed_fns() && output.verify_closed_fns()
            }
            SchemaIr::Rec { body, .. } => body.verify_closed_fns(),
            SchemaIr::String { .. }
            | SchemaIr::Number { .. }
            | SchemaIr::Boolean { .. }
            | SchemaIr::Date { .. }
            | SchemaIr::Null
            | SchemaIr::Undefined
            | SchemaIr::Never
            | SchemaIr::Enum { .. }
            | SchemaIr::Literal { .. }
            | SchemaIr::RecRef { .. }
            | SchemaIr::Any => true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectFieldIr {
    pub key: String,
    pub schema: SchemaIr,
}
