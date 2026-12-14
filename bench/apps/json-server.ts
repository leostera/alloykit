import { execFileSync, spawn } from "node:child_process";
import { copyFileSync, cpSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { createInterface } from "node:readline";
import { build, type BuildOptions, version } from "esbuild";
import { sha256 } from "./bundle";
import { sourceCache } from "./fixtures";
import { sourcePin, type HttpCase } from "./http";

// This release passes only the port to tinyhttp, even with --host, and
// prints the requested port (zero). Bind both variants to loopback and
// signal the actual port on listen without warming any request handler.
const loopback = `
import { Server } from "node:http";
const listen = Server.prototype.listen;
Server.prototype.listen = function (port, host, callback) {
  if (port !== 0 || host !== undefined || typeof callback !== "function") {
    throw new Error("Unexpected JSON Server listener");
  }
  this.once("listening", () => {
    const { address, port } = this.address();
    if (address !== "127.0.0.1") throw new Error("Expected loopback");
    console.log("alloykit-port=" + port);
  });
  return listen.call(this, 0, "127.0.0.1", callback);
};
`;
const args = ["db.json", "--host", "127.0.0.1", "--port", "0"];

export async function prepareJsonServer(root: string) {
  const pin = sourcePin("typicode/json-server");
  const { repo, commit } = pin;
  const source = resolve(root, "source");
  const dist = resolve(root, "dist");
  const file = join(dist, "index.mjs");
  mkdirSync(source);
  const tar = execFileSync("git", [
    "--no-replace-objects", "--git-dir", sourceCache({ repo, commit }), "archive", "--format=tar", commit,
    "src", "tsconfig.json", "package.json", "pnpm-lock.yaml", "views", "public",
  ]);
  execFileSync("tar", ["-xf", "-", "-C", source], { input: tar });
  const entry = "src/bin.ts";
  const entrySha256 = sha256(readFileSync(join(source, entry)));
  if (pin.entry !== entry || pin.entrySha256 !== entrySha256) {
    throw new Error("JSON Server entry mismatch");
  }
  const lock = () => sha256(readFileSync(join(source, "pnpm-lock.yaml")));
  const lockSha256 = pin.lockSha256?.["pnpm-lock.yaml"];
  if (lock() !== lockSha256) throw new Error("Unexpected JSON Server lock");
  const home = resolve(root, "build-home");
  mkdirSync(home);
  const env = { HOME: home, PATH: process.env.PATH ?? "", CI: "1" };
  const install = ["install", "--prod", "--frozen-lockfile", "--ignore-scripts"];
  const pnpm = execFileSync("pnpm", ["--version"], { cwd: source, env, encoding: "utf8" }).trim();
  execFileSync("pnpm", install, { cwd: source, env, timeout: 180_000 });
  if (lock() !== lockSha256) throw new Error("JSON Server lock changed during installation");
  const options = {
    entryPoints: [entry], platform: "node", target: "node22", format: "esm",
    bundle: true, minify: true, sourcemap: "linked", define: { "process.env.NODE_ENV": '"production"' },
  } satisfies BuildOptions;
  // pnpm resolves symlinks in dependency paths. Use that same root for
  // esbuild so /var and /private/var cannot leak a trial UUID into the map.
  await build({ ...options, absWorkingDir: realpathSync(source), outfile: relative(source, file) });
  for (const path of ["views", "public", "package.json"]) {
    cpSync(join(source, path), join(dist, path), { recursive: true });
  }
  return {
    file,
    provenance: {
      repo, commit, entry, entrySha256, lockSha256, pnpm, install, esbuild: version, options, args,
      listener: "Node --import forces loopback and reports the ephemeral port",
      listenerSha256: sha256(loopback), databaseSha256: sha256(database),
    },
  };
}

const authors = Array.from({ length: 12 }, (_, i) => ({ id: `a${i}`, name: `Author ${i}` }));
const posts = Array.from({ length: 480 }, (_, i) => ({
  id: `p${i}`, authorId: `a${i % authors.length}`, title: `Café ⟁ ${i}`,
  category: i % 4, score: (17 * i) % 480,
}));
const database = JSON.stringify({ authors, posts });
const ranked = posts.filter(p => p.category === 2).sort((a, b) => b.score - a.score);
const page = "/posts?category=2&_sort=-score&_per_page=10&_page=";
const created = { authorId: "a7", title: 'New "☕" story', category: 2, score: 999 };
const record = { ...created, id: ":createdId" };
const patch = { title: "Revised ⟁", score: 3 };
const updated = { ...record, ...patch };
const path = "/posts/:createdId";
const json = { "content-type": "application/json" };

function request(method: string, path: string, status: number, response: unknown, body?: unknown): HttpCase {
  return {
    method, path, status, headers: json, body: JSON.stringify(response, null, 2),
    ...(body === undefined ? {} : { requestBody: JSON.stringify(body), requestHeaders: json }),
  };
}

export const jsonServerCases: HttpCase[] = [
  { ...request("GET", "/posts/p391", 200, posts[391]), timed: true },
  { ...request("GET", "/posts/p83?_embed=author", 200, { ...posts[83], author: authors[11] }), timed: true },
  { ...request("GET", "/posts?score:gte=472&_sort=score", 200,
    posts.filter(p => p.score >= 472).sort((a, b) => a.score - b.score)), timed: true },
  { ...request("GET", page + "3", 200, {
    first: 1, prev: 2, next: 4, last: 12, pages: 12, items: 120, data: ranked.slice(20, 30),
  }), timed: true },
  request("POST", "/posts", 400, { error: "Body must be a JSON object" }, []),
  { ...request("POST", "/posts", 201, record, created), generatedId: true },
  request("GET", path, 200, record),
  request("GET", page + "1", 200, {
    first: 1, prev: null, next: 2, last: 13, pages: 13, items: 121, data: [record, ...ranked.slice(0, 9)],
  }),
  request("PATCH", path, 200, updated, patch),
  request("GET", path, 200, updated),
  request("DELETE", path, 200, updated),
  request("GET", path, 404, { error: "Not Found" }),
  request("GET", page + "1", 200, {
    first: 1, prev: null, next: 2, last: 12, pages: 12, items: 120, data: ranked.slice(0, 10),
  }),
];

export function seedDatabase(dir: string) {
  writeFileSync(join(dir, "db.json"), database, { flag: "wx" });
}

// A correct HTTP response can still hide a lost write or an unintended mutation.
// Keep this check outside the timed workload, once per preflight request.
export function databaseVerifier(dir: string) {
  // The upstream normalized adapter adds this field on its first write.
  const $schema = "./node_modules/json-server/schema.json";
  let expected: unknown = { authors, posts };
  return (c: HttpCase, id: string | undefined) => {
    if (c.generatedId || c.method === "PATCH") {
      if (!id) throw new Error("Expected the new record ID");
      expected = { $schema, authors, posts: [...posts, { ...(c.generatedId ? created : updated), id }] };
    } else if (c.method === "DELETE") {
      expected = { $schema, authors, posts };
    }
    const actual = JSON.parse(readFileSync(join(dir, "db.json"), "utf8"));
    if (!isDeepStrictEqual(actual, expected)) throw new Error(`Unexpected database after ${c.method} ${c.path}`);
  };
}

export async function startJsonServer(binary: string, dir: string, entry: string) {
  if (!/^[a-zA-Z0-9_-]+\.mjs$/.test(entry)) throw new Error("Expected a JSON Server .mjs basename");
  // Preserve the package layout used by ../views and ../package.json.
  mkdirSync(join(dir, "lib"));
  copyFileSync(join(dir, entry), join(dir, "lib", entry));
  seedDatabase(dir);
  writeFileSync(join(dir, "loopback.mjs"), loopback, { flag: "wx" });
  const startedAt = performance.now();
  const child = spawn(binary, ["--import", "./loopback.mjs", "./lib/" + entry, ...args], {
    cwd: dir, env: { HOME: dir, NODE_ENV: "production" }, stdio: ["ignore", "pipe", "pipe"],
  });
  const stopped = new Promise<void>(resolve => child.once("close", () => resolve()));
  const lines = createInterface({ input: child.stdout });
  let diagnostic = "";
  child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
    diagnostic = (diagnostic + chunk).slice(-2048);
  });
  async function close() {
    const kill = setTimeout(() => child.kill("SIGKILL"), 1_000);
    try {
      if (child.pid && child.exitCode === null && child.signalCode === null) child.kill("SIGTERM");
      await stopped;
    } finally {
      clearTimeout(kill);
    }
  }
  const deadline = AbortSignal.timeout(10_000);
  try {
    const port = await new Promise<number>((resolve, reject) => {
      child.once("error", reject);
      child.once("close", code => reject(new Error(`JSON Server exited before listening (${code}) ${diagnostic}`)));
      deadline.onabort = () => reject(new Error(`JSON Server listener timed out ${diagnostic}`));
      lines.on("line", line => {
        const match = /^alloykit-port=(\d+)$/.exec(line);
        if (match && Number(match[1]) > 0 && Number(match[1]) <= 65535) resolve(Number(match[1]));
      });
    });
    if (!child.pid) throw new Error("Missing JSON Server PID");
    return {
      url: `http://127.0.0.1:${port}`, startedAt, readyMs: performance.now() - startedAt, pid: child.pid, close,
      verifyState: databaseVerifier(dir),
    };
  } catch (error) {
    await close();
    throw error;
  } finally {
    deadline.onabort = null;
    lines.close();
  }
}
