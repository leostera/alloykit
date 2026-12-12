/**
 * End-to-end verification that all three bundler plugins (`@alloykit/vite`,
 * `@alloykit/esbuild`, `@alloykit/bun`) run `alloyc` cleanly at the END of the
 * bundle pipeline (post-bundle, zero per-file transforms) backed by the native
 * Rust `alloyc` compiler (`crates/alloyc-cli`).
 */

import { afterAll, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { build as viteBuild } from "vite";
import type { AlloyKitDiagnostic } from "@alloykit/core";
import {
  compileBundleAuto,
  compileBundleNative,
  resolveNativeAlloycBinary,
  resolveNativeNapiAddon,
} from "@alloykit/alloyc";
import { alloykit, alloykitVitePostBundle } from "@alloykit/vite";
import { alloykitEsbuild, alloykitEsbuildPostBundle } from "@alloykit/esbuild";
import { alloykitBun, alloykitBunPostBundle } from "@alloykit/bun";
import { alloykitRolldown } from "@alloykit/rolldown";
import { optimizeWranglerOutdir } from "@alloykit/wrangler";

const tempDirs: string[] = [];

afterAll(async () => {
  for (const dir of tempDirs) {
    await rm(dir, { recursive: true, force: true });
  }
});

const WORKER_SOURCE = `
import { Hono } from "hono";
import { z } from "zod";

const CONFIG = {
  version: "4.2.0",
  debug: false,
  allowedRoles: ["admin", "editor", "viewer"],
};

const UserCreateSchema = z.object({
  name: z.string().min(2),
  email: z.string().email(),
  age: z.number().int().min(13),
});

const app = new Hono();

app.get("/health", (c) => {
  if (CONFIG.debug) return c.json({ debug: true });
  return c.json({ ok: true, version: CONFIG.version });
});

app.get("/users/:id", (c) => {
  const id = c.req.param("id");
  const role = c.req.query("role") ?? "viewer";
  const allowed = CONFIG.allowedRoles.includes(role);
  return c.json({ id, role, allowed });
});

app.post("/users", async (c) => {
  const body = await c.req.json();
  const parsed = UserCreateSchema.safeParse(body);
  if (!parsed.success) {
    return c.json({ error: "invalid_user", issues: parsed.error.issues.length }, 400);
  }
  return c.json({ created: parsed.data, version: CONFIG.version }, 201);
});

export default { fetch: app.fetch };
`;

async function writeFixtureWorker(prefix: string): Promise<{ dir: string; entry: string }> {
  const dir = await mkdtemp(join(tmpdir(), prefix));
  tempDirs.push(dir);
  await symlink(join(process.cwd(), "node_modules"), join(dir, "node_modules"));
  const entry = join(dir, "worker.ts");
  await writeFile(entry, WORKER_SOURCE, "utf8");
  return { dir, entry };
}

async function exerciseWorker(filePath: string) {
  const mod = await import(`${pathToFileURL(filePath).href}?t=${Date.now()}-${Math.random()}`);
  const worker = mod.default as { fetch: (req: Request) => Promise<Response> | Response };

  const r1 = await worker.fetch(new Request("https://test.local/health"));
  const r2 = await worker.fetch(new Request("https://test.local/users/42?role=admin"));
  const r3 = await worker.fetch(new Request("https://test.local/users/99?role=guest"));
  const r4 = await worker.fetch(
    new Request("https://test.local/users", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name: "Ada", email: "ada@example.com", age: 30 }),
    }),
  );
  const r5 = await worker.fetch(
    new Request("https://test.local/users", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name: "A", email: "not-an-email", age: 10 }),
    }),
  );
  const j5 = (await r5.json()) as { error: string; issues: number };
  return {
    health: [r1.status, await r1.json()],
    admin: [r2.status, await r2.json()],
    guest: [r3.status, await r3.json()],
    validPost: [r4.status, await r4.json()],
    invalidPost: [r5.status, j5.error, j5.issues >= 1],
  };
}

