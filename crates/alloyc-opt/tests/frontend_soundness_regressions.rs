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
        "sccp must not propagate outer `e = 42` into shadowed `for (let e of ...)` or `catch (e)`:\n{}",
        out.code
    );
}

#[test]
fn context_split_and_lambda_lift_never_hoist_class_private_fields_or_lexical_arguments() {
    // Exact repro for P0 SyntaxError: `Private field '#secret' must be declared in an enclosing class`
    // plus sibling `lambda_lift` & arrow-`arguments` cases.
    let code = r#"
export class Box {
  #secret;
  constructor(v) { this.#secret = v; }
  makeChecker(bigPayload) {
    const self = this;
    const summary = bigPayload.length;
    const keepBig = () => bigPayload.slice(0, 1);
    const check = () => #secret in self && self.#secret + summary;
    return [check, keepBig];
  }
  makeCaller(bigPayload) {
    const self = this;
    const keepBig = () => bigPayload.length;
    const call = (...args) => self.#call(...args);
    return [call, keepBig];
  }
  mapPrivate(items) {
    return items.map((x) => #secret in x ? x.#secret : 0);
  }
  makeArgReader(bigPayload) {
    const tag = bigPayload.length;
    const keepBig = () => bigPayload.slice(0, 1);
    const readArgs = () => arguments.length + tag;
    return [readArgs, keepBig];
  }
  #call(x) { return x + this.#secret; }
}
"#;
    for minify in [false, true] {
        let out = compile_bundle(code, &[], &opts(minify)).expect("compile_bundle must succeed");
        let class_pos = out
            .code
            .find("class ")
            .expect("compiled output must retain class declaration");
        let prelude = &out.code[..class_pos];
        assert!(
            !prelude.contains("#secret") && !prelude.contains("#call"),
            "private field/method was illegally hoisted outside enclosing class (minify={minify}):\n{}",
            out.code
        );
        let alloc = oxc_allocator::Allocator::default();
        let parsed =
            oxc_parser::Parser::new(&alloc, &out.code, oxc_span::SourceType::mjs()).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "compiled class output had parse errors (minify={minify}): {:?}\n{}",
            parsed.diagnostics,
            out.code
        );
        let check = std::process::Command::new("node")
            .arg("--input-type=module")
            .arg("-e")
            .arg(format!(
                "{}\nconst b = new Box(10);\nconst [chk] = b.makeChecker('abc');\nconst [clr] = b.makeCaller('abc');\nconst [arg] = b.makeArgReader('abc', 99);\nif (chk() !== 13) throw new Error('chk=' + chk());\nif (clr(5) !== 15) throw new Error('clr=' + clr(5));\nif (b.mapPrivate([b, {{}}]).join(',') !== '10,0') throw new Error('mapPrivate');\nif (arg() !== 5) throw new Error('arg=' + arg());\nconsole.log('PRIVATE_HOIST_OK');\n",
                out.code.replace("export class ", "class ")
            ))
            .output()
            .expect("node must run");
        assert!(
            check.status.success(),
            "V8/Node rejected or failed compiled class (minify={minify}):\nstdout: {}\nstderr: {}\ncode:\n{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr),
            out.code
        );
        assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "PRIVATE_HOIST_OK");
    }
}

