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
const authHeader = "Basic " + Buffer.from("hello:world", "utf8").toString("base64");
const auth = { authorization: authHeader };

const ociManifestType = "application/vnd.oci.image.manifest.v1+json";
const dockerListType = "application/vnd.docker.distribution.manifest.list.v2+json";

const configBlob = '{"architecture":"amd64","os":"linux"}';
const configDigest = "sha256:" + sha256(configBlob);
const layerBlob = "alloykit-r2-registry-layer-v1";
const layerDigest = "sha256:" + sha256(layerBlob);

const manifestAlpha = JSON.stringify({
  schemaVersion: 2,
  mediaType: ociManifestType,
  config: {
    mediaType: "application/vnd.oci.image.config.v1+json",
    digest: configDigest,
    size: Buffer.byteLength(configBlob),
  },
  layers: [
    {
      mediaType: "application/vnd.oci.image.layer.v1.tar+gzip",
      digest: layerDigest,
      size: Buffer.byteLength(layerBlob),
    },
  ],
  annotations: { "org.opencontainers.image.title": "demo/alpha", "org.opencontainers.image.version": "1.0.0" },
});
const manifestAlphaDigest = "sha256:" + sha256(manifestAlpha);

const manifestBeta = JSON.stringify({
  schemaVersion: 2,
  mediaType: ociManifestType,
  config: {
    mediaType: "application/vnd.oci.image.config.v1+json",
    digest: configDigest,
    size: Buffer.byteLength(configBlob),
  },
  layers: [
    {
      mediaType: "application/vnd.oci.image.layer.v1.tar+gzip",
      digest: layerDigest,
      size: Buffer.byteLength(layerBlob),
    },
  ],
  annotations: { "org.opencontainers.image.title": "demo/beta", "org.opencontainers.image.version": "2.0.0" },
});
const manifestBetaDigest = "sha256:" + sha256(manifestBeta);

const manifestPush = JSON.stringify({
  schemaVersion: 2,
  mediaType: ociManifestType,
  config: {
    mediaType: "application/vnd.oci.image.config.v1+json",
    digest: configDigest,
    size: Buffer.byteLength(configBlob),
  },
  layers: [
    {
      mediaType: "application/vnd.oci.image.layer.v1.tar+gzip",
      digest: layerDigest,
      size: Buffer.byteLength(layerBlob),
    },
  ],
  annotations: { "org.opencontainers.image.title": "demo/alpha", "org.opencontainers.image.version": "3.0.0" },
});
const manifestPushDigest = "sha256:" + sha256(manifestPush);

const badDockerList = JSON.stringify({
  schemaVersion: 2,
  mediaType: dockerListType,
  manifests: [
    {
      mediaType: "application/vnd.docker.distribution.manifest.v2+json",
      digest: manifestAlphaDigest,
      size: Buffer.byteLength(manifestAlpha),
    },
  ],
});

const badSchemaManifest = JSON.stringify({ schemaVersion: 99, mediaType: 12345 });

const seedEntries = [
  { key: "demo/alpha/blobs/" + configDigest, body: configBlob, contentType: "application/octet-stream" },
  { key: "demo/alpha/blobs/" + layerDigest, body: layerBlob, contentType: "application/octet-stream" },
  { key: "demo/alpha/manifests/v1", body: manifestAlpha, contentType: ociManifestType },
  { key: "demo/alpha/manifests/" + manifestAlphaDigest, body: manifestAlpha, contentType: ociManifestType },
  { key: "demo/beta/blobs/" + configDigest, body: configBlob, contentType: "application/octet-stream" },
  { key: "demo/beta/blobs/" + layerDigest, body: layerBlob, contentType: "application/octet-stream" },
  { key: "demo/beta/manifests/v2", body: manifestBeta, contentType: ociManifestType },
  { key: "demo/beta/manifests/" + manifestBetaDigest, body: manifestBeta, contentType: ociManifestType },
].map((item) => ({
  ...item,
  sha256Hex: createHash("sha256").update(item.body).digest("hex"),
}));

