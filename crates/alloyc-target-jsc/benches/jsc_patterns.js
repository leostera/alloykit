// Microbenchmark suite for alloyc-target-jsc emitted JavaScript patterns.
// Runs directly on Apple WebKit JavaScriptCore (`jsc`) or Oven Bun (`bun`), zero eval/Function.
//
// Usage:
//   /System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc crates/alloyc-target-jsc/benches/jsc_patterns.js
//   bun crates/alloyc-target-jsc/benches/jsc_patterns.js
//   ... -- --json   (emit machine-readable JSON)

const isJscShell = typeof preciseTime === "function";
const nowMs = isJscShell ? () => preciseTime() * 1000 : () => performance.now();
const writeOut = typeof print === "function" ? print : console.log;
const rawArgs = typeof arguments !== "undefined"
  ? Array.from(arguments)
  : (typeof process !== "undefined" && Array.isArray(process.argv) ? process.argv.slice(2) : []);
const jsonMode = rawArgs.includes("--json");

function median(values) {
  const sorted = values.slice().sort((a, b) => a - b);
  return sorted[sorted.length >> 1];
}

function measure(name, fn, iters, runs) {
  let sink = 0;
  for (let i = 0; i < 60_000; i++) sink += fn(i);
  const samples = [];
  for (let r = 0; r < runs; r++) {
    const t0 = nowMs();
    for (let i = 0; i < iters; i++) sink += fn(i);
    const dt = nowMs() - t0;
    samples.push((dt * 1e6) / iters);
  }
  const med = +median(samples).toFixed(2);
  const min = +Math.min(...samples).toFixed(2);
  if (!jsonMode) {
    writeOut(`${name.padEnd(36)} ${med.toFixed(2).padStart(7)} ns/op  [min=${min.toFixed(2)}]`);
  }
  return { name, median_ns: med, min_ns: min, checksum: sink & 0xff };
}

function makeInputs(count) {
  const inputs = [];
  for (let i = 0; i < 256; i++) {
    if (i % 5 === 4) inputs.push("/api/v1/unknown_" + (i & 7));
    else inputs.push("/api/v1/resource_" + (i % count) + "/items");
  }
  return inputs;
}

// Static N=2 dispatchers
function dispatch2If(k) {
  if (k === "/api/v1/resource_0/items") return 0;
  else if (k === "/api/v1/resource_1/items") return 1;
  return -1;
}
function dispatch2Switch(k) {
  switch (k) {
    case "/api/v1/resource_0/items": return 0;
    case "/api/v1/resource_1/items": return 1;
    default: return -1;
  }
}

// Static N=8 dispatchers
function dispatch8If(k) {
  if (k === "/api/v1/resource_0/items") return 0;
  else if (k === "/api/v1/resource_1/items") return 1;
  else if (k === "/api/v1/resource_2/items") return 2;
  else if (k === "/api/v1/resource_3/items") return 3;
  else if (k === "/api/v1/resource_4/items") return 4;
  else if (k === "/api/v1/resource_5/items") return 5;
  else if (k === "/api/v1/resource_6/items") return 6;
  else if (k === "/api/v1/resource_7/items") return 7;
  return -1;
}
function dispatch8Switch(k) {
  switch (k) {
    case "/api/v1/resource_0/items": return 0;
    case "/api/v1/resource_1/items": return 1;
    case "/api/v1/resource_2/items": return 2;
    case "/api/v1/resource_3/items": return 3;
    case "/api/v1/resource_4/items": return 4;
    case "/api/v1/resource_5/items": return 5;
    case "/api/v1/resource_6/items": return 6;
    case "/api/v1/resource_7/items": return 7;
    default: return -1;
  }
}

