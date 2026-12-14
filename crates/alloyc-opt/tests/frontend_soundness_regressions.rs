//! Regression tests for soundness bugs discovered on large real-world minified frontend apps:
//! 1. drawDB (React): minified `return(0,jsx)(...)` replaced with `__ak_rx_v0` must preserve
//!    token separation (`return __ak_rx_v0`, never `return__ak_rx_v0`).
//! 2. mermaid-live-editor (CodeMirror / Monaco): `loop_unswitch` MUST NOT unswitch a loop
//!    guard referencing a variable shadowed by an inner block `let`/`const`/`catch` declaration
//!    inside the loop body.
//! 3. `sccp` MUST invalidate outer bindings shadowed by `for (let x ...)`, `for (let k in ...)`,
//!    `for (let x of ...)`, and `catch (x)`.

use alloyc_air::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::{apply_text_edits, normalize_token_boundary_edits, TextEdit};
use alloyc_opt::{compile_bundle, CompileOptions};

fn opts(minify: bool) -> CompileOptions<'static> {
    CompileOptions {
        file_path: "frontend_regression.mjs",
        source_map_json: None,
        target: CLOUDFLARE_WORKERD_V8,
        enable_adapters: false,
        enable_const_fold: true,
        minify,
        compute_gzip_stats: false,
    }
}

#[test]
fn normalize_token_boundary_prevents_minified_return_pasting() {
    let src = "function jMe(){return(0,jsx)('svg',{width:16})}";
    let start = src.find("(0,").unwrap();
    let end = src.len() - 1;
    let mut edits = vec![TextEdit::new(start, end, "__ak_rx_v90".to_string())];
    normalize_token_boundary_edits(src, &mut edits);
    let out = apply_text_edits(src, &edits);
    assert_eq!(out, "function jMe(){return __ak_rx_v90}");
}

#[test]
fn loop_unswitch_respects_inner_block_let_shadowing_codemirror() {
    // Exact minimized structure from CodeMirror `resolveInner` (`j1`/`m4`) in mermaid-live-editor.
    let code = r#"
export function resolveInner(e, t, n, r) {
  for (; e.from == e.to || e.from == t && n < 0;) {
    let t = !r && e.index < 0 ? null : e.parent;
    if (!t) return e;
    e = t;
  }
  for (;;) {
    let r = e.enter(t, n);
    if (!r) return e;
    e = r;
  }
}
"#;
    let out = compile_bundle(code, &[], &opts(false)).expect("compile_bundle must succeed");
    assert!(
        !out.code.contains("if (t) {") && !out.code.contains("if (r) {"),
        "loop_unswitch must not unswitch shadowed inner `let t` / `let r`:
{}",
        out.code
    );
    assert!(
        out.code.contains("if (!t)") && out.code.contains("if (!r)"),
        "inner null-guards must be preserved:
{}",
        out.code
    );
}

#[test]
fn loop_unswitch_and_sccp_respect_monaco_inner_let_shadowing() {
    // Exact minimized structure from Monaco `_updateThemeOrColorMap` in mermaid-live-editor:
    // outer `let t = {}` (always truthy) shadowed inside `for..of` by `let t = getColor(e.id)` (nullable).
    let code = r#"
export function updateColors(theme, colors) {
  let r = [];
  let t = {};
  for (let e of colors) {
    let t = theme.getColor(e.id, true);
    t && r.push(e.id + ":" + t.toString());
  }
  return [r, t];
}
"#;
    let out = compile_bundle(code, &[], &opts(false)).expect("compile_bundle must succeed");
    assert!(
        out.code.contains("t &&") || out.code.contains("if (t)"),
        "inner shadowed `t &&` guard must NOT be deleted:
{}",
        out.code
    );
}

#[test]
fn sccp_respects_for_of_and_catch_shadowing() {
    let code = r#"
export function f(items, run) {
  let e = 42;
  let sum = 0;
  for (let e of items) {
    sum += e === 42 ? 1 : 2;
  }
  try {
    run();
  } catch (e) {
    if (e === 42) return -1;
  }
  return sum + e;
}
"#;
    let out = compile_bundle(code, &[], &opts(false)).expect("compile_bundle must succeed");
    assert!(
        out.code.contains("e === 42"),
        "sccp must not propagate outer `e = 42` into shadowed `for (let e of ...)` or `catch (e)`:
{}",
        out.code
    );
}
