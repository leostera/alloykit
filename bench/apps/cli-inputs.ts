import { deepStrictEqual, ok, strictEqual } from "node:assert";

export const CLI_PACKAGES = {
  pi: {
    name: "@earendil-works/pi-coding-agent", version: "1.10.0",
    entry: "dist/bundle/cli.js", bundles: ["dist/bundle"],
  },
  prettier: {
    name: "prettier", version: "3.10.3", entry: "bin/prettier.cjs",
    bundles: ["internal/legacy-cli.mjs", "index.mjs", "plugins/typescript.mjs", "plugins/estree.mjs"],
  },
  marked: { name: "marked", version: "18.4.1", entry: "bin/marked.js", bundles: ["lib/marked.esm.js"] },
  terser: { name: "terser", version: "5.51.4", entry: "bin/terser", bundles: ["dist/bundle.min.js"] },
} as const;

export type NodeCli = keyof typeof CLI_PACKAGES;
export const CLI_IDS = ["pi", "opencode", "prettier", "marked", "terser"] as const;
export type Cli = typeof CLI_IDS[number];

export interface FileOperation {
  description: string;
  args: string[];
  input: string;
  source: string;
  output: string;
  verify: (text: string) => void;
}

// Exercise a branched session with Unicode and embedded markup. Validate the
// entire serialized tree independently of whether the two HTML files agree.
function piExport(): FileOperation {
  const start = Date.UTC(2024, 0, 1);
  const header = {
    type: "session", version: 3, id: "00000000-0000-4000-8000-000000000001",
    timestamp: new Date(start).toISOString(), cwd: "/project",
  };
  const id = (n: number) => n.toString(16).padStart(8, "0");
  const entries = Array.from({ length: 100 }, (_, i) => {
    const timestamp = start + (i + 1) * 1000;
    const text = `Review change ${i} café 漢字 & </script> 😀\n` + "```ts\nconst count = " + i + ";\n```";
    const content = [{ type: "text", text }];
    const message = i % 2 ? {
      role: "assistant", content, api: "openai-responses", provider: "openai", model: "offline-fixture",
      usage: {
        input: 8, output: 12, cacheRead: 0, cacheWrite: 0, totalTokens: 20,
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
      },
      stopReason: "stop", timestamp,
    } : { role: "user", content, timestamp };
    return {
      type: "message", id: id(i + 1), parentId: !i ? null : id(i === 50 ? 26 : i),
      timestamp: new Date(timestamp).toISOString(), message,
    };
  });
  return {
    description: "Export a branched 100-message session to HTML",
    args: ["--offline", "--export", "session.jsonl", "session.html"],
    input: "session.jsonl", source: [header, ...entries].map(x => JSON.stringify(x)).join("\n") + "\n",
    output: "session.html",
    verify(html) {
      ok(html.startsWith("<!DOCTYPE html>") && html.includes("<title>Session Export</title>"));
      ok(!/\{\{(CSS|JS|THEME_VARS|HIGHLIGHT_JS|SESSION_DATA|MARKED_JS)\}\}/.test(html));
      const slots = [...html.matchAll(/<script id="session-data" type="application\/json">([A-Za-z0-9+/=]+)<\/script>/g)];
      strictEqual(slots.length, 1);
      const data = JSON.parse(Buffer.from(slots[0]![1]!, "base64").toString("utf8"));
      deepStrictEqual(data, { header, entries, leafId: entries.at(-1)!.id });
    },
  };
}

export function operation(app: NodeCli): FileOperation {
  const lines = (fn: (n: number) => string) => Array.from({ length: 300 }, (_, i) => fn(i)).join("");
  switch (app) {
    case "pi": return piExport();
    case "prettier": return {
      description: "Format 300 TypeScript records in place",
      args: ["--write", "--no-config", "--ignore-path", "/dev/null", "users.ts", "--log-level", "silent"],
      input: "users.ts", output: "users.ts",
      source: lines(i => `export const user${i}={ active:${i%2===0},label:"café ${i}",id:${i} }\n`),
      verify: result => strictEqual(result, lines(i =>
        `export const user${i} = { active: ${i%2===0}, label: "café ${i}", id: ${i} };\n`)),
    };
    case "marked": return {
      description: "Render a 300-section Markdown document to HTML",
      args: ["-i", "review.md", "-o", "review.html"], input: "review.md", output: "review.html",
      source: lines(i => `# Review ${i}\n\n**Ready** & café\n\n`),
      verify: result => strictEqual(result, lines(i =>
        `<h1>Review ${i}</h1>\n<p><strong>Ready</strong> &amp; café</p>\n`)),
    };
    case "terser": return {
      description: "Compress a module with 300 named exports",
      args: ["input.js", "--module", "--compress", "--mangle", "-o", "output.js"],
      input: "input.js", output: "output.js",
      source: lines(i => `export function example${i}(){return ${i} + 2}\n`),
      verify: result => strictEqual(result, lines(i => `export function example${i}(){return ${i+2}}`)),
    };
  }
}