// Static N=16 dispatchers (threshold crossover)
function dispatch16If(k) {
  if (k === "/api/v1/resource_0/items") return 0;
  else if (k === "/api/v1/resource_1/items") return 1;
  else if (k === "/api/v1/resource_2/items") return 2;
  else if (k === "/api/v1/resource_3/items") return 3;
  else if (k === "/api/v1/resource_4/items") return 4;
  else if (k === "/api/v1/resource_5/items") return 5;
  else if (k === "/api/v1/resource_6/items") return 6;
  else if (k === "/api/v1/resource_7/items") return 7;
  else if (k === "/api/v1/resource_8/items") return 8;
  else if (k === "/api/v1/resource_9/items") return 9;
  else if (k === "/api/v1/resource_10/items") return 10;
  else if (k === "/api/v1/resource_11/items") return 11;
  else if (k === "/api/v1/resource_12/items") return 12;
  else if (k === "/api/v1/resource_13/items") return 13;
  else if (k === "/api/v1/resource_14/items") return 14;
  else if (k === "/api/v1/resource_15/items") return 15;
  return -1;
}
function dispatch16Switch(k) {
  switch (k) {
    case "/api/v1/resource_0/items": return 0;
    case "/api/v1/resource_1/items": return 1;
    case "/api/v1/resource_2/items": return 2;
    case "/api/v1/resource_3/items": return 3;
    case "/api/v1/resource_4/items": return 4;
    case "/api/v1/resource_5/items": return 5;
    case "/api/v1/resource_6/items": return 6;
    case "/api/v1/resource_7/items": return 7;
    case "/api/v1/resource_8/items": return 8;
    case "/api/v1/resource_9/items": return 9;
    case "/api/v1/resource_10/items": return 10;
    case "/api/v1/resource_11/items": return 11;
    case "/api/v1/resource_12/items": return 12;
    case "/api/v1/resource_13/items": return 13;
    case "/api/v1/resource_14/items": return 14;
    case "/api/v1/resource_15/items": return 15;
    default: return -1;
  }
}

const MAP16 = new Map([
  ["/api/v1/resource_0/items", 0],
  ["/api/v1/resource_1/items", 1],
  ["/api/v1/resource_2/items", 2],
  ["/api/v1/resource_3/items", 3],
  ["/api/v1/resource_4/items", 4],
  ["/api/v1/resource_5/items", 5],
  ["/api/v1/resource_6/items", 6],
  ["/api/v1/resource_7/items", 7],
  ["/api/v1/resource_8/items", 8],
  ["/api/v1/resource_9/items", 9],
  ["/api/v1/resource_10/items", 10],
  ["/api/v1/resource_11/items", 11],
  ["/api/v1/resource_12/items", 12],
  ["/api/v1/resource_13/items", 13],
  ["/api/v1/resource_14/items", 14],
  ["/api/v1/resource_15/items", 15],
]);

function dispatch16MapGuarded(k) {
  const id = MAP16.get(k);
  if (id !== undefined) {
    switch (id) {
      case 0: return 0;
      case 1: return 1;
      case 2: return 2;
      case 3: return 3;
      case 4: return 4;
      case 5: return 5;
      case 6: return 6;
      case 7: return 7;
      case 8: return 8;
      case 9: return 9;
      case 10: return 10;
      case 11: return 11;
      case 12: return 12;
      case 13: return 13;
      case 14: return 14;
      case 15: return 15;
    }
  }
  return -1;
}

function dispatch16MapUnguarded(k) {
  switch (MAP16.get(k)) {
    case 0: return 0;
    case 1: return 1;
    case 2: return 2;
    case 3: return 3;
    case 4: return 4;
    case 5: return 5;
    case 6: return 6;
    case 7: return 7;
    case 8: return 8;
    case 9: return 9;
    case 10: return 10;
    case 11: return 11;
    case 12: return 12;
    case 13: return 13;
    case 14: return 14;
    case 15: return 15;
    default: return -1;
  }
}

