import { afterEach, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { build } from "esbuild";
import { resolveNativeAlloycBinary } from "@alloykit/alloyc";
import { alloykitEsbuild } from "@alloykit/esbuild";

const source = `type Quantity = number;
export function charge(value: Quantity) {
  if (value < 0) {
    throw Error("失敗 🧾");
  }
  return value * 2;
}
try { charge(-1) } catch (error) { console.log((error as Error).stack) }
`;
const options = {
  stdin: { contents: source, sourcefile: "order.ts", loader: "ts" },
  bundle: true,
  format: "esm",
  platform: "node",
  target: "es2022",
  outfile: "app.mjs",
} as const;
const plugin = () => alloykitEsbuild({ target: "node", onUnsupported: "error" });

const dirs: string[] = [];
async function fixture() {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-esbuild-map-"));
  dirs.push(dir);
  return dir;
}

afterEach(async () => {
  for (const dir of dirs.splice(0)) await rm(dir, { recursive: true, force: true });
});

function stack(js: string) {
  const output = execFileSync("node", ["--enable-source-maps", js], { encoding: "utf8" });
  expect(output).toContain("失敗 🧾");
  return output.split("\n")[1]!;
}

function checkMap(json: string) {
  const map = JSON.parse(json);
  expect(map.version).toBe(3);
  expect(map.sources).toEqual(["order.ts"]);
  expect(map.sourcesContent).toEqual([source]);
  expect(map.mappings.length).toBeGreaterThan(0);
}

for (const write of [false, true]) {
  for (const sourcemap of [false, true, "inline", "external", "linked", "both"] as const) {
    test(`esbuild JS map delivery for sourcemap=${sourcemap}, write=${write}`, async () => {
      const dir = await fixture();
      const result = await build({
        ...options, absWorkingDir: dir, write, sourcemap, plugins: [plugin()],
      });
      expect(result.metafile).toBeUndefined();
      for (const file of result.outputFiles ?? []) {
        expect(file.text).toBe(new TextDecoder().decode(file.contents));
        await writeFile(file.path, file.contents);
      }
      const js = join(dir, "app.mjs");
      const code = await readFile(js, "utf8");
      const urls = [...code.matchAll(/^\/\/# sourceMappingURL=(.+)$/gm)].map(m => m[1]!);
      const sidecar = sourcemap && sourcemap !== "inline";
      expect(existsSync(js + ".map")).toBe(sidecar);
      const json = sidecar ? await readFile(js + ".map", "utf8") : undefined;
      if (json !== undefined) checkMap(json);
      if (sourcemap === "inline" || sourcemap === "both") {
        expect(urls).toHaveLength(1);
        expect(urls[0]).toStartWith("data:application/json");
        const inline = Buffer.from(urls[0]!.split(";base64,")[1]!, "base64").toString("utf8");
        checkMap(inline);
        if (sourcemap === "both") expect(inline).toBe(json!);
      } else {
        expect(urls).toEqual(sourcemap === "linked" || sourcemap === true ? ["app.mjs.map"] : []);
      }
      // External maps are deliberately undiscoverable. Make a separate copy
      // with a link so Node can also check the coordinates in that sidecar.
      if (sourcemap === "external") {
        const linked = join(dir, "manual.mjs");
        await writeFile(linked, code + "\n//# sourceMappingURL=app.mjs.map\n");
        expect(stack(linked)).toContain("order.ts:4:11");
      }
      expect(stack(js)).toContain(sourcemap && sourcemap !== "external" ? "order.ts:4:11" : "app.mjs:");
    });
  }
}

test("sourcemap:true on stdout embeds the updated map", async () => {
  const { outfile, ...stdout } = options;
  const result = await build({ ...stdout, write: false, sourcemap: true, plugins: [plugin()] });
  expect(result.outputFiles).toHaveLength(1);
  const js = join(await fixture(), outfile);
  await writeFile(js, result.outputFiles[0]!.contents);
  expect(stack(js)).toContain("order.ts:4:11");
});

test("linked map URL retains esbuild's escaping", async () => {
  const result = await build({
    ...options, outfile: "a #b %.mjs", write: false, sourcemap: "linked", plugins: [plugin()],
  });
  const js = result.outputFiles.find(f => f.path.endsWith(".mjs"))!;
  expect(js.text).toContain("//# sourceMappingURL=a%20%23b%20%25.mjs.map");
});

test("switching from linked to inline ignores stale files even with metafile:false", async () => {
  const dir = await fixture();
  const { outfile, ...rest } = options;
  const disk = { ...rest, absWorkingDir: dir, outdir: "out", outExtension: { ".js": ".mjs" },
    entryNames: "app", metafile: false };
  await build({ ...disk, stdin: { ...options.stdin, sourcefile: "retired.ts" }, sourcemap: "linked" });
  const js = join(dir, "out", outfile);
  const previous = await readFile(js + ".map", "utf8");
  const unrelated = join(dir, "out", "other.js");
  const sentinel = "export const v = 5 + 12;";
  await writeFile(unrelated, sentinel);
  const result = await build({ ...disk, sourcemap: "inline", plugins: [plugin()] });
  expect(result.metafile).toBeUndefined();
  expect(await readFile(unrelated, "utf8")).toBe(sentinel);
  expect(await readFile(js + ".map", "utf8")).toBe(previous);
  expect(stack(js)).toContain("order.ts:4:11");
});

test("explicit JS map opt-out omits current map artifacts", async () => {
  for (const write of [true, false]) {
    const dir = await fixture();
    const result = await build({
      ...options, absWorkingDir: dir, write, sourcemap: "both", metafile: true,
      plugins: [alloykitEsbuild({ sourcemap: false, onUnsupported: "error" })],
    });
    expect(Object.keys(result.metafile.outputs)).toEqual(["app.mjs"]);
    if (result.outputFiles) expect(result.outputFiles).toHaveLength(1);
    const js = join(dir, options.outfile);
    expect(existsSync(js + ".map")).toBeFalse();
    const text = result.outputFiles?.[0]?.text ?? await readFile(js, "utf8");
    expect(text).not.toContain("//# sourceMappingURL=");
  }
});

test("CLI transport preserves sourceRoot, omitted source text and literal map lookalikes", async () => {
  const binaryPath = resolveNativeAlloycBinary();
  expect(binaryPath).not.toBeNull();
  const contents = 'export const label: string = "//# sourceMappingURL=trap"; console.log(label);';
  const result = await build({
    ...options,
    stdin: { ...options.stdin, contents },
    write: false,
    sourcemap: "both",
    sourceRoot: "../typescript/",
    sourcesContent: false,
    plugins: [alloykitEsbuild({ binaryPath: binaryPath!, onUnsupported: "error" })],
  });
  const sidecar = result.outputFiles.find(f => f.path.endsWith(".map"))!.text;
  const map = JSON.parse(sidecar);
  expect(map.file).toBe("app.mjs");
  expect(map.sourceRoot).toBe("../typescript/");
  expect(map.sourcesContent).toBeUndefined();
  const code = result.outputFiles.find(f => f.path.endsWith(".mjs"))!.text;
  expect(Buffer.from(code.split(";base64,")[1]!, "base64").toString("utf8")).toBe(sidecar);
  const js = join(await fixture(), "app.mjs");
  await writeFile(js, code);
  expect(execFileSync("node", [js], { encoding: "utf8" }).trim()).toBe("//# sourceMappingURL=trap");
});

for (const minify of [false, true]) {
  test(`linked stack points into the original map callback after hoisting, esbuild minify=${minify}`, async () => {
    const dir = await fixture();
    await writeFile(join(dir, "price.ts"), `type Units = readonly number[];

export function price(units: Units): number {
  const total = units.map(qty => {
    if (qty < 0) {
      throw new RangeError("Negative quantity");
    }
    return qty * 2;
  }).filter(n => n > 0).reduce((a, b) => a + b, 0);
  if (total > 20) {
    throw new Error("Budget exceeded");
  }
  return total;
}
`);
    await writeFile(join(dir, "order.ts"), `import { price } from "./price.ts";

export function submit(units: number[]) {
  const value = price(units);
  return String(value);
}

for (const input of [[-1], [7, 5]]) {
  try {
    submit(input);
  } catch (e) {
    console.log(JSON.stringify((e as Error).stack));
  }
}
`);
    await build({
      absWorkingDir: dir, entryPoints: ["order.ts"], outfile: "app.mjs",
      platform: "node", format: "esm", target: "es2022", bundle: true, minify,
      sourcemap: "linked", plugins: [plugin()],
    });
    const stdout = execFileSync("node", ["--enable-source-maps", join(dir, "app.mjs")], {
      encoding: "utf8",
    });
    const traces = stdout.trim().split("\n").map(line => JSON.parse(line).split("\n"));
    expect(traces[0][0]).toBe("RangeError: Negative quantity");
    expect(traces[1][0]).toBe("Error: Budget exceeded");
    // Minification can remove 'new'. Accept the constructor or the 'new' token.
    expect(traces[0][1]).toMatch(/price\.ts:6:(13|17)\)?$/);
    expect(traces[1][1]).toMatch(/price\.ts:11:(11|15)\)?$/);
  });
}
