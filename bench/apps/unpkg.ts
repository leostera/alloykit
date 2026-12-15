import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { build, type BuildOptions, version } from "esbuild";
import { sha256 } from "./bundle";
import { sourceCache } from "./fixtures";
import { type HttpCase, sourcePin } from "./http";
import { startConfiguredWorker } from "./workerd";

const compatibilityDate = "2026-01-01";

function contentDigest(text: string): string {
  return "sha256=:" + createHash("sha256").update(text, "utf8").digest("base64") + ":";
}

function integrityHash(text: string): string {
  return "sha256-" + createHash("sha256").update(text, "utf8").digest("base64");
}

const demoIndexJs = `export function greet(name) {
  const greeting = "Hello, " + name + "!";
  return greeting;
}
`;

const demoStylesCss = `.hero {
  display: flex;
  align-items: center;
  accent-color: #2563eb;
  color: #0f172a;
}
`;

const demoPkgJson = JSON.stringify({ name: "demo-pkg", version: "2.0.0", main: "index.js" }, null, 2);
const alphaPkgJson = JSON.stringify({ name: "alpha-pkg", version: "1.5.0", main: "index.js" }, null, 2);

const originFixtures = {
  packages: {
    "demo-pkg": {
      name: "demo-pkg",
      description: "Deterministic UNPKG benchmark package",
      "dist-tags": { latest: "2.0.0", legacy: "1.2.0" },
      time: {
        "1.0.0": "2024-01-01T00:00:00.000Z",
        "1.2.0": "2024-06-01T00:00:00.000Z",
        "2.0.0": "2025-01-15T00:00:00.000Z",
      },
      versions: {
        "1.0.0": { name: "demo-pkg", version: "1.0.0", license: "MIT" },
        "1.2.0": { name: "demo-pkg", version: "1.2.0", license: "MIT" },
        "2.0.0": {
          name: "demo-pkg",
          version: "2.0.0",
          license: "MIT",
          homepage: "https://example.com/demo-pkg",
          repository: { type: "git", url: "https://github.com/example/demo-pkg.git" },
        },
      },
    },
    "alpha-pkg": {
      name: "alpha-pkg",
      description: "Second deterministic UNPKG benchmark package",
      "dist-tags": { latest: "1.5.0" },
      time: {
        "1.0.0": "2024-02-01T00:00:00.000Z",
        "1.5.0": "2025-02-01T00:00:00.000Z",
      },
      versions: {
        "1.0.0": { name: "alpha-pkg", version: "1.0.0", license: "Apache-2.0" },
        "1.5.0": { name: "alpha-pkg", version: "1.5.0", license: "Apache-2.0" },
      },
    },
  },
  listings: {
    "demo-pkg@2.0.0": {
      package: "demo-pkg",
      version: "2.0.0",
      prefix: "/",
      files: [
        {
          path: "/index.js",
          size: Buffer.byteLength(demoIndexJs),
          type: "text/javascript",
          integrity: integrityHash(demoIndexJs),
        },
        {
          path: "/package.json",
          size: Buffer.byteLength(demoPkgJson),
          type: "application/json",
          integrity: integrityHash(demoPkgJson),
        },
        {
          path: "/styles.css",
          size: Buffer.byteLength(demoStylesCss),
          type: "text/css",
          integrity: integrityHash(demoStylesCss),
        },
      ],
    },
    "alpha-pkg@1.5.0": {
      package: "alpha-pkg",
      version: "1.5.0",
      prefix: "/",
      files: [
        {
          path: "/package.json",
          size: Buffer.byteLength(alphaPkgJson),
          type: "application/json",
          integrity: integrityHash(alphaPkgJson),
        },
      ],
    },
  },
  files: {
    "/file/demo-pkg@2.0.0/index.js": {
      body: demoIndexJs,
      contentType: "text/javascript",
      digest: contentDigest(demoIndexJs),
    },
    "/file/demo-pkg@2.0.0/styles.css": {
      body: demoStylesCss,
      contentType: "text/css",
      digest: contentDigest(demoStylesCss),
    },
    "/file/demo-pkg@2.0.0/package.json": {
      body: demoPkgJson,
      contentType: "application/json",
      digest: contentDigest(demoPkgJson),
    },
    "/file/alpha-pkg@1.5.0/package.json": {
      body: alphaPkgJson,
      contentType: "application/json",
      digest: contentDigest(alphaPkgJson),
    },
  },
};

