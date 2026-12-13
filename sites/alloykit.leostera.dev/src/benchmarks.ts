import rawDrizzle from "../../../bench/results/drizzle-workerd.json";
import rawGeneric from "../../../bench/results/generic-multi-runtime.json";
import rawHono from "../../../bench/results/hono-effect-workerd.json";
import rawData from "../../../bench/results/multi-runtime.json";
import rawSchema from "../../../bench/results/schema-workerd.json";
import rawTargetWorkerd from "../../../bench/results/target-workerd.json";
import rawTrpc from "../../../bench/results/trpc-workerd.json";
import rawXstate from "../../../bench/results/xstate-workerd.json";

export type BundlerId = "vite" | "esbuild" | "bun" | "rolldown" | "wrangler";
export type RuntimeId =
  | "workerd"
  | "hono"
  | "honoZod"
  | "schema"
  | "drizzle"
  | "xstate"
  | "trpc"
  | "ts"
  | "tsNode"
  | "tsBun"
  | "node"
  | "bun";
export type MetricUnit = "kb" | "ms" | "ns";

export interface BundlerMeta {
  readonly id: BundlerId;
  readonly label: string;
  readonly pkg: string;
  readonly fnName: string;
  readonly configFile: string;
  readonly snippet: string;
}

export const BUNDLER_ORDER: readonly BundlerId[] = [
  "vite",
  "esbuild",
  "bun",
  "rolldown",
  "wrangler",
];

export const BUNDLER_META: Record<BundlerId, BundlerMeta> = {
  vite: {
    id: "vite",
    label: "Vite",
    pkg: "@alloykit/vite",
    fnName: "alloykit",
    configFile: "vite.config.ts",
    snippet: "plugins: [alloykit()]",
  },
  esbuild: {
    id: "esbuild",
    label: "esbuild",
    pkg: "@alloykit/esbuild",
    fnName: "alloykitEsbuild",
    configFile: "build.ts",
    snippet: "plugins: [alloykitEsbuild()]",
  },
  bun: {
    id: "bun",
    label: "Bun",
    pkg: "@alloykit/bun",
    fnName: "alloykitBun",
    configFile: "build.ts",
    snippet: "plugins: [alloykitBun()]",
  },
  rolldown: {
    id: "rolldown",
    label: "Rolldown",
    pkg: "@alloykit/rolldown",
    fnName: "alloykitRolldown",
    configFile: "rolldown.config.ts",
    snippet: "plugins: [alloykitRolldown()]",
  },
  wrangler: {
    id: "wrangler",
    label: "Wrangler",
    pkg: "@alloykit/wrangler",
    fnName: "alloykit-wrangler",
    configFile: "wrangler.jsonc",
    snippet: '"build": { "command": "alloykit-wrangler" }',
  },
};

export function formatInstallCommand(bundler: BundlerId): string {
  return `bun add -D ${BUNDLER_META[bundler].pkg}`;
}

export interface MetricRow {
  readonly id: string;
  readonly label: string;
  readonly native: number;
  readonly compiled: number;
  readonly ratio: number;
  readonly unit: MetricUnit;
  readonly verb: "smaller" | "faster";
}

export interface RuntimeBenchmarks {
  readonly id: RuntimeId;
  readonly label: string;
  readonly engine: string;
  readonly nativeSeriesLabel: string;
  readonly bundleSubtitle: string;
  readonly latencySubtitle: string;
  readonly sourceFile: string;
  readonly bundle: readonly MetricRow[];
  readonly memory: readonly MetricRow[];
  readonly latency: readonly MetricRow[];
}

export const BENCH_META = {
  effectVersion: rawData.effectVersion,
  honoVersion: "5.0.0",
  drizzleVersion: "0.45.4",
  xstateVersion: "5.33.5",
  trpcVersion: "11.36.9",
  cpu: rawData.machine.cpu,
  platform: `${rawData.machine.platform}/${rawData.machine.arch}`,
  hasEval: rawData.bundle.hasEval,
  effectStripped: rawData.bundle.effectStripped,
} as const;

export const BUNDLE_METRICS: readonly MetricRow[] = [
  {
    id: "minified",
    label: "Minified bundle",
    native: rawData.bundle.nativeMinBytes / 1024,
    compiled: rawData.bundle.compiledMinBytes / 1024,
    ratio: rawData.bundle.minRatio,
    unit: "kb",
    verb: "smaller",
  },
  {
    id: "gzipped",
    label: "Gzipped bundle",
    native: rawData.bundle.nativeGzBytes / 1024,
    compiled: rawData.bundle.compiledGzBytes / 1024,
    ratio: rawData.bundle.gzRatio,
    unit: "kb",
    verb: "smaller",
  },
];

export const HONO_BUNDLE_METRICS: readonly MetricRow[] = [
  {
    id: "hono-minified",
    label: "Minified bundle",
    native: rawHono.bundle.nativeMinKb,
    compiled: rawHono.bundle.compiledMinKb,
    ratio: rawHono.bundle.minRatio,
    unit: "kb",
    verb: "smaller",
  },
  {
    id: "hono-gzipped",
    label: "Gzipped bundle",
    native: rawHono.bundle.nativeGzKb,
    compiled: rawHono.bundle.compiledGzKb,
    ratio: rawHono.bundle.gzRatio,
    unit: "kb",
    verb: "smaller",
  },
];

const honoRssRatio =
  Math.round(
    (rawHono.isolateMemoryAndBoot.rssDeltaPerIsoKb.native /
      rawHono.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled) *
      10,
  ) / 10;

const honoBootRatio =
  Math.round(
    (rawHono.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native /
      rawHono.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled) *
      10,
  ) / 10;