// Timed GETs run strictly before any mutations and each returns a distinct
// independent payload & digest from the seeded local R2 store.
export const r2RegistryCases: HttpCase[] = [
  {
    method: "GET", path: "/v2/", status: 200, body: "", requestHeaders: auth, timed: true,
  },
  {
    method: "GET", path: "/v2/demo/alpha/manifests/v1", status: 200, body: manifestAlpha,
    requestHeaders: auth, timed: true,
    headers: { "content-type": ociManifestType, "docker-content-digest": manifestAlphaDigest },
  },
  {
    method: "GET", path: "/v2/demo/beta/manifests/v2", status: 200, body: manifestBeta,
    requestHeaders: auth, timed: true,
    headers: { "content-type": ociManifestType, "docker-content-digest": manifestBetaDigest },
  },
  {
    method: "GET", path: "/v2/demo/alpha/blobs/" + layerDigest, status: 200, body: layerBlob,
    requestHeaders: auth, timed: true,
    headers: { "docker-content-digest": layerDigest },
  },
  {
    method: "HEAD", path: "/v2/demo/alpha/manifests/v1", status: 200, body: "",
    requestHeaders: auth,
    headers: { "content-type": ociManifestType, "docker-content-digest": manifestAlphaDigest },
  },
  {
    method: "GET", path: "/v2/", status: 401, contains: "UNAUTHORIZED",
    headers: { "www-authenticate": 'Basic realm="<origin>/v2/"' },
  },
  {
    method: "GET", path: "/v2/demo/alpha/manifests/missing", status: 404, contains: "MANIFEST_UNKNOWN",
    requestHeaders: auth,
  },
  {
    method: "PUT", path: "/v2/demo/alpha/manifests/bad-list", status: 400,
    contains: "manifests.0.platform: platform is required for docker manifest lists",
    requestHeaders: { ...auth, "content-type": dockerListType },
    requestBody: badDockerList,
  },
  {
    method: "PUT", path: "/v2/demo/alpha/manifests/bad-schema", status: 400,
    contains: "MANIFEST_INVALID",
    requestHeaders: { ...auth, "content-type": ociManifestType },
    requestBody: badSchemaManifest,
  },
  {
    method: "PUT", path: "/v2/demo/alpha/manifests/v3", status: 201, body: "",
    requestHeaders: { ...auth, "content-type": ociManifestType },
    requestBody: manifestPush,
    headers: { "docker-content-digest": manifestPushDigest },
  },
  {
    method: "GET", path: "/v2/demo/alpha/manifests/v3", status: 200, body: manifestPush,
    requestHeaders: auth,
    headers: { "content-type": ociManifestType, "docker-content-digest": manifestPushDigest },
  },
  {
    method: "DELETE", path: "/v2/demo/alpha/manifests/v3", status: 202, body: "",
    requestHeaders: auth,
  },
  {
    method: "GET", path: "/v2/demo/alpha/manifests/v3", status: 404, contains: "MANIFEST_UNKNOWN",
    requestHeaders: auth,
  },
];

export async function prepareR2Registry(root: string) {
  const pin = sourcePin("cloudflare/serverless-registry");
  const { repo, commit } = pin;
  const source = resolve(root, "source");
  const dist = resolve(root, "dist");
  const file = join(dist, "index.mjs");
  mkdirSync(source);
  mkdirSync(dist, { recursive: true });

  const tar = execFileSync("git", [
    "--no-replace-objects", "--git-dir", sourceCache({ repo, commit }), "archive", "--format=tar", commit,
    "index.ts", "src", "tsconfig.json", "package.json", "pnpm-lock.yaml",
  ]);
  execFileSync("tar", ["-xf", "-", "-C", source], { input: tar });

  const entry = "index.ts";
  const entrySha256 = sha256(readFileSync(join(source, entry)));
  if (pin.entry !== entry || pin.entrySha256 !== entrySha256) {
    throw new Error("R2 Registry entry mismatch");
  }
  const lock = () => sha256(readFileSync(join(source, "pnpm-lock.yaml")));
  const lockSha256 = pin.lockSha256?.["pnpm-lock.yaml"];
  if (lock() !== lockSha256) throw new Error("Unexpected R2 Registry lock");

  const home = resolve(root, "build-home");
  mkdirSync(home);
  const env = { HOME: home, PATH: process.env.PATH ?? "", CI: "1" };
  const install = ["install", "--prod", "--frozen-lockfile", "--ignore-scripts"];
  const pnpm = execFileSync("pnpm", ["--version"], { cwd: source, env, encoding: "utf8" }).trim();
  execFileSync("pnpm", install, { cwd: source, env, timeout: 180_000 });
  if (lock() !== lockSha256) throw new Error("R2 Registry lock changed during installation");

  const options = {
    entryPoints: [entry], platform: "browser", target: "es2022", format: "esm",
    bundle: true, minify: true, sourcemap: "linked",
    define: { "process.env.NODE_ENV": '"production"' },
  } satisfies BuildOptions;
  await build({ ...options, absWorkingDir: realpathSync(source), outfile: relative(source, file) });

  return {
    file,
    provenance: {
      repo, commit, entry, entrySha256, lockSha256, pnpm, install, esbuild: version, options,
      compatibilityDate, storage: "in-memory R2Bucket binding inside isolated workerd",
      seedSha256: sha256(JSON.stringify(seedEntries)), outbound: "empty directory",
    },
  };
}

