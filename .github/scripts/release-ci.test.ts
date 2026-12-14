import { afterAll, describe, expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, cpSync, rmSync } from "node:fs";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import {
  ARCHIVES,
  NPM,
  OUTPUT,
  REPO,
  TARGETS,
  WORKSPACE_CRATES,
  npmDistTagsUrl,
  npmSlug,
  npmTarballUrl,
  npmVersionUrl,
  parseVersion,
  parseTag,
  parseSha,
  parseManifest,
  checkVersions,
  reconcileBytes,
  latestDecision,
  object,
  type Manifest,
  type FileIdentity,
} from "./release/model";
import { hash, identity, integrity, localFile, readRemote, requirePublisher, sourceGuard, tarMember, verifyFiles } from "./release/io";
import { gcAsset, GC_ASSETS } from "./release/bootstrap";
import { npmState, publishGithub, publishNpm, requireNpmOidc, type Providers } from "./release/publish";
import { assertReleaseEnvironment, assertSourceCi } from "./release/environment";
import { assertCredentialIsolation, credentialPaths } from "./release/credentials";

const roots: string[] = [];
function temporary() {
  const root = mkdtempSync(join(tmpdir(), "alloykit-release-ci-"));
  roots.push(root);
  return root;
}
afterAll(() => {
  for (const root of roots) rmSync(root, { recursive: true, force: true });
});

const source = "a".repeat(40), version = "0.2.0", tag = "v" + version;
const bytes = new TextEncoder().encode("tested artifact");

function makeManifest(root: string): Manifest {
  const file = (path: string): FileIdentity => {
    mkdirSync(resolve(root, path, ".."), { recursive: true });
    writeFileSync(join(root, path), bytes);
    return identity(root, path);
  };
  return parseManifest({
    schema: 1, tag, version, source, runId: "41", stagingAttempt: "1",
    archives: Object.fromEntries(ARCHIVES.map(n => [n, file(`${OUTPUT}/archives/${n}`)])),
    npm: Object.fromEntries(NPM.map(n => [n, file(`${OUTPUT}/npm-tarballs/${npmSlug(n)}.tgz`)])),
  });
}

function mockIo(documents: Map<string, unknown | Uint8Array | null>, env: Providers["env"] = {}) {
  const calls: string[][] = [];
  const io: Providers = {
    env,
    sleep: async () => {},
    read: async url => {
      if (!documents.has(url)) throw Error("unmocked URL: " + url);
      const value = documents.get(url);
      return value === null ? null : value instanceof Uint8Array ? value : new TextEncoder().encode(JSON.stringify(value));
    },
    run: async args => {
      calls.push(args);
      return { exitCode: 0, stdout: args[0] === "npm" ? "11.21.0" : "" };
    },
  };
  return { io, calls };
}

function npmDocs(manifest: Manifest, present: boolean, latest = version) {
  const docs = new Map<string, unknown | Uint8Array | null>();
  for (const name of NPM) {
    const url = npmTarballUrl(name, manifest.version);
    docs.set(npmVersionUrl(name, manifest.version), present ? {
      name, version: manifest.version, dist: { tarball: url, integrity: integrity(bytes) },
    } : null);
    docs.set(url, bytes);
    docs.set(npmDistTagsUrl(name), { latest });
  }
  return docs;
}

const oidc = {
  ACTIONS_ID_TOKEN_REQUEST_TOKEN: "fixture-only",
  ACTIONS_ID_TOKEN_REQUEST_URL: "https://fixture.actions.githubusercontent.com",
};

