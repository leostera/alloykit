import { execFileSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { sha256 } from "./bundle";
import { sourceCache } from "./fixtures";
import { type HttpCase, sourcePin } from "./http";
import { startConfiguredWorker } from "./workerd";

const compatibilityDate = "2026-01-01";
const links = {
  guide: "https://docs.example.org/start",
  "release-2": "https://example.org/releases?tag=stable#notes",
  lookup_3: "https://search.example.org/",
  notes: "paste:1\nHello, 世界!\n",
};

// Keep the expected URLs independent of the app's URL construction. Only
// successful GET redirects contribute to the timed workload.
function redirect(path: string, location: string): HttpCase {
  return {
    method: "GET", path, status: 302, body: "", timed: true,
    headers: { location, "cache-control": "public, max-age=60" },
  };
}

export const shortenerCases: HttpCase[] = [
  redirect("/guide", "https://docs.example.org/start"),
  redirect("/release-2?tag=beta&lang=en", "https://example.org/releases?tag=stable&tag=beta&lang=en#notes"),
  redirect("/lookup_3?q=foo%20bar&term=C%2B%2B", "https://search.example.org/?q=foo+bar&term=C%2B%2B"),
  {
    method: "HEAD", path: "/guide?lang=fr", status: 302, body: "",
    headers: { location: "https://docs.example.org/start?lang=fr", "cache-control": "public, max-age=60" },
  },
  { method: "GET", path: "/missing", status: 404, contains: "<h1>404 Not Found.</h1>" },
  { method: "GET", path: "/raw/guide", status: 404, contains: "<h1>404 Not Found.</h1>" },
  {
    method: "GET", path: "/raw/notes", status: 200, body: "Hello, 世界!\n",
    headers: { "content-type": "text/plain;charset=UTF-8", "content-disposition": 'inline; filename="notes.txt"' },
  },
  {
    method: "PUT", path: "/guide", status: 405, body: '{"status":405,"error":"Method Not Allowed"}',
    headers: { allow: "GET, HEAD, POST, OPTIONS" },
  },
];

export async function prepareShortener(root: string) {
  const pin = sourcePin("xyTom/Url-Shorten-Worker");
  if (pin.entry !== "index.js") throw new Error("Expected the classic URL Shorten Worker entry");
  const source = execFileSync("git", [
    "--no-replace-objects", "--git-dir", sourceCache(pin), "cat-file", "blob", `${pin.commit}:${pin.entry}`,
  ]);
  if (sha256(source) !== pin.entrySha256) throw new Error("URL Shorten Worker source hash mismatch");

  const dir = resolve(root, "shortener");
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, pin.entry), source);
  const args = ["build", pin.entry, "--target=browser", "--format=iife", "--minify", "--outfile=baseline.js"];
  execFileSync(process.execPath, args, { cwd: dir, timeout: 30_000 });
  return {
    file: join(dir, "baseline.js"),
    provenance: {
      repo: pin.repo, commit: pin.commit, entry: pin.entry, entrySha256: pin.entrySha256,
      bun: Bun.version, args, compatibilityDate, format: "service-worker",
      kv: "read-only local disk", seedSha256: sha256(JSON.stringify(links)), outbound: "empty directory",
    },
  };
}

export async function startShortener(binary: string, dir: string, entry: string) {
  if (!/^[a-zA-Z0-9_-]+\.js$/.test(entry)) throw new Error("Expected a classic Worker JS basename");
  // Each trial owns a fresh directory. Fail if it already contains stale keys.
  mkdirSync(join(dir, "links"));
  mkdirSync(join(dir, "offline"));
  for (const [key, value] of Object.entries(links)) writeFileSync(join(dir, "links", key), value);

  // workerd's native KV namespace reads from a disk service. Global fetch
  // can only reach an empty directory, even if the app requests a theme.
  return startConfiguredWorker(binary, dir, `using W = import "/workerd/workerd.capnp";
const config :W.Config = (
  services = [
    (name = "app", worker = (
      serviceWorkerScript = embed ${JSON.stringify(entry)},
      bindings = [(name = "LINKS", kvNamespace = "links")],
      compatibilityDate = "${compatibilityDate}",
      globalOutbound = "offline"
    )),
    (name = "links", disk = (path = "links", writable = false)),
    (name = "offline", disk = (path = "offline", writable = false))
  ],
  sockets = [(name = "local", address = "127.0.0.1:0", http = (), service = "app")]
);`);
}