function buildHostModule(entry: string): string {
  return `import app from ${JSON.stringify("./" + entry)};

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function hexToBuf(hex) {
  const bytes = new Uint8Array(hex.length / 2);
  for (let i = 0; i < bytes.length; i++) {
    bytes[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return bytes.buffer;
}

const seed = ${JSON.stringify(seedEntries)};
const store = new Map();
for (const item of seed) {
  store.set(item.key, {
    bytes: encoder.encode(item.body),
    sha256: hexToBuf(item.sha256Hex),
    httpMetadata: { contentType: item.contentType },
    customMetadata: {},
  });
}

function makeObject(key, record, withBody) {
  const obj = {
    key,
    size: record.bytes.byteLength,
    checksums: { sha256: record.sha256 },
    httpMetadata: record.httpMetadata,
    customMetadata: record.customMetadata,
    writeHttpMetadata(headers) {
      if (record.httpMetadata && record.httpMetadata.contentType) {
        headers.set("content-type", record.httpMetadata.contentType);
      }
    },
  };
  if (withBody) {
    obj.body = new ReadableStream({
      start(controller) {
        controller.enqueue(record.bytes);
        controller.close();
      },
    });
    obj.arrayBuffer = async () => record.bytes.buffer.slice(record.bytes.byteOffset, record.bytes.byteOffset + record.bytes.byteLength);
    obj.text = async () => decoder.decode(record.bytes);
    obj.json = async () => JSON.parse(decoder.decode(record.bytes));
  }
  return obj;
}

const bucket = {
  async head(key) {
    const rec = store.get(key);
    return rec ? makeObject(key, rec, false) : null;
  },
  async get(key, options) {
    const rec = store.get(key);
    if (!rec) return null;
    if (options && options.range && typeof options.range === "object") {
      const offset = options.range.offset ?? 0;
      const length = options.range.length ?? (rec.bytes.byteLength - offset);
      const sliced = rec.bytes.subarray(offset, offset + length);
      return makeObject(key, { ...rec, bytes: sliced }, true);
    }
    return makeObject(key, rec, true);
  },
  async put(key, value, options = {}) {
    let bytes;
    if (value instanceof Blob) bytes = new Uint8Array(await value.arrayBuffer());
    else if (value instanceof Uint8Array) bytes = new Uint8Array(value);
    else if (ArrayBuffer.isView(value)) bytes = new Uint8Array(value.buffer.slice(value.byteOffset, value.byteOffset + value.byteLength));
    else if (value instanceof ArrayBuffer) bytes = new Uint8Array(value.slice(0));
    else if (typeof value === "string") bytes = encoder.encode(value);
    else bytes = new Uint8Array(await new Response(value).arrayBuffer());
    const sha256 = await crypto.subtle.digest("SHA-256", bytes);
    const rec = {
      bytes,
      sha256,
      httpMetadata: options.httpMetadata || {},
      customMetadata: options.customMetadata || {},
    };
    store.set(key, rec);
    return makeObject(key, rec, false);
  },
  async delete(keys) {
    if (Array.isArray(keys)) {
      for (const k of keys) store.delete(k);
    } else {
      store.delete(keys);
    }
  },
  async list(options = {}) {
    const prefix = options.prefix || "";
    const limit = options.limit || 1000;
    const objects = [];
    for (const [key, rec] of [...store.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
      if (prefix && !key.startsWith(prefix)) continue;
      objects.push(makeObject(key, rec, false));
      if (objects.length >= limit) break;
    }
    return { objects, truncated: false, delimitedPrefixes: [] };
  },
};

export default {
  async fetch(request, _env, ctx) {
    return app.fetch(request, {
      REGISTRY: bucket,
      ENVIRONMENT: "dev",
      USERNAME: "hello",
      PASSWORD: "world",
    }, ctx);
  },
};
`;
}

export async function startR2Registry(binary: string, dir: string, entry: string) {
  if (!/^[a-zA-Z0-9_-]+\.mjs$/.test(entry)) throw new Error("Expected an R2 Registry .mjs basename");
  // Each trial owns a fresh directory. Fail if host.mjs or offline already exist.
  mkdirSync(join(dir, "offline"));
  writeFileSync(join(dir, "host.mjs"), buildHostModule(entry), { flag: "wx" });

  return startConfiguredWorker(binary, dir, `using W = import "/workerd/workerd.capnp";
const config :W.Config = (
  services = [
    (name = "app", worker = (
      modules = [
        (name = "host.mjs", esModule = embed "host.mjs"),
        (name = ${JSON.stringify(entry)}, esModule = embed ${JSON.stringify(entry)})
      ],
      bindings = [(name = "NODE_ENV", text = "production")],
      compatibilityDate = "${compatibilityDate}",
      compatibilityFlags = ["nodejs_compat"],
      globalOutbound = "offline"
    )),
    (name = "offline", disk = (path = "offline", writable = false))
  ],
  sockets = [(name = "local", address = "127.0.0.1:0", http = (), service = "app")]
);`);
}