describe("Post-bundle bundler plugins backed by native Rust alloyc", () => {
  test("resolveNativeAlloycBinary & resolveNativeNapiAddon find built Rust artifacts and spock-style staging works", async () => {
    const bin = resolveNativeAlloycBinary();
    expect(bin).not.toBeNull();
    expect(bin!).toContain("alloyc");

    const addon = resolveNativeNapiAddon();
    expect(addon).not.toBeNull();
    expect(addon!).toEndWith("alloyc.node");

    // Verify in-process NAPI transport is preferred in compileBundleAuto
    const res = await compileBundleAuto("const C = { v: 7 }; export const out = C.v + 3;", {
      engine: "rust",
    });
    expect(res.engine).toBe("rust");
    expect(res.transport).toBe("napi");
    expect(res.code).toContain("10");

    // Verify spock-style staging script stages the current platform + NAPI addon cleanly
    const stageOut = await mkdtemp(join(tmpdir(), "alloyc-stage-"));
    tempDirs.push(stageOut);
    const p1 = Bun.spawnSync([
      "node",
      "scripts/stage-alloyc-npm.mjs",
      "--target",
      "aarch64-apple-darwin",
      "--binary",
      bin!,
      "--napi",
      addon!,
      "--out",
      stageOut,
    ]);
    expect(p1.exitCode).toBe(0);
    const p2 = Bun.spawnSync([
      "node",
      "scripts/stage-alloyc-npm.mjs",
      "--main",
      "--allow-partial",
      "--out",
      stageOut,
    ]);
    expect(p2.exitCode).toBe(0);
    const stagedHelp = Bun.spawnSync([
      "node",
      join(stageOut, "alloykit-alloyc", "bin", "alloyc"),
      "--help",
    ]);
    expect(stagedHelp.exitCode).toBe(0);
  });

  test("@alloykit/esbuild postBundle runs native Rust alloyc at onEnd (both write: true and write: false)", async () => {
    const { dir, entry } = await writeFixtureWorker("alloykit-esbuild-pb-");
    const baselinePath = join(dir, "baseline.mjs");
    const diskOutPath = join(dir, "opt-disk.mjs");
    const memOutPath = join(dir, "opt-mem.mjs");

    // 1. Baseline unoptimized bundle
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "worker", "import", "default"],
      outfile: baselinePath,
    });
    const baselineCode = await readFile(baselinePath, "utf8");
    const expected = await exerciseWorker(baselinePath);

    // 2. esbuild with alloykitEsbuildPostBundle (write: true, native Rust engine)
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "worker", "import", "default"],
      sourcemap: true,
      outfile: diskOutPath,
      plugins: [
        alloykitEsbuildPostBundle({
          engine: "rust",
          target: "cloudflare-workerd-v8",
        }),
      ],
    });
    const diskCode = await readFile(diskOutPath, "utf8");
    expect(diskCode.length).toBeLessThan(baselineCode.length / 10);
    expect(diskCode).not.toContain("SmartRouter");
    expect(diskCode).not.toContain("ZodObject");
    expect(await exerciseWorker(diskOutPath)).toEqual(expected);

    // 3. esbuild with alloykitEsbuild({ postBundle: { engine: "rust" } }) and write: false
    const memRes = await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "worker", "import", "default"],
      write: false,
      outfile: memOutPath,
      plugins: [
        alloykitEsbuild({
          postBundle: { engine: "rust" },
          target: "cloudflare-workerd-v8",
        }),
      ],
    });
    const memCode = memRes.outputFiles[0]!.text;
    expect(memCode.length).toBeLessThan(baselineCode.length / 10);
    expect(memCode).not.toContain("SmartRouter");
    await writeFile(memOutPath, memCode, "utf8");
    expect(await exerciseWorker(memOutPath)).toEqual(expected);
  });

  test("@alloykit/bun postBundle runs native Rust alloyc at onEnd", async () => {
    const { dir, entry } = await writeFixtureWorker("alloykit-bun-pb-");
    const baseDir = join(dir, "base");
    const optDir = join(dir, "opt");

    const baseBuild = await Bun.build({
      entrypoints: [entry],
      outdir: baseDir,
      target: "browser",
    });
    expect(baseBuild.success).toBe(true);
    const basePath = baseBuild.outputs[0]!.path;
    const baseCode = await readFile(basePath, "utf8");
    const expected = await exerciseWorker(basePath);

    const optBuild = await Bun.build({
      entrypoints: [entry],
      outdir: optDir,
      target: "browser",
      sourcemap: "external",
      plugins: [
        alloykitBunPostBundle({
          engine: "rust",
          target: "cloudflare-workerd-v8",
        }),
      ],
    });
    expect(optBuild.success).toBe(true);
    const optPath = optBuild.outputs.find((o) => o.kind === "entry-point")!.path;
    const optCode = await readFile(optPath, "utf8");

    expect(optCode.length).toBeLessThan(baseCode.length / 10);
    expect(optCode).not.toContain("SmartRouter");
    expect(optCode).not.toContain("ZodObject");
    expect(await exerciseWorker(optPath)).toEqual(expected);

    // Also confirm explicit alloykitBun({ postBundle: true }) works cleanly
    const optDir2 = join(dir, "opt2");
    const optBuild2 = await Bun.build({
      entrypoints: [entry],
      outdir: optDir2,
      target: "browser",
      plugins: [alloykitBun({ postBundle: { engine: "auto" }, target: "cloudflare-workerd-v8" })],
    });
    expect(optBuild2.success).toBe(true);
    const optPath2 = optBuild2.outputs.find((o) => o.kind === "entry-point")!.path;
    expect(await exerciseWorker(optPath2)).toEqual(expected);
  });

  test("@alloykit/vite postBundle skips per-file transform and runs native Rust alloyc in generateBundle", async () => {
    const { dir, entry } = await writeFixtureWorker("alloykit-vite-pb-");
    const basePath = join(dir, "vite-in.mjs");
    const optPath = join(dir, "vite-out.mjs");

    // Verify plugin shape: postBundle skips per-file transform hook by default
    const plugin = alloykitVitePostBundle({
      engine: "rust",
      target: "cloudflare-workerd-v8",
    }) as unknown as {
      transform?: unknown;
      generateBundle?: (opts: unknown, bundle: Record<string, unknown>) => Promise<void>;
    };
    expect(plugin.transform).toBeUndefined();
    expect(typeof plugin.generateBundle).toBe("function");

    // Verify `alloykit({ postBundle: true })` also defaults perFile to false
    const plugin2 = alloykit({ postBundle: true }) as unknown as { transform?: unknown };
    expect(plugin2.transform).toBeUndefined();

    // Build a real bundle + sourcemap, feed into Vite's generateBundle hook, verify Rust optimization
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "worker", "import", "default"],
      sourcemap: true,
      outfile: basePath,
    });
    const origCode = await readFile(basePath, "utf8");
    const origMap = await readFile(`${basePath}.map`, "utf8");
    const expected = await exerciseWorker(basePath);

    const bundle: Record<string, { type: string; isEntry?: boolean; code?: string; source?: string }> = {
      "worker.mjs": { type: "chunk", isEntry: true, code: origCode },
      "worker.mjs.map": { type: "asset", source: origMap },
    };
    await plugin.generateBundle!({}, bundle);

    const optCode = bundle["worker.mjs"]!.code!;
    expect(optCode.length).toBeLessThan(origCode.length / 10);
    expect(optCode).not.toContain("SmartRouter");
    expect(optCode).not.toContain("ZodObject");

    await writeFile(optPath, optCode, "utf8");
    expect(await exerciseWorker(optPath)).toEqual(expected);

    // Verify compileBundleAuto reports engine === "rust" in auto mode for standard Hono+Zod bundles
    const autoRes = await compileBundleAuto(origCode, {
      filePath: "worker.mjs",
      sourceMap: origMap,
      target: "cloudflare-workerd-v8",
    });
    expect(autoRes.engine).toBe("rust");
    expect(autoRes.code.length).toBeLessThan(origCode.length / 10);
  });

  test("@alloykit/vite real vite.build() with alloykitVitePostBundle runs native Rust alloyc in generateBundle", async () => {
    const { dir, entry } = await writeFixtureWorker("alloykit-vite-real-");
    const baseOut = join(dir, "dist-base");
    const optOut = join(dir, "dist-opt");

    await viteBuild({
      root: dir,
      logLevel: "silent",
      build: {
        outDir: baseOut,
        emptyOutDir: true,
        minify: false,
        lib: {
          entry,
          formats: ["es"],
          fileName: () => "worker.mjs",
        },
      },
    });
    const baseFile = join(baseOut, "worker.mjs");
    const baseCode = await readFile(baseFile, "utf8");
    const expected = await exerciseWorker(baseFile);

    await viteBuild({
      root: dir,
      logLevel: "silent",
      plugins: [
        alloykitVitePostBundle({
          engine: "rust",
          target: "cloudflare-workerd-v8",
        }),
      ],
      build: {
        outDir: optOut,
        emptyOutDir: true,
        minify: false,
        sourcemap: true,
        lib: {
          entry,
          formats: ["es"],
          fileName: () => "worker.mjs",
        },
      },
    });
    const optFile = join(optOut, "worker.mjs");
    const optCode = await readFile(optFile, "utf8");

    expect(optCode.length).toBeLessThan(baseCode.length / 10);
    expect(optCode).not.toContain("SmartRouter");
    expect(optCode).not.toContain("ZodObject");
    expect(await exerciseWorker(optFile)).toEqual(expected);
  });

  test("@alloykit/rolldown runs native Rust alloyc in-process (NAPI) at generateBundle in real rolldown build", async () => {
    const { dir, entry } = await writeFixtureWorker("alloykit-rolldown-real-");
    const baseFile = join(dir, "base.mjs");
    const optFile = join(dir, "opt.mjs");

    const { rolldown } = (await import(
      join(process.cwd(), "node_modules/.bun/rolldown@1.4.0/node_modules/rolldown/dist/index.mjs")
    )) as {
      rolldown: (opts: Record<string, unknown>) => Promise<{
        write: (outOpts: Record<string, unknown>) => Promise<unknown>;
        close: () => Promise<void>;
      }>;
    };

    const baseBundle = await rolldown({
      input: entry,
      platform: "neutral",
    });
    await baseBundle.write({ file: baseFile, format: "esm" });
    await baseBundle.close();
    const baseCode = await readFile(baseFile, "utf8");
    const expected = await exerciseWorker(baseFile);

    const optBundle = await rolldown({
      input: entry,
      platform: "neutral",
      plugins: [
        alloykitRolldown({
          engine: "rust",
          target: "cloudflare-workerd-v8",
        }),
      ],
    });
    await optBundle.write({ file: optFile, format: "esm", sourcemap: true });
    await optBundle.close();
    const optCode = await readFile(optFile, "utf8");

    expect(optCode.length).toBeLessThan(baseCode.length / 10);
    expect(optCode).not.toContain("SmartRouter");
    expect(optCode).not.toContain("ZodObject");
    expect(await exerciseWorker(optFile)).toEqual(expected);
  });

  test("@alloykit/wrangler optimizeWranglerOutdir optimizes Worker entry in-place with native Rust alloyc and preserves assets", async () => {
    const { dir, entry } = await writeFixtureWorker("alloykit-wrangler-pb-");
    const outDir = join(dir, "wrangler-dist");
    const indexPath = join(outDir, "index.js");

    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "worker", "import", "default"],
      sourcemap: true,
      outfile: indexPath,
    });
    // Simulate a sibling wasm asset emitted by `wrangler deploy --dry-run --outdir`
    const wasmPath = join(outDir, "helper.wasm");
    await writeFile(wasmPath, new Uint8Array([0x00, 0x61, 0x73, 0x6d]));

    const origCode = await readFile(indexPath, "utf8");
    const expected = await exerciseWorker(indexPath);

    const res = await optimizeWranglerOutdir(outDir, {
      engine: "rust",
      target: "cloudflare-workerd-v8",
    });
    expect(res.files.length).toBe(1);
    expect(res.files[0]!.engine).toBe("rust");
    expect(res.files[0]!.transport).toBe("napi");
    expect(res.files[0]!.outputBytes).toBeLessThan(origCode.length / 10);

    const optCode = await readFile(indexPath, "utf8");
    expect(optCode).not.toContain("SmartRouter");
    expect(optCode).not.toContain("ZodObject");
    expect(await exerciseWorker(indexPath)).toEqual(expected);
    // Sibling wasm asset untouched
    const wasmBytes = await readFile(wasmPath);
    expect(wasmBytes.length).toBe(4);
  });

  test("All 5 post-bundle plugins + CLI transport forward structured native Rust diagnostics (compiled & fallback with line/col/spans)", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloykit-plugin-diags-"));
    tempDirs.push(dir);
    await symlink(join(process.cwd(), "node_modules"), join(dir, "node_modules"));

    const entry = join(dir, "worker.ts");
    await writeFile(
      entry,
      `
      import { Hono } from "hono";
      import { z } from "zod";

      const CompiledUser = z.object({ name: z.string().min(2) });
      const EscapedSchema = z.object({ tag: z.string().min(1) });
      const app = new Hono();
      app.get("/ok", (c) => c.json(CompiledUser.safeParse({ name: "Ada" })));
      export function leak(fn: (s: unknown) => unknown) {
        return [EscapedSchema.safeParse({ tag: "a" }), fn(EscapedSchema)];
      }
      export default { fetch: app.fetch };
      `,
    );

    // 1. @alloykit/esbuild (write: false)
    const esbuildDiags: AlloyKitDiagnostic[] = [];
    const esbRes = await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      write: false,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "worker", "import", "default"],
      outfile: join(dir, "esb-mem.mjs"),
      plugins: [
        alloykitEsbuild({
          postBundle: { engine: "rust" },
          target: "cloudflare-workerd-v8",
          onDiagnostic: (d) => esbuildDiags.push(d),
        }),
      ],
    });
    expect(esbRes.outputFiles?.length).toBe(1);
    expect(esbuildDiags.some((d) => d.adapter === "hono" && d.kind === "compiled")).toBe(true);
    expect(esbuildDiags.some((d) => d.adapter === "schema" && d.kind === "compiled")).toBe(true);
    const esbFallback = esbuildDiags.find(
      (d) => d.adapter === "schema" && d.kind === "fallback" && d.code === "schema.escape.fallback",
    );
    expect(esbFallback).toBeDefined();
    expect(esbFallback?.line).toBeGreaterThanOrEqual(1);
    expect(esbFallback?.col).toBeGreaterThanOrEqual(1);
    expect(esbFallback?.spanStart).toBeGreaterThanOrEqual(0);
    expect(esbFallback?.spanEnd).toBeGreaterThan(esbFallback?.spanStart ?? 0);

    // Build an unoptimized baseline bundle for Vite, Rolldown, Wrangler, and CLI transport checks
    const baseOut = join(dir, "base-dist", "index.mjs");
    await esbuild.build({
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      conditions: ["workerd", "worker", "import", "default"],
      outfile: baseOut,
    });
    const baseCode = await readFile(baseOut, "utf8");

    // 2. @alloykit/vite (generateBundle)
    const viteDiags: AlloyKitDiagnostic[] = [];
    const vitePlugin = alloykitVitePostBundle({
      engine: "rust",
      target: "cloudflare-workerd-v8",
      onDiagnostic: (d) => viteDiags.push(d),
    }) as unknown as {
      generateBundle: (opts: unknown, bundle: Record<string, { type: string; isEntry?: boolean; code?: string }>) => Promise<void>;
    };
    await vitePlugin.generateBundle({}, { "index.mjs": { type: "chunk", isEntry: true, code: baseCode } });
    expect(viteDiags.some((d) => d.adapter === "schema" && d.kind === "fallback")).toBe(true);
    expect(viteDiags.some((d) => d.adapter === "hono" && d.kind === "compiled")).toBe(true);

    // 3. @alloykit/rolldown (generateBundle)
    const rollDiags: AlloyKitDiagnostic[] = [];
    const rollPlugin = alloykitRolldown({
      engine: "rust",
      target: "cloudflare-workerd-v8",
      onDiagnostic: (d) => rollDiags.push(d),
    });
    await rollPlugin.generateBundle({}, { "index.mjs": { type: "chunk", isEntry: true, code: baseCode } });
    expect(rollDiags.some((d) => d.adapter === "schema" && d.kind === "fallback")).toBe(true);
    expect(rollDiags.some((d) => d.adapter === "hono" && d.kind === "compiled")).toBe(true);

    // 4. @alloykit/bun (Bun.build)
    const bunDiags: AlloyKitDiagnostic[] = [];
    const bunOutDir = join(dir, "bun-out");
    const bunRes = await Bun.build({
      entrypoints: [entry],
      outdir: bunOutDir,
      target: "browser",
      format: "esm",
      plugins: [
        alloykitBunPostBundle({
          engine: "rust",
          target: "oven-bun-jsc",
          onDiagnostic: (d) => bunDiags.push(d),
        }),
      ],
    });
    expect(bunRes.success).toBe(true);
    expect(bunDiags.some((d) => d.adapter === "schema" && d.kind === "fallback")).toBe(true);
    expect(bunDiags.some((d) => d.adapter === "hono" && d.kind === "compiled")).toBe(true);

    // 5. @alloykit/wrangler (optimizeWranglerOutdir)
    const wranglerDiags: AlloyKitDiagnostic[] = [];
    const wranglerRes = await optimizeWranglerOutdir(join(dir, "base-dist"), {
      engine: "rust",
      target: "cloudflare-workerd-v8",
      onDiagnostic: (d) => wranglerDiags.push(d),
    });
    expect(wranglerDiags.some((d) => d.adapter === "schema" && d.kind === "fallback")).toBe(true);
    expect(wranglerRes.files[0]?.diagnostics?.some((d) => d.source === "schema" && d.kind === "fallback")).toBe(true);

    // 6. CLI transport parity (`compileBundleNative` with explicit `binaryPath`)
    const binPath = resolveNativeAlloycBinary();
    expect(binPath).not.toBeNull();
    const cliRes = await compileBundleNative(baseCode, {
      filePath: "index.mjs",
      target: "cloudflare-workerd-v8",
      ...(binPath ? { binaryPath: binPath } : {}),
    });
    expect(cliRes.transport).toBe("cli");
    expect(cliRes.diagnostics?.some((d) => d.source === "schema" && d.kind === "fallback")).toBe(true);
    expect(cliRes.diagnostics?.some((d) => d.source === "hono" && d.kind === "compiled")).toBe(true);
  });
});
