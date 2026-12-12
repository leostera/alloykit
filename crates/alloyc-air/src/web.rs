use serde::{Deserialize, Serialize};

/// Framework-agnostic URL validity check lowering spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlParseCheckSpec {
    /// JS expression evaluating to the candidate URL string.
    pub input_js: String,
}

/// Framework-agnostic zero-allocation URL pathname extraction spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlPathnameSpec {
    /// JS expression evaluating to a full URL string (e.g. `req.url`).
    pub url_expr_js: String,
}

/// Standard Web Crypto hash algorithms supported natively by SubtleCrypto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING-KEBAB-CASE")]
pub enum CryptoHashAlgorithm {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl CryptoHashAlgorithm {
    pub const fn as_web_crypto_name(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
            Self::Sha384 => "SHA-384",
            Self::Sha512 => "SHA-512",
        }
    }
}

/// Framework-agnostic Web Crypto `crypto.subtle.digest(...)` lowering spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebCryptoDigestSpec {
    pub algorithm: CryptoHashAlgorithm,
    /// JS expression evaluating to a `BufferSource` (`Uint8Array` / `ArrayBuffer`).
    pub data_js: String,
}

/// Framework-agnostic Web Streams pass-through / byte-stream transform spec.
/// On runtimes with native JSG streams (e.g. `workerd`), lowers to `new FixedLengthStream(len)`
/// or `new IdentityTransformStream()`; on generic runtimes, falls back to `new TransformStream()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamTransformSpec {
    /// Optional JS expression evaluating to the exact byte length of the stream.
    pub fixed_length_js: Option<String>,
}
