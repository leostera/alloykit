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

#[test]
fn audit17_p0_3_call_inline_devirt_bag_and_arg_promote() {
    // `inline`: f(o.x) must preserve `this === undefined`, NOT bind `o`
    assert_node_equiv(
        "inline",
        "function f(x){return x()}const o={x(){return this===o}};console.log(f(o.x));\n",
    );
    // `dv`: devirt must inspect default parameter initializers for `this`
    assert_node_equiv(
        "dv",
        "function f(x=this){return typeof x}const t={f};console.log(t.f());\n",
    );
    // `dv3`: devirt must respect function-body local shadowing of target function/table
    assert_node_equiv(
        "dv3",
        "function f(){return 42}const t={f};export function g(){const f=()=>2;return [t.f(),f()]}console.log(g());\n",
    );
    // `bag`: bag_specialize must inspect callback parameter default initializers for `this`
    assert_node_equiv(
        "bag",
        "function f(x,b){return b.cb()+x}console.log(f(1,{cb:function(o=this){return typeof o}}));\n",
    );
    // `arg`: arg_promote must not reorder coercions (`+y` before `+x`)
    assert_node_equiv(
        "arg",
        "function f({a,b}){return a+b}export function g(x,y){return f({b:+y,a:+x})}console.log(g({valueOf(){console.log(1);return 1}},{valueOf(){console.log(2);return 2}}));\n",
    );
    // Mac Studio audit (`arg_promote.rs:680`): nested calls must commit atomically or bail
    assert_node_equiv(
        "arg_nested",
        "function f({a}){return a+1}export function g(x){return f({a:f({a:x})})}console.log(g(5));\n",
    );
}

#[test]
fn audit17_p0_6_object_array_and_allocation_soundness() {
    // `cond`: conditional spread must not lift `++x` ahead of reading `x`
    assert_node_equiv(
        "cond",
        "let x=0;console.log(({x,...(++x?{a:1}:{})}).x);\n",
    );
    // `order`: Object.assign evaluates all arguments before invoking source getters
    assert_node_equiv(
        "order",
        "const s={get x(){console.log(1)}};Object.assign({},s,{y:console.log(2)});\n",
    );
    // `assign`: Object.assign uses [[Set]] (`__proto__` sets prototype)
    assert_node_equiv(
        "assign",
        "const s=JSON.parse('{\"__proto__\":{\"x\":1}}');console.log(Object.assign({},s).x);\n",
    );
    // Mac Studio audit (`object_spread.rs:692`, `814`): nested fn param shadow & `base.fn()` mutating `this`
    assert_node_equiv(
        "os_shadow",
        "export function outer(){const base={a:1};function copy(base){return Object.keys({...base,b:2})}return copy({c:3})}console.log(outer());\n",
    );
    assert_node_equiv(
        "os_this",
        "export function outer(){const base={a:1,fn:function(){this.c=3}};base.fn();return Object.keys({...base,b:2})}console.log(outer());\n",
    );
    // `del2`: delete o.constructor exposes Object.prototype.constructor
    assert_node_equiv(
        "del2",
        "export function f(){const o={constructor:1};delete o.constructor;return typeof o.constructor}console.log(f());\n",
    );
    // `cp2`: capture_project must not snapshot missing own key from Object.prototype
    assert_node_equiv(
        "cp2",
        "export function f(){const o={};return ()=>o.x}const g=f();Object.prototype.x=42;console.log(g());delete Object.prototype.x;\n",
    );
    // `ll`: lambda_lift must not merge escaping fresh callback identities
    assert_node_equiv(
        "ll",
        "export function f(){return {cb:x=>x+123456}}console.log(f().cb===f().cb);\n",
    );
    // `sro`: sroa must preserve inferred function .name from object property key
    assert_node_equiv(
        "sro",
        "export function f(){const o={a:()=>{}};return o.a.name}console.log(JSON.stringify(f()));\n",
    );
    // `fi`, `fa`, `hkey`: for_of custom iterator, aliased push, and body-local shadowing TDZ
    assert_node_equiv(
        "fi",
        "const a=[1];a[Symbol.iterator]=function*(){yield 42};for(const x of a)console.log(x);\n",
    );
    assert_node_equiv(
        "fa",
        "const a=[1];const b=a;for(const x of a){console.log(x);if(x===1)b.push(2)}\n",
    );
    assert_node_equiv(
        "hkey",
        "export function f(){const a=[1];for(const x of a){const a=0;console.log(x)}}try{f()}catch(e){console.log(e.name)}\n",
    );
    // `proxy`, `df2`, `df4`, `df_reduce_init`, `df_await`: deforest soundness
    assert_node_equiv(
        "proxy",
        "const a=new Proxy([1],{has(){console.log(\"has\");return false}});console.log(a.map(x=>x).filter(Boolean));\n",
    );
    assert_node_equiv(
        "df2",
        "const a=[1,2];Object.defineProperty(a,1,{get(){console.log(2);return 2}});console.log(a.map(x=>x).some(x=>true));\n",
    );
    assert_node_equiv(
        "df4",
        "const a=[{valueOf(){console.log(\"coerce\");return 1}},2];Object.defineProperty(a,1,{get(){console.log(2);return 2}});console.log(Math.max(...a.map(x=>x)));\n",
    );
    assert_node_equiv(
        "df_reduce_init",
        "const xs=[1,2,3];console.log(xs.map(x=>x*10).reduce((a,b)=>a+b,xs.pop()));\n",
    );
    assert_node_equiv(
        "df_await",
        "export async function f(xs){return xs.map(x=>x+1).reduce((a,b)=>a+b,await Promise.resolve(10))}console.log(await f([1,2]));\n",
    );
}