export const TRPC_BUNDLE_METRICS: readonly MetricRow[] = [
  {
    id: "trpc-minified",
    label: "Minified bundle",
    native: rawTrpc.bundle.nativeMinKb,
    compiled: rawTrpc.bundle.compiledMinKb,
    ratio: rawTrpc.bundle.minRatio,
    unit: "kb",
    verb: "smaller",
  },
  {
    id: "trpc-gzipped",
    label: "Gzipped bundle",
    native: rawTrpc.bundle.nativeGzKb,
    compiled: rawTrpc.bundle.compiledGzKb,
    ratio: rawTrpc.bundle.gzRatio,
    unit: "kb",
    verb: "smaller",
  },
];

const trpcRssRatio =
  Math.round(
    (rawTrpc.isolateMemoryAndBoot.rssDeltaPerIsoKb.native /
      rawTrpc.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled) *
      10,
  ) / 10;

const trpcBootRatio =
  Math.round(
    (rawTrpc.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native /
      rawTrpc.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled) *
      10,
  ) / 10;

export const XSTATE_BUNDLE_METRICS: readonly MetricRow[] = [
  {
    id: "xstate-minified",
    label: "Minified bundle",
    native: rawXstate.bundle.nativeMinKb,
    compiled: rawXstate.bundle.compiledMinKb,
    ratio: rawXstate.bundle.minRatio,
    unit: "kb",
    verb: "smaller",
  },
  {
    id: "xstate-gzipped",
    label: "Gzipped bundle",
    native: rawXstate.bundle.nativeGzKb,
    compiled: rawXstate.bundle.compiledGzKb,
    ratio: rawXstate.bundle.gzRatio,
    unit: "kb",
    verb: "smaller",
  },
];

const xstateRssRatio =
  Math.round(
    (rawXstate.isolateMemoryAndBoot.rssDeltaPerIsoKb.native /
      rawXstate.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled) *
      10,
  ) / 10;

const xstateBootRatio =
  Math.round(
    (rawXstate.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native /
      rawXstate.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled) *
      10,
  ) / 10;

export const DRIZZLE_BUNDLE_METRICS: readonly MetricRow[] = [
  {
    id: "drizzle-minified",
    label: "Minified bundle",
    native: rawDrizzle.bundle.nativeMinKb,
    compiled: rawDrizzle.bundle.compiledMinKb,
    ratio: rawDrizzle.bundle.minRatio,
    unit: "kb",
    verb: "smaller",
  },
  {
    id: "drizzle-gzipped",
    label: "Gzipped bundle",
    native: rawDrizzle.bundle.nativeGzKb,
    compiled: rawDrizzle.bundle.compiledGzKb,
    ratio: rawDrizzle.bundle.gzRatio,
    unit: "kb",
    verb: "smaller",
  },
];

const drizzleRssRatio =
  Math.round(
    (rawDrizzle.isolateMemoryAndBoot.rssDeltaPerIsoKb.native /
      rawDrizzle.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled) *
      10,
  ) / 10;

const drizzleBootRatio =
  Math.round(
    (rawDrizzle.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native /
      rawDrizzle.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled) *
      10,
  ) / 10;

const zodBench = rawSchema.results.find((r) => r.frontend.startsWith("Zod"))!;
const valibotBench = rawSchema.results.find((r) => r.frontend.startsWith("Valibot"))!;
const arktypeBench = rawSchema.results.find((r) => r.frontend.startsWith("ArkType"))!;
const yupBench = rawSchema.results.find((r) => r.frontend.startsWith("Yup"))!;

const round1 = (n: number) => Math.round(n * 10) / 10;

export const SCHEMA_BUNDLE_METRICS: readonly MetricRow[] = [
  {
    id: "zod-minified",
    label: "Zod v4 minified bundle",
    native: zodBench.bundle.nativeMinKb,
    compiled: zodBench.bundle.compiledMinKb,
    ratio: round1(zodBench.bundle.nativeMinKb / zodBench.bundle.compiledMinKb),
    unit: "kb",
    verb: "smaller",
  },
  {
    id: "zod-gzipped",
    label: "Zod v4 gzipped bundle",
    native: zodBench.bundle.nativeGzKb,
    compiled: zodBench.bundle.compiledGzKb,
    ratio: round1(zodBench.bundle.nativeGzKb / zodBench.bundle.compiledGzKb),
    unit: "kb",
    verb: "smaller",
  },
];

export const RUNTIME_ORDER: readonly RuntimeId[] = [
  "workerd",
  "hono",
  "schema",
  "drizzle",
  "xstate",
  "trpc",
  "ts",
  "node",
  "bun",
];

const twE2e = rawTargetWorkerd.suiteC_e2e_hono_zod;
const twJsg = rawTargetWorkerd.suiteA_jsg_primitives.benchmarks;
const twDispatch128 = rawTargetWorkerd.suiteA2_dynamic_pathname_dispatch.routes_128;

export const TARGET_WORKERD_SUMMARY = {
  e2eNativeKb: Math.round((twE2e.native.bytes / 1024) * 100) / 100,
  e2eCompiledKb: Math.round((twE2e.compiled.bytes / 1024) * 100) / 100,
  e2eSizeReductionPct: twE2e.speedups.sizeReductionPct,
  e2eGzipReductionPct: twE2e.speedups.gzipReductionPct,
  e2eNativeHeapKb: twE2e.native.heapKb,
  e2eCompiledHeapKb: twE2e.compiled.heapKb,
  e2eHeapReductionPct: twE2e.speedups.heapReductionPct,
  e2eStaticGetRatio: twE2e.speedups.staticGet,
  e2eParamGetRatio: twE2e.speedups.paramGet,
  e2eNotFoundRatio: twE2e.speedups.notFound,
  e2ePostValidRatio: twE2e.speedups.postValid,
  cloneSpeedup: twJsg.objectClone.speedup,
  urlCanParseSpeedup: twJsg.urlCanParse.speedup,
  subarraySpeedup: twJsg.byteView32KiB.speedup,
  pathnameSpeedup: twJsg.urlPathname.speedup,
  dispatch128Speedup: twDispatch128.nullVsIfSpeedup,
  parityChecks: rawTargetWorkerd.suiteA_jsg_primitives.parityChecks,
} as const;

