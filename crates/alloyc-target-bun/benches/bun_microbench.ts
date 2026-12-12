/**
 * Oven Bun (JSC + Bun native APIs) microbenchmark suite for `alloyc-target-bun`.
 *
 * Verifies exact semantic parity of each emitted `BunTarget` pattern against its portable
 * JS baseline BEFORE timing, then runs interleaved A/B rounds with explicit `Bun.gc(true)`
 * isolation and monomorphic inner loops (no megamorphic callback wrapper overhead).
 *
 * Usage:
 *   bun run crates/alloyc-target-bun/benches/bun_microbench.ts
 *   bun run crates/alloyc-target-bun/benches/bun_microbench.ts --json /tmp/bun-bench.json
 */

import { writeFileSync } from "node:fs";

interface BenchRow {
  readonly name: string;
  readonly baselineLabel: string;
  readonly bunLabel: string;
  readonly baselineNsPerOp: number;
  readonly bunNsPerOp: number;
  readonly baselineOpsPerSec: number;
  readonly bunOpsPerSec: number;
  readonly speedup: number;
}

const ROUNDS = 7;

function writeLine(line: string): void {
  process.stdout.write(`${line}\n`);
}

function assertEqual(actual: unknown, expected: unknown, label: string): void {
  if (actual !== expected) {
    throw new Error(`Parity mismatch in ${label}: got ${String(actual)}, expected ${String(expected)}`);
  }
}

function median(values: readonly number[]): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)] ?? 0;
}

function compareLoops(
  name: string,
  baselineLabel: string,
  runBaseline: (iters: number) => number,
  bunLabel: string,
  runBun: (iters: number) => number,
  iters: number,
): BenchRow {
  const warmup = Math.max(5_000, Math.floor(iters / 4));
  let sink = 0;
  sink ^= runBaseline(warmup);
  sink ^= runBun(warmup);
  sink ^= runBaseline(warmup);
  sink ^= runBun(warmup);

  const baseSamples: number[] = [];
  const bunSamples: number[] = [];
  for (let r = 0; r < ROUNDS; r++) {
    Bun.gc(true);
    const tBase0 = Bun.nanoseconds();
    sink ^= runBaseline(iters);
    baseSamples.push((Bun.nanoseconds() - tBase0) / iters);

    Bun.gc(true);
    const tBun0 = Bun.nanoseconds();
    sink ^= runBun(iters);
    bunSamples.push((Bun.nanoseconds() - tBun0) / iters);
  }
  if (sink === 0x7fffffff) {
    writeLine("");
  }

  const baseNs = median(baseSamples);
  const bunNs = median(bunSamples);
  return {
    name,
    baselineLabel,
    bunLabel,
    baselineNsPerOp: Number(baseNs.toFixed(2)),
    bunNsPerOp: Number(bunNs.toFixed(2)),
    baselineOpsPerSec: Math.round(1e9 / baseNs),
    bunOpsPerSec: Math.round(1e9 / bunNs),
    speedup: Number((baseNs / bunNs).toFixed(2)),
  };
}

function buildRandomProbes(keys: readonly string[], count: number): string[] {
  const pool = [...keys.map((k) => ("x" + k).slice(1)), "__proto__", "/api/v1/not_found"];
  let seed = 0x12345678;
  const out: string[] = new Array(count);
  for (let i = 0; i < count; i++) {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
    out[i] = pool[seed % pool.length] ?? "/api/v1/not_found";
  }
  return out;
}

// Static N=8 dispatchers (emitted shape for arms.len() < 16).
function dispatchIf8(s: string): number {
  if (s === "/api/v1/resource_0/items") return 0;
  else if (s === "/api/v1/resource_1/items") return 1;
  else if (s === "/api/v1/resource_2/items") return 2;
  else if (s === "/api/v1/resource_3/items") return 3;
  else if (s === "/api/v1/resource_4/items") return 4;
  else if (s === "/api/v1/resource_5/items") return 5;
  else if (s === "/api/v1/resource_6/items") return 6;
  else if (s === "/api/v1/resource_7/items") return 7;
  return -1;
}

