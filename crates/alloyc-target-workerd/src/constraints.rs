use crate::config::WorkerdIsolateLimits;
use std::fmt;
use thiserror::Error;

/// Categories of hard runtime constraints enforced by Cloudflare Workers (`workerd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerdConstraintKind {
    /// Direct `eval(...)` throws `EvalError: Code generation from strings disallowed`.
    EvalCall,
    /// `new Function(...)` or `Function(...)` throws `EvalError` in `workerd`.
    FunctionConstructor,
    /// Dynamic `AsyncFunction` / `.constructor.constructor(...)` codegen is disallowed.
    AsyncFunctionConstructor,
    /// Dynamic `WebAssembly.compile` / `compileStreaming` / `new WebAssembly.Module` is blocked;
    /// Wasm modules must be static ES imports in Workers.
    DynamicWebAssemblyCompile,
    /// Top-level `fetch(...)`, `setTimeout(...)`, or `setInterval(...)` at module scope throws
    /// `Error: Disallowed operation called within global scope` during isolate startup.
    GlobalScopeIo,
    /// Emitted bundle exceeds the Workers script size budget.
    BundleSizeExceeded,
}

impl fmt::Display for WorkerdConstraintKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            Self::EvalCall => "eval() is disallowed in Cloudflare Workers (workerd)",
            Self::FunctionConstructor => {
                "Function() / new Function() is disallowed in Cloudflare Workers (workerd)"
            }
            Self::AsyncFunctionConstructor => {
                "dynamic AsyncFunction/constructor codegen is disallowed in Cloudflare Workers"
            }
            Self::DynamicWebAssemblyCompile => {
                "runtime WebAssembly compilation is disallowed in Cloudflare Workers (use static Wasm imports)"
            }
            Self::GlobalScopeIo => {
                "top-level I/O or timer call is disallowed in Cloudflare Workers global scope"
            }
            Self::BundleSizeExceeded => "bundle exceeds Cloudflare Workers script size limit",
        };
        f.write_str(msg)
    }
}

/// Non-fatal `workerd` V8 <-> JSG performance advisories detected statically in emitted JS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerdAdvisoryKind {
    /// `new TextEncoder()` / `new TextDecoder()` constructed inside a handler instead of hoisted
    /// at module scope (1.56x–4.22x JSG overhead).
    UnhoistedTextCodec,
    /// `structuredClone(...)` crosses V8's C++ ValueSerializer boundary (up to 66.8x slower than
    /// monomorphic shape cloning).
    StructuredCloneBoundary,
    /// `new URL(...)` constructed inside a handler where `URL.canParse`, zero-alloc pathname
    /// slicing, or zero-alloc query scanning avoids JSG allocation (6.9x–164x faster).
    JsgUrlHotPath,
}

impl fmt::Display for WorkerdAdvisoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            Self::UnhoistedTextCodec => {
                "hoist new TextEncoder()/new TextDecoder() to module scope to avoid per-request JSG allocation"
            }
            Self::StructuredCloneBoundary => {
                "replace structuredClone() with a monomorphic object literal when the shape is statically known"
            }
            Self::JsgUrlHotPath => {
                "prefer URL.canParse(), zero-alloc pathname slicing, or fast single-key query scan over new URL() in hot handlers"
            }
        };
        f.write_str(msg)
    }
}

/// A single static Workers runtime constraint violation located in emitted JS.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{kind} at line {line} (byte {byte_offset}): {snippet}")]
pub struct WorkerdConstraintViolation {
    pub kind: WorkerdConstraintKind,
    pub byte_offset: usize,
    pub line: usize,
    pub snippet: String,
}

/// A single non-fatal `workerd` JSG performance advisory located in emitted JS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerdAdvisory {
    pub kind: WorkerdAdvisoryKind,
    pub byte_offset: usize,
    pub line: usize,
    pub snippet: String,
}

