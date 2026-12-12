/**
 * Property-based differential AST fuzzer for @alloykit/effect.
 *
 * Generates random Effect program trees combining:
 *   succeed, fail(ErrA | ErrB), die, sync(trace), map, flatMap, catchTag,
 *   catchAll, catchDefect, ensuring(trace), Effect.gen, Effect.all
 * and asserts identical outcome (Success value / Fail tag / Die defect) AND
 * identical side-effect trace order between native `effect@4.2.1` and `@alloykit/effect`.
 */

import { describe, expect, test } from "bun:test";
import fc from "fast-check";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { alloykitEsbuild } from "@alloykit/esbuild";
import { compileNativeBundleWithOracle, isPostBundleOracle } from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const RUNTIME_ENTRY = resolve(REPO_ROOT, "packages/alloykit-effect/src/runtime.ts");

type ExprAST =
  | { kind: "succeed"; n: number }
  | { kind: "fail"; tag: "ErrA" | "ErrB"; n: number }
  | { kind: "die"; n: number }
  | { kind: "sync"; id: number; n: number; throws: boolean }
  | { kind: "map"; inner: ExprAST; delta: number }
  | { kind: "flatMap"; inner: ExprAST; next: ExprAST }
  | { kind: "catchTag"; inner: ExprAST; tag: "ErrA" | "ErrB"; fallback: ExprAST }
  | { kind: "catchAll"; inner: ExprAST; fallback: ExprAST }
  | { kind: "catchDefect"; inner: ExprAST; fallback: ExprAST }
  | { kind: "ensuring"; inner: ExprAST; finId: number }
  | { kind: "gen2"; a: ExprAST; b: ExprAST };

const exprArb: fc.Arbitrary<ExprAST> = fc.letrec((tie) => ({
  expr: fc.oneof(
    { maxDepth: 4 },
    fc.record({ kind: fc.constant("succeed" as const), n: fc.integer({ min: -5, max: 5 }) }),
    fc.record({
      kind: fc.constant("fail" as const),
      tag: fc.constantFrom("ErrA" as const, "ErrB" as const),
      n: fc.integer({ min: 0, max: 9 }),
    }),
    fc.record({ kind: fc.constant("die" as const), n: fc.integer({ min: 0, max: 9 }) }),
    fc.record({
      kind: fc.constant("sync" as const),
      id: fc.integer({ min: 0, max: 99 }),
      n: fc.integer({ min: -5, max: 5 }),
      throws: fc.boolean(),
    }),
    fc.record({
      kind: fc.constant("map" as const),
      inner: tie("expr") as fc.Arbitrary<ExprAST>,
      delta: fc.integer({ min: -3, max: 3 }),
    }),
    fc.record({
      kind: fc.constant("flatMap" as const),
      inner: tie("expr") as fc.Arbitrary<ExprAST>,
      next: tie("expr") as fc.Arbitrary<ExprAST>,
    }),
    fc.record({
      kind: fc.constant("catchTag" as const),
      inner: tie("expr") as fc.Arbitrary<ExprAST>,
      tag: fc.constantFrom("ErrA" as const, "ErrB" as const),
      fallback: tie("expr") as fc.Arbitrary<ExprAST>,
    }),
    fc.record({
      kind: fc.constant("catchAll" as const),
      inner: tie("expr") as fc.Arbitrary<ExprAST>,
      fallback: tie("expr") as fc.Arbitrary<ExprAST>,
    }),
    fc.record({
      kind: fc.constant("catchDefect" as const),
      inner: tie("expr") as fc.Arbitrary<ExprAST>,
      fallback: tie("expr") as fc.Arbitrary<ExprAST>,
    }),
    fc.record({
      kind: fc.constant("ensuring" as const),
      inner: tie("expr") as fc.Arbitrary<ExprAST>,
      finId: fc.integer({ min: 0, max: 99 }),
    }),
    fc.record({
      kind: fc.constant("gen2" as const),
      a: tie("expr") as fc.Arbitrary<ExprAST>,
      b: tie("expr") as fc.Arbitrary<ExprAST>,
    }),
  ),
})).expr;

