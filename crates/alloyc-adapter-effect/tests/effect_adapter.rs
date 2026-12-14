//! Comprehensive unit and integration tests for `alloyc-adapter-effect`.

use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind};
use alloyc_adapter_effect::analyze::EffectBundleMap;
use alloyc_adapter_effect::cps::try_emit_cps_gen_body;
use alloyc_adapter_effect::ir::{EffectCaps, LayerIr};
use alloyc_adapter_effect::EffectAdapter;
use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::apply_text_edits;
use alloyc_opt::{compile_bundle, CompileOptions};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;

fn run_effect_adapter(source: &str) -> (EffectBundleMap, alloyc_adapter::AdapterResult, String) {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "parse errors: {:?}",
        parsed.diagnostics
    );
    let bmap = EffectBundleMap::detect(&parsed.program, source, None);
    let ctx = AdapterContext {
        source,
        program: &parsed.program,
        target: &CLOUDFLARE_WORKERD_V8,
        provenance: None,
    };
    let res = EffectAdapter.transform(&ctx);
    let out = apply_text_edits(source, &res.edits);
    (bmap, res, out)
}

fn compile_with_opt(source: &str) -> alloyc_opt::CompileResult {
    let adapter = EffectAdapter;
    let adapters: Vec<&dyn BundleAdapter> = vec![&adapter];
    let opts = CompileOptions {
        file_path: "test.mjs",
        source_map_json: None,
        target: CLOUDFLARE_WORKERD_V8,
        enable_adapters: true,
        enable_const_fold: true,
        minify: true,
        compute_gzip_stats: false,
    };
    compile_bundle(source, &adapters, &opts).expect("compile_bundle should succeed")
}

#[test]
fn ir_effect_caps_lattice_operations() {
    let mut a = EffectCaps::pure();
    assert!(!a.is_async && !a.can_fail && !a.can_die && !a.needs_scope && a.services.is_empty());

    a.can_fail = true;
    a.services.insert("Db".to_string());

    let mut b = EffectCaps::pure();
    b.is_async = true;
    b.can_die = true;
    b.needs_scope = true;
    b.services.insert("Auth".to_string());

    let merged = a.merge(&b);
    assert!(merged.is_async);
    assert!(merged.can_fail);
    assert!(merged.can_die);
    assert!(merged.needs_scope);
    assert!(merged.services.contains("Db"));
    assert!(merged.services.contains("Auth"));

    let cleared = merged.without_services(&["Db".to_string()].into_iter().collect());
    assert!(cleared.is_async);
    assert!(cleared.can_fail);
    assert!(cleared.can_die);
    assert!(cleared.needs_scope);
    assert!(!cleared.services.contains("Db"));
    assert!(cleared.services.contains("Auth"));

    let empty_layer = LayerIr::Empty {
        id: "empty".to_string(),
        caps: EffectCaps::pure(),
    };
    assert!(empty_layer.provided_tags().is_empty());
    assert!(!empty_layer.caps().is_async);
}

#[test]
fn esm_effect_succeed_fail_try_promise_all_pipe() {
    let src = r#"
import { Effect } from "effect";

export const runSyncVal = () => Effect.runSync(Effect.succeed(42));

export const runPiped = (x) =>
  Effect.runSync(
    Effect.succeed(x).pipe(
      Effect.map((n) => n + 1),
      Effect.flatMap((n) => (n > 0 ? Effect.succeed(n * 2) : Effect.fail("nonpos"))),
      Effect.catch((e) => Effect.succeed("err:" + e)),
    ),
  );

export const runAsyncTryPromise = (url) =>
  Effect.runPromise(
    Effect.tryPromise({
      try: () => fetch(url),
      catch: (err) => ({ _tag: "NetErr", err }),
    }),
  );

export const runAll = () =>
  Effect.runSync(Effect.all([Effect.succeed(1), Effect.succeed(2), Effect.succeed(3)]));
"#;
    let (bmap, res, out) = run_effect_adapter(src);
    assert!(bmap.has_effect);
    assert_eq!(res.compiled_sites, 4, "diagnostics: {:?}", res.diagnostics);
    assert!(res.erased_packages.contains("effect"));
    assert!(!out.contains("Effect.runSync"), "out = {out}");
    assert!(!out.contains("Effect.runPromise"), "out = {out}");
    assert!(!out.contains("from \"effect\""), "import should be erased: {out}");
    assert!(!out.contains("eval(") && !out.contains("new Function"));
}