/// Result of validating a compiled JS bundle against Cloudflare Workers runtime constraints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerdValidationReport {
    pub violations: Vec<WorkerdConstraintViolation>,
    pub advisories: Vec<WorkerdAdvisory>,
    pub byte_len: usize,
    pub max_script_bytes: usize,
}

impl WorkerdValidationReport {
    pub fn is_valid(&self) -> bool {
        self.violations.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokKind {
    Ident(String),
    LParen,
    RParen,
    Dot,
    LBrace,
    RBrace,
    Other(char),
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    offset: usize,
    line: usize,
    brace_depth: usize,
}

/// Validate a JS bundle against Cloudflare Workers (`workerd`) runtime constraints and JSG
/// performance advisories:
/// - Hard violations (`violations`): `eval`, `new Function`, `Function(...)`, `AsyncFunction`,
///   `.constructor.constructor`, runtime `WebAssembly.compile` / `new WebAssembly.Module`,
///   top-level global-scope `fetch`/`setTimeout`/`setInterval`, and script size limit.
/// - Advisories (`advisories`): unhoisted `new TextEncoder`/`new TextDecoder`, hot-path `new URL`,
///   and `structuredClone` JSG crossings.
pub fn validate_workerd_bundle(
    source: &str,
    limits: &WorkerdIsolateLimits,
) -> WorkerdValidationReport {
    let mut violations = Vec::new();
    let mut advisories = Vec::new();
    let byte_len = source.len();
    if byte_len > limits.max_script_bytes {
        violations.push(WorkerdConstraintViolation {
            kind: WorkerdConstraintKind::BundleSizeExceeded,
            byte_offset: 0,
            line: 1,
            snippet: format!(
                "{} bytes exceeds {} byte limit",
                byte_len, limits.max_script_bytes
            ),
        });
    }

    let tokens = scan_js_tokens(source);
    check_token_patterns(source, &tokens, &mut violations, &mut advisories);

    WorkerdValidationReport {
        violations,
        advisories,
        byte_len,
        max_script_bytes: limits.max_script_bytes,
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_quoted_string(bytes: &[u8], start: usize, quote: u8, line: &mut usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                *line += 1;
            }
            i += 2;
            continue;
        }
        if b == b'\n' {
            *line += 1;
        }
        if b == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_line_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block_comment(bytes: &[u8], start: usize, line: &mut usize) -> usize {
    let mut i = start + 2;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\n' {
            *line += 1;
        }
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_template_chunk(
    bytes: &[u8],
    mut i: usize,
    line: &mut usize,
    brace_stack: &mut Vec<usize>,
) -> usize {
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                *line += 1;
            }
            i += 2;
            continue;
        }
        if b == b'\n' {
            *line += 1;
        }
        if b == b'`' {
            return i + 1;
        }
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            brace_stack.push(0);
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn try_skip_trivia_or_literal(
    bytes: &[u8],
    i: usize,
    line: &mut usize,
    brace_stack: &mut Vec<usize>,
) -> Option<usize> {
    let b = bytes[i];
    if b == b'\n' {
        *line += 1;
        return Some(i + 1);
    }
    if b.is_ascii_whitespace() {
        return Some(i + 1);
    }
    if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
        return Some(skip_line_comment(bytes, i));
    }
    if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
        return Some(skip_block_comment(bytes, i, line));
    }
    if b == b'\'' || b == b'"' {
        return Some(skip_quoted_string(bytes, i, b, line));
    }
    if b == b'`' {
        return Some(scan_template_chunk(bytes, i + 1, line, brace_stack));
    }
    None
}

