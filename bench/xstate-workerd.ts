/**
 * Real Cloudflare `workerd` V8 5-metric benchmark for @alloykit/xstate:
 * compares native `xstate@5` vs `@alloykit/xstate` compiled flat FSM bundles
 * across all 5 core metrics:
 *   1. Correctness (snapshot + context + status parity inside workerd V8)
 *   2. Bundle size (minified + gzipped, zero eval, xstate stripped 100%)
 *   3. Transition latency (ns/op: flat FSM, guarded+assign, hierarchical+always)
 *   4. Memory footprint (OS RSS delta / isolate)
 *   5. Cold isolate startup time (ms / isolate)
 */

import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { spawn, type ChildProcess } from "node:child_process";
import * as net from "node:net";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import { xstateAdapter } from "../packages/alloykit-xstate/src/index.js";

const REPO_ROOT = resolve(import.meta.dir, "..");
const XSTATE_NODE_MODULES = resolve(REPO_ROOT, ".cache/upstream/xstate/node_modules");
const XSTATE_RUNTIME = resolve(REPO_ROOT, "packages/alloykit-xstate/src/runtime.ts");
const WORKERD_BIN =
  "/opt/homebrew/Cellar/wrangler/4.148.0/libexec/lib/node_modules/wrangler/node_modules/@cloudflare/workerd-darwin-arm64/bin/workerd";

const XSTATE_BENCH_SRC = `
import { setup, createMachine, createActor, assign, and, not } from "xstate";

// 1. Flat zero-allocation FSM (traffic light)
const trafficMachine = createMachine({
  id: "traffic",
  initial: "green",
  states: {
    green: { on: { NEXT: "yellow" } },
    yellow: { on: { NEXT: "red" } },
    red: { on: { NEXT: "green" } },
  },
});

// 2. Guarded + assign counter FSM
const counterMachine = setup({
  guards: {
    belowLimit: ({ context }, params: { max: number }) => context.count < params.max,
    isPositive: ({ context }) => context.count > 0,
  },
  actions: {
    inc: assign({ count: ({ context, event }) => context.count + (event.delta ?? 1) }),
    dec: assign({ count: ({ context }) => context.count - 1 }),
    reset: assign({ count: 0 }),
  },
}).createMachine({
  id: "counter",
  initial: "active",
  context: { count: 0 },
  states: {
    active: {
      on: {
        INC: [
          { guard: { type: "belowLimit", params: { max: 100 } }, actions: "inc" },
          { actions: "reset" },
        ],
        DEC: { guard: "isPositive", actions: "dec" },
      },
    },
  },
});

// 3. Hierarchical + guarded + always + onDone workflow statechart
const workflowMachine = setup({
  guards: {
    canSubmit: ({ context }) => context.items > 0 && context.total <= 1000,
    needsReview: ({ context }) => context.items > 0 && context.total > 1000,
    notBlocked: ({ context }) => !context.blocked,
  },
  actions: {
    addItem: assign({
      items: ({ context }) => context.items + 1,
      total: ({ context, event }) => context.total + (event.price ?? 100),
    }),
    bumpRetries: assign({ retries: ({ context }) => context.retries + 1 }),
    clear: assign({ items: 0, total: 0, retries: 0 }),
  },
}).createMachine({
  id: "workflow",
  initial: "cart",
  context: { items: 0, total: 0, retries: 0, blocked: false },
  states: {
    cart: {
      on: {
        ADD: { actions: "addItem" },
        SUBMIT: [
          { guard: and(["canSubmit", "notBlocked"]), target: "checkout.express" },
          { guard: and(["needsReview", not(({ context }) => context.blocked)]), target: "checkout.review" },
        ],
      },
    },
    checkout: {
      initial: "express",
      on: {
        ABORT: { target: "cart", actions: "clear" },
      },
      states: {
        express: {
          on: {
            CONFIRM: "paid",
            RETRY: { target: "review", actions: "bumpRetries" },
          },
        },
        review: {
          always: {
            guard: ({ context }) => context.retries >= 2,
            target: "#workflow.cart",
            actions: "clear",
          },
          on: {
            APPROVE: "paid",
            RETRY: { actions: "bumpRetries" },
          },
        },
        paid: { type: "final" },
      },
      onDone: { target: "cart", actions: "clear" },
    },
  },
});

export function createActors() {
  return {
    traffic: createActor(trafficMachine).start(),
    counter: createActor(counterMachine).start(),
    workflow: createActor(workflowMachine).start(),
  };
}
`;

