import { afterEach, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { measureWorker, startWorker } from "../bench/apps/workerd";

const binary = process.env.WORKERD || Bun.which("workerd");
const workerdTest = test.skipIf(!binary);
const directories: string[] = [];

function fixture(source: string) {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-bench-"));
  directories.push(dir);
  writeFileSync(join(dir, "worker.mjs"), source);
  return dir;
}

afterEach(() => {
  for (const dir of directories.splice(0)) rmSync(dir, { recursive: true, force: true });
});

test("a missing workerd binary and invalid module paths leave no config behind", async () => {
  const dir = fixture("");
  const missing = join(dir, "workerd");
  await expect(startWorker(missing, dir, [])).rejects.toThrow("entry module");
  await expect(startWorker(missing, dir, ["../worker.mjs"])).rejects.toThrow("basename");
  await expect(startWorker(missing, dir, ["worker.mjs"])).rejects.toThrow();
  expect(readdirSync(dir)).toEqual(["worker.mjs"]);
});

workerdTest("readiness uses the control descriptor without sending a request", async () => {
  const dir = fixture(`
    import { body } from "./body.mjs";
    let calls = 0;
    export default { fetch() { return new Response(body + ++calls) } };
  `);
  writeFileSync(join(dir, "body.mjs"), 'export const body = "response ";');
  const worker = await startWorker(binary!, dir, ["worker.mjs", "body.mjs"]);
  try {
    expect(worker.url).toMatch(/^http:\/\/127\.0\.0\.1:\d+$/);
    const res = await fetch(worker.url, { signal: AbortSignal.timeout(3000) });
    expect(await res.text()).toBe("response 1");
  } finally {
    await worker.close();
  }
  expect(readdirSync(dir).sort()).toEqual(["body.mjs", "worker.mjs"]);
});

workerdTest("measurement only counts timed HTTP responses and uses body bytes", async () => {
  const dir = fixture(`export default { fetch(req) {
    const u = new URL(req.url);
    return new Response(u.pathname + u.search + " 茶", { status: 201 });
  } };`);
  const expected = { status: 201, body: "/posts?id=5 茶" };
  const result = await measureWorker({
    binary: binary!, file: join(dir, "worker.mjs"), dir, path: "/posts?id=5",
    warmup: 2, samples: 4, expected,
  });
  expect(result.spawnToBodyMs).toBeGreaterThanOrEqual(result.readyMs);
  expect(result.latencyUs).toHaveLength(4);
  expect(result.elapsedMs * 1000).toBeGreaterThanOrEqual(result.latencyUs.reduce((a, b) => a + b, 0));
  expect(result.bytes).toBe(4 * Buffer.byteLength(expected.body));
  if (result.rssKiB !== null) expect(result.rssKiB).toBeGreaterThan(0);
  expect(readdirSync(dir)).toEqual(["worker.mjs"]);
});

for (const [phase, index] of [["startup", 1], ["warmup", 2], ["last sample", 5]] as const) {
  workerdTest(`checks the ${phase} response and cleans up on mismatch`, async () => {
    const bad = index === 2 ? 'new Response("ok", {status: 404})' : 'new Response("NO")';
    const dir = fixture(`
      let calls = 0;
      export default { fetch() {
        if (++calls === ${index}) return ${bad};
        return new Response("ok");
      } };
    `);
    await expect(measureWorker({
      binary: binary!, file: "worker.mjs", dir, path: "/",
      warmup: 2, samples: 2, expected: { status: 200, body: "ok" },
    })).rejects.toThrow(`request ${index} expected`);
    expect(readdirSync(dir)).toEqual(["worker.mjs"]);
  });
}

workerdTest("reports a broken Worker module and removes the failed config", async () => {
  const dir = fixture("export default {");
  await expect(startWorker(binary!, dir, ["worker.mjs"])).rejects.toThrow("before listening");
  expect(readdirSync(dir)).toEqual(["worker.mjs"]);
});