#[test]
fn audit17_p0_7_and_8_memory_numeric_tdz_and_url() {
    // `ta5`: aliased TypedArray must not lower .slice() -> .subarray()
    assert_node_equiv(
        "ta5",
        "export function f(){const a=new Uint8Array(1);const b=a;const c=a.slice();b[0]=9;return c[0]}console.log(f());\n",
    );
    // `ta2`: detached buffer via a.buffer.transfer() must not lower fill loop
    assert_node_equiv(
        "ta2",
        "export function f(){const a=new Uint8Array(4);a.buffer.transfer();for(let i=0;i<a.length;i++)a[i]=1;return 7}try{console.log(f())}catch(e){console.log(e.name)}\n",
    );
    // `unpin3`: escaping subarray preserves byteOffset and buffer.byteLength
    assert_node_equiv(
        "unpin3",
        "export function f(){const a=new Uint8Array(8);return a.subarray(1,2)}const b=f();console.log(b.byteOffset,b.buffer.byteLength);\n",
    );
    // `br7` & `br2`: buffer_reclaim and pre_await_drop must bail on direct eval
    assert_node_equiv(
        "br7",
        "let b;export function f(){const a=new Uint8Array(4096);a.some(function(v){b=eval(\"arguments[2]\");return true})}f();console.log(b.length);\n",
    );
    assert_node_equiv(
        "br2",
        "export async function f(x){let y={x};console.log(y.x);await 0;return eval(\"y.x\")}console.log(await f(2));\n",
    );
    // `rnd`, `rnd2`, `fuel_compound_lhs`: Math.round(-0.5) / 0.5-ULP/2 & a[i++] += 5
    assert_node_equiv(
        "rnd",
        "function f(){return Math.round(-0.5)}console.log(1/f());\n",
    );
    assert_node_equiv(
        "rnd2",
        "function f(){return Math.round(0.49999999999999994)}console.log(f());\n",
    );
    assert_node_equiv(
        "fuel_compound_lhs",
        "function f(){const a=[10,20];let i=0;a[i++]+=5;return [i,a[0],a[1]]}console.log(f());\n",
    );
    // `letf`: let_float must not sink initializer past return when it reads a later TDZ var
    assert_node_equiv(
        "letf",
        "export function f(b){const x={a:y};if(b)return 1;let y=2;return x}try{console.log(f(true))}catch(e){console.log(e.name)}\n",
    );
    // `min`: minifier TDZ guard must account for hoisted FunctionDeclaration called before const
    assert_node_equiv(
        "min",
        "export function g(){try{console.log(h())}catch(e){console.log(e.name)}const x=2;function h(){return x}}g();\n",
    );
    // `url`: WHATWG URL pathname percent-encodes `^` -> `%5E`
    assert_node_equiv(
        "url",
        "export function f(u){return new URL(u).pathname}console.log(f(\"http://a.com/x^y\"));\n",
    );

    // === Audit #17 Round 3 & 25k Differential Fuzzer Regressions ===
    // `uncurry`: default params, recursive self-ref, inner let/var collision, local const/catch shadowing
    assert_node_equiv(
        "r3_uncurry_default",
        "const f=(a=10)=>(b=a+1)=>a+b;console.log(f()(2),f(3)());\n",
    );
    assert_node_equiv(
        "r3_uncurry_recursive",
        "const f=(n)=>(acc)=>n<=0?acc:f(n-1)(acc+n);console.log(f(4)(0));\n",
    );
    assert_node_equiv(
        "r3_uncurry_inner_let",
        "const f=(a)=>(b)=>{let a=b*2;return a+b};console.log(f(1)(3));\n",
    );
    assert_node_equiv(
        "r3_uncurry_inner_var",
        "const f=(a)=>(b)=>{var a;return [a,b]};console.log(f(1)(2));\n",
    );
    assert_node_equiv(
        "r3_uncurry_local_shadow",
        "const f=(a)=>(b)=>a+b;function g(){const f=(x)=>x*10;return f(3)}console.log(f(1)(2),g());\n",
    );
    assert_node_equiv(
        "r3_uncurry_catch_shadow",
        "const f=(a)=>(b)=>a+b;function g(){try{throw (x)=>x+9}catch(f){return f(1)}}console.log(f(1)(2),g());\n",
    );
    // `for_of`: computed method mutation + block-local non-array shadowing outer proven array
    assert_node_equiv(
        "r3_for_of_computed_push",
        "export function run(){const xs=[1];const out=[];for(const x of xs){out.push(x);if(x===1)xs[\"push\"](2)}return out}console.log(run());\n",
    );
    assert_node_equiv(
        "r3_for_of_block_shadow",
        "export function run(){const xs=[1];let s=0;{const xs=new Set([4,5]);for(const x of xs)s+=x}for(const x of xs)s+=x;return s}console.log(run());\n",
    );
    // `capture_project`: getter-bearing object from `await req.json()` or shadowed `structuredClone`
    assert_node_equiv(
        "r3_cp_req_json",
        "let hits=0;const req={async json(){return {get a(){hits++;return 1},b:2}}};export async function run(){const o=await req.json();const fn=()=>o.a;return [hits,fn(),hits]}console.log(await run());\n",
    );
    assert_node_equiv(
        "r3_cp_structured_clone_shadow",
        "let hits=0;const structuredClone=()=>({get a(){hits++;return 7},b:2});export function run(){const o=structuredClone({});const fn=()=>o.a;return [hits,fn(),hits]}console.log(run());\n",
    );
    // `let_float`: do not sink `const o = { x: 1 }` past branch calling earlier closure capturing `o`
    assert_node_equiv(
        "r3_let_float_prior_closure",
        "export function run(b){const get=()=>o.x;const o={x:42};if(b)return get();return o.x+1}console.log(run(true),run(false));\n",
    );
    // `trmc`: logical+ArrayCons syntax, n=0 base identity, sparse hole densification, string iterable, `__r` param, `-0`, hex key `0x10`
    assert_node_equiv(
        "r3_trmc_logical_cons",
        "function go(n,base){if(n<=0)return base||go(0,[]);return [n,...go(n-1,base)]}console.log(go(2,[9]),go(0,[7]));\n",
    );
    assert_node_equiv(
        "r3_trmc_cons_identity_sparse_string",
        "function go(n,base){if(n<=0)return base;return [n,...go(n-1,base)]}const b=[9];const s=[1,,3];console.log(go(0,b)===b,0 in go(1,s),1 in go(1,s),go(1,\"ab\"));\n",
    );
    assert_node_equiv(
        "r3_trmc_param_dunder_r",
        "function add(__r,n){if(n<=0)return __r;return 1+add(__r,n-1)}console.log(add(5,3));\n",
    );
    assert_node_equiv(
        "r3_trmc_neg_zero",
        "function z(n,x){if(n<=0)return x%2;return -0+z(n-1,x)}console.log(Object.is(z(2,-2),-0),Object.is(z(0,-2),-0));\n",
    );
    assert_node_equiv(
        "r3_trmc_hex_key",
        "function build(n){if(n<=0)return {};return {0x10:n,...build(n-1)}}console.log(Object.keys(build(1)));\n",
    );
    // `deforest`: Object.entries getter deleting later key, ArraySpeciesCreate constructor getter, valueOf coercion before slice(0,1)
    assert_node_equiv(
        "r3_deforest_entries_getter_delete",
        "export function run(x){return Object.entries({get first(){delete this.tail;return x},tail:4}).map(([,v])=>v)}console.log(run(7));\n",
    );
    assert_node_equiv(
        "r3_deforest_species_constructor_getter",
        "export function run(x){const a=[x];let n=0;Object.defineProperty(a,\"constructor\",{get(){n++;return Array}});return [a.map(v=>v).join(),n]}console.log(run(3));\n",
    );
    assert_node_equiv(
        "r3_deforest_coercion_before_slice",
        "export function run(x){let n=0;return [[x,{valueOf(){n++;return 1}}].map(v=>+v).slice(0,1),n]}console.log(run(3));\n",
    );
    // `fuel_eval`: closure identity, live for-of push, lazy generator & take(1), inner var scope, __defineGetter__, host powf 1-ULP
    assert_node_equiv(
        "r3_fuel_closure_identity",
        "function id(x){return x}function run(){const f=()=>1;return [id===id,f===f]}console.log(run());\n",
    );
    assert_node_equiv(
        "r3_fuel_for_of_push",
        "function run(){const a=[1];const out=[];for(const v of a){out.push(v);if(v===1)a.push(2)}return out}console.log(run());\n",
    );
    assert_node_equiv(
        "r3_fuel_lazy_gen_and_take",
        "function run(){let hits=0;function* g(){hits++;yield 10;yield 20}const it=g();const h0=hits;const t=it.take(1);return [h0,it.next().value,t.next().value,hits]}console.log(run());\n",
    );
    assert_node_equiv(
        "r3_fuel_inner_var",
        "function run(){var x=1;{var x=2}return x}console.log(run());\n",
    );
    assert_node_equiv(
        "r3_fuel_define_getter",
        "function run(){return typeof ({}).__defineGetter__}console.log(run());\n",
    );
    assert_node_equiv(
        "r3_fuel_powf_ulp",
        "function f(a){return a**0.5}export function run(){return f(1.7976931348623157e308)**2===1/0}console.log(run());\n",
    );
    // `a4990bf7955577fd` & `9e9f11142fb4a2ac`: Proxy masking index 2 in Math.max(...proxy.filter().map()) & getter hiding tail
    assert_node_equiv(
        "r3_deforest_math_max_proxy_has",
        r#"export function run(x){const p=new Proxy([undefined,null,x,0,4],{has(t,k){return k==="2"?false:Reflect.has(t,k)}});return Math.max(...p.filter(Boolean).map(v=>v*3))}console.log(run(Number.MAX_SAFE_INTEGER));"#,
    );
    assert_node_equiv(
        "r3_deforest_entries_getter_hide_nan",
        "export function run(x){const o={get first(){Object.defineProperty(this,\"tail\",{enumerable:false});return x},tail:4,mid:1};return Object.entries(o).map(([,v])=>v+NaN)}console.log(run(NaN));\n",
    );
    // `dbf53f48d6ae10c7`: Math.max(...a.map(...)) with Symbol.species getter on a.constructor
    assert_node_equiv(
        "r3_deforest_math_max_species_getter",
        "export function run(x){let hits=0;const a=[,x,2,x-1];a.constructor={get [Symbol.species](){hits++;return Array}};return [Math.max(...a.map(v=>v+x)),hits]}console.log(run(3));\n",
    );
    // `4f4377b43c2df325`: Proxy array get traps on map().join()
    assert_node_equiv(
        "r3_deforest_proxy_get_traps",
        "export function run(x){const log=[];const a=new Proxy([x,2],{get(t,k,r){log.push(String(k));return Reflect.get(t,k,r)}});return [a.map(v=>v).join(),log]}console.log(run(5));\n",
    );
    // `957d6b7674faa3a1`: Object.entries(...).map(...).every(...) must eagerly invoke getters before every() short-circuits
    assert_node_equiv(
        "r3_deforest_entries_every_eager_getters",
        "export function run(x){const a={get first(){a.more=x;return 1},2:x,1:3,b:x-1,tail:2};const y=Object.entries(a).map(([k,v])=>v+x).every(v=>v!==0);return [y,Object.keys(a)]}console.log(run(0));\n",
    );
}

