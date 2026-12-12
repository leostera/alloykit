use std::fmt;

/// Typed configuration error for Cloudflare Workers target settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerdConfigError {
    InvalidCompatibilityDate(String),
}

impl fmt::Display for WorkerdConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCompatibilityDate(raw) => {
                write!(f, "invalid workerd compatibility_date (expected YYYY-MM-DD): {raw}")
            }
        }
    }
}

impl std::error::Error for WorkerdConfigError {}

/// Validated Cloudflare Workers `compatibility_date` (`YYYY-MM-DD`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkerdCompatibilityDate {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl WorkerdCompatibilityDate {
    pub const DEFAULT: Self = Self {
        year: 2026,
        month: 3,
        day: 15,
    };

    /// Parse a strict `YYYY-MM-DD` compatibility date string.
    pub fn parse(raw: &str) -> Result<Self, WorkerdConfigError> {
        let mut parts = raw.trim().split('-');
        let year_s = parts
            .next()
            .ok_or_else(|| WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()))?;
        let month_s = parts
            .next()
            .ok_or_else(|| WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()))?;
        let day_s = parts
            .next()
            .ok_or_else(|| WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()))?;
        if parts.next().is_some() || year_s.len() != 4 || month_s.len() != 2 || day_s.len() != 2 {
            return Err(WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()));
        }
        let year: u16 = year_s
            .parse()
            .map_err(|_| WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()))?;
        let month: u8 = month_s
            .parse()
            .map_err(|_| WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()))?;
        let day: u8 = day_s
            .parse()
            .map_err(|_| WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()))?;
        if !(2021..=2100).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day)
        {
            return Err(WorkerdConfigError::InvalidCompatibilityDate(raw.to_string()));
        }
        Ok(Self { year, month, day })
    }
}

impl Default for WorkerdCompatibilityDate {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl fmt::Display for WorkerdCompatibilityDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Cloudflare Workers isolate resource and CPU isolation budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerdIsolateLimits {
    /// Per-isolate V8 heap memory cap (128 MiB on Cloudflare Workers).
    pub max_isolate_heap_bytes: usize,
    /// Per-request CPU time cap in milliseconds (10 ms Free, 30,000 ms Paid default).
    pub max_cpu_ms: u32,
    /// Maximum subrequests per invocation (50 Free, 1,000 Paid).
    pub max_subrequests: u32,
    /// Compressed Worker script size limit in bytes (3 MiB Free, 10 MiB Paid).
    pub max_script_bytes: usize,
    /// Minimum buffer allocation size for deterministic `ArrayBuffer.transfer(0)` reclamation.
    pub auto_free_min_bytes: usize,
    /// V8 Maglev hot-function inline bytecode budget.
    pub inline_bytecode_budget: usize,
}

impl WorkerdIsolateLimits {
    /// Standard Cloudflare Workers Paid tier isolate limits.
    pub const fn paid() -> Self {
        Self {
            max_isolate_heap_bytes: 128 * 1024 * 1024,
            max_cpu_ms: 30_000,
            max_subrequests: 1_000,
            max_script_bytes: 10 * 1024 * 1024,
            auto_free_min_bytes: 4096,
            inline_bytecode_budget: 100,
        }
    }

    /// Cloudflare Workers Free tier isolate limits.
    pub const fn free() -> Self {
        Self {
            max_isolate_heap_bytes: 128 * 1024 * 1024,
            max_cpu_ms: 10,
            max_subrequests: 50,
            max_script_bytes: 3 * 1024 * 1024,
            auto_free_min_bytes: 4096,
            inline_bytecode_budget: 100,
        }
    }
}

impl Default for WorkerdIsolateLimits {
    fn default() -> Self {
        Self::paid()
    }
}

/// Policy for `undefined` JSON response payloads on `workerd`.
///
/// Empirically, `workerd` JSG `Response.json(undefined)` emits status 200 with body
/// `"undefined"` instead of throwing `TypeError` per the Fetch standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsonUndefinedPolicy {
    /// Emit native C++ JSG `Response.json(...)` directly (fastest path for known JSON values).
    #[default]
    NativeFastPath,
    /// Guard via `JSON.stringify` so `undefined` throws `TypeError` with strict Fetch parity.
    StrictFetchTypeError,
}

/// Stream lowering preference on `workerd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkerdStreamMode {
    /// Prefer native zero-copy JSG `FixedLengthStream` / `IdentityTransformStream`.
    #[default]
    NativeJsgByteStreams,
    /// Fall back to standard Web `TransformStream`.
    StandardTransformStream,
}

/// Configuration knobs for `WorkerdTarget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerdConfig {
    pub compatibility_date: WorkerdCompatibilityDate,
    pub limits: WorkerdIsolateLimits,
    pub json_undefined_policy: JsonUndefinedPolicy,
    pub stream_mode: WorkerdStreamMode,
    pub string_dispatch_threshold_override: Option<usize>,
}

impl WorkerdConfig {
    pub const fn paid() -> Self {
        Self {
            compatibility_date: WorkerdCompatibilityDate::DEFAULT,
            limits: WorkerdIsolateLimits::paid(),
            json_undefined_policy: JsonUndefinedPolicy::NativeFastPath,
            stream_mode: WorkerdStreamMode::NativeJsgByteStreams,
            string_dispatch_threshold_override: None,
        }
    }

    pub const fn free() -> Self {
        Self {
            compatibility_date: WorkerdCompatibilityDate::DEFAULT,
            limits: WorkerdIsolateLimits::free(),
            json_undefined_policy: JsonUndefinedPolicy::NativeFastPath,
            stream_mode: WorkerdStreamMode::NativeJsgByteStreams,
            string_dispatch_threshold_override: None,
        }
    }
}

impl Default for WorkerdConfig {
    fn default() -> Self {
        Self::paid()
    }
}