#[test]
fn lambda_lift_and_context_split_never_hoist_named_class_or_fn_expr_ids() {
    // Bug 1 P0 repro: named class expression (`class _Box`) and named function expression
    // (`function _fn`) inner bindings are lexically scoped ONLY inside their own body.
    let code = r#"
export const Box = class _Box {
  filter(items) {
    return items.filter((x) => x instanceof _Box);
  }
  makeSplit(bigPayload) {
    const tag = bigPayload.length;
    const keepBig = () => bigPayload.slice(0, 1);
    const check = (x) => x instanceof _Box && tag > 0;
    return [check, keepBig];
  }
};
export const fn = function _fn(items) {
  return items.map((x) => _fn.tag + x);
};
fn.tag = "v:";
"#;
    for minify in [false, true] {
        let out = compile_bundle(code, &[], &opts(minify)).expect("compile_bundle must succeed");
        let check = std::process::Command::new("node")
            .arg("--input-type=module")
            .arg("-e")
            .arg(format!(
                "{}\nconst b = new Box();\nconst filtered = b.filter([b, {{}}]);\nif (filtered.length !== 1 || filtered[0] !== b) throw new Error('filter failed');\nconst [chk] = b.makeSplit('hello');\nif (chk(b) !== true || chk({{}}) !== false) throw new Error('split failed');\nconst mapped = fn(['a', 'b']);\nif (mapped.join(',') !== 'v:a,v:b') throw new Error('fn failed: ' + mapped.join(','));\nconsole.log('NAMED_EXPR_OK');\n",
                out.code.replace("export const ", "const ")
            ))
            .output()
            .expect("node must run");
        assert!(
            check.status.success(),
            "V8/Node failed on named class/fn expr (minify={minify}):\nstdout: {}\nstderr: {}\ncode:\n{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr),
            out.code
        );
        assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "NAMED_EXPR_OK");
    }
}

#[test]
fn capture_project_never_snapshots_escaping_mutable_objects() {
    // Bug 2 P0 repro: `ref` and `counter` escape via `return { ref, counter, read, count }`
    // (as well as array return, alias, external call, and sibling-closure mutation).
    let code = r#"
export function makeHolder(initial) {
  const ref = { current: initial };
  const counter = { value: 0 };
  const read = () => ref.current;
  const count = () => counter.value;
  return { ref, counter, read, count };
}
export function makeArrayEscape(initial) {
  const box = { v: initial };
  const get = () => box.v;
  return [box, get];
}
export function makeAliasEscape(initial, register) {
  const box = { v: initial };
  register(box);
  return () => box.v;
}
export function makeGetterRead() {
  let n = 0;
  const obj = { get current() { return ++n; } };
  const read = () => obj.current;
  return { read, bump: () => { n += 10; } };
}
export function makeDestructMutate(initial) {
  const box = { v: initial };
  const read = () => box.v;
  const update = (next) => { ([box.v] = [next]); };
  return { read, update };
}
"#;
    for minify in [false, true] {
        let out = compile_bundle(code, &[], &opts(minify)).expect("compile_bundle must succeed");
        assert!(
            !out.code.contains("__ak_cp"),
            "capture_project must NEVER snapshot escaping mutable objects (minify={minify}):\n{}",
            out.code
        );
        let check = std::process::Command::new("node")
            .arg("--input-type=module")
            .arg("-e")
            .arg(format!(
                "{}\nconst h = makeHolder('old');\nh.ref.current = 'new';\nh.counter.value += 1;\nif (h.read() !== 'new' || h.count() !== 1) throw new Error('holder stale: ' + h.read() + ',' + h.count());\nconst [b, get] = makeArrayEscape('a');\nb.v = 'b';\nif (get() !== 'b') throw new Error('arr stale: ' + get());\nlet ext;\nconst g2 = makeAliasEscape(1, (o) => {{ ext = o; }});\next.v = 99;\nif (g2() !== 99) throw new Error('alias stale: ' + g2());\nconst g3 = makeGetterRead();\ng3.bump();\nif (g3.read() !== 11 || g3.read() !== 12) throw new Error('getter stale');\nconst d = makeDestructMutate(1);\nd.update(42);\nif (d.read() !== 42) throw new Error('destruct stale: ' + d.read());\nconsole.log('ESCAPE_CP_OK');\n",
                out.code.replace("export function ", "function ")
            ))
            .output()
            .expect("node must run");
        assert!(
            check.status.success(),
            "V8/Node failed on escaping capture_project (minify={minify}):\nstdout: {}\nstderr: {}\ncode:\n{}",
            String::from_utf8_lossy(&check.stdout),
            String::from_utf8_lossy(&check.stderr),
            out.code
        );
        assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), "ESCAPE_CP_OK");
    }
}
