// Generic-bundle bench: builds each src/*.mjs with Bun (minified, prod), compiles it with
// alloyc, then reports paired original/compiled ratios plus two headroom oracles:
//   - executedPct: share of original bytes V8 coverage saw run (upper bound on deletion)
//   - compileShare: share of import time removed by a warm NODE_COMPILE_CACHE
// Usage: bun bench/generic/run.ts [--runtime node,bun] [--pairs 5] [--target nodejs-node-v8]
import { spawnSync } from "node:child_process";
import { mkdirSync, readdirSync, readFileSync, rmSync, statSync } from "node:fs";
import { gzipSync } from "node:zlib";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dir);
const out = join(root, ".out");
const arg = (k: string, d: string) => {
  const i = process.argv.indexOf(`--${k}`);
  return i >= 0 ? process.argv[i + 1] : d;
};
const runtimes = arg("runtime", "node,bun").split(",");
const pairs = +arg("pairs", "5");
const target = arg("target", "nodejs-node-v8");
const alloyc = process.env.ALLOYC_BIN ?? resolve(root, "../../target/release/alloyc");
const median = (xs: number[]) => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)];

mkdirSync(out, { recursive: true });
const apps = readdirSync(join(root, "src")).filter((f) => f.endsWith(".mjs")).map((f) => f.replace(/\.mjs$/, ""));

function sh(cmd: string, args: string[], env: Record<string, string> = {}) {
  const r = spawnSync(cmd, args, { encoding: "utf8", env: { ...process.env, ...env }, cwd: root });
  if (r.status !== 0) throw new Error(`${cmd} ${args.join(" ")}\n${r.stderr}`);
  return r.stdout;
}
const probe = (rt: string, file: string, env: Record<string, string> = {}) =>
  JSON.parse(sh(rt, [join(root, "probe.mjs"), file], env).trim().split("\n").pop()!);

const rows: any[] = [];
for (const app of apps) {
  const orig = join(out, `${app}.orig.mjs`);
  const comp = join(out, `${app}.alloyc.mjs`);
  sh("bun", ["build", join(root, "src", `${app}.mjs`), "--minify", "--target=node", "--format=esm",
    "--define", 'process.env.NODE_ENV="production"', "--outfile", orig]);
  sh(alloyc, [orig, "-o", comp, "--target", target, "--optimize", "balanced", "--no-sourcemap"]);
  const ob = readFileSync(orig), cb = readFileSync(comp);
  const row: any = { app, rawBytes: [ob.length, cb.length], gzipBytes: [gzipSync(ob, { level: 9 }).length, gzipSync(cb, { level: 9 }).length] };

  // Oracle 1: executed-byte share of the original bundle (V8 coverage).
  const covDir = join(out, `cov-${app}`);
  rmSync(covDir, { recursive: true, force: true });
  sh("node", [join(root, "probe.mjs"), orig], { NODE_V8_COVERAGE: covDir });
  row.executedPct = JSON.parse(sh("node", [join(root, "coverage.mjs"), covDir, orig]).trim()).executedPct;

  // Oracle 2: compile share of import time (N=0 skips the workload; cold vs warm compile cache).
  const cc = join(out, `cc-${app}`);
  const imp = (env: Record<string, string>) => median(Array.from({ length: 7 }, () => probe("node", orig, { N: "0", ...env }).importMs));
  const cold = imp({});
  rmSync(cc, { recursive: true, force: true });
  probe("node", orig, { N: "0", NODE_COMPILE_CACHE: cc });
  const warm = imp({ NODE_COMPILE_CACHE: cc });
  row.compileSharePct = +((100 * (cold - warm)) / cold).toFixed(0);

  // Paired, order-alternated runs per runtime.
  for (const rt of runtimes) {
    const o: any[] = [], c: any[] = [];
    for (let i = 0; i < pairs; i++) {
      const order = i % 2 ? [comp, orig] : [orig, comp];
      for (const f of order) (f === orig ? o : c).push(probe(rt, f));
    }
    const m = (xs: any[], k: string) => median(xs.map((x) => x[k]));
    row[rt] = {
      parity: o[0].r === c[0].r,
      importRatio: +(m(o, "importMs") / m(c, "importMs")).toFixed(2),
      workRatio: +(m(o, "workMs") / m(c, "workMs")).toFixed(2),
      rssRatio: +(m(o, "rssKb") / m(c, "rssKb")).toFixed(2),
    };
  }
  rows.push(row);
  console.error(JSON.stringify(row));
}
const result = { timestamp: new Date().toISOString(), target, pairs, node: process.version, rows };
console.log(JSON.stringify(result, null, 2));
void statSync;