#[test]
fn esm_schema_v4_struct_union_checks_and_standard_schema() {
    let src = r#"
import { Effect, Schema } from "effect";

const UserSchema = Schema.Struct({
  id: Schema.String.check(Schema.isMinLength(1)),
  sku: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
  age: Schema.Int.check(Schema.isGreaterThanOrEqualTo(0)),
  amount: Schema.Number.pipe(Schema.check(Schema.isGreaterThan(0))),
  role: Schema.Union([Schema.Literal("admin"), Schema.Literal("guest")]),
  tags: Schema.Array(Schema.String),
  nick: Schema.optional(Schema.String),
});

export const decodeSync = (raw) => Schema.decodeUnknownSync(UserSchema)(raw);
export const isUser = (raw) => Schema.is(UserSchema)(raw);
export const stdV1 = Schema.toStandardSchemaV1(UserSchema);
export const decodeEff = (raw) => Effect.runSyncExit(Schema.decodeUnknownEffect(UserSchema)(raw));
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 4, "diagnostics: {:?}", res.diagnostics);
    assert!(res.erased_packages.contains("effect"));
    assert!(!out.contains("Schema.Struct"), "schema should be pruned: {out}");
    assert!(!out.contains("Schema.decodeUnknownSync"));
    assert!(!out.contains("Schema.toStandardSchemaV1"));
    assert!(!out.contains("new Function") && !out.contains("eval("));
    assert!(out.contains("Number.isSafeInteger"), "Int check should emit isSafeInteger: {out}");
    assert!(out.contains("~standard"), "Standard Schema v1 helper should be emitted: {out}");
}

#[test]
fn esm_match_and_scoped_and_exit_helpers() {
    let src = r#"
import { Effect, Exit, Match } from "effect";

export function classify(x) {
  return Match.value(x).pipe(
    Match.tag("A", (a) => a.n + 1),
    Match.tag("B", (b) => b.s.length),
    Match.orElse(() => 0),
  );
}

export function withScope() {
  const log = [];
  const exit = Effect.runSyncExit(
    Effect.scoped(
      Effect.gen(function* () {
        const res = yield* Effect.acquireRelease(
          Effect.sync(() => { log.push("acq"); return 7; }),
          () => Effect.sync(() => { log.push("rel"); }),
        );
        yield* Effect.addFinalizer(() => Effect.sync(() => { log.push("fin"); }));
        return res;
      }),
    ),
  );
  return { ok: Exit.isSuccess(exit), fail: Exit.isFailure(exit), log };
}
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 4, "diagnostics: {:?}", res.diagnostics);
    assert!(res.erased_packages.contains("effect"));
    assert!(out.contains("switch ("), "Match should compile to switch: {out}");
    assert!(!out.contains("Match.value"));
    assert!(!out.contains("Exit.isSuccess"));
    assert!(!out.contains("Exit.isFailure"));
    assert!(!out.contains("Effect.scoped"));
}

