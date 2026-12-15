import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { preflight, sourcePin } from "../bench/apps/http";
import { r2RegistryCases, startR2Registry } from "../bench/apps/r2-registry";

test("timed R2 Registry reads are independent GETs before writes with distinct paths and bodies", () => {
  const timed = r2RegistryCases.filter(c => c.timed);
  expect(timed.length).toBeGreaterThanOrEqual(3);
  expect(new Set(timed.map(c => c.path)).size).toBe(timed.length);
  expect(new Set(timed.map(c => c.body)).size).toBe(timed.length);
  for (const c of timed) {
    expect(c.method).toBe("GET");
    expect(c.status).toBe(200);
    expect(c.body).toBeDefined();
  }
  expect(r2RegistryCases.some(c => c.method === "PUT" && c.status === 400 && c.contains?.includes("platform is required"))).toBeTrue();
  expect(r2RegistryCases.some(c => c.method === "PUT" && c.status === 201)).toBeTrue();
  expect(r2RegistryCases.some(c => c.method === "DELETE" && c.status === 202)).toBeTrue();
});

test("R2 Registry refuses shared state and invalid entry paths before launch", async () => {
  const dir = mkdtempSync(join(tmpdir(), "alloykit-r2reg-"));
  try {
    await expect(startR2Registry("unused", dir, "../index.mjs")).rejects.toThrow("basename");
    mkdirSync(join(dir, "offline"));
    await expect(startR2Registry("unused", dir, "index.mjs")).rejects.toThrow("EEXIST");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("R2 Registry catalog pin enforces immutable commit, entry, and pnpm lock hashes", () => {
  const pin = sourcePin("cloudflare/serverless-registry");
  expect(pin.commit).toMatch(/^[a-f0-9]{40}$/);
  expect(pin.entry).toBe("index.ts");
  expect(pin.entrySha256).toMatch(/^[a-f0-9]{64}$/);
  expect(pin.lockSha256?.["pnpm-lock.yaml"]).toMatch(/^[a-f0-9]{64}$/);
});

test("preflight normalizes the trial loopback origin in headers and rejects literal <origin>", async () => {
  const server = createServer((req, res) => {
    const host = req.headers.host!;
    if (req.url === "/auth") {
      res.writeHead(401, { "www-authenticate": `Basic realm="http://${host}/v2/"` });
      res.end("UNAUTHORIZED");
    } else {
      res.writeHead(401, { "www-authenticate": 'Basic realm="<origin>/v2/"' });
      res.end("UNAUTHORIZED");
    }
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  try {
    const { port } = server.address() as { port: number };
    const origin = `http://127.0.0.1:${port}`;
    const raw: any[] = [];
    const rows = await preflight(origin, [{
      method: "GET", path: "/auth", status: 401, contains: "UNAUTHORIZED",
      headers: { "www-authenticate": 'Basic realm="<origin>/v2/"' },
    }], raw);
    expect(rows[0]!.headers["www-authenticate"]).toBe('Basic realm="<origin>/v2/"');
    expect(raw[0]!.headers["www-authenticate"]).toBe(`Basic realm="${origin}/v2/"`);
    await expect(preflight(origin, [{
      method: "GET", path: "/spoof", status: 401, contains: "UNAUTHORIZED",
      headers: { "www-authenticate": 'Basic realm="<origin>/v2/"' },
    }], [])).rejects.toThrow("Reserved origin marker");
  } finally {
    await new Promise<void>(resolve => server.close(() => resolve()));
  }
});