#[test]
fn audit17_c1_through_c11_compiler_soundness_regressions() {
    // C1: const_fold Number::toString must use ECMA-262 formatting (1e+21, 1e-7)
    assert_node_equiv(
        "c1_const_fold_num_to_js_string",
        "const o={v:''+1e21,w:`${1e-7}`};console.log(o.v,o.w);\n",
    );
    // C2: const_pool must not share escaping regex literals
    assert_node_equiv(
        "c2_const_pool_regex_identity",
        "function a(){return /zz/}function b(){return /zz/}const r1=a();r1.custom=1;console.log(a()===a(),a().custom,b().custom);\n",
    );
    // C3: lazy_rodata must respect catch(DATA) parameter shadowing
    let mut big_items = String::new();
    for i in 0..300 {
        if i > 0 {
            big_items.push(',');
        }
        big_items.push_str(&format!("\"item-{i:04}\""));
    }
    let c3_src = format!(
        "const DATA=[{big_items}];export function read(){{return DATA.length}}export function k(){{try{{throw [9]}}catch(DATA){{return DATA.length}}}}console.log(read(),k());\n"
    );
    assert_node_equiv("c3_lazy_rodata_catch_shadow", &c3_src);
    // C4: collapse_ns must not treat value-snapshot data properties on mutable let/fn as live bindings
    assert_node_equiv(
        "c4_collapse_ns_mutable_let_snapshot",
        "let count=0;const ns={count};count=5;console.log(ns.count);\n",
    );
    assert_node_equiv(
        "c4_collapse_ns_reassigned_fn_snapshot",
        "function fn1(){return 1}const ns={fn1};fn1=()=>2;console.log(ns.fn1());\n",
    );
    // C9: const_fold numeric literal before `.` must parenthesize `(5).foo` (never `5.foo`)
    assert_node_equiv(
        "c9_const_fold_numeric_member_parens",
        "const o={n:5};export function f(k){return [o.n.foo,k].join()}console.log(f(1));console.log('after');\n",
    );
    // C10: edit group at byte 0 (regexp_specialize vs rodata hoist) must never drop hoist declaration
    let c10_src = "/^abc$/.test(s)||console.log('start');var s='x';export function f(y){return ['a','b','c','d','e','f'].includes(y)}\n";
    let res_c10 = compile_bundle(
        c10_src,
        &[],
        &CompileOptions {
            file_path: "c10.mjs",
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            source_map_json: None,
            compute_gzip_stats: false,
        },
    )
    .expect("c10 compiles cleanly");
    assert!(
        !res_c10.code.contains("__ak_ro0.has") || res_c10.code.contains("const __ak_ro0="),
        "C10: rodata site must never reference undeclared __ak_ro0:\n{}",
        res_c10.code
    );
    // C11: classic scripts (non-.mjs) must preserve global var/function & non-ESM `var await = 5;`
    let c11_globals = "function onLoad(){return 1}var CONFIG={a:1};\n";
    let res_c11a = compile_bundle(
        c11_globals,
        &[],
        &CompileOptions {
            file_path: "script.js",
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            source_map_json: None,
            compute_gzip_stats: false,
        },
    )
    .expect("classic script globals compile");
    assert!(
        res_c11a.code.contains("onLoad") && res_c11a.code.contains("CONFIG"),
        "C11: classic script globals must be preserved:\n{}",
        res_c11a.code
    );
    let c11_await = "var await=5;console.log(await);\n";
    let res_c11b = compile_bundle(
        c11_await,
        &[],
        &CompileOptions {
            file_path: "legacy.js",
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            source_map_json: None,
            compute_gzip_stats: false,
        },
    )
    .expect("classic script var await must not fail or emit empty");
    assert!(
        res_c11b.code.contains("var await=5") && res_c11b.code.contains("console.log(await)"),
        "C11: classic script with var await must pass through intact:\n{}",
        res_c11b.code
    );
}

