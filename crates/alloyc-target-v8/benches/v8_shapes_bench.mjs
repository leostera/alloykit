// Reproducible Node.js V8 microbenchmark comparing JS shapes emitted by `alloyc-target-v8`.
// Run: `node crates/alloyc-target-v8/benches/v8_shapes_bench.mjs`

import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath, pathToFileURL } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));

function buildBenchModuleSource() {
  const dispatchSizes = [4, 8, 16, 32, 64];
  const lines = [
    'import { performance } from "node:perf_hooks";',
    "function median(samples) { samples.sort((a, b) => a - b); return samples[Math.floor(samples.length / 2)]; }",
  ];

  // Emit one dedicated monomorphic timing harness per candidate so loop callsites never turn megamorphic.
  const emitHarness = (id, setupJs, callJs, iters, warmup) => {
    lines.push(`
export function bench_${id}() {
  ${setupJs}
  const samples = [];
  let sink = 0;
  for (let r = 0; r < 5; r++) {
    const w = r === 0 ? ${warmup} : ${Math.min(warmup, 5_000)};
    for (let i = 0; i < w; i++) sink += (${callJs});
    const t0 = performance.now();
    for (let i = 0; i < ${iters}; i++) sink += (${callJs});
    samples.push(((performance.now() - t0) * 1e6) / ${iters});
  }
  const ns = median(samples);
  return { nsPerOp: Number(ns.toFixed(2)), opsPerSec: Math.round(1e9 / ns), sink };
}`);
  };

  for (const n of dispatchSizes) {
    const keys = Array.from({ length: n }, (_, i) => `/api/v1/resource_${i}`);
    const ifBody =
      keys
        .map((k, i) => `${i === 0 ? "if" : "else if"}(s===${JSON.stringify(k)})return ${i + 1};`)
        .join("") + "return 0;";
    const entries = keys.map((k, i) => `${JSON.stringify(k)}:${i}`).join(",");
    const arms = keys.map((_, i) => `case ${i}:return ${i + 1};`).join("");
    const mapEntries = keys.map((k, i) => `[${JSON.stringify(k)},${i}]`).join(",");

    lines.push(`
const _urls_${n} = Array.from({ length: 1024 }, (_, i) => "https://example.com" + (i % 9 === 0 ? "/not-found" : ${JSON.stringify(keys)}[i % ${n}]) + "?q=" + i);
function _slice_${n}(u) { return u.slice(19, u.indexOf("?", 19)); }
function _if_${n}(s) { ${ifBody} }
const _nullTbl_${n} = Object.assign(Object.create(null), {${entries}});
function _nullHoisted_${n}(s) { switch(_nullTbl_${n}[s]) { ${arms} default: return 0; } }
const _mapTbl_${n} = new Map([${mapEntries}]);
function _mapHoisted_${n}(s) { switch(_mapTbl_${n}.get(s)) { ${arms} default: return 0; } }
function _nullInline_${n}(s) { const t = Object.assign(Object.create(null), {${entries}}); switch(t[s]) { ${arms} default: return 0; } }
`);

    emitHarness(`dispatch_if_${n}`, "", `_if_${n}(_slice_${n}(_urls_${n}[i & 1023]))`, 300_000, 30_000);
    emitHarness(`dispatch_null_${n}`, "", `_nullHoisted_${n}(_slice_${n}(_urls_${n}[i & 1023]))`, 300_000, 30_000);
    emitHarness(`dispatch_map_${n}`, "", `_mapHoisted_${n}(_slice_${n}(_urls_${n}[i & 1023]))`, 300_000, 30_000);
    emitHarness(`dispatch_inline_${n}`, "", `_nullInline_${n}(_slice_${n}(_urls_${n}[i & 1023]))`, 30_000, 3_000);
  }

  lines.push(`
const mkMono = (i) => ({ a: i, b: i & 1 ? i + 1 : undefined, c: i & 2 ? i + 2 : undefined, d: i & 4 ? i + 3 : undefined });
const mkPoly = (i) => { const o = { a: i }; if (i & 1) o.b = i + 1; if (i & 2) o.c = i + 2; if (i & 4) o.d = i + 3; return o; };
const mkDel = (i) => { const o = { a: i, b: i + 1, c: i + 2, d: i + 3 }; if (!(i & 1)) delete o.b; if (!(i & 2)) delete o.c; if (!(i & 4)) delete o.d; return o; };
function readMono(o) { return (o.a | 0) + (o.b | 0) + (o.c | 0) + (o.d | 0); }
function readPoly(o) { return (o.a | 0) + (o.b | 0) + (o.c | 0) + (o.d | 0); }
function readDel(o) { return (o.a | 0) + (o.b | 0) + (o.c | 0) + (o.d | 0); }
const monoArr = Array.from({ length: 1024 }, (_, i) => mkMono(i));
const polyArr = Array.from({ length: 1024 }, (_, i) => mkPoly(i));
const delArr = Array.from({ length: 1024 }, (_, i) => mkDel(i));
const packedArr = []; for (let i = 0; i < 32; i++) packedArr.push(i);
const holeyArr = new Array(32); for (let i = 0; i < 32; i++) holeyArr[i] = i;
function sumPacked(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i]; return s; }
function sumHoley(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i]; return s; }
const payload = { id: 42, name: "alloykit", roles: ["admin", "dev"], ok: true };
const sample = '{"ok":true,"id":42,"user":"alice","msg":"café 日本語 ⚡"}';
const sharedHeaderObj = { "content-type": "application/json" };
const sharedHeadersInst = new Headers({ "content-type": "application/json" });
const te = new TextEncoder();
const sampleBuf = Buffer.from(sample, "utf8");
function u8Concat(a, b) { const o = new Uint8Array(a.length + b.length); o.set(a, 0); o.set(b, a.length); return o.byteLength; }
function allocNoFree(sz) { const ab = new ArrayBuffer(sz); return ab.byteLength; }
function allocAutoFree(sz) { const ab = new ArrayBuffer(sz); const n = ab.byteLength; if (!ab.detached) ab.transfer(0); return n; }
`);

  emitHarness("hc_mono_read", "", "readMono(monoArr[i & 1023])", 1_000_000, 30_000);
  emitHarness("hc_poly_read", "", "readPoly(polyArr[i & 1023])", 1_000_000, 30_000);
  emitHarness("hc_del_read", "", "readDel(delArr[i & 1023])", 1_000_000, 30_000);
  emitHarness("hc_mono_alloc", "", "readMono(mkMono(i))", 1_000_000, 30_000);
  emitHarness("hc_poly_alloc", "", "readPoly(mkPoly(i))", 1_000_000, 30_000);
  emitHarness("hc_del_alloc", "", "readDel(mkDel(i))", 200_000, 10_000);
  emitHarness("arr_packed", "", "sumPacked(packedArr)", 1_000_000, 30_000);
  emitHarness("arr_holey", "", "sumHoley(holeyArr)", 1_000_000, 30_000);
  emitHarness(
    "resp_inline",
    "",
    'new Response(JSON.stringify(payload), { status: 200, headers: { "content-type": "application/json" } }).status',
    30_000,
    5_000,
  );
  emitHarness(
    "resp_hoisted_obj",
    "",
    "new Response(JSON.stringify(payload), { status: 200, headers: sharedHeaderObj }).status",
    30_000,
    5_000,
  );
  emitHarness(
    "resp_hoisted_inst",
    "",
    "new Response(JSON.stringify(payload), { status: 200, headers: sharedHeadersInst }).status",
    30_000,
    5_000,
  );
  emitHarness("resp_json", "", "Response.json(payload).status", 30_000, 5_000);
  emitHarness("buf_len", "", 'Buffer.byteLength(sample, "utf8")', 300_000, 30_000);
  emitHarness("te_len", "", "te.encode(sample).byteLength", 300_000, 30_000);
  emitHarness("buf_enc", "", 'Buffer.from(sample, "utf8").byteLength', 200_000, 30_000);
  emitHarness("te_enc", "", "te.encode(sample).byteLength", 200_000, 30_000);
  emitHarness("buf_cat", "", "Buffer.concat([sampleBuf, sampleBuf]).byteLength", 200_000, 30_000);
  emitHarness("u8_cat", "", "u8Concat(sampleBuf, sampleBuf)", 200_000, 30_000);

  for (const bytes of [1024, 4096, 16384, 65536]) {
    const iters = bytes >= 16384 ? 25_000 : 50_000;
    emitHarness(`ab_nofree_${bytes}`, "", `allocNoFree(${bytes})`, iters, 3_000);
    emitHarness(`ab_free_${bytes}`, "", `allocAutoFree(${bytes})`, iters, 3_000);
  }

  return lines.join("\n");
}