// Timed GETs run strictly before any untimed checks; each exercises a distinct route
// (health, semver range resolution, dist-tag resolution, and trailing-slash canonicalization).
// Preflight verifies full byte-for-byte parity on EVERY case including Preact SSR directory
// browse pages and highlight.js JS/CSS syntax-highlighted file-detail pages.
export const unpkgCases: HttpCase[] = [
  {
    method: "GET", path: "/_health", status: 200, body: "OK", timed: true,
  },
  {
    method: "GET", path: "/demo-pkg@^1.0.0", status: 302, body: "Redirecting to /demo-pkg@1.2.0",
    headers: { location: "/demo-pkg@1.2.0" }, timed: true,
  },
  {
    method: "GET", path: "/demo-pkg@2.0.0/", status: 301, body: "Redirecting to /demo-pkg@2.0.0",
    headers: { location: "/demo-pkg@2.0.0" }, timed: true,
  },
  {
    method: "GET", path: "/alpha-pkg/files", status: 301, body: "Redirecting to /alpha-pkg@1.5.0",
    headers: { location: "/alpha-pkg@1.5.0" }, timed: true,
  },
  {
    method: "GET", path: "/", status: 301, body: "Redirecting to https://unpkg.com",
    headers: { location: "https://unpkg.com" },
  },
  {
    method: "GET", path: "/demo-pkg@2.0.0", status: 200, contains: "VersionSelector",
    headers: { "content-type": "text/html", "x-robots-tag": "noindex" },
  },
  {
    method: "GET", path: "/alpha-pkg@1.5.0", status: 200, contains: "alpha-pkg",
    headers: { "content-type": "text/html", "x-robots-tag": "noindex" },
  },
  {
    method: "GET", path: "/demo-pkg@2.0.0/files/index.js", status: 200, contains: "hljs-keyword",
    headers: { "content-type": "text/html", "x-robots-tag": "noindex" },
  },
  {
    method: "GET", path: "/demo-pkg@2.0.0/files/styles.css", status: 200, contains: "accent-color",
    headers: { "content-type": "text/html", "x-robots-tag": "noindex" },
  },
  {
    method: "HEAD", path: "/demo-pkg@2.0.0", status: 200, body: "",
    headers: { "content-type": "text/html", "x-robots-tag": "noindex" },
  },
  {
    method: "GET", path: "/missing-pkg@1.0.0", status: 404, contains: "Package not found",
  },
  {
    method: "OPTIONS", path: "/demo-pkg@2.0.0", status: 200, body: "",
    headers: { allow: "GET, HEAD, OPTIONS" },
  },
  {
    method: "POST", path: "/demo-pkg@2.0.0", status: 405, body: "Invalid request method: POST",
  },
];

export async function prepareUnpkg(root: string) {
  const pin = sourcePin("unpkg/unpkg");
  const { repo, commit } = pin;
  const source = resolve(root, "source");
  const dist = resolve(root, "dist");
  const file = join(dist, "index.mjs");
  mkdirSync(source);
  mkdirSync(dist, { recursive: true });

  const tar = execFileSync("git", [
    "--no-replace-objects", "--git-dir", sourceCache({ repo, commit }), "archive", "--format=tar", commit,
    ".npmrc", "package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml", "patches", "packages", "scripts/package.json",
  ], { maxBuffer: 64 * 1024 * 1024 });
  execFileSync("tar", ["-xf", "-", "-C", source], { input: tar });

  const entry = "packages/unpkg-app/src/worker.ts";
  const entrySha256 = sha256(readFileSync(join(source, entry)));
  if (pin.entry !== entry || pin.entrySha256 !== entrySha256) {
    throw new Error("UNPKG entry mismatch");
  }
  const lock = () => sha256(readFileSync(join(source, "pnpm-lock.yaml")));
  const lockSha256 = pin.lockSha256?.["pnpm-lock.yaml"];
  if (lock() !== lockSha256) throw new Error("Unexpected UNPKG lock");

  const home = resolve(root, "build-home");
  mkdirSync(home);
  const env = { HOME: home, PATH: process.env.PATH ?? "", CI: "1" };
  const install = ["install", "--frozen-lockfile", "--ignore-scripts"];
  const pnpm = execFileSync("pnpm", ["--version"], { cwd: source, env, encoding: "utf8" }).trim();
  execFileSync("pnpm", install, { cwd: source, env, timeout: 180_000 });
  execFileSync("pnpm", ["--filter", "unpkg-worker", "run", "build"], { cwd: source, env, timeout: 120_000 });
  if (lock() !== lockSha256) throw new Error("UNPKG lock changed during installation");

  const options = {
    entryPoints: [entry], platform: "browser", target: "es2022", format: "esm",
    bundle: true, minify: true, keepNames: true, sourcemap: "linked",
    define: { "process.env.NODE_ENV": '"production"' },
  } satisfies BuildOptions;
  await build({ ...options, absWorkingDir: realpathSync(source), outfile: relative(source, file) });

  return {
    file,
    provenance: {
      repo, commit, entry, entrySha256, lockSha256, pnpm, install, esbuild: version, options,
      compatibilityDate, origin: "in-process deterministic local Worker outbound service",
      fixturesSha256: sha256(JSON.stringify(originFixtures)),
    },
  };
}