describe("release boundary parsers", () => {
  for (const valid of ["0.0.0", "0.0.2", "0.1.0", "0.1.1", "1.0.0", "21.92.0"]) {
    test("accept " + valid, () => {
      expect(parseVersion(valid)).toBe(valid);
      expect(parseTag("v" + valid)).toEqual({ tag: "v" + valid, version: valid });
    });
  }
  for (const invalid of ["01.2.0", "1.02.0", "1.2.01", "1.2", "v1.2.0", "1.2.0-rc", "1.2.0\n", "", "1.2.0;echo unsafe"]) {
    test("reject " + JSON.stringify(invalid), () => expect(() => parseVersion(invalid)).toThrow());
  }
  test("reject unprefixed tag", () => expect(() => parseTag(version)).toThrow());
  for (const invalid of ["abc", "A".repeat(40), "a".repeat(39), source + "\n"]) {
    test("reject source " + JSON.stringify(invalid), () => expect(() => parseSha(invalid)).toThrow());
  }
  test("workspace24, vendor6, npm7 explicit", () => {
    expect(WORKSPACE_CRATES).toHaveLength(24);
    expect(Object.keys(TARGETS)).toHaveLength(6);
    expect(NPM).toHaveLength(7);
  });
  test("scoped npm URLs match npm registry layout", () => {
    expect(npmSlug("@alloykit/alloyc")).toBe("alloykit-alloyc");
    expect(npmTarballUrl("@alloykit/alloyc", "0.1.0")).toBe("https://registry.npmjs.org/@alloykit/alloyc/-/alloyc-0.1.0.tgz");
    expect(npmVersionUrl("@alloykit/vite", "0.1.0")).toBe("https://registry.npmjs.org/@alloykit/vite/0.1.0");
    expect(npmDistTagsUrl("@alloykit/vite")).toBe("https://registry.npmjs.org/-/package/%40alloykit%2Fvite/dist-tags");
  });
  test("check actual source without git/network or version relabel", () => {
    const root = resolve(import.meta.dir, "../..");
    const cargo = object(Bun.TOML.parse(readFileSync(join(root, "Cargo.toml"), "utf8")), "test Cargo");
    const current = String(object(object(cargo.workspace, "test workspace").package, "test package").version);
    expect(() => checkVersions(root, current)).not.toThrow();
    expect(() => checkVersions(root, "999.0.0")).toThrow("workspace");
  });
  test("compiled/source package mismatch rejected before staging", () => {
    const original = resolve(import.meta.dir, "../.."), fixture = temporary();
    for (const path of ["Cargo.toml", "Cargo.lock", "crates", "packages"]) {
      cpSync(join(original, path), join(fixture, path), { recursive: true });
    }
    const pkg = join(fixture, "packages/alloykit-alloyc/package.json");
    const data = JSON.parse(readFileSync(pkg, "utf8"));
    data.version = "999.0.0";
    writeFileSync(pkg, JSON.stringify(data));
    const cargo = object(Bun.TOML.parse(readFileSync(join(fixture, "Cargo.toml"), "utf8")), "test Cargo");
    const current = String(object(object(cargo.workspace, "test workspace").package, "test package").version);
    expect(() => checkVersions(fixture, current)).toThrow("npm source");
  });
});