#[test]
fn cps_tier2_generator_erasure_and_sound_bailout() {
    let parse_gen_stmts = |code: &str, ns: &str| -> Option<String> {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        let Statement::ExpressionStatement(es) = &parsed.program.body[0] else {
            panic!("expected expression statement");
        };
        let Expression::FunctionExpression(f) =
            alloyc_adapter_effect::analyze::unwrap_parens(&es.expression)
        else {
            panic!("expected function* expression");
        };
        try_emit_cps_gen_body(&f.body.as_ref().unwrap().statements, code, ns)
    };

    // Linear yield* chain -> Effect.flatMap + tail Effect.map (zero generator allocation!)
    let linear = "(function* () { const a = yield* getA(); const b = yield* getB(a); return a + b; });";
    let cps = parse_gen_stmts(linear, "Ef").expect("linear gen must CPS-erase");
    assert!(cps.contains("Ef.flatMap"), "cps = {cps}");
    assert!(cps.contains("Ef.map"), "cps = {cps}");
    assert!(!cps.contains("function*"), "generator must be erased: {cps}");

    // Branching with early return + continuation
    let branch = "(function* () { const x = yield* load(); if (x < 0) { return yield* Ef.fail('neg'); } const y = yield* step(x); return y; });";
    let cps_b = parse_gen_stmts(branch, "Ef").expect("branching gen must CPS-erase");
    assert!(cps_b.contains("Ef.flatMap"), "cps_b = {cps_b}");
    assert!(!cps_b.contains("function*"), "cps_b = {cps_b}");

    // D7-9 soundness: try/finally containing yield* MUST bail out (return None)
    let try_fin = "(function* () { try { yield* Ef.fail('boom'); } finally { cleanup(); } });";
    assert!(
        parse_gen_stmts(try_fin, "Ef").is_none(),
        "try/finally with yield* must bail out soundly"
    );

    // Loop containing yield* MUST bail out (return None)
    let loop_yield = "(function* () { for (let i = 0; i < 3; i++) { yield* work(i); } });";
    assert!(
        parse_gen_stmts(loop_yield, "Ef").is_none(),
        "loop with yield* must bail out soundly"
    );
}

#[test]
fn hybrid_fallback_emits_diagnostics_and_preserves_runtime() {
    let src = r#"
import { Effect } from "effect";

export const hot = (x) => Effect.runSync(Effect.succeed(x + 1));
export const fiberOp = () => Effect.runPromise(Effect.fork(Effect.succeed(1)));
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 1, "hot path compiles while fork falls back");
    assert!(
        res.erased_packages.is_empty(),
        "effect runtime MUST NOT be erased when a fallback exists"
    );
    assert!(
        out.contains("from \"effect\""),
        "ESM import must stay intact for hybrid fallback"
    );
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "effect.runner.fallback"),
        "must emit structured fallback diagnostic: {:?}",
        res.diagnostics
    );
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::Warning && d.code == "effect.hybrid.partial"),
        "must emit hybrid partial warning diagnostic: {:?}",
        res.diagnostics
    );
}