/// Lexical scanner over JS source that skips comments and string contents while descending
/// into template-literal `${...}` interpolations and tracking lexical `{ ... }` brace depth.
fn scan_js_tokens(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut brace_depth = 0usize;
    let mut template_stack: Vec<usize> = Vec::new();

    while i < bytes.len() {
        if let Some(next_i) = try_skip_trivia_or_literal(bytes, i, &mut line, &mut template_stack) {
            i = next_i;
            continue;
        }
        let b = bytes[i];
        if b == b'{' {
            if let Some(depth) = template_stack.last_mut() {
                *depth += 1;
            }
            tokens.push(Token {
                kind: TokKind::LBrace,
                offset: i,
                line,
                brace_depth,
            });
            brace_depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            if let Some(depth) = template_stack.last_mut() {
                if *depth == 0 {
                    template_stack.pop();
                    i = scan_template_chunk(bytes, i + 1, &mut line, &mut template_stack);
                    continue;
                }
                *depth -= 1;
            }
            brace_depth = brace_depth.saturating_sub(1);
            tokens.push(Token {
                kind: TokKind::RBrace,
                offset: i,
                line,
                brace_depth,
            });
            i += 1;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokKind::Ident(source[start..i].to_string()),
                offset: start,
                line,
                brace_depth,
            });
            continue;
        }
        tokens.push(Token {
            kind: classify_punct(b),
            offset: i,
            line,
            brace_depth,
        });
        i += 1;
    }

    tokens
}

fn classify_punct(b: u8) -> TokKind {
    match b {
        b'(' => TokKind::LParen,
        b')' => TokKind::RParen,
        b'.' => TokKind::Dot,
        other => TokKind::Other(other as char),
    }
}

fn snippet_at(source: &str, offset: usize) -> String {
    let end = source.len().min(offset.saturating_add(48));
    let mut safe_end = end;
    while safe_end > offset && !source.is_char_boundary(safe_end) {
        safe_end -= 1;
    }
    source[offset..safe_end]
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn prev_is_dot(tokens: &[Token], idx: usize) -> bool {
    idx > 0 && matches!(tokens[idx - 1].kind, TokKind::Dot)
}

fn prev_is_keyword(tokens: &[Token], idx: usize, kw: &str) -> bool {
    idx > 0 && matches!(&tokens[idx - 1].kind, TokKind::Ident(k) if k == kw)
}

fn prev_is_decl_keyword(tokens: &[Token], idx: usize) -> bool {
    if idx == 0 {
        return false;
    }
    matches!(
        &tokens[idx - 1].kind,
        TokKind::Ident(k) if matches!(k.as_str(), "function" | "class" | "const" | "let" | "var")
    )
}

fn prev_is_colon(tokens: &[Token], idx: usize) -> bool {
    idx > 0 && matches!(tokens[idx - 1].kind, TokKind::Other(':'))
}

fn next_is_call_lparen(tokens: &[Token], idx: usize) -> bool {
    let lparen_idx = idx + 1;
    if lparen_idx >= tokens.len() || !matches!(tokens[lparen_idx].kind, TokKind::LParen) {
        return false;
    }
    !is_method_definition_head(tokens, lparen_idx)
}

/// True when `name(...)` is immediately followed by `{` (method definition like `{ eval(x) { ... } }`).
fn is_method_definition_head(tokens: &[Token], lparen_idx: usize) -> bool {
    let mut depth = 0usize;
    for (j, tok) in tokens.iter().enumerate().skip(lparen_idx) {
        match tok.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return tokens
                        .get(j + 1)
                        .is_some_and(|next| matches!(next.kind, TokKind::LBrace));
                }
            }
            TokKind::Ident(_) | TokKind::Dot | TokKind::LBrace | TokKind::RBrace | TokKind::Other(_) => {}
        }
    }
    false
}

