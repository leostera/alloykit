import { afterAll, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { rolldown } from "rolldown";
import { build } from "vite";
import { decodeInlineSourceMap, inlineSourceMapUrl, splitSourceMapComment } from "@alloykit/alloyc";
import { alloykitRolldown } from "@alloykit/rolldown";
import { alloykitVite } from "@alloykit/vite";

const root = mkdtempSync(join(tmpdir(), "alloykit-maps-"));
afterAll(() => rmSync(root, { recursive: true, force: true }));

const input = join(root, "entry.ts");
const check = [
  "export function check(text: string) {",
  "  const value = Number(text);",
  '  if (!Number.isFinite(value)) throw new RangeError("invalid quantity");',
  "  return value;",
  "}",
].join("\n");
writeFileSync(join(root, "check.ts"), check);
writeFileSync(input, 'import { check } from "./check";\nconsole.log(check(globalThis.name || "bad"));');

for (const host of ["vite", "rolldown"]) {
  describe(host + " source maps", () => {
    for (const sourcemap of [true, "inline", "hidden", false] as const) {
      test("source map mode " + sourcemap, async () => {
        const dir = join(root, host + "-" + sourcemap);
        const entryFileNames = "chunks/start.mjs";
        const output = {
          dir, entryFileNames, sourcemap,
          sourcemapFileNames: "maps/nested/[name]-[hash].map",
          sourcemapDebugIds: true,
        };
        let downstream = "";
        const probe = {
          name: "read-chunk-map",
          generateBundle(_: unknown, bundle: Record<string, { type: string; map?: unknown }>) {
            downstream = JSON.stringify(bundle[entryFileNames]?.map ?? null);
          },
        };
        const options = { onUnsupported: "error" } as const;
        if (host === "vite") {
          await build({
            root, configFile: false, logLevel: "silent",
            plugins: [alloykitVite(options), probe],
            build: {
              outDir: dir, minify: false, sourcemap,
              rolldownOptions: { input, output },
            },
          });
        } else {
          const bundle = await rolldown({ input, plugins: [alloykitRolldown(options), probe] });
          try {
            await bundle.write(output);
          } finally {
            await bundle.close();
          }
        }

        const file = join(dir, entryFileNames);
        const code = readFileSync(file, "utf8");
        const links = code.match(/\/\/# sourceMappingURL=\S+/g) ?? [];
        const maps = readdirSync(dir, { recursive: true, encoding: "utf8" })
          .filter(f => f.endsWith(".map"));
        expect(links.length).toBe(sourcemap === false || sourcemap === "hidden" ? 0 : 1);
        expect(maps.length).toBe(sourcemap === true || sourcemap === "hidden" ? 1 : 0);
        if (!sourcemap) {
          expect(downstream).toBe("null");
          return;
        }

        const url = splitSourceMapComment(code).url;
        const json = sourcemap === "inline"
          ? decodeInlineSourceMap(url!)
          : readFileSync(join(dir, maps[0]!), "utf8");
        const map = JSON.parse(json);
        expect(JSON.parse(downstream)).toEqual(map);
        expect(map.sourcesContent).toContain(check);
        expect(map.debugId).toBeTruthy();
        expect(code).toContain("//# debugId=" + map.debugId);
        if (sourcemap === true) expect(url).toBe("../" + maps[0]);
        if (sourcemap === "hidden") {
          // Deliberately link this private test copy to query the hidden sidecar.
          writeFileSync(file, code + "\n//# sourceMappingURL=../" + maps[0]);
        }
        const run = spawnSync("node", ["--enable-source-maps", file], { encoding: "utf8" });
        expect(run.status).toBe(1);
        expect(run.stderr).toContain("RangeError: invalid quantity");
        expect(run.stderr).toMatch(/    at .*check\.ts:3:\d+/);
      });
    }
  });
}

test("external source map base URL is preserved", async () => {
  const bundle = await rolldown({ input, plugins: [alloykitRolldown({ onUnsupported: "error" })] });
  try {
    const { output } = await bundle.generate({
      sourcemap: true, entryFileNames: "js/start.mjs",
      sourcemapFileNames: "maps/[name].map",
      sourcemapBaseUrl: "https://example.test/assets/",
    });
    const chunk = output.find(o => o.type === "chunk")!;
    expect(splitSourceMapComment(chunk.code).url).toBe("https://example.test/assets/maps/entry.map");
  } finally {
    await bundle.close();
  }
});

test("disabling emission removes just the selected chunk's sidecar", async () => {
  const source = JSON.stringify({ version: 3, sources: ["entry.ts"], names: [], mappings: "AAAA" });
  const entry = {
    type: "chunk", isEntry: true, map: JSON.parse(source), sourcemapFileName: "maps/a.map",
    code: "export const n = 2 + 3;\n//# sourceMappingURL=maps/a.map",
  } as const;
  const bundle = {
    "a.mjs": entry,
    "maps/a.map": { type: "asset", source: new TextEncoder().encode(source) },
    "b.mjs": { type: "chunk", isEntry: false, code: "export const b=1;\n//# sourceMappingURL=b.mjs.map" },
    "b.mjs.map": { type: "asset", source },
  } as const;
  await alloykitRolldown({ emitSourceMap: false, onUnsupported: "error" }).generateBundle(
    { sourcemap: true }, bundle,
  );
  expect(entry.map).toBeNull();
  expect(entry.code).not.toContain("sourceMappingURL");
  expect(bundle).not.toHaveProperty(["maps/a.map"]);
  expect(bundle["b.mjs.map"].source).toBe(source);
  expect(bundle["b.mjs"].code).toContain("sourceMappingURL=b.mjs.map");
});

test("invalid map leaves both chunk and asset intact on fallback", async () => {
  const entry = { type: "chunk", code: "export const x=1;\n//# sourceMappingURL=a.mjs.map" } as const;
  const asset = { type: "asset", source: "malformed" } as const;
  const before = { ...entry };
  const diagnostics: string[] = [];
  await alloykitRolldown({ onDiagnostic: d => diagnostics.push(d.kind) }).generateBundle(
    { sourcemap: true }, { "a.mjs": entry, "a.mjs.map": asset },
  );
  expect(diagnostics).toEqual(["fallback"]);
  expect(entry).toEqual(before);
  expect(asset.source).toBe("malformed");
});

test("standalone map comments, UTF-8 inline data and directive lookalikes", () => {
  const code = 'const s = `\n//# sourceMappingURL=foo.map`;';
  expect(splitSourceMapComment(code)).toEqual({ code });
  const json = '{"version":3,"sources":["café.ts"],"names":[],"mappings":"AAAA"}';
  const url = inlineSourceMapUrl(json);
  expect(decodeInlineSourceMap(url)).toBe(json);
  expect(decodeInlineSourceMap("data:application/json," + encodeURIComponent(json))).toBe(json);
  expect(splitSourceMapComment(code + "\r\n//@ sourceMappingURL=" + url + "\r\n")).toEqual({
    code: code + "\r\n", url,
  });
  expect(() => decodeInlineSourceMap("data:application/json;base64,invalid")).toThrow();
});