#[test]
fn bundled_esbuild_worker_app_erases_effect_end_to_end() {
    let src = r#"
var __export = (target, all) => { for (var name in all) Object.defineProperty(target, name, { get: all[name], enumerable: true }); };
var FiberTag = "~effect/Fiber/currentFiber";
var Context_exports = {};
__export(Context_exports, { Service: () => Service, ServiceTypeId: () => ServiceTypeId, Reference: () => Reference });
var Data_exports = {};
__export(Data_exports, { TaggedError: () => TaggedError, Class: () => Class });
var Effect_exports = {};
__export(Effect_exports, { gen: () => gen, runSync: () => runSync, runPromise: () => runPromise, succeed: () => succeed, fail: () => fail, flatMap: () => flatMap, promise: () => promise, catchTags: () => catchTags, catch: () => catch_, provide: () => provide, fn: () => fn });
var Layer_exports = {};
__export(Layer_exports, { succeed: () => l_succeed, effect: () => l_effect, merge: () => l_merge, provide: () => l_provide, empty: () => l_empty });
var Schema_exports = {};
__export(Schema_exports, { Struct: () => Struct, String: () => SString, Int: () => SInt, Literal: () => Literal, Union: () => Union, Class: () => SClass, TaggedError: () => STaggedErr, isMinLength: () => isMinLength, isGreaterThanOrEqualTo: () => isGte, decodeUnknownEffect: () => decodeUnknownEffect });
var ManagedRuntime_exports = {};
__export(ManagedRuntime_exports, { isManagedRuntime: () => isMrt, make: () => makeMrt });

var NotFound = class extends Data_exports.TaggedError("NotFound") {};
var Forbidden = class extends Data_exports.TaggedError("Forbidden") {};
var RequestSchema = Schema_exports.Union([
  Schema_exports.Struct({
    action: Schema_exports.Literal("get_user"),
    id: Schema_exports.String.check(Schema_exports.isMinLength(1)),
    role: Schema_exports.Union([Schema_exports.Literal("admin"), Schema_exports.Literal("guest")])
  }),
  Schema_exports.Struct({
    action: Schema_exports.Literal("ping"),
    seq: Schema_exports.Int.check(Schema_exports.isGreaterThanOrEqualTo(0))
  })
]);
var Config = class extends Context_exports.Service()("Config") {};
var Users = class extends Context_exports.Service()("Users") {};
var Auth = class extends Context_exports.Service()("Auth") {};
var ConfigLive = Layer_exports.succeed(Config, { tenant: "cf" });
var UsersLive = Layer_exports.effect(
  Users,
  Effect_exports.gen(function* () {
    const cfg = yield* Config;
    return {
      find: (id2) => id2 === "u1" ? Effect_exports.succeed({ id: id2, name: cfg.tenant + ":alice" }) : Effect_exports.fail(new NotFound({ id: id2 })),
      findAsync: (id2) => id2 === "u1" ? Effect_exports.promise(() => Promise.resolve({ id: id2, name: cfg.tenant + ":alice" })) : Effect_exports.fail(new NotFound({ id: id2 }))
    };
  })
).pipe(Layer_exports.provide(ConfigLive));
var AuthLive = Layer_exports.effect(
  Auth,
  Effect_exports.gen(function* () {
    yield* Config;
    return {
      requireAdmin: (role) => role === "admin" ? Effect_exports.succeed(void 0) : Effect_exports.fail(new Forbidden({ role }))
    };
  })
).pipe(Layer_exports.provide(ConfigLive));
var AppLive = Layer_exports.merge(UsersLive, AuthLive);
var AppRuntime = ManagedRuntime_exports.make(AppLive);
var processSync = Effect_exports.fn("processSync")(function* (raw) {
  const req = yield* Schema_exports.decodeUnknownEffect(RequestSchema)(raw);
  if (req.action === "ping") {
    return { status: 200, body: "pong:" + req.seq };
  }
  const auth = yield* Auth;
  const users = yield* Users;
  yield* auth.requireAdmin(req.role);
  const user = yield* users.find(req.id);
  return { status: 200, body: user.name };
});
export function handleSync(raw) {
  return Effect_exports.runSync(
    processSync(raw).pipe(
      Effect_exports.catchTags({
        NotFound: (e) => Effect_exports.succeed({ status: 404, body: "not_found:" + e.id }),
        Forbidden: (e) => Effect_exports.succeed({ status: 403, body: "forbidden:" + e.role })
      }),
      Effect_exports.catch(() => Effect_exports.succeed({ status: 400, body: "bad_request" })),
      Effect_exports.provide(AppLive)
    )
  );
}
export function handleManaged(raw) {
  return AppRuntime.runSync(
    processSync(raw).pipe(
      Effect_exports.catchTags({
        NotFound: (e) => Effect_exports.succeed({ status: 404, body: "not_found:" + e.id }),
        Forbidden: (e) => Effect_exports.succeed({ status: 403, body: "forbidden:" + e.role })
      }),
      Effect_exports.catch(() => Effect_exports.succeed({ status: 400, body: "bad_request" }))
    )
  );
}
"#;
    let compiled = compile_with_opt(src);
    assert_eq!(compiled.stats.adapter_sites, 4);
    assert_eq!(compiled.stats.erased_packages, vec!["effect".to_string()]);
    assert!(!compiled.code.contains("effect/Fiber"), "code = {}", compiled.code);
    assert!(!compiled.code.contains("Effect_exports"), "code = {}", compiled.code);
    assert!(!compiled.code.contains("Schema_exports"), "code = {}", compiled.code);
    assert!(!compiled.code.contains("Layer_exports"), "code = {}", compiled.code);
    assert!(!compiled.code.contains("new Function") && !compiled.code.contains("eval("));
}