#[test]
fn audit17_r2_guard_merge_jsc_gate_and_size_preset_gate() {
    use alloyc_air::{OptimizePreset, NODEJS_NODE_V8, OVEN_BUN_JSC};

    // R2 P1: optional-chain literal coalescing is enabled on V8 and disabled on JSC/Bun
    let opt_src = "export function pick(u){return {a:u?.a,b:u?.b,c:u?.c}}\n";
    let v8_res = compile_bundle(
        opt_src,
        &[],
        &CompileOptions {
            file_path: "opt.mjs",
            target: NODEJS_NODE_V8,
            enable_adapters: false,
            enable_const_fold: true,
            minify: false,
            source_map_json: None,
            compute_gzip_stats: false,
        },
    )
    .expect("v8 compiles");
    let bun_res = compile_bundle(
        opt_src,
        &[],
        &CompileOptions {
            file_path: "opt.mjs",
            target: OVEN_BUN_JSC,
            enable_adapters: false,
            enable_const_fold: true,
            minify: false,
            source_map_json: None,
            compute_gzip_stats: false,
        },
    )
    .expect("bun compiles");
    assert!(
        v8_res.code.contains("u == null") || v8_res.code.contains("u==null"),
        "V8 should coalesce optional-chain object literals:\n{}",
        v8_res.code
    );
    assert!(
        bun_res.code.contains("u?.a") && !bun_res.code.contains("u == null"),
        "JSC/Bun must not coalesce optional-chain object literals:\n{}",
        bun_res.code
    );

    // R2 P1: OptimizePreset::Size must not expand Math.max(...arr.filter().map()) pipelines
    let pipe_src =
        "export function mx(a){return Math.max(...a.filter(x=>x>0).map(x=>x*2))}\n";
    let mut size_target = NODEJS_NODE_V8;
    size_target.optimize = OptimizePreset::Size;
    let size_res = compile_bundle(
        pipe_src,
        &[],
        &CompileOptions {
            file_path: "pipe.mjs",
            target: size_target,
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            source_map_json: None,
            compute_gzip_stats: false,
        },
    )
    .expect("size preset compiles");
    assert!(
        size_res.code.len() <= pipe_src.len() + 16,
        "Size preset must not expand deforest pipelines ({} -> {} bytes):\n{}",
        pipe_src.len(),
        size_res.code.len(),
        size_res.code
    );
}