function dispatch16MapUnhoisted(k) {
  const tbl = new Map([
    ["/api/v1/resource_0/items", 0],
    ["/api/v1/resource_1/items", 1],
    ["/api/v1/resource_2/items", 2],
    ["/api/v1/resource_3/items", 3],
    ["/api/v1/resource_4/items", 4],
    ["/api/v1/resource_5/items", 5],
    ["/api/v1/resource_6/items", 6],
    ["/api/v1/resource_7/items", 7],
    ["/api/v1/resource_8/items", 8],
    ["/api/v1/resource_9/items", 9],
    ["/api/v1/resource_10/items", 10],
    ["/api/v1/resource_11/items", 11],
    ["/api/v1/resource_12/items", 12],
    ["/api/v1/resource_13/items", 13],
    ["/api/v1/resource_14/items", 14],
    ["/api/v1/resource_15/items", 15],
  ]);
  const id = tbl.get(k);
  if (id !== undefined) {
    switch (id) {
      case 0: return 0;
      case 1: return 1;
      case 2: return 2;
      case 3: return 3;
      case 4: return 4;
      case 5: return 5;
      case 6: return 6;
      case 7: return 7;
      case 8: return 8;
      case 9: return 9;
      case 10: return 10;
      case 11: return 11;
      case 12: return 12;
      case 13: return 13;
      case 14: return 14;
      case 15: return 15;
    }
  }
  return -1;
}

const results = [];
const in2 = makeInputs(2);
const in8 = makeInputs(8);
const in16 = makeInputs(16);

results.push(measure("dispatch_n2_if_else", (i) => dispatch2If(in2[i & 255]), 600_000, 5));
results.push(measure("dispatch_n2_switch_str", (i) => dispatch2Switch(in2[i & 255]), 600_000, 5));
results.push(measure("dispatch_n8_if_else", (i) => dispatch8If(in8[i & 255]), 600_000, 5));
results.push(measure("dispatch_n8_switch_str", (i) => dispatch8Switch(in8[i & 255]), 600_000, 5));
results.push(measure("dispatch_n16_if_else", (i) => dispatch16If(in16[i & 255]), 600_000, 5));
results.push(measure("dispatch_n16_switch_str", (i) => dispatch16Switch(in16[i & 255]), 600_000, 5));
results.push(measure("dispatch_n16_map_guarded", (i) => dispatch16MapGuarded(in16[i & 255]), 600_000, 5));
results.push(measure("dispatch_n16_map_unguarded", (i) => dispatch16MapUnguarded(in16[i & 255]), 600_000, 5));
results.push(measure("dispatch_n16_map_unhoisted", (i) => dispatch16MapUnhoisted(in16[i & 255]), 80_000, 5));

for (const n of [32, 128]) {
  results.push(measure(`array_n${n}_push_int`, (seed) => {
    const a = [];
    for (let j = 0; j < n; j++) a.push((seed + j) | 0);
    return a[n - 1];
  }, 300_000, 5));
  results.push(measure(`array_n${n}_new_array_int`, (seed) => {
    const a = new Array(n);
    for (let j = 0; j < n; j++) a[j] = (seed + j) | 0;
    return a[n - 1];
  }, 300_000, 5));
}

const sparse = new Array(64);
for (let i = 0; i < 64; i += 2) sparse[i] = i;
results.push(measure("hole_check_in", (i) => ((i & 63) in sparse) ? 1 : 0, 1_000_000, 5));
results.push(measure("hole_check_has_own", (i) => Object.hasOwn(sparse, i & 63) ? 1 : 0, 1_000_000, 5));

const sampleObj = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
results.push(measure("entries_object_entries", () => {
  let s = 0;
  for (const [k, v] of Object.entries(sampleObj)) s += k.length + v;
  return s;
}, 250_000, 5));
results.push(measure("entries_for_in_has_own", () => {
  let s = 0;
  for (const k in sampleObj) if (Object.hasOwn(sampleObj, k)) s += k.length + sampleObj[k];
  return s;
}, 250_000, 5));

const ring = new Array(64);
const baseHeaders = { "content-type": "application/json" };
results.push(measure("obj_spread_headers", (i) => {
  const o = { ...baseHeaders, "x-req": i };
  ring[i & 63] = o;
  return o["x-req"];
}, 400_000, 5));
results.push(measure("obj_fixed_literal_headers", (i) => {
  const o = { "content-type": "application/json", "x-req": i };
  ring[i & 63] = o;
  return o["x-req"];
}, 400_000, 5));

if (jsonMode) {
  const runtime = isJscShell ? "apple-webkit-jsc" : (typeof Bun !== "undefined" ? `oven-bun-jsc-${Bun.version}` : "unknown");
  writeOut(JSON.stringify({ runtime, benchmarks: results }, null, 2));
}