fn check_violation_at(
    source: &str,
    tokens: &[Token],
    idx: usize,
) -> Option<WorkerdConstraintViolation> {
    let tok = &tokens[idx];
    let TokKind::Ident(name) = &tok.kind else {
        return None;
    };

    let kind = match name.as_str() {
        "eval"
            if !prev_is_dot(tokens, idx)
                && !prev_is_decl_keyword(tokens, idx)
                && next_is_call_lparen(tokens, idx) =>
        {
            WorkerdConstraintKind::EvalCall
        }
        "Function"
            if !prev_is_dot(tokens, idx)
                && !prev_is_decl_keyword(tokens, idx)
                && next_is_call_lparen(tokens, idx) =>
        {
            WorkerdConstraintKind::FunctionConstructor
        }
        "AsyncFunction"
            if !prev_is_decl_keyword(tokens, idx) && next_is_call_lparen(tokens, idx) =>
        {
            WorkerdConstraintKind::AsyncFunctionConstructor
        }
        "constructor" if is_constructor_constructor_call(tokens, idx) => {
            WorkerdConstraintKind::AsyncFunctionConstructor
        }
        "WebAssembly" if is_dynamic_wasm_compile_call(tokens, idx) => {
            WorkerdConstraintKind::DynamicWebAssemblyCompile
        }
        "fetch" | "setTimeout" | "setInterval"
            if tok.brace_depth == 0
                && !prev_is_dot(tokens, idx)
                && !prev_is_decl_keyword(tokens, idx)
                && !prev_is_colon(tokens, idx)
                && next_is_call_lparen(tokens, idx) =>
        {
            WorkerdConstraintKind::GlobalScopeIo
        }
        _ => return None,
    };

    Some(WorkerdConstraintViolation {
        kind,
        byte_offset: tok.offset,
        line: tok.line,
        snippet: snippet_at(source, tok.offset),
    })
}

fn check_advisory_at(source: &str, tokens: &[Token], idx: usize) -> Option<WorkerdAdvisory> {
    let tok = &tokens[idx];
    let TokKind::Ident(name) = &tok.kind else {
        return None;
    };

    let kind = match name.as_str() {
        "TextEncoder" | "TextDecoder"
            if tok.brace_depth > 0
                && prev_is_keyword(tokens, idx, "new")
                && next_is_call_lparen(tokens, idx) =>
        {
            WorkerdAdvisoryKind::UnhoistedTextCodec
        }
        "URL"
            if tok.brace_depth > 0
                && prev_is_keyword(tokens, idx, "new")
                && next_is_call_lparen(tokens, idx) =>
        {
            WorkerdAdvisoryKind::JsgUrlHotPath
        }
        "structuredClone"
            if !prev_is_dot(tokens, idx)
                && !prev_is_decl_keyword(tokens, idx)
                && next_is_call_lparen(tokens, idx) =>
        {
            WorkerdAdvisoryKind::StructuredCloneBoundary
        }
        _ => return None,
    };

    Some(WorkerdAdvisory {
        kind,
        byte_offset: tok.offset,
        line: tok.line,
        snippet: snippet_at(source, tok.offset),
    })
}

fn is_constructor_constructor_call(tokens: &[Token], idx: usize) -> bool {
    prev_is_dot(tokens, idx)
        && idx + 2 < tokens.len()
        && matches!(tokens[idx + 1].kind, TokKind::Dot)
        && matches!(&tokens[idx + 2].kind, TokKind::Ident(n) if n == "constructor")
        && next_is_call_lparen(tokens, idx + 2)
}

fn is_dynamic_wasm_compile_call(tokens: &[Token], idx: usize) -> bool {
    if prev_is_dot(tokens, idx)
        || idx + 2 >= tokens.len()
        || !matches!(tokens[idx + 1].kind, TokKind::Dot)
    {
        return false;
    }
    matches!(
        &tokens[idx + 2].kind,
        TokKind::Ident(member) if matches!(member.as_str(), "compile" | "compileStreaming" | "Module")
    ) && next_is_call_lparen(tokens, idx + 2)
}

fn check_token_patterns(
    source: &str,
    tokens: &[Token],
    violations: &mut Vec<WorkerdConstraintViolation>,
    advisories: &mut Vec<WorkerdAdvisory>,
) {
    for idx in 0..tokens.len() {
        if let Some(violation) = check_violation_at(source, tokens, idx) {
            violations.push(violation);
        }
        if let Some(advisory) = check_advisory_at(source, tokens, idx) {
            advisories.push(advisory);
        }
    }
}
