// Child process: import a bundle, run its exported `work()`, print one JSON line.
const f = process.argv[2];
const t0 = performance.now();
const m = await import(f);
const t1 = performance.now();
const r = await m.work();
const t2 = performance.now();
const mu = process.memoryUsage();
console.log(JSON.stringify({
  importMs: +(t1 - t0).toFixed(2),
  workMs: +(t2 - t1).toFixed(2),
  rssKb: Math.round(mu.rss / 1024),
  heapKb: Math.round(mu.heapUsed / 1024),
  r,
}));
