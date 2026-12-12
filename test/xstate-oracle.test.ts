/**
 * Differential oracle tests for @alloykit/xstate:
 * compares native `xstate@5` actor traces & snapshots step-by-step against
 * `@alloykit/xstate` compiled bundles across flat, hierarchical, guarded,
 * action-bearing, `always`, final-state, randomized fuzz, and fallback cases.
 */

import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import {
  AlloyXStateUnsupportedError,
  transformXStateSource,
  xstateAdapter,
} from "../packages/alloykit-xstate/src/index.js";
import {
  compileNativeBundleWithOracle,
  isPerFileOracle,
  isPostBundleOracle,
  shouldAssertOptimized,
} from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const XSTATE_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/xstate/node_modules");
const XSTATE_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-xstate/src/runtime.ts");

async function buildXStatePair(
  src: string,
  onUnsupported: "fallback" | "warn" | "error" = "error",
) {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-xstate-"));
  const entry = join(dir, "machine.ts");
  await writeFile(entry, src);

  const nodePaths = [XSTATE_NODE_MODULES, join(REPO_ROOT, "node_modules")];

  if (isPostBundleOracle()) {
    const nOut = join(dir, "native.mjs");
    const cOut = join(dir, "compiled.mjs");
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      sourcemap: true,
      outfile: nOut,
    });
    const nativeCode = await Bun.file(nOut).text();
    const nativeMap = await Bun.file(`${nOut}.map`).text();
    const opt = await compileNativeBundleWithOracle(nativeCode, {
      filePath: nOut,
      sourceMap: nativeMap,
      minify: true,
    });
    const compiledCode = opt.code;
    await writeFile(cOut, compiledCode);
    const nativeMod = await import(pathToFileURL(nOut).href);
    const compiledMod = await import(pathToFileURL(cOut).href);
    return {
      nativeCode,
      compiledCode,
      nativeMod,
      compiledMod,
      cleanup: () => rm(dir, { recursive: true, force: true }),
    };
  }

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      alias: {
        "@alloykit/xstate/runtime": XSTATE_RUNTIME,
      },
      write: false,
      plugins: [
        alloykitEsbuild({
          onUnsupported,
          adapters: [xstateAdapter()],
        }),
      ],
    }),
  ]);

  const nativeCode = nativeRes.outputFiles?.[0]?.text ?? "";
  const compiledCode = compiledRes.outputFiles?.[0]?.text ?? "";

  const nOut = join(dir, "native.mjs");
  const cOut = join(dir, "compiled.mjs");
  await writeFile(nOut, nativeCode);
  await writeFile(cOut, compiledCode);

  const nativeMod = await import(pathToFileURL(nOut).href);
  const compiledMod = await import(pathToFileURL(cOut).href);

  return {
    nativeCode,
    compiledCode,
    nativeMod,
    compiledMod,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

function assertXStateStrippedAndSafe(code: string) {
  if (!shouldAssertOptimized("xstate")) return;
  expect(code).not.toMatch(/\beval\s*\(/);
  expect(code).not.toMatch(/\bnew\s+Function\b/);
  expect(code).not.toContain("StateNode");
  expect(code).not.toContain("StateMachine");
  expect(code).not.toContain("createMachine(");
  expect(code).not.toContain("resolveActions");
  expect(code).not.toContain("findLeastCommonAncestor");
}

describe("@alloykit/xstate differential oracle", () => {
  test("Flat FSM + setup() named/parameterized guards & actions + and/or/not + assign ordering + input + subscribe + stop", async () => {
    const src = `
      import { setup, createActor, assign, and, or, not } from "xstate";

      export function runScenario(inputStart: number) {
        const log: string[] = [];
        const machine = setup({
          types: {} as {
            context: { count: number; locked: boolean; sum: number };
            input: { start: number };
          },
          guards: {
            isAbove: ({ context }, params: { min: number }) => context.count > params.min,
            isEven: ({ context }) => context.count % 2 === 0,
            isLocked: ({ context }) => context.locked,
          },
          actions: {
            logBefore: ({ context, event }) => log.push("before:" + event.type + ":" + context.count),
            addN: assign({
              count: ({ context }, params: { n: number }) => context.count + params.n,
              sum: ({ context }) => context.sum + context.count,
            }),
            logAfter: ({ context, event }) => log.push("after:" + event.type + ":" + context.count + ":" + context.sum),
            onExitIdle: ({ context }) => log.push("exit:idle:" + context.count),
            onEnterActive: ({ context }) => log.push("enter:active:" + context.count),
          },
        }).createMachine({
          id: "counter",
          initial: "idle",
          context: ({ input }) => ({ count: input.start, locked: false, sum: 0 }),
          states: {
            idle: {
              tags: ["waiting"],
              exit: "onExitIdle",
              on: {
                BUMP: {
                  actions: [
                    "logBefore",
                    { type: "addN", params: ({ context }) => ({ n: context.count >= 5 ? 2 : 1 }) },
                    "logAfter",
                  ],
                },
                LOCK: {
                  actions: assign(({ context }) => ({ locked: !context.locked })),
                },
                START: [
                  {
                    guard: and([
                      { type: "isAbove", params: { min: 3 } },
                      not("isLocked"),
                      or(["isEven", ({ event }) => Boolean(event.force)]),
                    ]),
                    target: "active",
                    actions: ["logBefore", { type: "addN", params: { n: 10 } }, "logAfter"],
                  },
                  {
                    guard: "isLocked",
                    actions: () => log.push("blocked:locked"),
                  },
                ],
              },
            },
            active: {
              tags: ["running", "live"],
              entry: "onEnterActive",
              on: {
                INC: {
                  actions: assign({
                    count: ({ context, event }) => context.count + (event.delta ?? 1),
                    sum: ({ context }) => context.sum + context.count,
                  }),
                },
                FINISH: "done",
              },
            },
            done: {
              type: "final",
            },
          },
          output: ({ context }) => ({ finalCount: context.count, finalSum: context.sum }),
        });

        const actor = createActor(machine, { input: { start: inputStart } });
        const subLog: Array<{ value: unknown; status: string }> = [];
        const sub = actor.subscribe((s) => subLog.push({ value: s.value, status: s.status }));

        const preStart = {
          value: actor.getSnapshot().value,
          context: actor.getSnapshot().context,
          status: actor.getSnapshot().status,
        };
        actor.start();

        const steps: unknown[] = [];
        const record = (label: string) => {
          const s = actor.getSnapshot();
          steps.push({
            label,
            value: s.value,
            context: s.context,
            status: s.status,
            output: s.output,
            matchesIdle: s.matches("idle"),
            matchesActive: s.matches("active"),
            canStart: s.can({ type: "START" }),
            canStartForce: s.can({ type: "START", force: true }),
            canFinish: s.can({ type: "FINISH" }),
            hasWaiting: s.hasTag("waiting"),
            hasLive: s.hasTag("live"),
            tags: [...s.tags].sort(),
          });
        };

        record("start");
        actor.send({ type: "START" });
        record("start_fail");
        actor.send({ type: "BUMP" });
        actor.send({ type: "BUMP" });
        actor.send({ type: "LOCK" });
        actor.send({ type: "START", force: true });
        record("locked_blocked");
        actor.send({ type: "LOCK" });
        actor.send({ type: "START", force: true });
        record("entered_active");
        actor.send({ type: "INC", delta: 5 });
        record("after_inc");
        actor.send({ type: "UNKNOWN_EV" });
        record("after_unknown");
        actor.send({ type: "FINISH" });
        record("after_finish");
        actor.send({ type: "INC", delta: 99 });
        record("after_post_done_send");
        sub.unsubscribe();

        // Also verify stop()
        const a2 = createActor(machine, { input: { start: 1 } }).start();
        a2.stop();
        a2.send({ type: "BUMP" });

        return {
          preStart,
          steps,
          log,
          subLog,
          stoppedStatus: a2.getSnapshot().status,
          stoppedCount: a2.getSnapshot().context.count,
        };
      }
    `;

    const pair = await buildXStatePair(src);
    try {
      assertXStateStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledMod.runScenario(2)).toEqual(pair.nativeMod.runScenario(2));
      expect(pair.compiledMod.runScenario(4)).toEqual(pair.nativeMod.runScenario(4));
    } finally {
      await pair.cleanup();
    }
  });

  test("Hierarchical LCA exit/entry order, reenter true/false, targetless, child->parent fallthrough, wildcard *, #id & .child targets", async () => {
    const src = `
      import { createMachine, createActor, assign } from "xstate";

      export function runHierarchy() {
        const log: string[] = [];
        const m = createMachine({
          id: "h",
          initial: "a",
          context: { ok: false, n: 0 },
          on: {
            "*": { actions: ({ event }) => log.push("root:*:" + event.type) },
          },
          states: {
            a: {
              tags: ["groupA"],
              entry: () => log.push("in:a"),
              exit: () => log.push("out:a"),
              initial: "a1",
              on: {
                TO_CHILD_DEF: { target: ".a2", actions: () => log.push("act:to_a2") },
                TO_CHILD_RE: { target: ".a2", reenter: true, actions: () => log.push("act:to_a2_re") },
                SELF_DEF: { target: "a", actions: () => log.push("act:self_a_def") },
                SELF_RE: { target: "a", reenter: true, actions: () => log.push("act:self_a_re") },
                PING: { target: "#h.b.b1", actions: () => log.push("parent:PING") },
              },
              states: {
                a1: {
                  tags: "leafA1",
                  entry: () => log.push("in:a1"),
                  exit: () => log.push("out:a1"),
                  on: {
                    PING: {
                      guard: ({ context }) => context.ok,
                      target: "a2",
                      actions: () => log.push("a1:PING"),
                    },
                    LEAF_SELF_DEF: { target: "a1", actions: () => log.push("leaf:self_def") },
                    LEAF_SELF_RE: { target: "a1", reenter: true, actions: () => log.push("leaf:self_re") },
                    TARGETLESS: { actions: [assign({ n: ({ context }) => context.n + 1 }), () => log.push("leaf:targetless")] },
                    TO_PARENT_DEF: { target: "#h.a", actions: () => log.push("act:to_parent_def") },
                    TO_COUSIN: { target: "#customB2", actions: () => log.push("act:to_customB2") },
                  },
                },
                a2: {
                  entry: () => log.push("in:a2"),
                  exit: () => log.push("out:a2"),
                  on: {
                    BACK: "a1",
                    "*": { actions: ({ event }) => log.push("a2:*:" + event.type) },
                  },
                },
              },
            },
            b: {
              entry: () => log.push("in:b"),
              exit: () => log.push("out:b"),
              initial: "b1",
              states: {
                b1: {
                  entry: () => log.push("in:b1"),
                  exit: () => log.push("out:b1"),
                  on: { RESET: "#h.a.a1" },
                },
                b2: {
                  id: "customB2",
                  entry: () => log.push("in:b2"),
                  exit: () => log.push("out:b2"),
                  on: { RESET: "#h.a" },
                },
              },
            },
          },
        });

        const seq = [
          "LEAF_SELF_DEF",
          "LEAF_SELF_RE",
          "TARGETLESS",
          "SELF_DEF",
          "SELF_RE",
          "TO_PARENT_DEF",
          "TO_CHILD_DEF",
          "PING", // in a2: a2 has wildcard *, so a2:* catches PING before parent a!
          "BACK",
          "TO_CHILD_RE",
          "BACK",
          "TO_COUSIN",
          "MYSTERY", // root:* catches
          "RESET",
          "PING", // in a1 with ok=false: child guard fails -> parent:PING fires -> b.b1!
        ];

        const actor = createActor(m).start();
        const snaps: unknown[] = [];
        for (const type of seq) {
          log.push("---" + type);
          actor.send({ type });
          const s = actor.getSnapshot();
          snaps.push({
            type,
            value: s.value,
            context: s.context,
            matchesA: s.matches("a"),
            matchesA1: s.matches({ a: "a1" }),
            matchesDotA2: s.matches("a.a2"),
            hasGroupA: s.hasTag("groupA"),
            hasLeafA1: s.hasTag("leafA1"),
          });
        }
        return { snaps, log };
      }
    `;

    const pair = await buildXStatePair(src);
    try {
      assertXStateStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledMod.runHierarchy()).toEqual(pair.nativeMod.runHierarchy());
    } finally {
      await pair.cleanup();
    }
  });

  test("Eventless `always` (initial, chained multi-hop, post-assign) + nested final `onDone` -> top-level final `output`", async () => {
    const src = `
      import { createMachine, createActor, assign } from "xstate";

      export function runAlwaysAndFinal(initN: number) {
        const log: string[] = [];
        const m = createMachine({
          id: "pipe",
          initial: "boot",
          context: ({ input }: { input: { n: number } }) => ({ n: input.n, hops: 0 }),
          output: ({ context }) => ({ result: context.n, hops: context.hops }),
          states: {
            boot: {
              entry: [
                assign({ n: ({ context }) => context.n + 1 }),
                ({ context }) => log.push("enter:boot:" + context.n),
              ],
              always: {
                guard: ({ context }) => context.n >= 2,
                target: "stage1",
                actions: () => log.push("always:boot->stage1"),
              },
              on: {
                INC: { actions: assign({ n: ({ context }) => context.n + 1 }) },
              },
            },
            stage1: {
              entry: [assign({ hops: ({ context }) => context.hops + 1 }), () => log.push("enter:stage1")],
              always: [
                {
                  guard: ({ context }) => context.n >= 5,
                  target: "work",
                  actions: () => log.push("always:stage1->work"),
                },
              ],
              on: {
                ADD: { actions: assign({ n: ({ context, event }) => context.n + event.v }) },
              },
            },
            work: {
              initial: "stepA",
              entry: () => log.push("enter:work"),
              exit: () => log.push("exit:work"),
              states: {
                stepA: {
                  entry: () => log.push("enter:stepA"),
                  always: {
                    guard: ({ context }) => context.n >= 10,
                    target: "stepDone",
                    actions: () => log.push("always:stepA->stepDone"),
                  },
                  on: {
                    ADD: { actions: assign({ n: ({ context, event }) => context.n + event.v }) },
                  },
                },
                stepDone: {
                  type: "final",
                  entry: () => log.push("enter:stepDone"),
                  output: ({ context }) => ({ subN: context.n }),
                },
              },
              onDone: {
                target: "finished",
                actions: [
                  assign({ hops: ({ context }) => context.hops + 10 }),
                  ({ event }) => log.push("onDone:" + event.type + ":" + event.output?.subN),
                ],
              },
            },
            finished: {
              type: "final",
              entry: () => log.push("enter:finished"),
            },
          },
        });

        const actor = createActor(m, { input: { n: initN } });
        const pre = {
          value: actor.getSnapshot().value,
          context: actor.getSnapshot().context,
          status: actor.getSnapshot().status,
          logBeforeStart: [...log],
        };
        actor.start();
        const afterStart = {
          value: actor.getSnapshot().value,
          context: actor.getSnapshot().context,
          status: actor.getSnapshot().status,
          output: actor.getSnapshot().output,
        };
        actor.send({ type: "INC" });
        actor.send({ type: "ADD", v: 4 });
        actor.send({ type: "ADD", v: 6 });
        actor.send({ type: "ADD", v: 100 }); // post-done no-op
        const end = {
          value: actor.getSnapshot().value,
          context: actor.getSnapshot().context,
          status: actor.getSnapshot().status,
          output: actor.getSnapshot().output,
        };
        return { pre, afterStart, end, log };
      }
    `;

    const pair = await buildXStatePair(src);
    try {
      assertXStateStrippedAndSafe(pair.compiledCode);
      // Case 1: starts in boot (n=0 -> 1 < 2), walks step by step
      expect(pair.compiledMod.runAlwaysAndFinal(0)).toEqual(pair.nativeMod.runAlwaysAndFinal(0));
      // Case 2: starts with n=2 -> initial always jumps boot->stage1
      expect(pair.compiledMod.runAlwaysAndFinal(2)).toEqual(pair.nativeMod.runAlwaysAndFinal(2));
      // Case 3: starts with n=10 -> initial chained always boot->stage1->work.stepA->work.stepDone->onDone->finished!
      expect(pair.compiledMod.runAlwaysAndFinal(10)).toEqual(pair.nativeMod.runAlwaysAndFinal(10));
    } finally {
      await pair.cleanup();
    }
  });

  test("Randomized fuzz differential oracle: 300 random events across complex hierarchical + guarded + assign + always statechart", async () => {
    const src = `
      import { setup, createActor, assign, and, not } from "xstate";

      const orderSetup = setup({
        guards: {
          hasItems: ({ context }) => context.items > 0,
          underCap: ({ context }, params: { cap: number }) => context.total <= params.cap,
          isVip: ({ context }) => context.vip,
          isRisky: ({ context }) => context.total > 500,
        },
        actions: {
          addItem: assign({
            items: ({ context }) => context.items + 1,
            total: ({ context, event }) => context.total + (event.price ?? 50),
          }),
          clearCart: assign({ items: 0, total: 0, retries: 0 }),
          bumpRetry: assign({ retries: ({ context }) => context.retries + 1 }),
          toggleVip: assign({ vip: ({ context }) => !context.vip }),
        },
      });

      export function runFuzz(events: Array<{ type: string; price?: number }>) {
        const log: string[] = [];
        const machine = orderSetup.createMachine({
          id: "checkout",
          initial: "browsing",
          context: { items: 0, total: 0, retries: 0, vip: false },
          output: ({ context }) => ({ paid: context.total, items: context.items }),
          states: {
            browsing: {
              tags: "shop",
              entry: () => log.push("in:browsing"),
              exit: () => log.push("out:browsing"),
              on: {
                ADD: { actions: ["addItem", ({ context }) => log.push("add:" + context.items)] },
                VIP: { actions: "toggleVip" },
                CLEAR: { actions: "clearCart" },
                CHECKOUT: [
                  {
                    guard: and(["hasItems", { type: "underCap", params: { cap: 200 } }]),
                    target: "payment.fast",
                    actions: () => log.push("go:fast"),
                  },
                  {
                    guard: and(["hasItems", not("isRisky")]),
                    target: "payment.review",
                    actions: () => log.push("go:review"),
                  },
                  {
                    guard: and(["hasItems", "isVip"]),
                    target: "payment.review",
                    actions: () => log.push("go:vip_review"),
                  },
                ],
              },
            },
            payment: {
              tags: ["paying"],
              entry: () => log.push("in:payment"),
              exit: () => log.push("out:payment"),
              initial: "fast",
              on: {
                CANCEL: {
                  target: "browsing",
                  actions: () => log.push("parent:cancel"),
                },
                RETRY: {
                  target: "payment",
                  reenter: true,
                  actions: ["bumpRetry", () => log.push("parent:retry")],
                },
              },
              states: {
                fast: {
                  tags: "express",
                  entry: () => log.push("in:fast"),
                  exit: () => log.push("out:fast"),
                  on: {
                    PAY: { target: "settled", actions: () => log.push("fast:pay") },
                    FAIL: {
                      guard: ({ context }) => context.retries < 2,
                      target: "review",
                      actions: ["bumpRetry", () => log.push("fast:fail->review")],
                    },
                  },
                },
                review: {
                  entry: () => log.push("in:review"),
                  exit: () => log.push("out:review"),
                  always: {
                    guard: ({ context }) => context.retries >= 3,
                    target: "#checkout.browsing",
                    actions: ["clearCart", () => log.push("always:too_many_retries")],
                  },
                  on: {
                    APPROVE: { target: "settled", actions: () => log.push("review:approve") },
                    FAIL: { actions: ["bumpRetry", () => log.push("review:fail")] },
                  },
                },
                settled: {
                  type: "final",
                  entry: () => log.push("in:settled"),
                },
              },
              onDone: {
                target: "complete",
                actions: () => log.push("payment:onDone"),
              },
            },
            complete: {
              type: "final",
              entry: () => log.push("in:complete"),
            },
          },
        });

        const actor = createActor(machine).start();
        const trace: unknown[] = [];
        for (const ev of events) {
          actor.send(ev);
          const s = actor.getSnapshot();
          trace.push({
            v: s.value,
            c: s.context,
            st: s.status,
            o: s.output,
            mPay: s.matches("payment"),
            mFast: s.matches({ payment: "fast" }),
            cPay: s.can({ type: "PAY" }),
            cChk: s.can({ type: "CHECKOUT" }),
            tPay: s.hasTag("paying"),
          });
        }
        return { trace, log };
      }
    `;

    // Deterministic xorshift32 PRNG for reproducible fuzzing
    let seed = 0x5f3759df;
    const rand = () => {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      return (seed >>> 0) / 0x100000000;
    };

    const eventPool = [
      "ADD",
      "VIP",
      "CLEAR",
      "CHECKOUT",
      "CANCEL",
      "RETRY",
      "PAY",
      "FAIL",
      "APPROVE",
      "NOOP",
    ];

    const pair = await buildXStatePair(src);
    try {
      assertXStateStrippedAndSafe(pair.compiledCode);

      for (let trial = 0; trial < 10; trial++) {
        const events: Array<{ type: string; price?: number }> = [];
        for (let i = 0; i < 35; i++) {
          const type = eventPool[Math.floor(rand() * eventPool.length)] ?? "NOOP";
          if (type === "ADD") {
            events.push({ type, price: 25 + Math.floor(rand() * 250) });
          } else {
            events.push({ type });
          }
        }
        expect(pair.compiledMod.runFuzz(events)).toEqual(pair.nativeMod.runFuzz(events));
      }
    } finally {
      await pair.cleanup();
    }
  });

  test("Graceful onUnsupported: 'fallback' for parallel regions, invoke, after timers, provide(), and mixed files", async () => {
    const src = `
      import { createMachine, createActor, fromPromise } from "xstate";

      // 1. Unsupported: parallel region -> falls back cleanly to native xstate
      const parallelMachine = createMachine({
        id: "par",
        type: "parallel",
        states: {
          bold: {
            initial: "off",
            states: { off: { on: { TOGGLE_BOLD: "on" } }, on: { on: { TOGGLE_BOLD: "off" } } },
          },
          italic: {
            initial: "off",
            states: { off: { on: { TOGGLE_ITALIC: "on" } }, on: { on: { TOGGLE_ITALIC: "off" } } },
          },
        },
      });

      // 2. Unsupported: delayed after timer -> falls back cleanly
      const timerMachine = createMachine({
        id: "timer",
        initial: "wait",
        states: {
          wait: { after: { 5000: "done" } },
          done: { type: "final" },
        },
      });

      // 3. Unsupported: invoke promise -> falls back cleanly
      const invokeMachine = createMachine({
        id: "inv",
        initial: "loading",
        states: {
          loading: {
            invoke: {
              src: fromPromise(async () => 42),
              onDone: "ok",
            },
          },
          ok: { type: "final" },
        },
      });

      // 4. Supported flat machine in the SAME file -> STILL compiled!
      const toggleMachine = createMachine({
        id: "toggle",
        initial: "off",
        states: {
          off: { on: { TOGGLE: "on" } },
          on: { on: { TOGGLE: "off" } },
        },
      });

      export function runMixed() {
        const p = createActor(parallelMachine).start();
        p.send({ type: "TOGGLE_BOLD" });
        p.send({ type: "TOGGLE_ITALIC" });

        const t = createActor(toggleMachine).start();
        t.send({ type: "TOGGLE" });

        const tm = createActor(timerMachine).start();
        const tmVal = tm.getSnapshot().value;
        tm.stop();

        const inv = createActor(invokeMachine).start();
        const invVal = inv.getSnapshot().value;
        inv.stop();

        return {
          parallel: p.getSnapshot().value,
          toggle: t.getSnapshot().value,
          timer: tmVal,
          invoke: invVal,
        };
      }
    `;

    const pair = await buildXStatePair(src, "fallback");
    try {
      expect(pair.compiledMod.runMixed()).toEqual(pair.nativeMod.runMixed());
      if (isPerFileOracle()) {
        // Verify the supported toggleMachine WAS compiled while unsupported ones fell back
        expect(pair.compiledCode).toContain("_makeMachine");
        expect(pair.compiledCode).toContain("_createActor");
      }
    } finally {
      await pair.cleanup();
    }

    // Verify onUnsupported: "error" throws AlloyXStateUnsupportedError
    expect(() =>
      transformXStateSource(src, "mixed.ts", { onUnsupported: "error" }),
    ).toThrow(AlloyXStateUnsupportedError);
  });

  test("Graceful fallback on dynamic machine.provide()", async () => {
    const src = `
      import { createMachine, createActor } from "xstate";
      const base = createMachine({
        id: "dyn",
        initial: "a",
        states: {
          a: { on: { GO: { guard: "allow", target: "b" } } },
          b: {},
        },
      });
      export function runProvide() {
        const provided = base.provide({ guards: { allow: () => true } });
        const a = createActor(provided).start();
        a.send({ type: "GO" });
        return a.getSnapshot().value;
      }
    `;
    const pair = await buildXStatePair(src, "fallback");
    try {
      expect(pair.compiledMod.runProvide()).toEqual(pair.nativeMod.runProvide());
    } finally {
      await pair.cleanup();
    }
  });

  test("3-level deep hierarchy, inline createActor(createMachine(...)), namespace import, exit/entry assign propagation, and actor isolation", async () => {
    const src = `
      import * as XS from "xstate";

      const deepMachine = XS.createMachine(
        {
          id: "deep",
          initial: "l1",
          context: { n: 1, trace: [] as string[] },
          states: {
            l1: {
              entry: XS.assign({ trace: ({ context }) => [...context.trace, "in:l1:" + context.n] }),
              exit: XS.assign({
                n: ({ context }) => context.n + 1,
                trace: ({ context }) => [...context.trace, "out:l1:" + context.n],
              }),
              initial: "l2",
              states: {
                l2: {
                  entry: XS.assign({ trace: ({ context }) => [...context.trace, "in:l2:" + context.n] }),
                  exit: XS.assign({
                    n: ({ context }) => context.n + 1,
                    trace: ({ context }) => [...context.trace, "out:l2:" + context.n],
                  }),
                  initial: "l3",
                  states: {
                    l3: {
                      entry: XS.assign({ trace: ({ context }) => [...context.trace, "in:l3:" + context.n] }),
                      exit: XS.assign({
                        n: ({ context }) => context.n + 1,
                        trace: ({ context }) => [...context.trace, "out:l3:" + context.n],
                      }),
                      on: {
                        JUMP: {
                          guard: "canJump",
                          target: "#deep.r1.r2.r3",
                          actions: "doubleN",
                        },
                      },
                    },
                  },
                },
              },
            },
            r1: {
              entry: XS.assign({ trace: ({ context }) => [...context.trace, "in:r1:" + context.n] }),
              initial: "r2",
              states: {
                r2: {
                  entry: XS.assign({ trace: ({ context }) => [...context.trace, "in:r2:" + context.n] }),
                  initial: "r3",
                  states: {
                    r3: {
                      entry: XS.assign({
                        n: ({ context }) => context.n + 100,
                        trace: ({ context }) => [...context.trace, "in:r3:" + context.n],
                      }),
                    },
                  },
                },
              },
            },
          },
        },
        {
          guards: { canJump: ({ context }) => context.n >= 1 },
          actions: { doubleN: XS.assign({ n: ({ context }) => context.n * 2 }) },
        },
      );

      export function runDeepAndInline() {
        // Two isolated actors from the same machine
        const a1 = XS.createActor(deepMachine).start();
        const a2 = XS.createActor(deepMachine).start();
        a1.send({ type: "JUMP" });

        // Inline createActor(createMachine(...))
        const inlineActor = XS.createActor(
          XS.createMachine({
            id: "inl",
            initial: "red",
            states: {
              red: { on: { NEXT: "green" } },
              green: { on: { NEXT: "yellow" } },
              yellow: { on: { NEXT: "red" } },
            },
          }),
        ).start();
        inlineActor.send({ type: "NEXT" });
        inlineActor.send({ type: "NEXT" });

        const s1 = a1.getSnapshot();
        const s2 = a2.getSnapshot();
        return {
          a1Value: s1.value,
          a1Ctx: s1.context,
          a1MatchesObj: s1.matches({ r1: { r2: "r3" } }),
          a1MatchesMid: s1.matches({ r1: "r2" }),
          a2Value: s2.value,
          a2Ctx: s2.context,
          inlineValue: inlineActor.getSnapshot().value,
        };
      }
    `;

    const pair = await buildXStatePair(src);
    try {
      assertXStateStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledMod.runDeepAndInline()).toEqual(pair.nativeMod.runDeepAndInline());
    } finally {
      await pair.cleanup();
    }
  });

  test("Adversarial parity: identifier fns in assign/context/output/params, undefined fields, can({}) semantics, and matches({})", async () => {
    const src = `
      import { setup, createActor, assign } from "xstate";

      const incByParam = ({ context }: { context: { n: number } }, p: { k: number }) => context.n + p.k;
      const computeParams = ({ context }: { context: { n: number } }) => ({ k: context.n * 2 });
      const initCtx = ({ input }: { input?: { start?: number } }) => ({ n: input?.start ?? 3 });
      const computeOut = ({ context }: { context: { n: number } }) => ({ res: context.n });

      export function runCallablesAndCan() {
        const m = setup({
          actions: {
            bump: assign({ n: incByParam }),
          },
        }).createMachine({
          id: "callables",
          initial: "a",
          context: initCtx,
          output: computeOut,
          states: {
            a: {
              on: {
                EMPTY: {},
                UNDEF_ALL: { target: undefined, guard: undefined, actions: undefined },
                GUARDED_EMPTY_THEN_TARGET: [
                  { guard: ({ context }) => context.n < 5 },
                  { target: "done" },
                ],
                ACT: { actions: { type: "bump", params: computeParams } },
                GO: { target: "done", actions: assign({ n: ({ context }) => context.n + 1 }) },
              },
            },
            done: { type: "final" },
          },
        });

        const actor = createActor(m, { input: { start: 3 } }).start();
        const s0 = actor.getSnapshot();
        const checks0 = {
          canEmpty: s0.can({ type: "EMPTY" }),
          canUndefAll: s0.can({ type: "UNDEF_ALL" }),
          canGuardedEmptyLow: s0.can({ type: "GUARDED_EMPTY_THEN_TARGET" }),
          canAct: s0.can({ type: "ACT" }),
          matchesEmptyObjFlat: s0.matches({}),
          matchesA: s0.matches("a"),
        };

        actor.send({ type: "UNDEF_ALL" });
        actor.send({ type: "ACT" }); // 3 + 3*2 = 9
        const s1 = actor.getSnapshot();
        const checks1 = {
          ctx: s1.context,
          canGuardedEmptyHigh: s1.can({ type: "GUARDED_EMPTY_THEN_TARGET" }),
        };

        actor.send({ type: "GO" }); // 9 + 1 = 10 -> done
        const s2 = actor.getSnapshot();
        return {
          checks0,
          checks1,
          finalVal: s2.value,
          finalCtx: s2.context,
          finalStatus: s2.status,
          finalOut: s2.output,
        };
      }
    `;

    const pair = await buildXStatePair(src);
    try {
      assertXStateStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledMod.runCallablesAndCan()).toEqual(
        pair.nativeMod.runCallablesAndCan(),
      );
    } finally {
      await pair.cleanup();
    }
  });

  test("Adversarial parity: re-entrant send() in subscribe(), late complete(), single-shot guarded onDone, top-level final exit order, and hierarchical matches({})", async () => {
    const src = `
      import { createMachine, createActor, assign } from "xstate";

      export function runEdgeRuntime() {
        // 1. Re-entrant send inside subscribe must preserve FIFO delivery to all subscribers
        const subTrace: string[] = [];
        const mRe = createMachine({
          id: "re",
          initial: "s0",
          states: {
            s0: { on: { A: "s1" } },
            s1: { on: { B: "s2" } },
            s2: { type: "final" },
          },
        });
        const aRe = createActor(mRe);
        aRe.subscribe((s) => {
          subTrace.push("sub1:" + s.value);
          if (s.value === "s1") aRe.send({ type: "B" });
        });
        aRe.subscribe((s) => {
          subTrace.push("sub2:" + s.value);
        });
        aRe.start();
        aRe.send({ type: "A" });

        // Late subscribe on already-done actor fires complete()
        const lateTrace: string[] = [];
        aRe.subscribe({
          next: (s) => lateTrace.push("next:" + s.status),
          complete: () => lateTrace.push("complete"),
        });

        // 2. Guarded onDone that fails on entry MUST NOT re-fire on a later unrelated event
        const odLog: string[] = [];
        const mOd = createMachine({
          id: "od",
          initial: "p",
          context: { ok: false },
          on: {
            ALLOW: { actions: assign({ ok: true }) },
          },
          states: {
            p: {
              initial: "f",
              states: {
                f: { type: "final" },
              },
              onDone: {
                guard: ({ context }) => context.ok,
                target: "after",
                actions: () => odLog.push("onDone"),
              },
            },
            after: {},
          },
        });
        const aOd = createActor(mOd).start();
        const odSnap0 = aOd.getSnapshot();
        const hierMatches = {
          empty: odSnap0.matches({}),
          pEmpty: odSnap0.matches({ p: {} }),
          p: odSnap0.matches("p"),
          pf: odSnap0.matches({ p: "f" }),
        };
        aOd.send({ type: "ALLOW" });

        // 3. Top-level final state computes output BEFORE running exit on final leaf & root
        const finLog: string[] = [];
        const mFin = createMachine({
          id: "finExit",
          initial: "a",
          context: { n: 1 },
          output: ({ context }) => ({ outN: context.n }),
          exit: [() => finLog.push("exit:root")],
          states: {
            a: { on: { GO: "b" } },
            b: {
              type: "final",
              entry: [
                assign({ n: ({ context }) => context.n + 10 }),
                ({ context }) => finLog.push("entry:b:" + context.n),
              ],
              exit: [
                assign({ n: ({ context }) => context.n + 100 }),
                ({ context }) => finLog.push("exit:b:" + context.n),
              ],
            },
          },
        });
        const aFin = createActor(mFin).start();
        aFin.send({ type: "GO" });
        const sFin = aFin.getSnapshot();

        return {
          subTrace,
          reFinal: aRe.getSnapshot().value,
          lateTrace,
          odValueAfterAllow: aOd.getSnapshot().value,
          odCtxAfterAllow: aOd.getSnapshot().context,
          odLog,
          hierMatches,
          finOutput: sFin.output,
          finCtx: sFin.context,
          finStatus: sFin.status,
          finLog,
        };
      }
    `;

    const pair = await buildXStatePair(src);
    try {
      assertXStateStrippedAndSafe(pair.compiledCode);
      expect(pair.compiledMod.runEdgeRuntime()).toEqual(pair.nativeMod.runEdgeRuntime());
    } finally {
      await pair.cleanup();
    }
  });

  test("Adversarial soundness: exported machine escape, let reassignment, same-name shadowed fallback, context({ spawn }), and __proto__ guard", async () => {
    const src = `
      import { createMachine, createActor } from "xstate";

      // 1. Exported machine MUST fall back to native XState so external native createActor() works!
      export const exportedMachine = createMachine({
        id: "exp",
        initial: "off",
        states: {
          off: { on: { TOGGLE: "on" } },
          on: { on: { TOGGLE: "off" } },
        },
      });

      // 2. Non-const (let) machine MUST fall back so reassignment never causes ABI mismatch
      let mutableMachine = createMachine({
        id: "mut",
        initial: "a",
        states: { a: { on: { GO: "b" } }, b: {} },
      });

      // 3. Same variable name "m" in two scopes: compiled flat FSM vs native parallel fallback!
      export function runCompiledScope() {
        const m = createMachine({
          id: "okScope",
          initial: "x",
          states: { x: { on: { NEXT: "y" } }, y: {} },
        });
        const a = createActor(m).start();
        a.send({ type: "NEXT" });
        return a.getSnapshot().value;
      }

      export function runFallbackScope() {
        const m = createMachine({
          id: "parScope",
          type: "parallel",
          states: {
            r1: { initial: "a", states: { a: { on: { GO: "b" } }, b: {} } },
            r2: { initial: "c", states: { c: {} } },
          },
        });
        const a = createActor(m).start();
        a.send({ type: "GO" });
        return a.getSnapshot().value;
      }

      // 4. context factory destructuring { spawn } MUST fall back safely
      const spawnCtxMachine = createMachine({
        id: "spawnCtx",
        initial: "idle",
        context: ({ spawn }) => ({ hasSpawn: typeof spawn === "function" }),
        states: { idle: {} },
      });

      export function runAllEscapeChecks() {
        const aExp = createActor(exportedMachine).start();
        aExp.send({ type: "TOGGLE" });
        const aMut = createActor(mutableMachine).start();
        aMut.send({ type: "GO" });
        const aSpawn = createActor(spawnCtxMachine).start();
        return {
          exportedHasNativeApi: typeof (exportedMachine as unknown as Record<string, unknown>).provide === "function",
          exportedVal: aExp.getSnapshot().value,
          mutVal: aMut.getSnapshot().value,
          compiledScopeVal: runCompiledScope(),
          fallbackScopeVal: runFallbackScope(),
          spawnCtx: aSpawn.getSnapshot().context,
        };
      }
    `;

    const pair = await buildXStatePair(src, "fallback");
    try {
      expect(pair.compiledMod.runAllEscapeChecks()).toEqual(
        pair.nativeMod.runAllEscapeChecks(),
      );
      if (isPerFileOracle()) {
        // Verify the non-escaping `runCompiledScope` machine WAS still compiled!
        expect(pair.compiledCode).toContain("_makeMachine");
        expect(pair.compiledCode).toContain("_createActor");
      }
    } finally {
      await pair.cleanup();
    }
  });
});