function getFreePort(): Promise<number> {
  return new Promise((res, rej) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (typeof addr === "object" && addr) {
        const p = addr.port;
        srv.close(() => res(p));
      } else rej(new Error("no port"));
    });
  });
}

function getRssKb(pid: number): number {
  const proc = Bun.spawnSync(["ps", "-o", "rss=", "-p", String(pid)]);
  return Number(new TextDecoder().decode(proc.stdout).trim()) || 0;
}

async function waitForHttp(url: string, timeoutMs = 15000): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const r = await fetch(url);
      if (r.ok) return;
    } catch {
      // workerd booting
    }
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function runWorkerdPerf(bundleCode: string, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-xstate-wd-${label}-`));
  const port = await getFreePort();
  writeFileSync(join(dir, "app.mjs"), bundleCode);

  const driver = `
import { createActors } from "./app.mjs";

const EV_NEXT = { type: "NEXT" };
const EV_INC = { type: "INC", delta: 3 };
const EV_DEC = { type: "DEC" };
const EV_ADD = { type: "ADD", price: 150 };
const EV_SUBMIT = { type: "SUBMIT" };
const EV_RETRY = { type: "RETRY" };
const EV_APPROVE = { type: "APPROVE" };

function benchSync(fn, chunk) {
  for (let i = 0; i < 2000; i++) fn();
  let iters = 0;
  const t0 = Date.now();
  let dt = 0;
  while (dt < 120) {
    for (let i = 0; i < chunk; i++) fn();
    iters += chunk;
    dt = Date.now() - t0;
  }
  return Number(((dt * 1e6) / iters).toFixed(1));
}

export default {
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/verify") {
      const { traffic, counter, workflow } = createActors();
      traffic.send(EV_NEXT);
      traffic.send(EV_NEXT);
      for (let i = 0; i < 40; i++) counter.send(EV_INC);
      counter.send(EV_DEC);
      workflow.send(EV_ADD);
      workflow.send(EV_SUBMIT);
      workflow.send(EV_RETRY);
      const midVal = workflow.getSnapshot().value;
      workflow.send(EV_APPROVE);
      return Response.json({
        traffic: traffic.getSnapshot().value,
        counter: counter.getSnapshot().context,
        workflowMid: midVal,
        workflowEnd: workflow.getSnapshot().value,
        workflowCtx: workflow.getSnapshot().context,
      });
    }
    if (u.pathname === "/bench") {
      const { traffic, counter, workflow } = createActors();
      const flatTransitionNs = benchSync(() => {
        traffic.send(EV_NEXT);
      }, 2000);
      const guardedAssignNs = benchSync(() => {
        counter.send(EV_INC);
      }, 1000);
      const hierarchicalCycleNs = benchSync(() => {
        workflow.send(EV_ADD);
        workflow.send(EV_SUBMIT);
        workflow.send(EV_RETRY);
        workflow.send(EV_APPROVE);
      }, 500);
      return Response.json({
        flatTransitionNs,
        guardedAssignNs,
        hierarchicalCycleNs,
      });
    }
    return new Response("not found", { status: 404 });
  }
};
`;

  writeFileSync(join(dir, "driver.mjs"), driver);
  writeFileSync(
    join(dir, "config.capnp"),
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "main", worker = .mainWorker) ],
  sockets = [ (name = "http", address = "127.0.0.1:${port}", http = (), service = "main") ]
);
const mainWorker :Workerd.Worker = (
  modules = [
    (name = "driver.mjs", esModule = embed "driver.mjs"),
    (name = "app.mjs", esModule = embed "app.mjs"),
  ],
  compatibilityDate = "2025-01-01",
);
`,
  );

  const proc: ChildProcess = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], {
    stdio: "ignore",
  });
  try {
    await waitForHttp(`http://127.0.0.1:${port}/ping`);
    const verify = await (await fetch(`http://127.0.0.1:${port}/verify`)).json();
    const benchRes = (await (await fetch(`http://127.0.0.1:${port}/bench`)).json()) as Record<
      string,
      number
    >;
    return { verify, benchRes };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function measureIsolateFootprint(bundleCode: string | null, count: number, label: string) {
  const dir = mkdtempSync(join(tmpdir(), `ak-xstate-iso-${label}-`));
  const port = await getFreePort();
  if (bundleCode !== null) writeFileSync(join(dir, "app.mjs"), bundleCode);

  const services: string[] = [];
  const workers: string[] = [];
  for (let i = 0; i < count; i++) {
    const wSrc =
      bundleCode === null
        ? `export default { fetch() { return new Response("ok"); } };`
        : `import { createActors } from "./app.mjs";
           const a = createActors();
           export default { fetch() { a.traffic.send({ type: "NEXT" }); return new Response(String(a.traffic.getSnapshot().value)); } };`;
    writeFileSync(join(dir, `w${i}.mjs`), wSrc);
    services.push(`(name = "w${i}", worker = .worker${i})`);
    workers.push(`const worker${i} :Workerd.Worker = (
  modules = [
    (name = "w${i}.mjs", esModule = embed "w${i}.mjs"),
    ${bundleCode !== null ? '(name = "app.mjs", esModule = embed "app.mjs"),' : ""}
  ],
  compatibilityDate = "2025-01-01",
);`);
  }

  const router = `
export default {
  async fetch(req, env) {
    const u = new URL(req.url);
    if (u.pathname === "/ping") return new Response("ok");
    if (u.pathname === "/boot-all") {
      const t0 = Date.now();
      for (let i = 0; i < ${count}; i++) {
        await env["W" + i].fetch("http://localhost/");
      }
      return Response.json({ totalMs: Date.now() - t0 });
    }
    return new Response("ok");
  }
};
`;
  writeFileSync(join(dir, "router.mjs"), router);
  const bindings = Array.from({ length: count }, (_, i) => `(name = "W${i}", service = "w${i}")`).join(", ");
  writeFileSync(
    join(dir, "config.capnp"),
    `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [ (name = "router", worker = .routerWorker), ${services.join(", ")} ],
  sockets = [ (name = "http", address = "127.0.0.1:${port}", http = (), service = "router") ]
);
const routerWorker :Workerd.Worker = (
  modules = [ (name = "router.mjs", esModule = embed "router.mjs") ],
  bindings = [ ${bindings} ],
  compatibilityDate = "2025-01-01",
);
${workers.join("\n")}
`,
  );

  const proc = spawn(WORKERD_BIN, ["serve", join(dir, "config.capnp")], { stdio: "ignore" });
  try {
    await waitForHttp(`http://127.0.0.1:${port}/ping`);
    const { totalMs } = (await (await fetch(`http://127.0.0.1:${port}/boot-all`)).json()) as {
      totalMs: number;
    };
    const rssKb = getRssKb(proc.pid!);
    return { bootPerIsoMs: totalMs / count, rssKb };
  } finally {
    proc.kill("SIGKILL");
    rmSync(dir, { recursive: true, force: true });
  }
}

async function main() {
  const dir = mkdtempSync(join(tmpdir(), "ak-xstate-build-"));
  const entry = join(dir, "machines.ts");
  writeFileSync(entry, XSTATE_BENCH_SRC);

  const nodePaths = [XSTATE_NODE_MODULES, join(REPO_ROOT, "node_modules")];

  const [nativeRes, compiledRes] = await Promise.all([
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      minify: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      nodePaths,
      write: false,
    }),
    esbuild.build({
      entryPoints: [entry],
      bundle: true,
      minify: true,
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
          onUnsupported: "error",
          adapters: [xstateAdapter()],
        }),
      ],
    }),
  ]);
  rmSync(dir, { recursive: true, force: true });

  const nativeCode = nativeRes.outputFiles![0]!.text;
  const compiledCode = compiledRes.outputFiles![0]!.text;

  const nativeMinKb = Number((Buffer.byteLength(nativeCode) / 1024).toFixed(2));
  const compiledMinKb = Number((Buffer.byteLength(compiledCode) / 1024).toFixed(2));
  const nativeGzKb = Number((gzipSync(nativeCode).byteLength / 1024).toFixed(2));
  const compiledGzKb = Number((gzipSync(compiledCode).byteLength / 1024).toFixed(2));

  const zeroEval = !/\beval\s*\(|\bnew\s+Function\b/.test(compiledCode);
  const xstateStripped = !/StateNode|StateMachine|findLeastCommonAncestor/.test(compiledCode);

  const nativePerf = await runWorkerdPerf(nativeCode, "native");
  const compiledPerf = await runWorkerdPerf(compiledCode, "compiled");

  if (JSON.stringify(nativePerf.verify) !== JSON.stringify(compiledPerf.verify)) {
    throw new Error(
      `Parity mismatch!\nNative: ${JSON.stringify(nativePerf.verify)}\nCompiled: ${JSON.stringify(compiledPerf.verify)}`,
    );
  }

  const ISO_COUNT = 20;
  const emptyIso = await measureIsolateFootprint(null, ISO_COUNT, "empty");
  const nativeIso = await measureIsolateFootprint(nativeCode, ISO_COUNT, "native");
  const compiledIso = await measureIsolateFootprint(compiledCode, ISO_COUNT, "compiled");

  const report = {
    benchmark: "XState v5.33.5 -> @alloykit/xstate (flat integer-tagged FSM)",
    runtime: "Cloudflare workerd (V8)",
    parityVerified: true,
    zeroEval,
    xstateStripped,
    bundle: {
      nativeMinKb,
      compiledMinKb,
      minRatio: Number((nativeMinKb / compiledMinKb).toFixed(1)),
      nativeGzKb,
      compiledGzKb,
      gzRatio: Number((nativeGzKb / compiledGzKb).toFixed(1)),
    },
    latencyNs: Object.fromEntries(
      Object.keys(nativePerf.benchRes).map((k) => {
        const n = nativePerf.benchRes[k]!;
        const c = compiledPerf.benchRes[k]!;
        return [k, { native: n, compiled: c, speedup: Number((n / Math.max(c, 0.1)).toFixed(1)) }];
      }),
    ),
    isolateMemoryAndBoot: {
      rssDeltaPerIsoKb: {
        native: Math.max(1, Math.round((nativeIso.rssKb - emptyIso.rssKb) / ISO_COUNT)),
        compiled: Math.max(1, Math.round((compiledIso.rssKb - emptyIso.rssKb) / ISO_COUNT)),
      },
      coldBootDeltaPerIsoMs: {
        native: Number(Math.max(0.01, nativeIso.bootPerIsoMs - emptyIso.bootPerIsoMs).toFixed(2)),
        compiled: Number(Math.max(0.01, compiledIso.bootPerIsoMs - emptyIso.bootPerIsoMs).toFixed(2)),
      },
    },
  };

  mkdirSync(join(REPO_ROOT, "bench/results"), { recursive: true });
  writeFileSync(
    join(REPO_ROOT, "bench/results/xstate-workerd.json"),
    JSON.stringify(report, null, 2) + "\n",
  );
  console.log(JSON.stringify(report, null, 2));
}

main();
