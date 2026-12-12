use alloyc_adapter::{AdapterContext, BundleAdapter, DiagnosticKind};
use alloyc_adapter_xstate::ir::{
    lower_machine_to_flat_fsm, ActionIr, CompiledFnExpr, ContextInitIr, EventTransitionGroupIr,
    GuardIr, MachineIr, RawTransitionIr, StateNodeIr, StateNodeKind,
};
use alloyc_adapter_xstate::XStateAdapter;
use alloyc_air::target::CLOUDFLARE_WORKERD_V8;
use alloyc_mir::apply_text_edits;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use rustc_hash::FxHashMap;

fn run_adapter(source: &str) -> (String, alloyc_adapter::AdapterResult) {
    let adapter = XStateAdapter;
    // Pass 1: pre_normalize
    let normalized = {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, source, SourceType::mjs()).parse();
        let ctx = AdapterContext {
            source,
            program: &parsed.program,
            provenance: None,
            target: &CLOUDFLARE_WORKERD_V8,
        };
        let norm_edits = adapter.pre_normalize(&ctx);
        if norm_edits.is_empty() {
            source.to_string()
        } else {
            apply_text_edits(source, &norm_edits)
        }
    };
    // Pass 2: transform
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, &normalized, SourceType::mjs()).parse();
    let ctx = AdapterContext {
        source: &normalized,
        program: &parsed.program,
        provenance: None,
        target: &CLOUDFLARE_WORKERD_V8,
    };
    let res = adapter.transform(&ctx);
    let out = if res.edits.is_empty() {
        normalized
    } else {
        apply_text_edits(&normalized, &res.edits)
    };
    (out, res)
}

#[test]
fn compiles_cjs_minified_top_level_setup_var_and_bang_bool_reenter() {
    let src = r#"
var Me = () => ({});
var g = qe(Me(), 1);
var Ms = (0, g.setup)({ actions: { inc: (0, g.assign)({ n: ({ context: n }) => n.n + 1 }) } });
export function Gs() {
  let n = Ms.createMachine({
    id: "t",
    initial: "a",
    context: { n: 0 },
    states: { a: { on: { RE: { target: "a", reenter: !0, actions: "inc" } } } }
  }), t = (0, g.createActor)(n).start();
  return t.send({ type: "RE" }), t.getSnapshot().context.n;
}
"#;
    let (out, res) = run_adapter(src);
    assert_eq!(
        res.compiled_sites, 2,
        "expected 2 sites, diagnostics={:?}, out={out}",
        res.diagnostics
    );
    assert!(res.erased_packages.contains("xstate"));
    assert!(out.contains("void 0"), "dead setup var should be void 0: {out}");
    assert!(out.contains("_makeMachine"));
    assert!(out.contains("_createActor"));
}

#[test]
fn compiles_flat_fsm_with_setup_guards_and_actions() {
    let src = r#"
import { setup, createActor, assign, and, or, not } from "xstate";
export function run() {
  const m = setup({
    guards: {
      pos: ({ context }) => context.n > 0,
      even: ({ context }) => context.n % 2 === 0,
    },
    actions: {
      inc: assign({ n: ({ context }) => context.n + 1 }),
    },
  }).createMachine({
    id: "cnt",
    initial: "idle",
    context: { n: 0 },
    states: {
      idle: {
        tags: ["waiting"],
        on: {
          BUMP: { actions: "inc" },
          GO: { guard: and(["pos", or(["even", not("pos")])]), target: "done" },
        },
      },
      done: { type: "final" },
    },
    output: ({ context }) => context.n,
  });
  const a = createActor(m).start();
  a.send({ type: "BUMP" });
  return a.getSnapshot();
}
"#;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 2);
    assert!(res.erased_packages.contains("xstate"));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Compiled && d.code == "xstate.machine.compiled"));
    assert!(out.contains("switch (a._s)"));
    assert!(out.contains("Boolean("));
    assert!(out.contains("a._st = 1;"));
}

#[test]
fn rejects_exported_reassigned_parallel_invoke_and_spawn_context() {
    let src = r#"
import { createMachine, createActor, fromPromise } from "xstate";
export const expM = createMachine({ id: "e", initial: "a", states: { a: {} } });
let mutM = createMachine({ id: "m", initial: "a", states: { a: {} } });
mutM = expM;
const parM = createMachine({
  id: "p",
  type: "parallel",
  states: { r1: { initial: "a", states: { a: {} } }, r2: { initial: "b", states: { b: {} } } }
});
const invM = createMachine({
  id: "i",
  initial: "a",
  states: { a: { invoke: { src: fromPromise(async () => 1) } } }
});
const spawnM = createMachine({
  id: "s",
  initial: "a",
  context: ({ spawn }) => ({ spawn }),
  states: { a: {} }
});
const okM = createMachine({ id: "ok", initial: "off", states: { off: { on: { T: "on" } }, on: {} } });
export function run() {
  return [
    createActor(expM).start(),
    createActor(mutM).start(),
    createActor(parM).start(),
    createActor(invM).start(),
    createActor(spawnM).start(),
    createActor(okM).start(),
  ];
}
"#;
    let (_out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 2, "diagnostics={:?}", res.diagnostics);
    assert!(!res.erased_packages.contains("xstate"));
    let fallbacks: Vec<_> = res
        .diagnostics
        .iter()
        .filter(|d| d.kind == DiagnosticKind::Fallback)
        .collect();
    assert_eq!(fallbacks.len(), 5, "fallbacks={fallbacks:?}");
}

