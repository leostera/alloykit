import { BUNDLE_METRICS, formatRatio, formatValue, RUNTIME_BENCHMARKS } from "./benchmarks";

export type CodeTabId = "lowering" | "hono" | "ts" | "bundler";

const minBundle = BUNDLE_METRICS[0]!;
const wdManaged = RUNTIME_BENCHMARKS.workerd.latency[0]!;
const wdSchema = RUNTIME_BENCHMARKS.workerd.latency[3]!;

export interface CodeExampleTab {
  readonly id: CodeTabId;
  readonly label: string;
  readonly leftTitle: string;
  readonly leftTag: string;
  readonly leftCode: string;
  readonly rightTitle: string;
  readonly rightTag: string;
  readonly rightCode: string;
  readonly footnote: string;
}

export const CODE_EXAMPLES: readonly CodeExampleTab[] = [
  {
    id: "lowering",
    label: "Handler + Schema + Layer",
    leftTitle: "handler.ts",
    leftTag: "You write Effect v4",
    leftCode: `import {
  Effect, Layer, Context,
  ManagedRuntime, Data, Schema,
} from "effect";

class NotFound extends Data.TaggedError("NotFound")<{
  readonly id: string;
}> {}

const Req = Schema.Struct({
  id: Schema.String.check(Schema.isMinLength(1)),
});

class Users extends Context.Service<Users, {
  readonly find: (id: string) =>
    Effect.Effect<{ name: string }, NotFound>;
}>()("Users") {}

const UsersLive = Layer.succeed(Users, {
  find: (id) => id === "u1"
    ? Effect.succeed({ name: "alice" })
    : Effect.fail(new NotFound({ id })),
});

const AppRuntime = ManagedRuntime.make(UsersLive);

const getUser = Effect.fn("getUser")(function* (raw: unknown) {
  const { id } = yield* Schema.decodeUnknownEffect(Req)(raw);
  const users = yield* Users;
  const user = yield* users.find(id);
  return { status: 200, body: user.name };
});

export function handle(raw: unknown) {
  return AppRuntime.runSync(
    getUser(raw).pipe(
      Effect.catchTags({
        NotFound: (e) =>
          Effect.succeed({ status: 404, body: "not_found:" + e.id }),
      }),
      Effect.catch(() =>
        Effect.succeed({ status: 400, body: "bad_request" }),
      ),
    ),
  );
}`,
    rightTitle: "handler.compiled.js",
    rightTag: "AlloyKit ships plain JS",
    rightCode: `import {
  _fail, _schemaFail, _runSync, _isFail, _taggedError,
} from "@alloykit/effect/runtime";

// effect@4.2.1 stripped completely · 0 eval calls
const __ak_fn_getUser = (raw, __ak_env) => {
  if (typeof raw !== "object" || !raw || Array.isArray(raw))
    return _schemaFail("$", "expected object");
  if (!("id" in raw))
    return _schemaFail("$.id", "missing required property");
  const id = raw["id"];
  if (typeof id !== "string" || id.length < 1)
    return _schemaFail("$.id", "expected length >= 1");

  const users = __ak_env["Users"];
  const user = users.find(id);
  if (_isFail(user)) return user;
  return { status: 200, body: user.name };
};

// Isolate-hoisted ManagedRuntime environment (built once)
const __ak_mrt_AppRuntime = (() => {
  let _e;
  return {
    get: () =>
      _e !== undefined ? _e : (_e = {
        Users: {
          find: (id) =>
            id === "u1" ? { name: "alice" } : _fail(new NotFound({ id })),
        },
      }),
  };
})();

class NotFound extends _taggedError("NotFound") {}

export function handle(raw) {
  return _runSync(() => {
    const _r = __ak_fn_getUser(raw, __ak_mrt_AppRuntime.get());
    if (_isFail(_r) && _r.e?._tag === "NotFound") {
      return { status: 404, body: "not_found:" + _r.e.id };
    }
    return _isFail(_r) ? { status: 400, body: "bad_request" } : _r;
  });
}`,
    footnote:
      "Direct output of @alloykit/effect: zero effect runtime in the bundle, zero generator allocations, lazy Error.stack, CSP-safe for workerd.",
  },
  {
    id: "hono",
    label: "Hono + Effect + Schema",
    leftTitle: "worker.ts",
    leftTag: "Hono v5 + Effect v4",
    leftCode: `import { Hono } from "hono";
import { Effect, Exit, Layer, ManagedRuntime, Schema } from "effect";

const OrderInput = Schema.Struct({
  sku: Schema.String.pipe(Schema.check(Schema.isMinLength(1))),
  amount: Schema.Number.pipe(Schema.check(Schema.isGreaterThan(0))),
});

const rt = ManagedRuntime.make(PolicyLive);
const app = new Hono();

app.get("/users/:id", (c) =>
  c.json({ id: c.req.param("id"), q: c.req.query("q") ?? null }),
);

app.post("/orders/:tenant", async (c) => {
  const tenant = c.req.param("tenant");
  const raw = await c.req.json();
  const exit = rt.runSyncExit(
    Effect.gen(function* () {
      const input = yield* Schema.decodeUnknownEffect(OrderInput)(raw);
      const policy = yield* Policy;
      return { tenant, sku: input.sku, total: input.amount + policy.fee };
    }),
  );
  return Exit.isSuccess(exit)
    ? c.json(exit.value, 200)
    : c.json({ error: exit.cause.reasons[0]?._tag ?? "BadRequest" }, 400);
});

export default app;`,
    rightTitle: "worker.compiled.js",
    rightTag: "Both runtimes stripped",
    rightCode: `// hono@5.0.0 AND effect@4.2.1 100% erased · 5.46 KB min (2.20 KB gz)
const JSON_HDR = { "content-type": "application/json; charset=UTF-8" };

export default {
  async fetch(req) {
    const url = req.url;
    const qIdx = url.indexOf("?");
    const path = extractPath(url, qIdx);

    if (req.method === "GET" && path.startsWith("/users/")) {
      const id = path.slice(7);
      if (id && !id.includes("/")) {
        const q = readQueryParam(url, qIdx, "q");
        return new Response(JSON.stringify({ id, q }), { headers: JSON_HDR });
      }
    }

    if (req.method === "POST" && path.startsWith("/orders/")) {
      const tenant = path.slice(8);
      if (tenant && !tenant.includes("/")) {
        const raw = await req.json();
        const res = __ak_orderHandler(tenant, raw, __ak_mrt_rt.get());
        return _isFail(res)
          ? new Response(JSON.stringify({ error: res.e._tag }), { status: 400, headers: JSON_HDR })
          : new Response(JSON.stringify(res), { status: 200, headers: JSON_HDR });
      }
    }

    return new Response("404 Not Found", { status: 404 });
  },
};`,
    footnote:
      "Hono ⋈ Effect ⋈ Schema fusion on workerd: 385.1 KB -> 5.46 KB minified (70.5× smaller), 6,512 KB -> 14 KB OS RSS (465.1× smaller), 1.2–1.5× faster HTTP, 619/619 upstream Hono tests passing.",
  },
  {
    id: "ts",
    label: "Plain TS & comptime()",
    leftTitle: "metrics.ts",
    leftTag: "Plain TypeScript (default-on)",
    leftCode: `import { comptime } from "@alloykit/comptime";

// Evaluated once at bundle time -> static literal, import stripped
export const ALLOWED_ROLES = comptime(() =>
  ["admin", "editor", "viewer"].map((r) => r.toUpperCase()),
);

// Pure curried factory specialized at build time
const makeMinCheck = (min: number) => (x: number) => x >= min;
export const isAdult = makeMinCheck(18);

// Pure array pipeline fused into a single zero-alloc loop
export function sumEvenSquares(nums: number[]): number {
  return nums
    .map((x) => x * x)
    .filter((sq) => sq % 2 === 0)
    .reduce((acc, n) => acc + n, 0);
}`,
    rightTitle: "metrics.compiled.js",
    rightTag: "Zero-alloc loop · 0 eval",
    rightCode: `// @alloykit/comptime completely pruned from the bundle
export const ALLOWED_ROLES = ["ADMIN", "EDITOR", "VIEWER"];

export const isAdult = (x) => x >= 18;

export function sumEvenSquares(nums) {
  // Array.isArray guard preserves custom .map() classes
  if (!Array.isArray(nums)) {
    return nums
      .map((x) => x * x)
      .filter((sq) => sq % 2 === 0)
      .reduce((acc, n) => acc + n, 0);
  }
  let _acc = 0;
  for (let _i = 0; _i < nums.length; _i++) {
    const sq = nums[_i] * nums[_i];
    if (sq % 2 === 0) _acc += sq;
  }
  return _acc;
}`,
    footnote:
      "Enabled by default in Vite, esbuild, and Bun even with zero frameworks (plus standalone @alloykit/comptime). Wave 6 also folds optional chains, IIFEs, dead #private/rest bindings, recursive functions, and function* generators at build time.",
  },
  {
    id: "bundler",
    label: "1-line setup & adapters",
    leftTitle: "vite.config.ts",
    leftTag: "Vite + Cloudflare Workers",
    leftCode: `import { defineConfig } from "vite";
import { cloudflare } from "@cloudflare/vite-plugin";
import { alloykit } from "@alloykit/vite";
import { myDslAdapter } from "./my-dsl-adapter";

export default defineConfig({
  plugins: [
    // Runs @alloykit/ts, standalone @alloykit/hono, and
    // @alloykit/effect on production builds automatically
    alloykit({
      adapters: [myDslAdapter], // optional custom AlloyKitAdapter[]
    }),
    cloudflare(),
  ],
});`,
    rightTitle: "build.ts",
    rightTag: "esbuild & Bun.build",
    rightCode: `// esbuild
import esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";

await esbuild.build({
  entryPoints: ["src/worker.ts"],
  bundle: true,
  format: "esm",
  plugins: [alloykitEsbuild()],
});

// Bun.build (opt out of plain TS pass with { ts: false })
import { alloykitBun } from "@alloykit/bun";

await Bun.build({
  entrypoints: ["src/worker.ts"],
  plugins: [alloykitBun()],
});`,
    footnote:
      "Unified AlloyKitAdapter interface across Vite, esbuild, and Bun. Plain TS, standalone Hono, Effect, and custom DSL adapters compose cleanly.",
  },
];

