use serde::{Deserialize, Serialize};

/// Canonical schema IR shared across Zod v3/v4, Valibot, Standard Schema, and Hono validators.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SchemaIr {
    String {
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
        int: bool,
        #[serde(default)]
        min: Option<f64>,
        #[serde(default)]
        max: Option<f64>,
    },
    Boolean,
    Null,
    Enum {
        values: Vec<String>,
    },
    Literal {
        value: serde_json::Value,
    },
    Default {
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
    Readonly {
        inner: Box<SchemaIr>,
    },
    Array {
        element: Box<SchemaIr>,
    },
    Tuple {
        items: Vec<SchemaIr>,
    },
    Object {
        fields: Vec<ObjectFieldIr>,
        #[serde(default)]
        strict: bool,
    },
    Record {
        value: Box<SchemaIr>,
    },
    Union {
        options: Vec<SchemaIr>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectFieldIr {
    pub key: String,
    pub schema: SchemaIr,
}