#[test]
fn lexical_shadowing_binds_create_actor_to_nearest_declaration() {
    let src = r#"
import { createMachine, createActor } from "xstate";
export function runCompiled() {
  const m = createMachine({ id: "ok", initial: "a", states: { a: { on: { GO: "b" } }, b: {} } });
  return createActor(m).start();
}
export function runFallback() {
  const m = createMachine({
    id: "par",
    type: "parallel",
    states: { r1: { initial: "a", states: { a: {} } }, r2: { initial: "b", states: { b: {} } } }
  });
  return createActor(m).start();
}
"#;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 2, "diagnostics={:?}", res.diagnostics);
    assert!(!res.erased_packages.contains("xstate"));
    let fb_idx = out.find("function runFallback").expect("runFallback present");
    assert!(
        out[fb_idx..].contains("return createActor(m).start()"),
        "fallback createActor must stay native: {}",
        &out[fb_idx..]
    );
}

#[test]
fn child_wildcard_beats_parent_specific_and_nested_ondone_emits_drain() {
    let src = r#"
import { createMachine, createActor } from "xstate";
export function run() {
  const m = createMachine({
    id: "h",
    initial: "p",
    states: {
      p: {
        initial: "c1",
        on: { PING: "done" },
        states: {
          c1: {
            on: { "*": "c2" }
          },
          c2: { type: "final", output: () => 42 }
        },
        onDone: "done"
      },
      done: { type: "final" }
    }
  });
  return createActor(m).start();
}
"#;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 2, "diagnostics={:?}", res.diagnostics);
    assert!(res.erased_packages.contains("xstate"));
    assert!(out.contains("xstate.done.state.h.p"));
    assert!(out.contains("_drain"));
    let ping_pos = out.find("case \"PING\":").expect("PING case");
    let slice = &out[ping_pos..ping_pos + 120];
    assert!(
        slice.contains("a._s = 1;"),
        "child wildcard must beat parent specific PING: {slice}"
    );
}

#[test]
fn rejects_unsupported_create_actor_options_and_taints_machine() {
    let src = r#"
import { createMachine, createActor } from "xstate";
export function run(snap) {
  const m = createMachine({ id: "t", initial: "a", states: { a: {} } });
  return createActor(m, { snapshot: snap }).start();
}
"#;
    let (_out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 0);
    assert!(!res.erased_packages.contains("xstate"));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Fallback && d.message.contains("snapshot")));
}

#[test]
fn rejects_dynamic_provide_and_reexport_and_inline_escape() {
    let src = r#"
import { createMachine, createActor } from "xstate";
const base = createMachine({ id: "b", initial: "a", states: { a: {} } });
const reexp = createMachine({ id: "r", initial: "a", states: { a: {} } });
export { reexp };
export function run() {
  const provided = base.provide({});
  const leaked = [createMachine({ id: "inl", initial: "a", states: { a: {} } })];
  return [createActor(provided), leaked];
}
"#;
    let (_out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 0, "diagnostics={:?}", res.diagnostics);
    assert!(!res.erased_packages.contains("xstate"));
    assert_eq!(
        res.diagnostics
            .iter()
            .filter(|d| d.kind == DiagnosticKind::Fallback)
            .count(),
        3
    );
}

#[test]
fn compiles_inline_create_actor_create_machine_and_dynamic_callables() {
    let src = r#"
import { createMachine, createActor, assign } from "xstate";
const incFn = ({ context }, p) => context.n + p.k;
const calcParams = ({ context }) => ({ k: context.n });
const initCtx = ({ input }) => ({ n: input ?? 1 });
const calcOut = ({ context }) => context.n * 2;
export function run() {
  const a = createActor(createMachine(
    {
      id: "dyn",
      initial: "a",
      context: initCtx,
      output: calcOut,
      states: {
        a: {
          on: {
            EMPTY: {},
            ACT: { actions: { type: "bump", params: calcParams } },
            GO: "done"
          }
        },
        done: { type: "final" }
      }
    },
    { actions: { bump: assign({ n: incFn }) } }
  ), { input: 5 }).start();
  return a.getSnapshot();
}
"#;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 2, "diagnostics={:?}", res.diagnostics);
    assert!(res.erased_packages.contains("xstate"));
    // Dynamic callable checks emitted for identifier refs
    assert!(out.contains("typeof __ci === \"function\""));
    assert!(out.contains("typeof __ov === \"function\""));
    assert!(out.contains("typeof __pv === \"function\""));
    assert!(out.contains("typeof __av === \"function\""));
    // Empty targetless transition returns false in `can`
    assert!(out.contains("case \"EMPTY\": return false;"));
}