#[test]
fn minified_gen_sequence_and_ternary_return_compiles() {
    let src = r#"
var Yp = (t, a) => { for (var n in a) Object.defineProperty(t, n, { get: a[n], enumerable: true }); };
var ve = {};
Yp(ve, { gen: () => g, runSync: () => rs, succeed: () => s, fail: () => f, die: () => d, flatMap: () => fm, ensuring: () => ens, sync: () => sy, catch: () => ca });
function XI(e){let t=[],r=ve.gen(function*(){return t.push("start"),e<0?yield*ve.fail("neg"):e===0?yield*ve.die("zero"):e*2}).pipe(ve.ensuring(ve.sync(()=>{t.push("cleanup")})),ve.catch(n=>ve.succeed("caught:"+n)));return{res:ve.runSync(r),log:t}}export{XI as run};
"#;
    let compiled = compile_with_opt(src);
    assert_eq!(compiled.stats.adapter_sites, 1);
    assert_eq!(compiled.stats.erased_packages, vec!["effect".to_string()]);
    assert!(!compiled.code.contains("function*"), "generator must be erased: {}", compiled.code);
}

#[test]
fn audit_a9_1_sibling_functions_local_effect_bindings_do_not_collide() {
    let src = r#"
import { Effect } from "effect";
export function f1() {
  const prog = Effect.succeed(1);
  return Effect.runSync(prog);
}
export function f2() {
  const prog = Effect.succeed(2);
  return Effect.runSync(prog);
}
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 2, "diagnostics: {:?}", res.diagnostics);
    assert!(res.erased_packages.contains("effect"));
    assert!(!out.contains("Effect.runSync"), "out = {out}");
}

#[test]
fn audit_d7_9_try_finally_with_fallible_yield_falls_back_soundly() {
    let src = r#"
import { Effect, Exit } from "effect";
export function d7_9() {
  const log = [];
  const exit = Effect.runSyncExit(Effect.gen(function* () {
    try {
      log.push("try");
      yield* Effect.fail("boom");
    } finally {
      log.push("finally");
    }
  }));
  return { ok: Exit.isSuccess(exit), log };
}
"#;
    let (_bmap, res, _out) = run_effect_adapter(src);
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::Fallback && d.code == "effect.runner.fallback"),
        "try/finally with fallible yield* MUST fall back: {:?}",
        res.diagnostics
    );
    assert!(res.erased_packages.is_empty());
}

#[test]
fn standalone_gen_with_effect_exit_preserves_native_exit_shape() {
    let src_with_exit = r#"
import { Effect, Exit } from "effect";
export const prog = Effect.gen(function* () {
  const exit = yield* Effect.exit(Effect.fail("boom"));
  return exit;
});
"#;
    let (_bmap, res, out) = run_effect_adapter(src_with_exit);
    assert_eq!(res.compiled_sites, 1, "diagnostics: {:?}", res.diagnostics);
    assert!(
        res.erased_packages.is_empty(),
        "standalone fused Effect.gen still references Effect/Exit, must NOT erase"
    );
    assert!(
        out.contains("from \"effect\""),
        "import must be preserved: {out}"
    );
    assert!(
        out.contains("Exit.fail(") && !out.contains("_tag: \"Failure\""),
        "must emit native Exit.fail(...) instead of plain object: {out}"
    );

    let src_without_exit = r#"
import { Effect } from "effect";
export const prog = Effect.gen(function* () {
  const exit = yield* Effect.exit(Effect.fail("boom"));
  return exit;
});
"#;
    let (_bmap2, res2, out2) = run_effect_adapter(src_without_exit);
    assert_eq!(res2.compiled_sites, 1, "diagnostics: {:?}", res2.diagnostics);
    assert!(res2.erased_packages.is_empty());
    assert!(
        out2.contains("Effect.exit(") && !out2.contains("_tag: \"Failure\""),
        "without Exit in scope, must fall through to Tier-2 CPS keeping native Effect.exit: {out2}"
    );
}

