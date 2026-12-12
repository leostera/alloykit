//! Minimal JS expression precedence helpers for safe target lowering.

/// Returns true if `expr` contains a top-level comma operator outside brackets/strings,
/// meaning it must be parenthesized when passed as a single call argument or property value.
pub(crate) fn has_top_level_comma(expr: &str) -> bool {
    scan_top_level(expr, |b, _| b == b',')
}

/// Parenthesize `expr` when needed for a single function call argument or object property value.
pub(crate) fn wrap_arg(expr: &str) -> String {
    let trimmed = expr.trim();
    if has_top_level_comma(trimmed) {
        format!("({trimmed})")
    } else {
        trimmed.to_string()
    }
}

/// Parenthesize `expr` when placed as the receiver of a member expression like `<expr>.transfer(0)`.
pub(crate) fn wrap_member_receiver(expr: &str) -> String {
    let trimmed = expr.trim();
    if is_simple_member_expr(trimmed) {
        trimmed.to_string()
    } else {
        format!("({trimmed})")
    }
}

/// Parenthesize `expr` when placed on the LHS of `===` or `in`.
pub(crate) fn wrap_equality_operand(expr: &str) -> String {
    let trimmed = expr.trim();
    if is_simple_member_expr(trimmed) {
        trimmed.to_string()
    } else {
        format!("({trimmed})")
    }
}

fn is_simple_member_expr(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let bytes = s.as_bytes();
    if bytes[0] == b'(' && bytes[bytes.len() - 1] == b')' {
        return is_single_balanced_group(s);
    }
    // Identifier, dotted member chain, or numeric literal.
    bytes.iter().all(|&b| {
        b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'.'
    })
}

fn is_single_balanced_group(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut depth: i32 = 0;
    let mut quote: u8 = 0;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if quote != 0 {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                quote = 0;
            }
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = b,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 && idx + 1 != bytes.len() {
                    return false;
                }
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

fn scan_top_level(expr: &str, pred: impl Fn(u8, usize) -> bool) -> bool {
    let mut paren: usize = 0;
    let mut bracket: usize = 0;
    let mut brace: usize = 0;
    let mut quote: u8 = 0;
    let mut escaped = false;
    for (idx, &b) in expr.as_bytes().iter().enumerate() {
        if quote != 0 {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                quote = 0;
            }
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = b,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            _ if paren == 0 && bracket == 0 && brace == 0 && pred(b, idx) => return true,
            _ => {}
        }
    }
    false
}