#[test]
fn compiles_deep_hierarchy_and_custom_id_targets_and_machine_id_read() {
    let src = r##"
import * as XS from "xstate";
const m = XS.createMachine({
  id: "deep",
  initial: "l1",
  states: {
    l1: {
      initial: "l2",
      tags: "outer",
      states: {
        l2: {
          tags: ["inner"],
          on: { JUMP: "#customR" }
        }
      }
    },
    r1: {
      id: "customR",
      on: { BACK: "#deep.l1.l2" }
    }
  }
});
export function run() {
  const id = m.id;
  const a = XS.createActor(m).start();
  return { id, a };
}
"##;
    let (out, res) = run_adapter(src);
    assert_eq!(res.compiled_sites, 2, "diagnostics={:?}", res.diagnostics);
    assert!(res.erased_packages.contains("xstate"));
    assert!(out.contains("\"l1.l2\""));
    assert!(out.contains("\"outer\",\"inner\""));
}

#[test]
fn ir_lower_rejects_proto_key_and_cyclic_named_actions() {
    let proto_machine = MachineIr {
        id: "bad".to_string(),
        var_name: "m".to_string(),
        context_init: ContextInitIr::None,
        output: None,
        named_guards: FxHashMap::default(),
        named_actions: FxHashMap::default(),
        root: StateNodeIr {
            key: String::new(),
            path: Vec::new(),
            custom_id: None,
            kind: StateNodeKind::Compound,
            initial: Some("__proto__".to_string()),
            entry: Vec::new(),
            exit: Vec::new(),
            on: Vec::new(),
            always: Vec::new(),
            on_done: Vec::new(),
            tags: Vec::new(),
            output: None,
            states: vec![StateNodeIr {
                key: "__proto__".to_string(),
                path: vec!["__proto__".to_string()],
                custom_id: None,
                kind: StateNodeKind::Atomic,
                initial: None,
                entry: Vec::new(),
                exit: Vec::new(),
                on: Vec::new(),
                always: Vec::new(),
                on_done: Vec::new(),
                tags: Vec::new(),
                output: None,
                states: Vec::new(),
            }],
        },
    };
    let err = lower_machine_to_flat_fsm(&proto_machine).unwrap_err();
    assert!(err.message.contains("__proto__"));

    let mut cyclic_actions = FxHashMap::default();
    cyclic_actions.insert(
        "a".to_string(),
        ActionIr::NamedAction {
            name: "b".to_string(),
            params_js: None,
            params_mode: None,
        },
    );
    cyclic_actions.insert(
        "b".to_string(),
        ActionIr::NamedAction {
            name: "a".to_string(),
            params_js: None,
            params_mode: None,
        },
    );
    let cyclic_machine = MachineIr {
        id: "cyc".to_string(),
        var_name: "m".to_string(),
        context_init: ContextInitIr::None,
        output: None,
        named_guards: FxHashMap::default(),
        named_actions: cyclic_actions,
        root: StateNodeIr {
            key: String::new(),
            path: Vec::new(),
            custom_id: None,
            kind: StateNodeKind::Compound,
            initial: Some("s".to_string()),
            entry: Vec::new(),
            exit: Vec::new(),
            on: Vec::new(),
            always: Vec::new(),
            on_done: Vec::new(),
            tags: Vec::new(),
            output: None,
            states: vec![StateNodeIr {
                key: "s".to_string(),
                path: vec!["s".to_string()],
                custom_id: None,
                kind: StateNodeKind::Atomic,
                initial: None,
                entry: vec![ActionIr::NamedAction {
                    name: "a".to_string(),
                    params_js: None,
                    params_mode: None,
                }],
                exit: Vec::new(),
                on: vec![EventTransitionGroupIr {
                    event_type: "GO".to_string(),
                    transitions: vec![RawTransitionIr {
                        target: Some("s".to_string()),
                        reenter: false,
                        guard: Some(GuardIr::Fn {
                            fn_expr: CompiledFnExpr::Raw {
                                fn_js: "() => true".to_string(),
                            },
                            params_js: None,
                            params_mode: None,
                        }),
                        actions: Vec::new(),
                    }],
                }],
                always: Vec::new(),
                on_done: Vec::new(),
                tags: Vec::new(),
                output: None,
                states: Vec::new(),
            }],
        },
    };
    let err2 = lower_machine_to_flat_fsm(&cyclic_machine).unwrap_err();
    assert!(err2.message.contains("Cyclic named action"));
}