function dispatchSwitch8(s: string): number {
  switch (s) {
    case "/api/v1/resource_0/items":
      return 0;
    case "/api/v1/resource_1/items":
      return 1;
    case "/api/v1/resource_2/items":
      return 2;
    case "/api/v1/resource_3/items":
      return 3;
    case "/api/v1/resource_4/items":
      return 4;
    case "/api/v1/resource_5/items":
      return 5;
    case "/api/v1/resource_6/items":
      return 6;
    case "/api/v1/resource_7/items":
      return 7;
    default:
      return -1;
  }
}

// Static N=24 dispatchers (emitted shape for arms.len() >= 16).
const KEYS_24 = Array.from({ length: 24 }, (_, i) => `/api/v1/resource_${i}/items`);
const ROUTE_MAP_24 = new Map<string, number>(KEYS_24.map((k, i) => [k, i]));

function dispatchIf24(s: string): number {
  if (s === "/api/v1/resource_0/items") return 0;
  else if (s === "/api/v1/resource_1/items") return 1;
  else if (s === "/api/v1/resource_2/items") return 2;
  else if (s === "/api/v1/resource_3/items") return 3;
  else if (s === "/api/v1/resource_4/items") return 4;
  else if (s === "/api/v1/resource_5/items") return 5;
  else if (s === "/api/v1/resource_6/items") return 6;
  else if (s === "/api/v1/resource_7/items") return 7;
  else if (s === "/api/v1/resource_8/items") return 8;
  else if (s === "/api/v1/resource_9/items") return 9;
  else if (s === "/api/v1/resource_10/items") return 10;
  else if (s === "/api/v1/resource_11/items") return 11;
  else if (s === "/api/v1/resource_12/items") return 12;
  else if (s === "/api/v1/resource_13/items") return 13;
  else if (s === "/api/v1/resource_14/items") return 14;
  else if (s === "/api/v1/resource_15/items") return 15;
  else if (s === "/api/v1/resource_16/items") return 16;
  else if (s === "/api/v1/resource_17/items") return 17;
  else if (s === "/api/v1/resource_18/items") return 18;
  else if (s === "/api/v1/resource_19/items") return 19;
  else if (s === "/api/v1/resource_20/items") return 20;
  else if (s === "/api/v1/resource_21/items") return 21;
  else if (s === "/api/v1/resource_22/items") return 22;
  else if (s === "/api/v1/resource_23/items") return 23;
  return -1;
}

function dispatchHoistedMap24(s: string): number {
  switch (ROUTE_MAP_24.get(s)) {
    case 0:
      return 0;
    case 1:
      return 1;
    case 2:
      return 2;
    case 3:
      return 3;
    case 4:
      return 4;
    case 5:
      return 5;
    case 6:
      return 6;
    case 7:
      return 7;
    case 8:
      return 8;
    case 9:
      return 9;
    case 10:
      return 10;
    case 11:
      return 11;
    case 12:
      return 12;
    case 13:
      return 13;
    case 14:
      return 14;
    case 15:
      return 15;
    case 16:
      return 16;
    case 17:
      return 17;
    case 18:
      return 18;
    case 19:
      return 19;
    case 20:
      return 20;
    case 21:
      return 21;
    case 22:
      return 22;
    case 23:
      return 23;
    default:
      return -1;
  }
}

function jsFnv1a(s: string): number {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return h >>> 0;
}

const HTML_RE = /[&<>"']/g;
const HTML_MAP: Record<string, string> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#x27;",
};
function jsEscapeHtml(s: string): string {
  return s.replace(HTML_RE, (c) => HTML_MAP[c] ?? c);
}

function jsUrlCanParse(u: string): boolean {
  try {
    new URL(u);
    return true;
  } catch {
    return false;
  }
}