describe("immutable manifest", () => {
  test("stage attempt independent of successful apply retry", () => {
    const manifest = makeManifest(temporary());
    expect(() => requirePublisher(manifest, {
      GITHUB_ACTIONS: "true", GITHUB_REPOSITORY: REPO, GITHUB_EVENT_NAME: "push",
      GITHUB_REF: "refs/tags/" + tag, GITHUB_SHA: source, GITHUB_RUN_ID: "41", GITHUB_RUN_ATTEMPT: "2",
    })).not.toThrow();
  });
  for (const mutation of ["source", "tag", "version", "runId", "schema"]) {
    test("reject bad manifest " + mutation, () => {
      const manifest: Record<string, unknown> = makeManifest(temporary()) as unknown as Record<string, unknown>;
      manifest[mutation] = "wrong";
      expect(() => parseManifest(manifest)).toThrow();
    });
  }
  for (const field of ["archives", "npm"] as const) {
    test("reject missing/extra " + field, () => {
      const manifest = makeManifest(temporary());
      (manifest[field] as Record<string, FileIdentity>).unexpected = manifest.npm["@alloykit/alloyc"]!;
      expect(() => parseManifest(manifest)).toThrow("inventory");
    });
  }
  test("reject traversal", () => {
    const manifest = makeManifest(temporary());
    manifest.npm["@alloykit/alloyc"]!.path = "../payload";
    expect(() => parseManifest(manifest)).toThrow("path");
  });
  test("reject local mutation", () => {
    const root = temporary(), manifest = makeManifest(root);
    verifyFiles(root, manifest);
    writeFileSync(join(root, manifest.npm["@alloykit/alloyc"]!.path), "changed");
    expect(() => verifyFiles(root, manifest)).toThrow("changed");
  });
  test("local reads cannot escape output", () => expect(() => localFile(temporary(), "../../Cargo.toml")).toThrow("outside"));
  test("tar reader returns exact bytes without extraction", async () => {
    const tar = await new Bun.Archive({ "package/package.json": JSON.stringify({ version }) }).bytes();
    const gzip = Bun.gzipSync(tar);
    expect(JSON.parse(new TextDecoder().decode(await tarMember(gzip, "package/package.json"))).version).toBe(version);
  });
});

describe("source lease", () => {
  const replies: Record<string, string> = {
    "rev-parse HEAD": source,
    ["cat-file -t refs/tags/" + tag]: "tag",
    ["rev-parse refs/tags/" + tag + "^{commit}"]: source,
    [`merge-base ${source} refs/remotes/origin/main`]: source,
    "status --porcelain --untracked-files=all": "",
    "remote get-url origin": `https://github.com/${REPO}`,
    [`fetch --force --no-tags origin +refs/tags/${tag}:refs/tags/${tag} +refs/heads/main:refs/remotes/origin/main`]: "",
  };
  test("re-fetches the published tag before reading it", async () => {
    const calls: string[] = [];
    await sourceGuard(tag, source, async args => {
      calls.push(args.slice(1).join(" "));
      return { exitCode: 0, stdout: replies[args.slice(1).join(" ")]! };
    });
    expect(calls.findIndex(c => c.startsWith("fetch "))).toBeLessThan(calls.indexOf("cat-file -t refs/tags/" + tag));
  });
  test("exact clean annotated source accepted", async () => {
    await sourceGuard(tag, source, async args => ({ exitCode: 0, stdout: replies[args.slice(1).join(" ")]! }));
  });
  for (const [key, value] of [
    ["rev-parse HEAD", "b".repeat(40)],
    ["cat-file -t refs/tags/" + tag, "commit"],
    ["rev-parse refs/tags/" + tag + "^{commit}", "b".repeat(40)],
    [`merge-base ${source} refs/remotes/origin/main`, "b".repeat(40)],
    ["status --porcelain --untracked-files=all", "?? pending"],
    ["remote get-url origin", "https://github.com/other/alloykit"],
  ]) {
    test("refuse changed " + key, async () => {
      await expect(sourceGuard(tag, source, async args => ({
        exitCode: 0,
        stdout: ({ ...replies, [key!]: value })[args.slice(1).join(" ")]!,
      }))).rejects.toThrow();
    });
  }
  for (const field of ["GITHUB_ACTIONS", "GITHUB_REPOSITORY", "GITHUB_EVENT_NAME", "GITHUB_REF", "GITHUB_SHA", "GITHUB_RUN_ID"]) {
    test("publisher refuses wrong " + field, () => {
      const env = {
        GITHUB_ACTIONS: "true", GITHUB_REPOSITORY: REPO, GITHUB_EVENT_NAME: "push",
        GITHUB_REF: "refs/tags/" + tag, GITHUB_SHA: source, GITHUB_RUN_ID: "41", [field]: "bad",
      };
      expect(() => requirePublisher(makeManifest(temporary()), env)).toThrow();
    });
  }
});