function ratio(slow, fast) {
  return Number((slow / fast).toFixed(2));
}

async function main() {
  const tmpDir = mkdtempSync(join(tmpdir(), "alloyc-v8-bench-"));
  const modPath = join(tmpDir, "harness.mjs");
  try {
    writeFileSync(modPath, buildBenchModuleSource(), "utf8");
    const t0 = performance.now();
    const mod = await import(pathToFileURL(modPath).href);

    const stringDispatch = [4, 8, 16, 32, 64].map((arms) => {
      const rIf = mod[`bench_dispatch_if_${arms}`]();
      const rNull = mod[`bench_dispatch_null_${arms}`]();
      const rMap = mod[`bench_dispatch_map_${arms}`]();
      const rInline = mod[`bench_dispatch_inline_${arms}`]();
      return {
        arms,
        ifElseChainNs: rIf.nsPerOp,
        hoistedNullProtoIntSwitchNs: rNull.nsPerOp,
        hoistedMapIntSwitchNs: rMap.nsPerOp,
        inlineNullProtoIntSwitchNs: rInline.nsPerOp,
        speedupVsIfElse: ratio(rIf.nsPerOp, rNull.nsPerOp),
        speedupVsMap: ratio(rMap.nsPerOp, rNull.nsPerOp),
        speedupVsInlineAlloc: ratio(rInline.nsPerOp, rNull.nsPerOp),
      };
    });

    const monoRead = mod.bench_hc_mono_read();
    const polyRead = mod.bench_hc_poly_read();
    const delRead = mod.bench_hc_del_read();
    const monoAlloc = mod.bench_hc_mono_alloc();
    const polyAlloc = mod.bench_hc_poly_alloc();
    const delAlloc = mod.bench_hc_del_alloc();
    const arrPacked = mod.bench_arr_packed();
    const arrHoley = mod.bench_arr_holey();
    const respInline = mod.bench_resp_inline();
    const respHoistedObj = mod.bench_resp_hoisted_obj();
    const respHoistedInst = mod.bench_resp_hoisted_inst();
    const respJson = mod.bench_resp_json();
    const bufLen = mod.bench_buf_len();
    const teLen = mod.bench_te_len();
    const bufEnc = mod.bench_buf_enc();
    const teEnc = mod.bench_te_enc();
    const bufCat = mod.bench_buf_cat();
    const u8Cat = mod.bench_u8_cat();

    const autoFreeTransfer = [1024, 4096, 16384, 65536].map((bytes) => {
      const rNoFree = mod[`bench_ab_nofree_${bytes}`]();
      const rFree = mod[`bench_ab_free_${bytes}`]();
      return {
        bytes,
        noFreeNs: rNoFree.nsPerOp,
        autoFreeTransfer0Ns: rFree.nsPerOp,
        speedupAutoFree: ratio(rNoFree.nsPerOp, rFree.nsPerOp),
      };
    });

    const report = {
      runtime: {
        node: process.versions.node,
        v8: process.versions.v8,
        arch: process.arch,
        platform: process.platform,
        elapsedMs: Math.round(performance.now() - t0),
      },
      stringDispatch,
      hiddenClasses: {
        monomorphicReadNs: monoRead.nsPerOp,
        polymorphicReadNs: polyRead.nsPerOp,
        deleteDictReadNs: delRead.nsPerOp,
        readSpeedupVsPoly: ratio(polyRead.nsPerOp, monoRead.nsPerOp),
        readSpeedupVsDelete: ratio(delRead.nsPerOp, monoRead.nsPerOp),
        monomorphicAllocReadNs: monoAlloc.nsPerOp,
        polymorphicAllocReadNs: polyAlloc.nsPerOp,
        deleteAllocReadNs: delAlloc.nsPerOp,
        allocSpeedupVsDelete: ratio(delAlloc.nsPerOp, monoAlloc.nsPerOp),
      },
      packedArrays: {
        packedSmiSumNs: arrPacked.nsPerOp,
        holeySmiSumNs: arrHoley.nsPerOp,
        speedupPackedVsHoley: ratio(arrHoley.nsPerOp, arrPacked.nsPerOp),
      },
      nodeJsonAndBuffers: {
        responseInlineHeadersNs: respInline.nsPerOp,
        responseHoistedPlainHeadersNs: respHoistedObj.nsPerOp,
        responseHoistedHeadersInstNs: respHoistedInst.nsPerOp,
        responseStaticJsonNs: respJson.nsPerOp,
        hoistedPlainSpeedupVsResponseJson: ratio(respJson.nsPerOp, respHoistedObj.nsPerOp),
        hoistedPlainSpeedupVsHeadersInst: ratio(respHoistedInst.nsPerOp, respHoistedObj.nsPerOp),
        bufferByteLengthNs: bufLen.nsPerOp,
        textEncoderByteLengthNs: teLen.nsPerOp,
        byteLengthSpeedup: ratio(teLen.nsPerOp, bufLen.nsPerOp),
        bufferFromUtf8Ns: bufEnc.nsPerOp,
        textEncoderEncodeNs: teEnc.nsPerOp,
        utf8EncodeSpeedup: ratio(teEnc.nsPerOp, bufEnc.nsPerOp),
        bufferConcatNs: bufCat.nsPerOp,
        uint8ArrayConcatNs: u8Cat.nsPerOp,
        concatSpeedup: ratio(u8Cat.nsPerOp, bufCat.nsPerOp),
      },
      autoFreeTransfer,
    };

    const json = `${JSON.stringify(report, null, 2)}\n`;
    writeFileSync(join(HERE, "results.json"), json, "utf8");
    process.stdout.write(json);
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
}

await main();