function buildCacheShimModule(): string {
  return `function createMemoryCache() {
  const entries = new Map();
  const keyFor = (req) => (typeof req === "string" ? req : req.url);
  return {
    async match(req) {
      if (typeof req !== "string" && req.method && req.method !== "GET" && req.method !== "HEAD") {
        return undefined;
      }
      const hit = entries.get(keyFor(req));
      if (!hit) return undefined;
      return new Response(hit.body.slice(0), {
        status: hit.status,
        statusText: hit.statusText,
        headers: hit.headers,
      });
    },
    async put(req, res) {
      const clone = res.clone();
      const body = await clone.arrayBuffer();
      entries.set(keyFor(req), {
        status: clone.status,
        statusText: clone.statusText,
        headers: [...clone.headers.entries()],
        body,
      });
    },
    async delete(req) {
      return entries.delete(keyFor(req));
    },
  };
}

const defaultCache = createMemoryCache();
const namedCaches = new Map();

Object.defineProperty(globalThis, "caches", {
  configurable: true,
  writable: true,
  value: {
    default: defaultCache,
    async open(name) {
      let c = namedCaches.get(name);
      if (!c) {
        c = createMemoryCache();
        namedCaches.set(name, c);
      }
      return c;
    },
  },
});
`;
}

function buildHostModule(entry: string): string {
  return `import "./cache-shim.mjs";
import app from ${JSON.stringify("./" + entry)};

const workerEnv = {
  ASSETS_ORIGIN: "https://app.unpkg.com",
  DEV: false,
  FILES_ORIGIN: "https://files.unpkg.com",
  MODE: "test",
  ORIGIN: "https://app.unpkg.com",
  WWW_ORIGIN: "https://unpkg.com",
};

export default {
  async fetch(request, _env, ctx) {
    return app.fetch(request, workerEnv, ctx);
  },
};
`;
}

function buildOriginModule(): string {
  return `const fixtures = ${JSON.stringify(originFixtures)};

export default {
  async fetch(request) {
    const url = new URL(request.url);
    if (url.origin === "https://registry.npmjs.org") {
      const pkg = decodeURIComponent(url.pathname.slice(1));
      const data = fixtures.packages[pkg];
      if (!data) return new Response("Not Found", { status: 404 });
      return new Response(JSON.stringify(data), {
        status: 200,
        headers: {
          "content-type": "application/json",
          "cache-control": "public, max-age=300",
        },
      });
    }
    if (url.origin === "https://files.unpkg.com") {
      if (url.pathname.startsWith("/list/")) {
        const key = url.pathname.slice("/list/".length).replace(/\\/$/, "");
        const listing = fixtures.listings[key];
        if (!listing) return new Response("Not Found", { status: 404 });
        const body = JSON.stringify(listing);
        return new Response(body, {
          status: 200,
          headers: {
            "content-type": "application/json",
            "content-length": String(new TextEncoder().encode(body).byteLength),
            "cache-control": "public, max-age=300",
          },
        });
      }
      const entry = fixtures.files[url.pathname];
      if (entry) {
        const bytes = new TextEncoder().encode(entry.body);
        return new Response(bytes, {
          status: 200,
          headers: {
            "content-type": entry.contentType,
            "content-length": String(bytes.byteLength),
            "content-digest": entry.digest,
            "cache-control": "public, max-age=31536000, immutable",
          },
        });
      }
      return new Response("Not Found", { status: 404 });
    }
    return new Response("Blocked outbound origin", { status: 502 });
  },
};
`;
}

export async function startUnpkg(binary: string, dir: string, entry: string) {
  if (!/^[a-zA-Z0-9_-]+\.mjs$/.test(entry)) throw new Error("Expected an UNPKG .mjs basename");
  // Each trial owns a fresh directory. Fail if host.mjs, cache-shim.mjs, or origin.mjs already exist.
  writeFileSync(join(dir, "cache-shim.mjs"), buildCacheShimModule(), { flag: "wx" });
  writeFileSync(join(dir, "host.mjs"), buildHostModule(entry), { flag: "wx" });
  writeFileSync(join(dir, "origin.mjs"), buildOriginModule(), { flag: "wx" });

  return startConfiguredWorker(binary, dir, `using W = import "/workerd/workerd.capnp";
const config :W.Config = (
  services = [
    (name = "app", worker = (
      modules = [
        (name = "host.mjs", esModule = embed "host.mjs"),
        (name = "cache-shim.mjs", esModule = embed "cache-shim.mjs"),
        (name = ${JSON.stringify(entry)}, esModule = embed ${JSON.stringify(entry)})
      ],
      bindings = [(name = "NODE_ENV", text = "production")],
      compatibilityDate = "${compatibilityDate}",
      compatibilityFlags = ["nodejs_compat"],
      globalOutbound = "origin"
    )),
    (name = "origin", worker = (
      modules = [(name = "origin.mjs", esModule = embed "origin.mjs")],
      compatibilityDate = "${compatibilityDate}"
    ))
  ],
  sockets = [(name = "local", address = "127.0.0.1:0", http = (), service = "app")]
);`);
}