#[test]
fn esm_module_with_cps_erased_gen_keeps_effect_import() {
    let src = r#"
import * as Effect from "effect/Effect";
import { Fetch } from "./index.js";

export const setup = (script, config = {}) =>
  Effect.gen(function* () {
    const mock = makeMockClient(script);
    const api = yield* Fetch.make({ baseUrl: "https://api.test", ...config }).pipe(
      Effect.provide(mock.layer),
    );
    return { mock, api };
  });
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 1, "diagnostics: {:?}", res.diagnostics);
    assert!(
        res.erased_packages.is_empty(),
        "CPS output still calls Effect.suspend/Effect.map/Effect.provide; must NOT erase effect"
    );
    assert!(
        out.contains("import * as Effect from \"effect/Effect\""),
        "must preserve Effect import: {out}"
    );
    assert!(
        out.contains("Effect.suspend(") && !out.contains("function*"),
        "generator should still be CPS-erased: {out}"
    );
}

#[test]
fn esm_module_with_surviving_non_core_effect_import_keeps_import() {
    let src = r#"
import { Effect, Option } from "effect";
export const run = (x) => {
  const n = Effect.runSync(Effect.succeed(x + 1));
  return Option.some(n);
};
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 1, "diagnostics: {:?}", res.diagnostics);
    assert!(
        res.erased_packages.is_empty(),
        "Option is still referenced; must NOT erase effect import"
    );
    assert!(
        out.contains("import { Effect, Option } from \"effect\""),
        "must preserve import containing surviving Option binding: {out}"
    );
    assert!(!out.contains("Effect.runSync"), "Effect.runSync should still be compiled: {out}");
}

#[test]
fn hybrid_esm_module_never_deletes_live_local_schema_or_layer_decls() {
    let src = r#"
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";

export function buildCodec(extra) {
  const errors = Schema.Union([Schema.String, extra]);
  return {
    errors,
    run: Effect.gen(function* () {
      const v = yield* Effect.succeed(1);
      return { v, errors };
    }),
  };
}
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 1, "diagnostics: {:?}", res.diagnostics);
    assert!(res.erased_packages.is_empty());
    assert!(
        out.contains("const errors = Schema.Union"),
        "live local Schema binding MUST NOT be deleted in hybrid mode: {out}"
    );
    assert!(
        out.contains("import * as Schema from \"effect/Schema\""),
        "Schema import must stay intact: {out}"
    );
}

#[test]
fn audit_r12_18_optional_proto_uses_define_property() {
    let src = r#"
import { Schema } from "effect";
const S = Schema.Struct({
  ["__proto__"]: Schema.optional(Schema.Unknown),
  ok: Schema.String,
});
export const decode = (raw) => Schema.decodeUnknownSync(S)(raw);
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 1, "diagnostics: {:?}", res.diagnostics);
    assert!(
        out.contains("Object.defineProperty(") && out.contains("\"__proto__\""),
        "optional __proto__ MUST use Object.defineProperty: {out}"
    );
    assert!(
        !out.contains("[\"__proto__\"] ="),
        "MUST NOT assign via _o[\"__proto__\"] = ...: {out}"
    );
}