const RELEASES = `https://api.github.com/repos/${REPO}/releases?per_page=100`;

describe("reconcile, never existence-only", () => {
  const expected = { path: "fixture", size: bytes.length, sha256: hash(bytes) };
  test("absent", () => expect(reconcileBytes(expected, { kind: "absent" }, hash)).toBe("publish"));
  test("exact bytes", () => expect(reconcileBytes(expected, { kind: "present", bytes }, hash)).toBe("verified"));
  test("conflicting bytes", () => expect(() => reconcileBytes(expected, { kind: "present", bytes: new Uint8Array([1]) }, hash)).toThrow());
  test("latest advance", () => expect(latestDecision(version, "0.1.0")).toBe("advance"));
  test("latest keep", () => expect(latestDecision(version, version)).toBe("keep"));
  test("never downgrade latest", () => expect(() => latestDecision(version, "0.3.0")).toThrow("later"));
  test("missing npm auth is failure not successful skip", async () => {
    const root = temporary(), manifest = makeManifest(root), { io, calls } = mockIo(npmDocs(manifest, false), {});
    await expect(publishNpm(manifest, root, io)).rejects.toThrow("OIDC");
    expect(calls).toHaveLength(0);
  });
  test("legacy token fallback refused", () => expect(() => requireNpmOidc({ ...oidc, NODE_AUTH_TOKEN: "fixture-only" })).toThrow("legacy"));
  test("already published exact set needs no publication auth", async () => {
    const root = temporary(), manifest = makeManifest(root), { io, calls } = mockIo(npmDocs(manifest, true));
    await publishNpm(manifest, root, io);
    expect(calls).toHaveLength(0);
  });
  test("conflict in one npm package prevents publishing any package", async () => {
    const root = temporary(), manifest = makeManifest(root), docs = npmDocs(manifest, false);
    docs.set(npmVersionUrl("@alloykit/vite", version), { name: "@alloykit/vite", version, dist: { integrity: "wrong" } });
    const { io, calls } = mockIo(docs, oidc);
    await expect(publishNpm(manifest, root, io)).rejects.toThrow("conflicts");
    expect(calls).toHaveLength(0);
  });
  test("public tarball bytes are checked after matching metadata", async () => {
    const root = temporary(), manifest = makeManifest(root), docs = npmDocs(manifest, true);
    docs.set(npmTarballUrl("@alloykit/alloyc", version), new Uint8Array([3]));
    await expect(npmState(manifest, root, "@alloykit/alloyc", mockIo(docs).io)).rejects.toThrow("conflicts");
  });
  test("GitHub unexpected assets refuse without delete or clobber", async () => {
    const manifest = makeManifest(temporary()), docs = new Map<string, unknown>();
    docs.set(RELEASES, [{ id: 1, tag_name: tag, draft: false, prerelease: false, assets: [{ name: "unexpected" }] }]);
    const { io, calls } = mockIo(docs, { GH_TOKEN: "fixture-only" });
    await expect(publishGithub(manifest, io)).rejects.toThrow("unexpected");
    expect(calls).toHaveLength(0);
  });
  test("GitHub absent token refuses creation", async () => {
    const manifest = makeManifest(temporary()), docs = new Map<string, unknown>([[RELEASES, []]]);
    const { io, calls } = mockIo(docs);
    await expect(publishGithub(manifest, io)).rejects.toThrow("token absent");
    expect(calls).toHaveLength(0);
  });
});