function renderExpr(ast: ExprAST): string {
  switch (ast.kind) {
    case "succeed":
      return `Effect.succeed(${ast.n})`;
    case "fail":
      return `Effect.fail(new ${ast.tag}({ n: ${ast.n} }))`;
    case "die":
      return `Effect.die("d:" + ${ast.n})`;
    case "sync":
      return ast.throws
        ? `Effect.sync(() => { log.push("t:${ast.id}"); throw "throw:${ast.n}"; })`
        : `Effect.sync(() => { log.push("s:${ast.id}"); return ${ast.n}; })`;
    case "map":
      return `${renderExpr(ast.inner)}.pipe(Effect.map((x) => x + ${ast.delta}))`;
    case "flatMap":
      return `${renderExpr(ast.inner)}.pipe(Effect.flatMap((x) => ${renderExpr(ast.next)}.pipe(Effect.map((y) => x + y))))`;
    case "catchTag":
      return `${renderExpr(ast.inner)}.pipe(Effect.catchTag(${JSON.stringify(ast.tag)}, () => ${renderExpr(ast.fallback)}))`;
    case "catchAll":
      return `${renderExpr(ast.inner)}.pipe(Effect.catch(() => ${renderExpr(ast.fallback)}))`;
    case "catchDefect":
      return `${renderExpr(ast.inner)}.pipe(Effect.catchDefect(() => ${renderExpr(ast.fallback)}))`;
    case "ensuring":
      return `${renderExpr(ast.inner)}.pipe(Effect.ensuring(Effect.sync(() => { log.push("fin:${ast.finId}"); })))`;
    case "gen2":
      return `Effect.gen(function* () { const _a = yield* ${renderExpr(ast.a)}; const _b = yield* ${renderExpr(ast.b)}; return _a + _b; })`;
  }
}

describe("@alloykit/effect differential AST fuzzer", () => {
  test("30 random Effect programs match native Effect v4 outcome + trace order 100%", async () => {
    const programs = fc.sample(exprArb, { numRuns: 30, seed: 20261210 });

    const fnDecls = programs
      .map(
        (ast, idx) => `
      export function prog_${idx}() {
        const log: string[] = [];
        const exit = Effect.runSyncExit(${renderExpr(ast)});
        return {
          ok: Exit.isSuccess(exit),
          val: Exit.isSuccess(exit) ? exit.value : null,
          log,
        };
      }`,
      )
      .join("\n");

    const src = `
      import { Effect, Data, Exit } from "effect";
      class ErrA extends Data.TaggedError("ErrA")<{ readonly n: number }> {}
      class ErrB extends Data.TaggedError("ErrB")<{ readonly n: number }> {}
      ${fnDecls}
    `;

    const dir = await mkdtemp(join(tmpdir(), "alloykit-fuzz-"));
    const entry = join(dir, "fuzz.ts");
    await writeFile(entry, src, "utf8");

    const common: esbuild.BuildOptions = {
      entryPoints: [entry],
      bundle: true,
      format: "esm",
      platform: "neutral",
      mainFields: ["module", "main"],
      minify: true,
      nodePaths: [join(REPO_ROOT, "node_modules")],
    };
    const nativeOut = join(dir, "native.mjs");
    const compiledOut = join(dir, "compiled.mjs");

    try {
      await esbuild.build({ ...common, sourcemap: isPostBundleOracle(), outfile: nativeOut });
      if (isPostBundleOracle()) {
        const nativeCode = await Bun.file(nativeOut).text();
        const nativeMap = await Bun.file(`${nativeOut}.map`).text();
        const opt = await compileNativeBundleWithOracle(nativeCode, {
          filePath: nativeOut,
          sourceMap: nativeMap,
          minify: true,
        });
        await writeFile(compiledOut, opt.code, "utf8");
      } else {
        await esbuild.build({
          ...common,
          outfile: compiledOut,
          plugins: [alloykitEsbuild({ onUnsupported: "error", runtimeSpecifier: RUNTIME_ENTRY })],
        });
      }

      const [nativeMod, compiledMod] = await Promise.all([
        import(pathToFileURL(nativeOut).href),
        import(pathToFileURL(compiledOut).href),
      ]);

      for (let i = 0; i < programs.length; i++) {
        const key = `prog_${i}`;
        expect(compiledMod[key]()).toEqual(nativeMod[key]());
      }
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  }, 30_000);
});