#[test]
fn audit_r12_19_optional_key_own_prop_and_decimal_multiple_of() {
    let src = r#"
import { Schema } from "effect";
const OptKey = Schema.Struct({ a: Schema.optionalKey(Schema.String) });
const ToStr = Schema.Struct({ toString: Schema.Unknown });
const OptToStr = Schema.Struct({ toString: Schema.optional(Schema.Unknown), x: Schema.Number });
const Mult = Schema.Number.check(Schema.isMultipleOf(0.1));
export const checkOptKey = (raw) => Schema.is(OptKey)(raw);
export const checkToStr = (raw) => Schema.is(ToStr)(raw);
export const decOptToStr = (raw) => Schema.decodeUnknownSync(OptToStr)(raw);
export const checkMult = (raw) => Schema.is(Mult)(raw);
"#;
    let (_bmap, res, out) = run_effect_adapter(src);
    assert_eq!(res.compiled_sites, 4, "diagnostics: {:?}", res.diagnostics);
    assert!(
        out.contains(r#"Object.prototype.hasOwnProperty.call(_v, "toString")"#),
        "Object.prototype keys MUST use Object.prototype.hasOwnProperty.call: {out}"
    );
    assert!(
        out.contains(r#"("a" in _v)"#),
        "Non-Object.prototype keys MUST use `in` (matching effect@4.2.1 requiresOwnProperty): {out}"
    );
    assert!(
        out.contains("toExponential()") && out.contains("BigInt("),
        "decimal isMultipleOf(0.1) MUST use BigInt scientific remainder: {out}"
    );
    assert!(
        !out.contains("% 0.1"),
        "MUST NOT use naive floating-point `% 0.1`: {out}"
    );
}

#[test]
fn codex_effect_4_2_1_six_semantic_parity_regressions() {
    // (1) Union([String, Number]) decodeUnknownSync must NOT throw on branch 1 mismatch
    let src1 = r#"
import { Schema } from "effect";
const S = Schema.Union([Schema.String, Schema.Number]);
export function run(x) { return Schema.decodeUnknownSync(S)(x); }
"#;
    let (_, _, out1) = run_effect_adapter(src1);
    assert!(
        out1.contains("__ak_efsFail") && out1.contains("__ak_efsThrow"),
        "Union decodeUnknownSync must use non-throwing branch_fail_fn inside branches and throwing fail_fn outside:\n{out1}"
    );

    // (2) Tuple([Struct({ x: Number })]) decodeUnknownSync must rebuild stripped tuple
    let src2 = r#"
import { Schema } from "effect";
const S = Schema.Tuple([Schema.Struct({ x: Schema.Number })]);
export function run(x) { return Schema.decodeUnknownSync(S)(x); }
"#;
    let (_, _, out2) = run_effect_adapter(src2);
    assert!(
        out2.contains("_v = [_t0];"),
        "Tuple decodeUnknownSync must write stripped element back to _v:\n{out2}"
    );

    // (3) isBetween({ minimum: 0, maximum: 2, exclusiveMinimum: true }) must use strict >
    let src3 = r#"
import { Schema } from "effect";
const S = Schema.Number.check(Schema.isBetween({ minimum: 0, maximum: 2, exclusiveMinimum: true }));
export function run(x) { return Schema.is(S)(x); }
"#;
    let (_, _, out3) = run_effect_adapter(src3);
    assert!(
        out3.contains("_v > 0 && _v <= 2"),
        "exclusiveMinimum must emit strict >:\n{out3}"
    );

    // (4) isUUID(4) must enforce version 4 + RFC variant [89abAB]
    let src4 = r#"
import { Schema } from "effect";
const S = Schema.String.check(Schema.isUUID(4));
export function run(x) { return Schema.is(S)(x); }
"#;
    let (_, _, out4) = run_effect_adapter(src4);
    assert!(
        out4.contains("-4[0-9a-fA-F]{3}-[89abAB]"),
        "isUUID(4) must enforce version 4 and RFC variant bits:\n{out4}"
    );

    // (5) Struct({ x: Unknown }) uses ("x" in _v) so Object.create({ x: 1 }) succeeds
    let src5 = r#"
import { Schema } from "effect";
const S = Schema.Struct({ x: Schema.Unknown });
export function run(x) { return Schema.decodeUnknownSync(S)(x); }
"#;
    let (_, _, out5) = run_effect_adapter(src5);
    assert!(
        out5.contains(r#"("x" in _v)"#),
        "Struct({{ x: Unknown }}) must allow inherited non-Object.prototype keys:\n{out5}"
    );

    // (6) Escaping Data.TaggedError instantiated in uncompiled export must NOT be lowered
    let src6 = r#"
import { Data, Schema } from "effect";
class Local extends Data.TaggedError("Local") {}
export function valid(x) { return Schema.is(Schema.String)(x); }
export function make() { return new Local({}); }
"#;
    let (_, res6, out6) = run_effect_adapter(src6);
    assert!(
        out6.contains(r#"Data.TaggedError("Local")"#),
        "Escaping Data.TaggedError must stay native so Symbol.iterator / YieldableError is preserved:\n{out6}"
    );
    assert!(
        !res6.erased_packages.contains("effect"),
        "effect must NOT be erased when native Data.TaggedError survives"
    );

    // (7) Effect.ensuring with both body & cleanup defects must preserve BOTH Die reasons
    let src7 = r#"
import { Effect } from "effect";
export function run() {
  return Effect.runSyncExit(Effect.die("body").pipe(Effect.ensuring(Effect.die("cleanup"))));
}
"#;
    let (_, _, out7) = run_effect_adapter(src7);
    assert!(
        out7.contains(".concat(") && out7.contains("e.rs"),
        "Effect.ensuring must combine body and cleanup defect causes:
{out7}"
    );

    // (8) Generator inline yield* hoisting must NOT reorder observable A before yield* B
    let src8 = r#"
import { Effect } from "effect";
export function run(log) {
  return Effect.runSync(Effect.gen(function* () {
    return (log("A"), 1) + (yield* Effect.sync(() => { log("B"); return 2; }));
  }));
}
"#;
    let (_, res8, _) = run_effect_adapter(src8);
    assert!(
        res8.compiled_sites == 0,
        "Effect.gen with observable expression before inline yield* must bail out instead of reordering A and B"
    );
}

#[test]
fn audit_r12_20_nested_arrow_arguments_and_this_bail_out_in_tier1_and_cps() {
    // Tier-2 CPS standalone Effect.gen with nested arrow reading `arguments`
    let cps_src = r#"
import { Effect } from "effect";
export function run(a, b) {
  return Effect.gen(function* () {
    const getLen = () => arguments.length;
    const x = yield* externalEff(a + b);
    return x + getLen();
  });
}
"#;
    let (_bmap1, res1, out1) = run_effect_adapter(cps_src);
    assert_eq!(
        res1.compiled_sites, 0,
        "CPS must bail out on nested arrow referencing `arguments`: {out1}"
    );
    assert!(out1.contains("function*"), "generator must remain native: {out1}");

    // Tier-1 Effect.runSync(Effect.gen(...)) with nested arrow reading `arguments`
    let tier1_src = r#"
import { Effect } from "effect";
export function runSyncWithArrow(a, b, c) {
  return Effect.runSync(
    Effect.gen(function* () {
      const getArgLen = () => arguments.length;
      const x = yield* Effect.succeed(a + b);
      return x + getArgLen() + c;
    }),
  );
}
"#;
    let (_bmap2, res2, out2) = run_effect_adapter(tier1_src);
    assert_eq!(
        res2.compiled_sites, 0,
        "Tier-1 must bail out on nested arrow referencing `arguments`: {out2}"
    );
    assert!(out2.contains("function*"), "generator must remain native: {out2}");
}