export interface ArchitectureTab {
  readonly id: string;
  readonly title: string;
  readonly summary: string;
  readonly points: readonly string[];
  readonly traceTitle: string;
  readonly traceLines: readonly { readonly kind: "dim" | "key" | "pass" | "accent" | "code"; readonly text: string }[];
}

export const ARCHITECTURE_TABS: readonly ArchitectureTab[] = [
  {
    id: "tier1",
    title: "Tier 1 runtime erasure",
    summary:
      "Fiber-free handlers compile to a zero-allocation calling convention: success returns unboxed JS values, typed failures return a branded _Fail sentinel without capturing a V8 stack trace, and defects throw on a separate channel.",
    points: [
      "Sync specialization omits async/await when static analysis proves !isAsync.",
      "Dead failure-branch elimination drops _isFail checks and unreachable catch handlers when !canFail.",
      "Three-channel separation keeps Effect.catchAll and catchTags from swallowing defects while ensuring runs on all channels.",
    ],
    traceTitle: "capability inference · processSync",
    traceLines: [
      { kind: "dim", text: "analyze Effect.fn(\"processSync\")" },
      { kind: "key", text: "  isAsync   : false  -> sync fn (no microtasks)" },
      { kind: "key", text: "  canFail   : true   -> _Fail sentinel checks" },
      { kind: "key", text: "  canDie    : false  -> no defect try/catch" },
      { kind: "key", text: "  services  : [Auth, Users] -> __ak_env reads" },
      { kind: "key", text: "  needsFiber: false  -> Tier 1 full erasure" },
      {
        kind: "pass",
        text: `ok: effect runtime stripped (${formatValue(minBundle.native, "kb")} -> ${formatValue(minBundle.compiled, "kb")} minified)`,
      },
    ],
  },
  {
    id: "layers",
    title: "Layers & schemas",
    summary:
      "Static Layer graphs lower to post-order memoized local bindings with monomorphic property reads, while Schema.decodeUnknownEffect slices the live Effect v4 Schema AST at build time into inline validators.",
    points: [
      "Diamond layers build at most once per Effect.provide scope — identical to native Layer memoization.",
      "ManagedRuntime.make hoists the memoized environment once per isolate and reuses it across every request.",
      `Schema validators and private Data.TaggedError classes use zero eval and lazy .stack getters (${formatRatio(wdSchema.ratio, "faster")} schema rejection on workerd).`,
    ],
    traceTitle: "layer DAG + schema fusion · AppLive",
    traceLines: [
      { kind: "dim", text: "resolve Layer.merge(UsersLive, AuthLive)" },
      { kind: "key", text: "  ConfigLive -> memoized once as _L0 (shared diamond root)" },
      { kind: "key", text: "  UsersLive  -> reads _L0, binds __ak_env[\"Users\"]" },
      { kind: "key", text: "  AuthLive   -> reuses _L0, binds __ak_env[\"Auth\"]" },
      { kind: "accent", text: "inline Schema.decodeUnknownEffect(RequestSchema)" },
      { kind: "code", text: "  switch (_v[\"action\"]) { case \"get_user\": ... case \"ping\": ... }" },
      {
        kind: "pass",
        text: `ok: 0 eval · 0 Context hash maps · ${formatValue(wdManaged.compiled, "ns")} ManagedRuntime hit`,
      },
    ],
  },
  {
    id: "hono-fusion",
    title: "Standalone Hono & fusion",
    summary:
      "Adapter #2 (@alloykit/hono) works 100% standalone without Effect — lowering Hono routes, params, query lookups, and middleware into a flat Worker fetch handler — and fuses directly with @alloykit/effect when combined.",
    points: [
      "Standalone: 619/619 upstream honojs/hono@5.0.0 tests (0 Effect imports, 202 apps compiled AOT, 0 regressions).",
      "Fused with Effect + Schema: cuts bundles 70.5× (385.1 KB -> 5.46 KB) and isolate OS RSS 465.1× (6,512 KB -> 14 KB), 1.2–1.5× faster HTTP.",
      "Proven sound in Lean 4 (HonoRouting.lean, 0 sorry) with exact middleware onion order and 404/onError parity.",
    ],
    traceTitle: "cross-library staging · @alloykit/hono",
    traceLines: [
      { kind: "dim", text: "alloykit(@alloykit/ts + @alloykit/hono + @alloykit/effect)" },
      { kind: "key", text: "  routes  : GET /users/:id, POST /orders/:tenant -> flat fetch" },
      { kind: "key", text: "  context : c.req.param + c.req.query + c.json -> scalarized" },
      { kind: "key", text: "  effect  : rt.runSyncExit fused into HTTP 200 / 400 branch" },
      { kind: "pass", text: "  bundle  : 385.08 KB -> 5.46 KB min (70.5x) · 0 eval" },
      { kind: "pass", text: "  rss     : 6,512 KB -> 14 KB / isolate (465.1x smaller)" },
      { kind: "accent", text: "ok: works standalone OR fused · 619/619 hono@5.0.0 tests pass" },
    ],
  },
  {
    id: "ts-adapters",
    title: "Plain TS & 7 adapters",
    summary:
      "All 7 built-in adapters compose in one pass with LLVM-style AIR Target Triples (cloudflare-workerd-v8, oven-bun-jsc, nodejs-node-v8, mozilla-firefox-spidermonkey, oracle-graalvm-graaljs, generic-es-any) — up to 102.1× faster on plain TS — plus custom AlloyKitAdapter[] plugins.",
    points: [
      "OCaml Flambda + TRMC + ReScript + AIR cross-engine codegen: target-driven O(1) dispatch, no-delete Schema strip, ts:preAwaitDrop NLL, hoisted TextEncoder, Perceus buffer reclamation, self-TCO & TRMC [@tail_mod_cons], and chained ECMA-426 Source Maps V3.",
      "Standalone @alloykit/comptime, Standard Schema v1 (~standard + Effect Schema.toStandardSchemaV1), Hono sValidator/zValidator/vValidator + c.req.valid() fusion, tRPC .input()/.output() fusion, and 0 ms build-time JSON Schema folding.",
      "Lean 4 & Spock run strictly offline in AlloyKit's own repo to verify our compiler's rewrite rules — user builds run only pure TypeScript inside Vite, esbuild, or Bun with zero Lean dependency.",
    ],
    traceTitle: "offline compiler verification · main (7,422+ checks)",
    traceLines: [
      { kind: "dim", text: "offline formal & upstream oracle suite · 12 packages (zero Lean in user builds)" },
      { kind: "pass", text: "  pass  Effect-TS/effect@4.2.1 + 3 repos     4,133 / 4,133" },
      { kind: "pass", text: "  pass  honojs/hono@5.0.0 (19 suites, AOT)     619 / 619" },
      { kind: "pass", text: "  pass  Local oracle + fuzz (88/88 suites)   2,670+ / 2,670+" },
      { kind: "pass", text: "  pass  CF Workflows (22 Vite 8 Workers)     2,850+ / 0 regr." },
      { kind: "pass", text: "  pass  Lean 4.36.0 (offline) & Spock        11/11 · 232/232" },
      { kind: "accent", text: "total   7,422+ core checks · 2,850+ CF Workflows · 0 semguard errors" },
    ],
  },
];


