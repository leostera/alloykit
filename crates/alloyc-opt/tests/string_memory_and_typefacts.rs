use alloyc_air::{CLOUDFLARE_WORKERD_V8, OVEN_BUN_JSC};
use alloyc_mir::apply_text_edits;
use alloyc_opt::deforest::run_deforest_pass_for_target;
use alloyc_opt::sccp::run_sccp_pass;
use alloyc_opt::string_build::run_string_build_pass;
use alloyc_opt::string_unpin::run_string_unpin_pass;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn assert_valid_js(code: &str) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "invalid JS emitted:\n{code}\ndiagnostics: {:?}",
        parsed.diagnostics
    );
}

#[test]
fn string_unpin_wraps_escaping_slices_and_regex_captures_with_target_min_len() {
    let src = r#"
export function extractKey(bigDoc, cache) {
  const m = /id=([a-z0-9]+)/.exec(bigDoc);
  if (m) {
    cache.set("last", m[1]);
  }
  return bigDoc.slice(10, 34);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();

    // V8/workerd: threshold = 13
    let v8 = run_string_unpin_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    let v8_code = apply_text_edits(src, &v8.edits);
    assert_valid_js(&v8_code);
    assert_eq!(
        v8.unpinned_slices, 2,
        "expected 2 unpinned slices:\n{v8_code}"
    );
    assert!(
        v8_code.contains("sl<13"),
        "V8 threshold must be 13:\n{v8_code}"
    );
    assert!(v8_code.contains("__ak_unpin(bigDoc,m[1])"), "{v8_code}");
    assert!(
        v8_code.contains("return __ak_unpin(bigDoc,bigDoc.slice(10, 34))"),
        "{v8_code}"
    );

    // JSC/Bun: threshold = 3
    let jsc = run_string_unpin_pass(&parsed.program, src, &OVEN_BUN_JSC);
    let jsc_code = apply_text_edits(src, &jsc.edits);
    assert_valid_js(&jsc_code);
    assert!(
        jsc_code.contains("sl<3"),
        "JSC threshold must be 3:\n{jsc_code}"
    );
}

#[test]
fn string_unpin_rewrites_escaping_dead_parent_subarray_to_slice_but_guards_live_parent() {
    // Audit #17 P0.7 (`unpin`, `unpin3`): rewriting escaping `buf.subarray(s, e)` to
    // `buf.slice(s, e)` changes externally observable `.byteOffset` and `.buffer.byteLength`,
    // so BOTH functions must preserve `.subarray(...)` verbatim!
    let src = r#"
export function deadParent(n) {
  const buf = new Uint8Array(65536);
  buf[0] = n;
  buf[1] = n + 1;
  return buf.subarray(1, 16);
}
export function liveParent(n) {
  const buf = new Uint8Array(65536);
  const sub = buf.subarray(0, 16);
  buf[0] = n;
  return sub;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let res = run_string_unpin_pass(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    let code = apply_text_edits(src, &res.edits);
    assert_valid_js(&code);
    assert_eq!(
        res.unpinned_subarrays, 0,
        "escaping subarray must never be rewritten to slice (preserves byteOffset & buffer.byteLength):\n{code}"
    );
    assert!(code.contains("buf.subarray(1, 16)"), "{code}");
    assert!(code.contains("buf.subarray(0, 16)"), "{code}");
}

#[test]
fn string_build_rewrites_cons_string_loop_to_array_join_with_coercion_and_try_guard() {
    let src = r#"
export function buildHtml(items) {
  let out = "<ul>";
  for (let i = 0; i < items.length; i++) {
    out += "<li>";
    out += items[i];
    out += "</li>";
  }
  return out + "</ul>";
}
export function unsafeTry(items) {
  let out = "";
  try {
    for (let i = 0; i < items.length; i++) {
      out += items[i].toString();
    }
  } catch {
    return out;
  }
  return out;
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let res = run_string_build_pass(&parsed.program, src);
    let code = apply_text_edits(src, &res.edits);
    assert_valid_js(&code);
    assert_eq!(
        res.rewritten_loops, 1,
        "only buildHtml should rewrite:\n{code}"
    );
    let build_part = code.split("unsafeTry").next().unwrap();
    let try_part = code.split("unsafeTry").nth(1).unwrap();
    assert!(
        build_part.contains(r#"const __ak_sb0=["<ul>"];"#),
        "{build_part}"
    );
    assert!(
        build_part.contains(r#"__ak_sb0.push("<li>");"#),
        "{build_part}"
    );
    // Unknown-type `items[i]` MUST coerce with `""+(...)` for null/undefined parity!
    assert!(
        build_part.contains(r#"__ak_sb0.push(""+(items[i]));"#),
        "{build_part}"
    );
    assert!(
        build_part.contains(r#"let out=__ak_sb0.join("");"#),
        "{build_part}"
    );
    // Loop inside try must stay untouched!
    assert!(
        try_part.contains("out += items[i].toString()"),
        "{try_part}"
    );
}

#[test]
fn deforest_fuses_for_of_object_entries_new_map_from_entries_and_split_streams() {
    let src = r#"
export function sumEntries(obj) {
  let total = 0;
  for (const [k, v] of Object.entries(obj)) {
    total += k.length + v;
  }
  return total;
}
export function indexById(rows) {
  return new Map(rows.filter((r) => r.active).map((r) => [r.id, r.name]));
}
export function dictById(rows) {
  return Object.fromEntries(rows.map((r) => [r.id, r.score]));
}
export function sumCsv(csv) {
  return csv.split(",").filter((s) => s.length > 0).map((s) => +s).reduce((a, b) => a + b, 0);
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let res = run_deforest_pass_for_target(&parsed.program, src, &CLOUDFLARE_WORKERD_V8);
    let code = apply_text_edits(src, &res.edits);
    assert_valid_js(&code);
    assert_eq!(
        res.compiled_sites, 4,
        "expected all 4 sites fused:\n{code}"
    );
    assert!(
        code.contains("Object.entries(obj);for(let "),
        "external for-of Object.entries must snapshot before iterating to prevent getter/coercion interleaving:\n{code}"
    );
    assert!(code.contains(".set(("), "{code}");
    assert!(
        code.contains("Object.defineProperty("),
        "Object.fromEntries must guard __proto__:\n{code}"
    );
    assert!(
        code.contains(r#".indexOf(","#),
        "csv.split must stream via indexOf:\n{code}"
    );
}

#[test]
fn sccp_interprocedural_return_shape_propagates_proven_schema_validator_type_facts() {
    let src = r#"
function __ak_parse_user(v) {
  if (typeof v !== "object" || v === null || Array.isArray(v)) throw new TypeError("obj");
  const id = v.id;
  if (typeof id !== "string") throw new TypeError("str");
  const age = v.age;
  if (typeof age !== "number") throw new TypeError("num");
  const tags = v.tags;
  if (!Array.isArray(tags)) throw new TypeError("arr");
  return { id, age, tags };
}
const UserSchema = { parse: __ak_parse_user };

export function handle(raw) {
  const user = UserSchema.parse(raw);
  const okObj = user !== null;
  const okId = typeof user.id === "string";
  const okAge = typeof user.age === "number";
  const okTags = Array.isArray(user.tags);
  if (!okObj) return "dead";
  return [okId, okAge, okTags];
}

export function handleDestructured(raw) {
  const { id, tags } = UserSchema.parse(raw);
  return typeof id === "string" && Array.isArray(tags);
}

export function handleMutated(raw) {
  const user = UserSchema.parse(raw);
  user.id = 123;
  return typeof user.id === "string";
}
"#;
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    let res = run_sccp_pass(&parsed.program, src);
    let code = apply_text_edits(src, &res.edits);
    assert_valid_js(&code);

    let handle_part = code.split("handleDestructured").next().unwrap();
    let destr_part = code
        .split("handleDestructured")
        .nth(1)
        .unwrap()
        .split("handleMutated")
        .next()
        .unwrap();
    let mut_part = code.split("handleMutated").nth(1).unwrap();

    assert!(
        handle_part.contains("const okObj = true;"),
        "user !== null must fold:\n{handle_part}"
    );
    assert!(
        handle_part.contains("const okId = true;"),
        "typeof user.id === string must fold:\n{handle_part}"
    );
    assert!(
        handle_part.contains("const okAge = true;"),
        "typeof user.age === number must fold:\n{handle_part}"
    );
    assert!(
        handle_part.contains("const okTags = true;"),
        "Array.isArray(user.tags) must fold:\n{handle_part}"
    );
    assert!(
        !handle_part.contains(r#""dead""#),
        "dead null guard must vanish:\n{handle_part}"
    );

    assert!(
        destr_part.contains("return true;") || destr_part.contains("(true)"),
        "destructured schema fields must fold:\n{destr_part}"
    );

    // Soundness: mutating `user.id = 123` MUST demote PlainObj so `typeof user.id === "string"` is NOT folded!
    assert!(
        mut_part.contains(r#"typeof user.id === "string""#),
        "mutated user.id must NOT fold to true!\n{mut_part}"
    );
}

#[test]
fn end_to_end_pipeline_runs_string_memory_and_typefacts_cleanly() {
    let src = r#"
export function parseAndBuild(bigStr, lines) {
  const key = bigStr.slice(0, 20);
  let out = "";
  for (let i = 0; i < lines.length; i++) {
    out += lines[i];
  }
  return [key, out];
}
"#;
    let res = compile_bundle(
        src,
        &[],
        &CompileOptions {
            file_path: "string_memory_and_typefacts.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle ok");
    assert_valid_js(&res.code);
    assert!(
        res.code.contains(r#".join("")"#),
        "string_build must run in pipeline:\n{}",
        res.code
    );
}
