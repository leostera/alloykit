//! Differential Node/V8 execution regression tests for Formal Audit #17 soundness fixes.
//! Every test runs the original JS and the `alloyc-opt` compiled output through `node` and
//! asserts exact observable output equivalence.

use alloyc_air::CLOUDFLARE_WORKERD_V8;
use alloyc_opt::{compile_bundle, CompileOptions};
use std::process::Command;

fn run_node_mjs(code: &str, name: &str) -> String {
    let dir = std::env::temp_dir().join("alloyc-audit17-tests");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{name}-{}.mjs", std::process::id()));
    std::fs::write(&path, code).expect("write temp mjs");
    let out = Command::new("node")
        .arg(&path)
        .output()
        .expect("run node");
    let _ = std::fs::remove_file(&path);
    assert!(
        out.status.success(),
        "node failed for {name}:\n--- code ---\n{code}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn assert_node_equiv(name: &str, src: &str) {
    let native = run_node_mjs(src, &format!("{name}-native"));
    for (label, minify) in [("min", true), ("nomin", false)] {
        let out = compile_bundle(
            src,
            &[],
            &CompileOptions {
                file_path: "audit17.mjs",
                source_map_json: None,
                target: CLOUDFLARE_WORKERD_V8,
                enable_adapters: false,
                enable_const_fold: true,
                minify,
                compute_gzip_stats: false,
            },
        )
        .expect("compile_bundle");
        assert!(
            !out.code.trim().is_empty(),
            "{name} ({label}) silently emitted empty code!"
        );
        let compiled = run_node_mjs(&out.code, &format!("{name}-{label}"));
        assert_eq!(
            compiled, native,
            "DIVERGENCE in {name} ({label}):\n--- compiled ---\n{}\n--- native stdout ---\n{native}\n--- compiled stdout ---\n{compiled}",
            out.code
        );
    }
}

#[test]
fn audit17_p0_1_hashbang_and_prelude_insertion() {
    // Witness `hash`: hashbang + regex pool / prelude
    assert_node_equiv(
        "hash",
        "#!/usr/bin/env node\nconsole.log(/x/===/x/);\n",
    );
    // Witness `hash2`: hashbang + lambda lift
    assert_node_equiv(
        "hash2",
        "#!/usr/bin/env node\nexport function f(){return [x=>x+123456,x=>x+123456]}\nconsole.log(f()[0](1));\n",
    );
    // Directive prologue + hashbang
    assert_node_equiv(
        "hash_directive",
        "#!/usr/bin/env node\n\"use strict\";\nconst s=\"abcdefghijklmnopqrstuvwxyz1234567890\";\nconsole.log(s,s);\n",
    );
}

#[test]
fn audit17_p0_2_sccp_soundness_all_witnesses() {
    // `round5`: +0 vs -0 in DenseVal::join
    assert_node_equiv(
        "round5",
        "export function f(b){let x=0;if(b)x=-0;console.log(1/x)}f(false);f(true);\n",
    );
    // `lhs5`: computed LHS evaluated before RHS
    assert_node_equiv(
        "lhs5",
        "export function f(o){let x=1;o[x=2]=x;console.log(o[2])}f({});\n",
    );
    // `lhs4`: compound assignment uses pre-RHS LHS value
    assert_node_equiv(
        "lhs4",
        "export function f(){let x=1;x+=(x=2);console.log(x)}f();\n",
    );
    // `short`: logical assignment RHS is conditional
    assert_node_equiv(
        "short",
        "export function f(b){let x=1;b&&=(x=2);return x}console.log(f(false),f(true));\n",
    );
    // `forinit2`: loop init executes once even when test is false
    assert_node_equiv(
        "forinit2",
        "export function f(){let x=1;for(x=2;false;){}return x}console.log(f());\n",
    );
    // `label`: labeled break completion joins into exit state
    assert_node_equiv(
        "label",
        "export function f(b){let x=1;L:{if(b)break L;x=2}return x}console.log(f(true),f(false));\n",
    );
    // `des`: block destructuring TDZ shadows outer binding
    assert_node_equiv(
        "des",
        "export function f(){let x=1;{console.log(x);let [x]=[2]}}try{f()}catch(e){console.log(e.name)}\n",
    );
    // `sw`: switch-wide lexical TDZ shadows outer binding
    assert_node_equiv(
        "sw",
        "export function f(k){let x=1;switch(k){case 0:console.log(x);break;case 1:let x=2;break;}}try{f(0)}catch(e){console.log(e.name)}\n",
    );
    // `defo2`: destructuring default initializer side effect widens outer var
    assert_node_equiv(
        "defo2",
        "export function f(o){let x=1;const {a=(x=2)}=o;return x}console.log(f({}),f({a:9}));\n",
    );
}

#[test]
fn audit17_p0_3_ipsccp_param_effects_and_shadowing() {
    // `ip3`: unary + on identifier can invoke valueOf
    assert_node_equiv(
        "ip3",
        "function f(x){return 42}const o={valueOf(){console.log(1);return 1}};console.log(f(+o));\n",
    );
    // `ip4`: default parameter initializer side effect
    assert_node_equiv(
        "ip4",
        "function f(x=console.log(1)){return 42}console.log(f());\n",
    );
    // `ip5`: destructuring parameter throws TypeError on null
    assert_node_equiv(
        "ip5",
        "function f({x}){return 42}try{console.log(f(null))}catch(e){console.log(e.name)}\n",
    );
    // `ip7`: outer const `a=1` must not shadow parameter `a` in call argument
    assert_node_equiv(
        "ip7",
        "const a=1;function f(x){console.log(x)}export function g(a){f(a)}g(2);\n",
    );
    // Mac Studio audit (`ipsccp.rs:648`): `const x=41; function id(x){return x}` must not return 41
    assert_node_equiv(
        "ip_param_return_shadow",
        "const x=41;function id(x){return x}const id2=(x)=>{return x};export function run(y){return [id(y),id2(y)]}console.log(run(2));\n",
    );
    // `rx` & `rx2`: regex identity and lastIndex writes on non-g/y regexes
    assert_node_equiv(
        "rx_identity",
        "console.log(/a/===/a/);const r1=/b/,r2=/b/;r1.lastIndex=7;console.log(r1.lastIndex,r2.lastIndex);\n",
    );
    // `pipeline.rs:147`: string literal containing `//# sourceMappingURL=` must not truncate module
    assert_node_equiv(
        "sourcemap_string_literal",
        "export const banner=\"//# sourceMappingURL=foo\";export const answer=42;console.log(banner,answer);\n",
    );
    // Malformed JS input must return Err(CompileError::Parse), never empty output with Ok
    let malformed = compile_bundle(
        "export const value = ;",
        &[],
        &CompileOptions {
            file_path: "bad.mjs",
            source_map_json: None,
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: false,
            minify: true,
            compute_gzip_stats: false,
        },
    );
    assert!(
        malformed.is_err(),
        "malformed JS must return Err, not Ok({:?})",
        malformed.ok().map(|r| r.code)
    );
}

#[test]
fn audit17_p0_4_mir_free_vars_nested_block_shadowing_and_paren_eval() {
    // `cs`: context_split must see write `x=4` after inner `{let x=3}` block
    assert_node_equiv(
        "cs",
        "export function f(x,y){const g=()=>{{let x=3}x=4};const h=()=>y;return [()=>x,g,h]}const [a,b]=f(1,2);b();console.log(a());\n",
    );
    // `lu`: loop_unswitch must see closure write `x=false` after `{let x=3}`
    assert_node_equiv(
        "lu",
        "export function f(x){const g=()=>{{let x=3}x=false};for(let i=0;i<2;i++){if(x)console.log(1);g()}}f(true);\n",
    );
    // `fv2`: sccp must see async closure write `x=2` after `{let x=0}`
    assert_node_equiv(
        "fv2",
        "export async function f(){let x=1;await Promise.resolve().then(()=>{{let x=0}x=2});return x}console.log(await f());\n",
    );
    // `ev2`: parenthesized `(eval)(...)` is direct eval
    assert_node_equiv(
        "ev2",
        "export function f(){let x=1;(eval)(\"x=2\");return x}console.log(f());\n",
    );
}

#[test]
fn audit17_p0_5_and_6a_guard_merge_and_const_fold() {
    // `gm`: getter mutating guard variable
    assert_node_equiv(
        "gm",
        "export function f(x){const o={get a(){x=false}};if(x)o.a;if(x)console.log(1);console.log(2)}f(true);\n",
    );
    // `gm2`: getter calling closure that mutates guard variable
    assert_node_equiv(
        "gm2",
        "export function f(x){const g=()=>x=false;const o={get a(){g()}};if(x)o.a;if(x)console.log(1);console.log(2)}f(true);\n",
    );
    // `gm3`: await allowing microtask to mutate guard variable
    assert_node_equiv(
        "gm3",
        "export async function f(x){queueMicrotask(()=>x=false);if(x)await 0;if(x)console.log(1);console.log(2)}await f(true);\n",
    );
    // `gm4`: nested block shadow leak in guard_merge
    assert_node_equiv(
        "gm4",
        "export function f(x){const g=()=>{{let x=0}x=false};if(x)g();if(x)console.log(1);console.log(2)}f(true);\n",
    );
    // `cfif`: nested if(false) deletion must not let outer `if(x)` steal following statement
    assert_node_equiv(
        "cfif",
        "export function f(x){if(x)if(false)console.log(1);console.log(2)}f(false);f(true);\n",
    );
    // `cft`: conditional expression folding must strip Reference Record (`this === undefined`)
    assert_node_equiv(
        "cft",
        "const o={m(){return this===o}};console.log((true?o.m:null)());\n",
    );
}

#[test]
fn audit17_p1_4_sourcemap_cr_and_u2028_line_terminators() {
    for (tag, sep) in [("lf", "\n"), ("cr", "\r"), ("ls", "\u{2028}")] {
        let src = format!("const a = 1 + 2;{sep}console.log(\"last\");");
        let in_map = serde_json::json!({
            "version": 3,
            "sources": ["first.ts", "last.ts"],
            "sourcesContent": ["const a = 1 + 2;", "console.log(\"last\");"],
            "names": [],
            "mappings": "AAAA;ACAA"
        })
        .to_string();
        let out = compile_bundle(
            &src,
            &[],
            &CompileOptions {
                file_path: "map.mjs",
                source_map_json: Some(&in_map),
                target: CLOUDFLARE_WORKERD_V8,
                enable_adapters: false,
                enable_const_fold: true,
                minify: true,
                compute_gzip_stats: false,
            },
        )
        .expect("compile_bundle");
        let map_json = out.source_map.expect("source_map");
        let sm = oxc_sourcemap::SourceMap::from_json_string(&map_json).expect("parse map");
        let col = out
            .code
            .rfind("console.log")
            .expect("console.log in output") as u32;
        let table = sm.generate_lookup_table();
        let tok = sm.lookup_token(&table, 0, col).expect("lookup token");
        let orig = tok.get_source_id().and_then(|id| sm.get_source(id));
        assert_eq!(
            orig,
            Some("last.ts"),
            "SourceMap misattributed {tag}-separated second line to {orig:?} (code={})",
            out.code
        );
    }
}