/** A fake GitHub whose releases become immutable once published, like the real repository. */
function fakeGithub(manifest: Manifest, initial: { draft: boolean; assets: string[] } | null) {
  const docs = new Map<string, unknown | Uint8Array | null>();
  let release = initial ? { ...initial, assets: [...initial.assets] } : null;
  const asset = (name: string) => ({
    name,
    state: "uploaded",
    size: manifest.archives[name]!.size,
    digest: "sha256:" + manifest.archives[name]!.sha256,
    browser_download_url: `https://github.com/${REPO}/releases/download/${tag}/${name}`,
  });
  const sync = () => {
    docs.set(RELEASES, release ? [{ id: 7, tag_name: tag, draft: release.draft, prerelease: false, assets: release.assets.map(asset) }] : []);
    for (const name of Object.keys(manifest.archives)) {
      docs.set(`https://github.com/${REPO}/releases/download/${tag}/${name}`, bytes);
    }
  };
  sync();
  const { io, calls } = mockIo(docs, { GH_TOKEN: "fixture-only" });
  const nameOf = (path: string) => Object.keys(manifest.archives).find(n => manifest.archives[n]!.path === path)!;
  io.run = async args => {
    calls.push(args);
    if (args[2] === "create") {
      expect(args).toContain("--draft");
      release = { draft: true, assets: args.filter(a => a.includes("/archives/")).map(nameOf) };
    } else if (args[2] === "upload") {
      if (!release!.draft) throw new Error("HTTP 422: Cannot upload assets to an immutable release");
      release!.assets.push(nameOf(args[4]!));
    } else if (args[2] === "edit") {
      expect(args).toContain("--draft=false");
      release!.draft = false;
    }
    sync();
    return { exitCode: 0, stdout: "" };
  };
  return { io, calls, state: () => release };
}

describe("GitHub release is complete before it becomes immutable", () => {
  test("fresh release attaches every asset to a draft, then publishes", async () => {
    const manifest = makeManifest(temporary()), gh = fakeGithub(manifest, null);
    await publishGithub(manifest, gh.io);
    expect(gh.calls.map(c => c[2])).toEqual(["create", "edit"]);
    expect(gh.state()).toEqual({ draft: false, assets: Object.keys(manifest.archives) });
    gh.calls.length = 0;
    await publishGithub(manifest, gh.io);
    expect(gh.calls).toHaveLength(0);
  });
  test("interrupted draft uploads only missing assets, then publishes", async () => {
    const manifest = makeManifest(temporary()), names = Object.keys(manifest.archives);
    const gh = fakeGithub(manifest, { draft: true, assets: names.slice(0, 1) });
    await publishGithub(manifest, gh.io);
    expect(gh.calls.map(c => c[2])).toEqual([...names.slice(1).map(() => "upload"), "edit"]);
    expect(gh.state()!.draft).toBe(false);
  });
  test("published release missing assets stops: immutable releases cannot gain assets", async () => {
    const manifest = makeManifest(temporary()), gh = fakeGithub(manifest, { draft: false, assets: [] });
    await expect(publishGithub(manifest, gh.io)).rejects.toThrow("cut a new version");
    expect(gh.calls).toHaveLength(0);
  });
});

describe("transport failure is never absence", () => {
  for (const status of [401, 403, 429, 500, 503]) {
    test("HTTP " + status, async () => {
      const original = globalThis.fetch;
      globalThis.fetch = Object.assign(async () => new Response("failed", { status }), { preconnect: () => {} });
      try {
        await expect(readRemote(npmVersionUrl("@alloykit/alloyc", "0.2.0"), true)).rejects.toThrow("HTTP " + status);
      } finally {
        globalThis.fetch = original;
      }
    });
  }
  test("only explicit HTTP404 can mean missing", async () => {
    const original = globalThis.fetch;
    globalThis.fetch = Object.assign(async () => new Response("", { status: 404 }), { preconnect: () => {} });
    try {
      expect(await readRemote(npmVersionUrl("@alloykit/alloyc", "0.2.0"), true)).toBeNull();
      await expect(readRemote(npmVersionUrl("@alloykit/alloyc", "0.2.0"))).rejects.toThrow("HTTP 404");
    } finally {
      globalThis.fetch = original;
    }
  });
  test("unapproved host refused", async () => await expect(readRemote("https://example.com")).rejects.toThrow("host"));
});