#[test]
fn bundled_multi_declarator_var_erases_when_all_declarators_map_to_erased_package() {
    use alloyc_adapter::{AdapterContext, AdapterResult, BundleAdapter};

    struct EraseZodStub;
    impl BundleAdapter for EraseZodStub {
        fn name(&self) -> &'static str {
            "zod-stub"
        }
        fn transform(&self, ctx: &AdapterContext<'_>) -> AdapterResult {
            let mut erased_packages = rustc_hash::FxHashSet::default();
            erased_packages.insert("zod".to_string());
            AdapterResult {
                edits: vec![alloyc_mir::TextEdit::new(
                    ctx.source.len(),
                    ctx.source.len(),
                    "\n".to_string(),
                )],
                compiled_sites: 1,
                erased_packages,
                ..AdapterResult::default()
            }
        }
    }

    let src = "function mk(n){return{n}}\nvar a=mk(\"ZodA\"),b=mk(\"ZodB\");\nexport const keep=42;\n";
    let mut sm_builder = oxc_sourcemap::SourceMapBuilder::default();
    let zod_sid = sm_builder.add_source_and_content("node_modules/zod/v4/core/schemas.js", "");
    let app_sid = sm_builder.add_source_and_content("src/app.ts", "");
    sm_builder.add_token(0, 0, 0, 0, Some(zod_sid), None);
    sm_builder.add_token(1, 4, 1, 0, Some(zod_sid), None);
    sm_builder.add_token(1, 17, 2, 0, Some(zod_sid), None);
    sm_builder.add_token(2, 0, 0, 0, Some(app_sid), None);
    let sm_json = sm_builder.into_sourcemap().to_json_string();

    let stub = EraseZodStub;
    let adapters: [&dyn BundleAdapter; 1] = [&stub];
    let out = compile_bundle(
        src,
        &adapters,
        &CompileOptions {
            file_path: "bundle.js",
            source_map_json: Some(&sm_json),
            target: CLOUDFLARE_WORKERD_V8,
            enable_adapters: true,
            enable_const_fold: true,
            minify: false,
            compute_gzip_stats: false,
        },
    )
    .expect("compile_bundle");
    assert!(
        !out.code.contains("ZodA") && !out.code.contains("ZodB"),
        "stats={:?} diags={:?}\ncode:\n{}",
        out.stats,
        out.diagnostics,
        out.code
    );
    assert!(out.code.contains("keep"));
}