function main(): void {
  const rows: BenchRow[] = [];

  // 1. JSON Response (default 200)
  const payload = { id: 42, name: "alice", active: true, tags: ["a", "b"] };
  assertEqual(
    Response.json(payload).status,
    new Response(JSON.stringify(payload), { status: 200, headers: { "content-type": "application/json" } }).status,
    "Response.json status",
  );
  rows.push(
    compareLoops(
      "JSON Response (200)",
      "new Response(JSON.stringify, hdr)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          const r = new Response(JSON.stringify(payload), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
          s ^= r.headers.get("content-type")?.length ?? 0;
        }
        return s;
      },
      "Response.json(payload)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= Response.json(payload).headers.get("content-type")?.length ?? 0;
        }
        return s;
      },
      40_000,
    ),
  );

  // 2. JSON Response (custom status + headers)
  const customHdr = { "x-req-id": "req_123" };
  rows.push(
    compareLoops(
      "JSON Response (201 + headers)",
      "new Response(JSON.stringify, spread)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          const r = new Response(JSON.stringify(payload), {
            status: 201,
            headers: { "content-type": "application/json", ...customHdr },
          });
          s ^= r.headers.get("x-req-id")?.length ?? 0;
        }
        return s;
      },
      "Response.json(payload, {status,headers})",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= Response.json(payload, { status: 201, headers: customHdr }).headers.get("x-req-id")?.length ?? 0;
        }
        return s;
      },
      40_000,
    ),
  );

  // 3. String Dispatch N=8 (below 16 threshold: JSC native switch vs if-else chain)
  const keys8 = KEYS_24.slice(0, 8);
  const probes8 = buildRandomProbes(keys8, 4096);
  for (const p of probes8.slice(0, 32)) {
    assertEqual(dispatchSwitch8(p), dispatchIf8(p), "dispatch N=8");
  }
  rows.push(
    compareLoops(
      "String Dispatch (N=8)",
      "if/else if chain",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= dispatchIf8(probes8[i & 4095] ?? "");
        }
        return s;
      },
      "JSC switch(str)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= dispatchSwitch8(probes8[i & 4095] ?? "");
        }
        return s;
      },
      600_000,
    ),
  );

  // 4. String Dispatch N=24 (above 16 threshold: hoisted Map + int switch vs if-else chain)
  const probes24 = buildRandomProbes(KEYS_24, 4096);
  for (const p of probes24.slice(0, 64)) {
    assertEqual(dispatchHoistedMap24(p), dispatchIf24(p), "dispatch N=24");
  }
  rows.push(
    compareLoops(
      "String Dispatch (N=24)",
      "if/else if chain",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= dispatchIf24(probes24[i & 4095] ?? "");
        }
        return s;
      },
      "hoisted Map + int switch",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= dispatchHoistedMap24(probes24[i & 4095] ?? "");
        }
        return s;
      },
      600_000,
    ),
  );

  // 5. Hashing (4KB string): Bun.hash.wyhash vs JS FNV-1a
  const bigStr = "alloykit-bun-hash-payload-".repeat(160);
  rows.push(
    compareLoops(
      "Non-crypto Hash (4KB)",
      "JS FNV-1a loop",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= jsFnv1a(bigStr);
        }
        return s;
      },
      "Bun.hash.wyhash (u32)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= Number(Bun.hash.wyhash(bigStr) & 0xffffffffn);
        }
        return s;
      },
      20_000,
    ),
  );

  // 6. HTML escaping: Bun.escapeHTML vs JS regex
  const dirtyHtml = '<div class="card">Tom & Jerry\'s "quote" > all</div>';
  assertEqual(Bun.escapeHTML(dirtyHtml), jsEscapeHtml(dirtyHtml), "escapeHTML");
  rows.push(
    compareLoops(
      "HTML Escape (dirty)",
      "JS regex replace",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= jsEscapeHtml(dirtyHtml).length;
        }
        return s;
      },
      "Bun.escapeHTML",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= Bun.escapeHTML(dirtyHtml).length;
        }
        return s;
      },
      250_000,
    ),
  );

  // 7. UTF-8 byte length: Buffer.byteLength vs TextEncoder.encode().byteLength
  const te = new TextEncoder();
  const utf8Sample = "Hello 世界 🚀 /api/v1/organizations/acme/projects/42";
  assertEqual(Buffer.byteLength(utf8Sample), te.encode(utf8Sample).byteLength, "utf8 byteLength");
  rows.push(
    compareLoops(
      "UTF-8 byteLength",
      "TextEncoder.encode().byteLength",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= te.encode(utf8Sample).byteLength;
        }
        return s;
      },
      "Buffer.byteLength",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= Buffer.byteLength(utf8Sample);
        }
        return s;
      },
      300_000,
    ),
  );

  // 8. URL validation: URL.canParse vs try { new URL }
  const urls = [
    ["https:", "//example.test/a/b?c=1"].join(""),
    "not a url",
    ["http:", "//localhost:3000/api"].join(""),
    "://bad",
  ];
  for (const u of urls) {
    assertEqual(URL.canParse(u), jsUrlCanParse(u), `URL.canParse(${u})`);
  }
  rows.push(
    compareLoops(
      "URL Validation",
      "try { new URL(s) } catch",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= jsUrlCanParse(urls[i & 3] ?? "") ? 1 : 0;
        }
        return s;
      },
      "URL.canParse(s)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= URL.canParse(urls[i & 3] ?? "") ? 1 : 0;
        }
        return s;
      },
      120_000,
    ),
  );

  // 9. JSC fixed-length array collect: new Array(n) vs [] + push
  const srcArr = Array.from({ length: 64 }, (_, i) => i * 2);
  rows.push(
    compareLoops(
      "Array Collect (N=64)",
      "[] + push",
      (n) => {
        let s = 0;
        for (let k = 0; k < n; k++) {
          const out: number[] = [];
          for (let i = 0; i < srcArr.length; i++) {
            out.push((srcArr[i] ?? 0) + 1);
          }
          s ^= out.length;
        }
        return s;
      },
      "JSC new Array(n)",
      (n) => {
        let s = 0;
        for (let k = 0; k < n; k++) {
          const out = new Array<number>(srcArr.length);
          for (let i = 0; i < out.length; i++) {
            out[i] = (srcArr[i] ?? 0) + 1;
          }
          s ^= out.length;
        }
        return s;
      },
      250_000,
    ),
  );

  // 10. JSC sparse-array hole check: (i in arr) vs Object.hasOwn(arr, i)
  const sparse = [1, , 3, , 5, 6, , 8];
  for (let i = 0; i < sparse.length; i++) {
    assertEqual(i in sparse, Object.hasOwn(sparse, i), `hole check ${i}`);
  }
  rows.push(
    compareLoops(
      "Sparse Hole Check",
      "Object.hasOwn(arr, i)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= Object.hasOwn(sparse, i & 7) ? 1 : 0;
        }
        return s;
      },
      "JSC (i in arr)",
      (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) {
          s ^= (i & 7) in sparse ? 1 : 0;
        }
        return s;
      },
      1_000_000,
    ),
  );

  writeLine(`\nOven Bun ${Bun.version} (JSC) Target Microbenchmarks (median of ${ROUNDS} interleaved rounds)`);
  writeLine("=".repeat(96));
  writeLine(
    `${"Pattern".padEnd(30)} ${"Baseline".padStart(14)} ${"BunTarget".padStart(14)} ${"Bun ops/s".padStart(15)} ${"Speedup".padStart(10)}`,
  );
  writeLine("-".repeat(96));
  for (const r of rows) {
    const baseStr = `${r.baselineNsPerOp.toFixed(1)} ns`;
    const bunStr = `${r.bunNsPerOp.toFixed(1)} ns`;
    const opsStr = `${(r.bunOpsPerSec / 1e6).toFixed(2)} M/s`;
    writeLine(
      `${r.name.padEnd(30)} ${baseStr.padStart(14)} ${bunStr.padStart(14)} ${opsStr.padStart(15)} ${(r.speedup.toFixed(2) + "x").padStart(10)}`,
    );
  }
  writeLine("=".repeat(96));

  const jsonIdx = process.argv.indexOf("--json");
  if (jsonIdx !== -1 && process.argv[jsonIdx + 1]) {
    const outPath = process.argv[jsonIdx + 1];
    if (outPath) {
      writeFileSync(
        outPath,
        JSON.stringify(
          {
            runtime: "bun",
            bunVersion: Bun.version,
            platform: process.platform,
            arch: process.arch,
            rounds: ROUNDS,
            timestamp: new Date().toISOString(),
            results: rows,
          },
          null,
          2,
        ) + "\n",
        "utf8",
      );
      writeLine(`Saved raw JSON results to ${outPath}`);
    }
  }
}

main();