describe("reviewed cargo-gc bootstrap inventory", () => {
  for (const [platform, arch] of [["darwin", "arm64"], ["darwin", "x64"], ["linux", "arm64"], ["linux", "x64"], ["win32", "x64"]]) {
    test(platform + "/" + arch, () => expect(gcAsset(platform!, arch!).sha256).toMatch(/^[a-f0-9]{64}$/));
  }
  test("all five unique pins", () => expect(new Set(Object.values(GC_ASSETS).map(a => a.sha256)).size).toBe(5));
  test("unknown host refuses", () => expect(() => gcAsset("win32", "arm64")).toThrow());
});

describe("environment, CI and credential isolation guards", () => {
  test("release environment requires custom tag-only v* policy", () => {
    const env = {
      name: "release",
      protection_rules: [{ type: "branch_policy" }],
      deployment_branch_policy: { protected_branches: false, custom_branch_policies: true },
    };
    const policies = { total_count: 1, branch_policies: [{ type: "tag", name: "v*" }] };
    expect(() => assertReleaseEnvironment(env, policies)).not.toThrow();
    expect(() => assertReleaseEnvironment(env, { total_count: 0, branch_policies: [] })).toThrow();
  });

  test("source CI requires latest successful main push of ci.yml", () => {
    const runDoc = {
      head_sha: source, head_branch: "main", event: "push",
      path: ".github/workflows/ci.yml", status: "completed", conclusion: "success",
      repository: { full_name: REPO }, head_repository: { full_name: REPO },
    };
    expect(() => assertSourceCi({ workflow_runs: [runDoc] }, source)).not.toThrow();
    expect(() => assertSourceCi({ workflow_runs: [{ ...runDoc, conclusion: "failure" }] }, source)).toThrow();
  });

  test("credential isolation refuses legacy tokens and mutated npmrc", () => {
    const temp = temporary();
    const paths = credentialPaths(temp);
    mkdirSync(paths.cargo, { recursive: true });
    writeFileSync(paths.npmUser, "registry=https://registry.npmjs.org/\n");
    writeFileSync(paths.npmGlobal, "# No global credential fallback.\n");
    const env = {
      RUNNER_TEMP: temp,
      CARGO_HOME: paths.cargo,
      NPM_CONFIG_USERCONFIG: paths.npmUser,
      NPM_CONFIG_GLOBALCONFIG: paths.npmGlobal,
    };
    expect(() => assertCredentialIsolation(env)).not.toThrow();
    expect(() => assertCredentialIsolation({ ...env, NPM_TOKEN: "bad" })).toThrow("forbidden");
  });
});

describe("successful mocked publication and retry", () => {
  test("partial npm set resumes only missing exact tarball", async () => {
    const root = temporary(), manifest = makeManifest(root), docs = npmDocs(manifest, true);
    const name = "@alloykit/vite", endpoint = npmVersionUrl(name, version);
    docs.set(endpoint, null);
    docs.set(npmDistTagsUrl(name), { latest: "0.1.0" });
    const { io, calls } = mockIo(docs, oidc);
    io.run = async args => {
      calls.push(args);
      if (args[1] === "publish") {
        expect(args[2]).toBe(manifest.npm[name]!.path);
        const url = npmTarballUrl(name, version);
        docs.set(endpoint, { name, version, dist: { tarball: url, integrity: integrity(bytes) } });
      }
      if (args[1] === "dist-tag") {
        docs.set(npmDistTagsUrl(name), { latest: version });
      }
      return { exitCode: 0, stdout: args[0] === "npm" ? "11.21.0" : "" };
    };
    await publishNpm(manifest, root, io);
    expect(calls.map(c => `${c[0]} ${c[1]}`)).toEqual(["npm --version", "npm publish", "npm dist-tag"]);
  });
});