export const RUNTIME_BENCHMARKS: Record<RuntimeId, RuntimeBenchmarks> = {
  honoZod: {
    id: "honoZod",
    label: "Hono + Zod · alloyc",
    engine: "Cloudflare workerd (V8) · Rust alloyc",
    nativeSeriesLabel: "hono+zod",
    bundleSubtitle: "Real hono@5.0.0 + zod@4.6.7 E2E · both runtimes 100% stripped",
    latencySubtitle: "Live workerd E2E routes + JSG boundary primitives · lower is better",
    sourceFile: "bench/results/target-workerd.json",
    bundle: [
      {
        id: "hz-min",
        label: "Minified bundle",
        native: Math.round((twE2e.native.bytes / 1024) * 100) / 100,
        compiled: Math.round((twE2e.compiled.bytes / 1024) * 100) / 100,
        ratio: Math.round((twE2e.native.bytes / twE2e.compiled.bytes) * 10) / 10,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "hz-gz",
        label: "Gzipped bundle",
        native: Math.round((twE2e.native.gzipBytes / 1024) * 100) / 100,
        compiled: Math.round((twE2e.compiled.gzipBytes / 1024) * 100) / 100,
        ratio: Math.round((twE2e.native.gzipBytes / twE2e.compiled.gzipBytes) * 10) / 10,
        unit: "kb",
        verb: "smaller",
      },
    ],
    memory: [
      {
        id: "hz-heap",
        label: "Isolate V8 heap",
        native: twE2e.native.heapKb,
        compiled: twE2e.compiled.heapKb,
        ratio: Math.round((twE2e.native.heapKb / twE2e.compiled.heapKb) * 10) / 10,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "hz-boot-16",
        label: "16-isolate cold boot",
        native: rawTargetWorkerd.suiteB_cold_start_16iso.empty.boot16Ms,
        compiled: rawTargetWorkerd.suiteB_cold_start_16iso.hoistedJsgPrealloc.boot16Ms,
        ratio:
          Math.round(
            (rawTargetWorkerd.suiteB_cold_start_16iso.empty.boot16Ms /
              rawTargetWorkerd.suiteB_cold_start_16iso.hoistedJsgPrealloc.boot16Ms) *
              10,
          ) / 10,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "hz-static-get",
        label: "E2E static GET",
        native: twE2e.native.latency.staticGet.p50Ns,
        compiled: twE2e.compiled.latency.staticGet.p50Ns,
        ratio: twE2e.speedups.staticGet,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "hz-param-get",
        label: "E2E param GET",
        native: twE2e.native.latency.paramGet.p50Ns,
        compiled: twE2e.compiled.latency.paramGet.p50Ns,
        ratio: twE2e.speedups.paramGet,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "hz-not-found",
        label: "E2E 404 Not Found",
        native: twE2e.native.latency.notFound.p50Ns,
        compiled: twE2e.compiled.latency.notFound.p50Ns,
        ratio: twE2e.speedups.notFound,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "hz-post-valid",
        label: "E2E POST + Zod validate",
        native: twE2e.native.latency.postValid.p50Ns,
        compiled: twE2e.compiled.latency.postValid.p50Ns,
        ratio: twE2e.speedups.postValid,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "jsg-clone",
        label: "JSG monomorphic clone",
        native: twJsg.objectClone.structuredClone.p50Ns,
        compiled: twJsg.objectClone.monomorphicLiteral.p50Ns,
        ratio: twJsg.objectClone.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "jsg-url-can-parse",
        label: "JSG URL.canParse",
        native: twJsg.urlCanParse.tryNewUrl.p50Ns,
        compiled: twJsg.urlCanParse.nativeUrlCanParse.p50Ns,
        ratio: twJsg.urlCanParse.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "jsg-subarray",
        label: "JSG zero-copy subarray (32 KiB)",
        native: twJsg.byteView32KiB.uint8SliceCopy.p50Ns,
        compiled: twJsg.byteView32KiB.uint8SubarrayZeroCopy.p50Ns,
        ratio: twJsg.byteView32KiB.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "jsg-dispatch-128",
        label: "128-route NullProtoIntSwitch",
        native: twDispatch128.ifChainNetNs,
        compiled: twDispatch128.nullProtoNetNs,
        ratio: twDispatch128.nullVsIfSpeedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "jsg-pathname",
        label: "Zero-alloc URL pathname",
        native: twJsg.urlPathname.newUrlPathname.p50Ns,
        compiled: twJsg.urlPathname.zeroAllocSlice.p50Ns,
        ratio: twJsg.urlPathname.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "jsg-streams",
        label: "IdentityTransformStream (64 KiB)",
        native: twJsg.streams64KiB.standardTransformStream.p50Ns,
        compiled: twJsg.streams64KiB.identityTransformStream.p50Ns,
        ratio: twJsg.streams64KiB.identityVsStandardSpeedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  workerd: {
    id: "workerd",
    label: "workerd",
    engine: "Cloudflare V8 isolate",
    nativeSeriesLabel: "effect",
    bundleSubtitle: "Same across runtimes · effect stripped",
    latencySubtitle: "Nanoseconds per operation · lower is better",
    sourceFile: "bench/effect-worker-app.ts",
    bundle: BUNDLE_METRICS,
    memory: [
      {
        id: "cold-heap",
        label: "Cold V8 heap Δ",
        native: rawData.runtimes.workerd.coldHeapDeltaKb.native,
        compiled: rawData.runtimes.workerd.coldHeapDeltaKb.compiled,
        ratio: rawData.runtimes.workerd.coldHeapDeltaKb.ratio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "rss-delta",
        label: "OS RSS Δ / isolate",
        native: rawData.runtimes.workerd.rssDeltaPerIsolateKb.native,
        compiled: rawData.runtimes.workerd.rssDeltaPerIsolateKb.compiled,
        ratio: rawData.runtimes.workerd.rssDeltaPerIsolateKb.ratio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "cold-boot",
        label: "Isolate cold boot Δ",
        native: rawData.runtimes.workerd.coldBootDeltaPerIsolateMs.native,
        compiled: rawData.runtimes.workerd.coldBootDeltaPerIsolateMs.compiled,
        ratio: rawData.runtimes.workerd.coldBootDeltaPerIsolateMs.speedup,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "managed-valid",
        label: "ManagedRuntime valid",
        native: rawData.runtimes.workerd.managedValid.native,
        compiled: rawData.runtimes.workerd.managedValid.compiled,
        ratio: rawData.runtimes.workerd.managedValid.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "provide-valid",
        label: "Effect.provide valid",
        native: rawData.runtimes.workerd.valid.native,
        compiled: rawData.runtimes.workerd.valid.compiled,
        ratio: rawData.runtimes.workerd.valid.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "typed-err",
        label: "Typed error (NotFound)",
        native: rawData.runtimes.workerd.typedErr.native,
        compiled: rawData.runtimes.workerd.typedErr.compiled,
        ratio: rawData.runtimes.workerd.typedErr.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "schema-reject",
        label: "Schema reject",
        native: rawData.runtimes.workerd.schemaReject.native,
        compiled: rawData.runtimes.workerd.schemaReject.compiled,
        ratio: rawData.runtimes.workerd.schemaReject.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "async-valid",
        label: "Async Promise",
        native: rawData.runtimes.workerd.asyncValid.native,
        compiled: rawData.runtimes.workerd.asyncValid.compiled,
        ratio: rawData.runtimes.workerd.asyncValid.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  hono: {
    id: "hono",
    label: "Hono + Effect",
    engine: "Cloudflare V8 isolate · hono@5.0.0 + effect@4.2.1",
    nativeSeriesLabel: "native",
    bundleSubtitle: "Both hono & effect 100% stripped · 0 eval",
    latencySubtitle: "End-to-end workerd HTTP (incl. C++ Request/Response)",
    sourceFile: "bench/hono-workerd.ts",
    bundle: HONO_BUNDLE_METRICS,
    memory: [
      {
        id: "hono-rss",
        label: "OS RSS Δ / isolate",
        native: rawHono.isolateMemoryAndBoot.rssDeltaPerIsoKb.native,
        compiled: rawHono.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled,
        ratio: honoRssRatio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "hono-boot",
        label: "Isolate cold boot Δ",
        native: rawHono.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native,
        compiled: rawHono.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled,
        ratio: honoBootRatio,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "hono-param-get",
        label: "GET /users/:id?q=hi",
        native: rawHono.latencyNs.paramGetNs.native,
        compiled: rawHono.latencyNs.paramGetNs.compiled,
        ratio: rawHono.latencyNs.paramGetNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "hono-404",
        label: "404 Not Found",
        native: rawHono.latencyNs.notFoundNs.native,
        compiled: rawHono.latencyNs.notFoundNs.compiled,
        ratio: rawHono.latencyNs.notFoundNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "hono-post-reject",
        label: "POST /orders/:tenant (reject)",
        native: rawHono.latencyNs.fusedPostRejectNs.native,
        compiled: rawHono.latencyNs.fusedPostRejectNs.compiled,
        ratio: rawHono.latencyNs.fusedPostRejectNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "hono-post-valid",
        label: "POST /orders/:tenant (valid)",
        native: rawHono.latencyNs.fusedPostValidNs.native,
        compiled: rawHono.latencyNs.fusedPostValidNs.compiled,
        ratio: rawHono.latencyNs.fusedPostValidNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "hono-two-param",
        label: "GET /orders/:tenant/items/:id",
        native: rawHono.latencyNs.twoParamGetNs.native,
        compiled: rawHono.latencyNs.twoParamGetNs.compiled,
        ratio: rawHono.latencyNs.twoParamGetNs.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  schema: {
    id: "schema",
    label: "Zod / Schema",
    engine: "Cloudflare V8 isolate · Zod v4, Valibot v1, ArkType v2, Yup v1",
    nativeSeriesLabel: "native",
    bundleSubtitle: "Validator runtime 100% stripped · 0 eval",
    latencySubtitle: "Validation latency on workerd V8 (lower is better)",
    sourceFile: "bench/results/schema-workerd.json",
    bundle: SCHEMA_BUNDLE_METRICS,
    memory: [
      {
        id: "zod-rss",
        label: "Zod v4 OS RSS Δ / isolate",
        native: zodBench.isolateFootprint.nativeRssDeltaPerIsoKb,
        compiled: zodBench.isolateFootprint.compiledRssDeltaPerIsoKb,
        ratio: round1(
          zodBench.isolateFootprint.nativeRssDeltaPerIsoKb /
            zodBench.isolateFootprint.compiledRssDeltaPerIsoKb,
        ),
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "zod-boot",
        label: "Zod v4 isolate cold boot Δ",
        native: zodBench.isolateFootprint.nativeBootMs,
        compiled: zodBench.isolateFootprint.compiledBootMs,
        ratio: round1(
          zodBench.isolateFootprint.nativeBootMs / zodBench.isolateFootprint.compiledBootMs,
        ),
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "yup-invalid",
        label: "Yup v1 reject",
        native: yupBench.latencyNsPerOp.native.invalidNs,
        compiled: yupBench.latencyNsPerOp.compiled.invalidNs,
        ratio: round1(
          yupBench.latencyNsPerOp.native.invalidNs / yupBench.latencyNsPerOp.compiled.invalidNs,
        ),
        unit: "ns",
        verb: "faster",
      },
      {
        id: "yup-valid",
        label: "Yup v1 valid",
        native: yupBench.latencyNsPerOp.native.validNs,
        compiled: yupBench.latencyNsPerOp.compiled.validNs,
        ratio: round1(
          yupBench.latencyNsPerOp.native.validNs / yupBench.latencyNsPerOp.compiled.validNs,
        ),
        unit: "ns",
        verb: "faster",
      },
      {
        id: "valibot-invalid",
        label: "Valibot v1 reject",
        native: valibotBench.latencyNsPerOp.native.invalidNs,
        compiled: valibotBench.latencyNsPerOp.compiled.invalidNs,
        ratio: round1(
          valibotBench.latencyNsPerOp.native.invalidNs /
            valibotBench.latencyNsPerOp.compiled.invalidNs,
        ),
        unit: "ns",
        verb: "faster",
      },
      {
        id: "zod-invalid",
        label: "Zod v4 reject",
        native: zodBench.latencyNsPerOp.native.invalidNs,
        compiled: zodBench.latencyNsPerOp.compiled.invalidNs,
        ratio: round1(
          zodBench.latencyNsPerOp.native.invalidNs / zodBench.latencyNsPerOp.compiled.invalidNs,
        ),
        unit: "ns",
        verb: "faster",
      },
      {
        id: "zod-valid",
        label: "Zod v4 valid",
        native: zodBench.latencyNsPerOp.native.validNs,
        compiled: zodBench.latencyNsPerOp.compiled.validNs,
        ratio: round1(
          zodBench.latencyNsPerOp.native.validNs / zodBench.latencyNsPerOp.compiled.validNs,
        ),
        unit: "ns",
        verb: "faster",
      },
      {
        id: "arktype-valid",
        label: "ArkType v2 valid",
        native: arktypeBench.latencyNsPerOp.native.validNs,
        compiled: arktypeBench.latencyNsPerOp.compiled.validNs,
        ratio: round1(
          arktypeBench.latencyNsPerOp.native.validNs /
            arktypeBench.latencyNsPerOp.compiled.validNs,
        ),
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  drizzle: {
    id: "drizzle",
    label: "Drizzle",
    engine: "Cloudflare V8 isolate · drizzle-orm@0.45.4 (D1 / SQLite & Postgres)",
    nativeSeriesLabel: "drizzle",
    bundleSubtitle: "drizzle-orm 100% stripped · 0 eval",
    latencySubtitle: "Query compilation + row hydration on workerd V8 (lower is better)",
    sourceFile: "bench/results/drizzle-workerd.json",
    bundle: DRIZZLE_BUNDLE_METRICS,
    memory: [
      {
        id: "drizzle-rss",
        label: "OS RSS Δ / isolate",
        native: rawDrizzle.isolateMemoryAndBoot.rssDeltaPerIsoKb.native,
        compiled: rawDrizzle.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled,
        ratio: drizzleRssRatio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "drizzle-boot",
        label: "Isolate cold boot Δ",
        native: rawDrizzle.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native,
        compiled: rawDrizzle.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled,
        ratio: drizzleBootRatio,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "drizzle-insert",
        label: "insertReturning",
        native: rawDrizzle.latencyNs.insertReturningNs.native,
        compiled: rawDrizzle.latencyNs.insertReturningNs.compiled,
        ratio: rawDrizzle.latencyNs.insertReturningNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "drizzle-filtered",
        label: "selectFiltered (and + gt + inArray + limit)",
        native: rawDrizzle.latencyNs.selectFilteredNs.native,
        compiled: rawDrizzle.latencyNs.selectFilteredNs.compiled,
        ratio: rawDrizzle.latencyNs.selectFilteredNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "drizzle-update",
        label: "updateReturning",
        native: rawDrizzle.latencyNs.updateReturningNs.native,
        compiled: rawDrizzle.latencyNs.updateReturningNs.compiled,
        ratio: rawDrizzle.latencyNs.updateReturningNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "drizzle-select",
        label: "selectById",
        native: rawDrizzle.latencyNs.selectByIdNs.native,
        compiled: rawDrizzle.latencyNs.selectByIdNs.compiled,
        ratio: rawDrizzle.latencyNs.selectByIdNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "drizzle-delete",
        label: "deleteRun",
        native: rawDrizzle.latencyNs.deleteRunNs.native,
        compiled: rawDrizzle.latencyNs.deleteRunNs.compiled,
        ratio: rawDrizzle.latencyNs.deleteRunNs.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  xstate: {
    id: "xstate",
    label: "XState",
    engine: "Cloudflare V8 isolate · xstate@5.33.5 -> flat integer-tagged FSM",
    nativeSeriesLabel: "xstate",
    bundleSubtitle: "xstate 100% stripped · 0 eval",
    latencySubtitle: "Statechart transitions on workerd V8 (lower is better)",
    sourceFile: "bench/results/xstate-workerd.json",
    bundle: XSTATE_BUNDLE_METRICS,
    memory: [
      {
        id: "xstate-rss",
        label: "OS RSS Δ / isolate",
        native: rawXstate.isolateMemoryAndBoot.rssDeltaPerIsoKb.native,
        compiled: rawXstate.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled,
        ratio: xstateRssRatio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "xstate-boot",
        label: "Isolate cold boot Δ",
        native: rawXstate.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native,
        compiled: rawXstate.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled,
        ratio: xstateBootRatio,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "xstate-hierarchical",
        label: "Hierarchical LCA + always + onDone",
        native: rawXstate.latencyNs.hierarchicalCycleNs.native,
        compiled: rawXstate.latencyNs.hierarchicalCycleNs.compiled,
        ratio: rawXstate.latencyNs.hierarchicalCycleNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "xstate-flat",
        label: "Flat FSM transition",
        native: rawXstate.latencyNs.flatTransitionNs.native,
        compiled: rawXstate.latencyNs.flatTransitionNs.compiled,
        ratio: rawXstate.latencyNs.flatTransitionNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "xstate-guarded",
        label: "Guarded + assign transition",
        native: rawXstate.latencyNs.guardedAssignNs.native,
        compiled: rawXstate.latencyNs.guardedAssignNs.compiled,
        ratio: rawXstate.latencyNs.guardedAssignNs.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  trpc: {
    id: "trpc",
    label: "tRPC",
    engine: "Cloudflare V8 isolate · @trpc/server@11.36.9",
    nativeSeriesLabel: "trpc",
    bundleSubtitle: "@trpc/server 100% stripped · 0 eval",
    latencySubtitle: "End-to-end workerd HTTP (incl. C++ Request/Response)",
    sourceFile: "bench/results/trpc-workerd.json",
    bundle: TRPC_BUNDLE_METRICS,
    memory: [
      {
        id: "trpc-rss",
        label: "OS RSS Δ / isolate",
        native: rawTrpc.isolateMemoryAndBoot.rssDeltaPerIsoKb.native,
        compiled: rawTrpc.isolateMemoryAndBoot.rssDeltaPerIsoKb.compiled,
        ratio: trpcRssRatio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "trpc-boot",
        label: "Isolate cold boot Δ",
        native: rawTrpc.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.native,
        compiled: rawTrpc.isolateMemoryAndBoot.coldBootDeltaPerIsoMs.compiled,
        ratio: trpcBootRatio,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "trpc-static-get",
        label: "Static GET query",
        native: rawTrpc.latencyNs.staticQueryNs.native,
        compiled: rawTrpc.latencyNs.staticQueryNs.compiled,
        ratio: rawTrpc.latencyNs.staticQueryNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "trpc-404",
        label: "404 Not Found",
        native: rawTrpc.latencyNs.notFound404Ns.native,
        compiled: rawTrpc.latencyNs.notFound404Ns.compiled,
        ratio: rawTrpc.latencyNs.notFound404Ns.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "trpc-authed",
        label: "Authed nested query (2 middlewares)",
        native: rawTrpc.latencyNs.authedNestedQueryNs.native,
        compiled: rawTrpc.latencyNs.authedNestedQueryNs.compiled,
        ratio: rawTrpc.latencyNs.authedNestedQueryNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "trpc-batch",
        label: "Batch GET (?batch=1)",
        native: rawTrpc.latencyNs.batchGetNs.native,
        compiled: rawTrpc.latencyNs.batchGetNs.compiled,
        ratio: rawTrpc.latencyNs.batchGetNs.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "trpc-401",
        label: "401 auth short-circuit",
        native: rawTrpc.latencyNs.unauth401Ns.native,
        compiled: rawTrpc.latencyNs.unauth401Ns.compiled,
        ratio: rawTrpc.latencyNs.unauth401Ns.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "trpc-mutation",
        label: "POST mutation",
        native: rawTrpc.latencyNs.mutationPostNs.native,
        compiled: rawTrpc.latencyNs.mutationPostNs.compiled,
        ratio: rawTrpc.latencyNs.mutationPostNs.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  ts: {
    id: "ts",
    label: "Your Code",
    engine: "Cloudflare V8 isolate · alloyc-opt TTI (zero frameworks)",
    nativeSeriesLabel: "native",
    bundleSubtitle: "Zero frameworks · target = cloudflare-workerd-v8 · 0 eval",
    latencySubtitle: "Generic JS/TS on workerd V8 (lower is better)",
    sourceFile: "bench/results/generic-multi-runtime.json",
    bundle: [],
    memory: [],
    latency: [
      {
        id: "ts-flatmap",
        label: ".flatMap().filter().reduce() fusion",
        native: rawGeneric.runtimes.workerd.ops.flatMapPipeline.nativeNs,
        compiled: rawGeneric.runtimes.workerd.ops.flatMapPipeline.compiledNs,
        ratio: rawGeneric.runtimes.workerd.ops.flatMapPipeline.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-prealloc",
        label: ".map().map() prealloc (new Array(n))",
        native: rawGeneric.runtimes.workerd.ops.mapPrealloc.nativeNs,
        compiled: rawGeneric.runtimes.workerd.ops.mapPrealloc.compiledNs,
        ratio: rawGeneric.runtimes.workerd.ops.mapPrealloc.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-entries",
        label: "Object.entries() fusion (V8 KeysIndexed)",
        native: rawGeneric.runtimes.workerd.ops.entriesClean.nativeNs,
        compiled: rawGeneric.runtimes.workerd.ops.entriesClean.compiledNs,
        ratio: rawGeneric.runtimes.workerd.ops.entriesClean.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-join",
        label: ".filter().map().join(',') (V8-gated)",
        native: rawGeneric.runtimes.workerd.ops.joinPipeline.nativeNs,
        compiled: rawGeneric.runtimes.workerd.ops.joinPipeline.compiledNs,
        ratio: rawGeneric.runtimes.workerd.ops.joinPipeline.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-dispatch",
        label: "16-arm if/else chain (V8 MapIntSwitch)",
        native: rawGeneric.runtimes.workerd.ops.ifChainDispatch.nativeNs,
        compiled: rawGeneric.runtimes.workerd.ops.ifChainDispatch.compiledNs,
        ratio: rawGeneric.runtimes.workerd.ops.ifChainDispatch.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-prefix",
        label: "charAt/slice/indexOf (bs_match)",
        native: rawGeneric.runtimes.workerd.ops.strPrefixScan.nativeNs,
        compiled: rawGeneric.runtimes.workerd.ops.strPrefixScan.compiledNs,
        ratio: rawGeneric.runtimes.workerd.ops.strPrefixScan.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-egraph",
        label: "Boolean/int32 e-graph + Eclear",
        native: rawGeneric.runtimes.workerd.ops.boolIntEgraph.nativeNs,
        compiled: rawGeneric.runtimes.workerd.ops.boolIntEgraph.compiledNs,
        ratio: rawGeneric.runtimes.workerd.ops.boolIntEgraph.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  tsNode: {
    id: "tsNode",
    label: "Your Code",
    engine: rawGeneric.runtimes.node.version + " · V8 · alloyc-opt TTI (zero frameworks)",
    nativeSeriesLabel: "native",
    bundleSubtitle: "Zero frameworks · target = nodejs-node-v8 · 0 eval",
    latencySubtitle: "Generic JS/TS on Node V8 (lower is better)",
    sourceFile: "bench/results/generic-multi-runtime.json",
    bundle: [],
    memory: [],
    latency: [
      {
        id: "ts-node-flatmap",
        label: ".flatMap().filter().reduce() fusion",
        native: rawGeneric.runtimes.node.ops.flatMapPipeline.nativeNs,
        compiled: rawGeneric.runtimes.node.ops.flatMapPipeline.compiledNs,
        ratio: rawGeneric.runtimes.node.ops.flatMapPipeline.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-node-entries",
        label: "Object.entries() fusion (V8 KeysIndexed)",
        native: rawGeneric.runtimes.node.ops.entriesClean.nativeNs,
        compiled: rawGeneric.runtimes.node.ops.entriesClean.compiledNs,
        ratio: rawGeneric.runtimes.node.ops.entriesClean.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-node-dispatch",
        label: "16-arm if/else chain (V8 MapIntSwitch)",
        native: rawGeneric.runtimes.node.ops.ifChainDispatch.nativeNs,
        compiled: rawGeneric.runtimes.node.ops.ifChainDispatch.compiledNs,
        ratio: rawGeneric.runtimes.node.ops.ifChainDispatch.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-node-egraph",
        label: "Boolean/int32 e-graph + Eclear",
        native: rawGeneric.runtimes.node.ops.boolIntEgraph.nativeNs,
        compiled: rawGeneric.runtimes.node.ops.boolIntEgraph.compiledNs,
        ratio: rawGeneric.runtimes.node.ops.boolIntEgraph.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-node-prefix",
        label: "charAt/slice/indexOf (bs_match)",
        native: rawGeneric.runtimes.node.ops.strPrefixScan.nativeNs,
        compiled: rawGeneric.runtimes.node.ops.strPrefixScan.compiledNs,
        ratio: rawGeneric.runtimes.node.ops.strPrefixScan.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-node-prealloc",
        label: ".map().map() prealloc (new Array(n))",
        native: rawGeneric.runtimes.node.ops.mapPrealloc.nativeNs,
        compiled: rawGeneric.runtimes.node.ops.mapPrealloc.compiledNs,
        ratio: rawGeneric.runtimes.node.ops.mapPrealloc.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-node-join",
        label: ".filter().map().join(',') (V8-gated)",
        native: rawGeneric.runtimes.node.ops.joinPipeline.nativeNs,
        compiled: rawGeneric.runtimes.node.ops.joinPipeline.compiledNs,
        ratio: rawGeneric.runtimes.node.ops.joinPipeline.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  tsBun: {
    id: "tsBun",
    label: "Your Code",
    engine: rawGeneric.runtimes.bun.version + " · JSC · alloyc-opt TTI (zero frameworks)",
    nativeSeriesLabel: "native",
    bundleSubtitle: "Zero frameworks · target = oven-bun-jsc · 0 eval",
    latencySubtitle: "Generic JS/TS on Bun JSC (lower is better)",
    sourceFile: "bench/results/generic-multi-runtime.json",
    bundle: [],
    memory: [],
    latency: [
      {
        id: "ts-bun-entries",
        label: "Object.entries() fusion (JSC ForIn)",
        native: rawGeneric.runtimes.bun.ops.entriesClean.nativeNs,
        compiled: rawGeneric.runtimes.bun.ops.entriesClean.compiledNs,
        ratio: rawGeneric.runtimes.bun.ops.entriesClean.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-bun-flatmap",
        label: ".flatMap().filter().reduce() fusion",
        native: rawGeneric.runtimes.bun.ops.flatMapPipeline.nativeNs,
        compiled: rawGeneric.runtimes.bun.ops.flatMapPipeline.compiledNs,
        ratio: rawGeneric.runtimes.bun.ops.flatMapPipeline.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-bun-prefix",
        label: "charAt/slice/indexOf (bs_match)",
        native: rawGeneric.runtimes.bun.ops.strPrefixScan.nativeNs,
        compiled: rawGeneric.runtimes.bun.ops.strPrefixScan.compiledNs,
        ratio: rawGeneric.runtimes.bun.ops.strPrefixScan.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-bun-contify",
        label: "Closure contify + uncurry (JSC-gated)",
        native: rawGeneric.runtimes.bun.ops.contifyAndUncurry.nativeNs,
        compiled: rawGeneric.runtimes.bun.ops.contifyAndUncurry.compiledNs,
        ratio: rawGeneric.runtimes.bun.ops.contifyAndUncurry.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-bun-prealloc",
        label: ".map().map() prealloc (new Array(n))",
        native: rawGeneric.runtimes.bun.ops.mapPrealloc.nativeNs,
        compiled: rawGeneric.runtimes.bun.ops.mapPrealloc.compiledNs,
        ratio: rawGeneric.runtimes.bun.ops.mapPrealloc.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-bun-egraph",
        label: "Boolean/int32 e-graph + Eclear",
        native: rawGeneric.runtimes.bun.ops.boolIntEgraph.nativeNs,
        compiled: rawGeneric.runtimes.bun.ops.boolIntEgraph.compiledNs,
        ratio: rawGeneric.runtimes.bun.ops.boolIntEgraph.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "ts-bun-devirt",
        label: "Handler map M[op]() (JSC Consolidate)",
        native: rawGeneric.runtimes.bun.ops.handlerMapDispatch.nativeNs,
        compiled: rawGeneric.runtimes.bun.ops.handlerMapDispatch.compiledNs,
        ratio: rawGeneric.runtimes.bun.ops.handlerMapDispatch.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  node: {
    id: "node",
    label: "Node v26",
    engine: rawData.runtimes.node.runtimeVersion + " · V8",
    nativeSeriesLabel: "effect",
    bundleSubtitle: "Same across runtimes · effect stripped",
    latencySubtitle: "Nanoseconds per operation · lower is better",
    sourceFile: "bench/effect-worker-app.ts",
    bundle: BUNDLE_METRICS,
    memory: [
      {
        id: "cold-heap",
        label: "Cold V8 heap Δ",
        native: rawData.runtimes.node.coldHeapDeltaKb.native,
        compiled: rawData.runtimes.node.coldHeapDeltaKb.compiled,
        ratio: rawData.runtimes.node.coldHeapDeltaKb.ratio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "cold-boot",
        label: "Cold startup Δ",
        native: rawData.runtimes.node.coldStartupDeltaMs.native,
        compiled: rawData.runtimes.node.coldStartupDeltaMs.compiled,
        ratio: rawData.runtimes.node.coldStartupDeltaMs.speedup,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "managed-valid",
        label: "ManagedRuntime valid",
        native: rawData.runtimes.node.managedValid.native,
        compiled: rawData.runtimes.node.managedValid.compiled,
        ratio: rawData.runtimes.node.managedValid.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "provide-valid",
        label: "Effect.provide valid",
        native: rawData.runtimes.node.valid.native,
        compiled: rawData.runtimes.node.valid.compiled,
        ratio: rawData.runtimes.node.valid.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "typed-err",
        label: "Typed error (NotFound)",
        native: rawData.runtimes.node.typedErr.native,
        compiled: rawData.runtimes.node.typedErr.compiled,
        ratio: rawData.runtimes.node.typedErr.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "schema-reject",
        label: "Schema reject",
        native: rawData.runtimes.node.schemaReject.native,
        compiled: rawData.runtimes.node.schemaReject.compiled,
        ratio: rawData.runtimes.node.schemaReject.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "async-valid",
        label: "Async Promise",
        native: rawData.runtimes.node.asyncValid.native,
        compiled: rawData.runtimes.node.asyncValid.compiled,
        ratio: rawData.runtimes.node.asyncValid.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
  bun: {
    id: "bun",
    label: "Bun 1.4.5",
    engine: rawData.runtimes.bun.runtimeVersion + " · JSC",
    nativeSeriesLabel: "effect",
    bundleSubtitle: "Same across runtimes · effect stripped",
    latencySubtitle: "Nanoseconds per operation · lower is better",
    sourceFile: "bench/effect-worker-app.ts",
    bundle: BUNDLE_METRICS,
    memory: [
      {
        id: "cold-heap",
        label: "Cold JSC heap Δ",
        native: rawData.runtimes.bun.coldHeapDeltaKb.native,
        compiled: rawData.runtimes.bun.coldHeapDeltaKb.compiled,
        ratio: rawData.runtimes.bun.coldHeapDeltaKb.ratio,
        unit: "kb",
        verb: "smaller",
      },
      {
        id: "cold-boot",
        label: "Cold startup Δ",
        native: rawData.runtimes.bun.coldStartupDeltaMs.native,
        compiled: rawData.runtimes.bun.coldStartupDeltaMs.compiled,
        ratio: rawData.runtimes.bun.coldStartupDeltaMs.speedup,
        unit: "ms",
        verb: "faster",
      },
    ],
    latency: [
      {
        id: "managed-valid",
        label: "ManagedRuntime valid",
        native: rawData.runtimes.bun.managedValid.native,
        compiled: rawData.runtimes.bun.managedValid.compiled,
        ratio: rawData.runtimes.bun.managedValid.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "provide-valid",
        label: "Effect.provide valid",
        native: rawData.runtimes.bun.valid.native,
        compiled: rawData.runtimes.bun.valid.compiled,
        ratio: rawData.runtimes.bun.valid.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "typed-err",
        label: "Typed error (NotFound)",
        native: rawData.runtimes.bun.typedErr.native,
        compiled: rawData.runtimes.bun.typedErr.compiled,
        ratio: rawData.runtimes.bun.typedErr.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "schema-reject",
        label: "Schema reject",
        native: rawData.runtimes.bun.schemaReject.native,
        compiled: rawData.runtimes.bun.schemaReject.compiled,
        ratio: rawData.runtimes.bun.schemaReject.speedup,
        unit: "ns",
        verb: "faster",
      },
      {
        id: "async-valid",
        label: "Async Promise",
        native: rawData.runtimes.bun.asyncValid.native,
        compiled: rawData.runtimes.bun.asyncValid.compiled,
        ratio: rawData.runtimes.bun.asyncValid.speedup,
        unit: "ns",
        verb: "faster",
      },
    ],
  },
};

export function formatValue(value: number, unit: MetricUnit): string {
  if (unit === "kb") {
    if (value >= 1000) return `${Math.round(value).toLocaleString("en-US")} KB`;
    if (value >= 100) return `${value.toFixed(1)} KB`;
    if (value >= 10) return `${Number.isInteger(value) ? value.toFixed(0) : value.toFixed(1)} KB`;
    return `${value.toFixed(2)} KB`;
  }
  if (unit === "ms") {
    return `${value.toFixed(2)} ms`;
  }
  if (value >= 10000) return `${(value / 1000).toFixed(1)} µs`;
  if (value >= 1000) return `${Math.round(value).toLocaleString("en-US")} ns`;
  return `${value.toFixed(1)} ns`;
}

export function formatRatio(ratio: number, verb: "smaller" | "faster"): string {
  return `${ratio.toFixed(1)}× ${verb}`;
}

export function barPercent(value: number, max: number): number {
  if (max <= 0) return 0;
  const pct = (value / max) * 100;
  return Math.max(pct, 1.8);
}
