import { Database } from "bun:sqlite";
import { describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { OPENCODE, openCodeArgs, openCodeEnv, seedOpenCode } from "../bench/apps/opencode.ts";

describe("OpenCode session listing", () => {
  test("pins upstream and keeps the operation offline and local", () => {
    expect(OPENCODE.commit).toMatch(/^[a-f0-9]{40}$/);
    expect(OPENCODE.lockSha256).toMatch(/^[a-f0-9]{64}$/);
    expect(openCodeArgs).toEqual(["session", "list", "--format", "json", "-n", "25"]);
    const env = openCodeEnv("/work");
    expect(env.OPENCODE_DB).toBe(join("/work", "home/opencode.db"));
    expect(env.OPENCODE_DISABLE_MODELS_FETCH).toBe("1");
    expect(env.OPENCODE_DISABLE_AUTOUPDATE).toBe("1");
    expect(env.OPENCODE_PURE).toBe("1");
    expect(() => seedOpenCode(process.execPath, "missing", "/work", {})).toThrow("fresh OpenCode DB");
  });

  test("expected output agrees with an independent SQLite query over the seed", () => {
    const work = mkdtempSync(join(tmpdir(), "alloykit-opencode-"));
    try {
      const env = openCodeEnv(work);
      mkdirSync(join(work, "home"));
      // Offline unit test of the seed only. The benchmark itself migrates with
      // the real, pinned CLI, which is too large to install during unit tests.
      const init = join(work, "schema.mjs");
      writeFileSync(init, `
        import { Database } from "bun:sqlite";
        const db = new Database(process.env.OPENCODE_DB);
        db.exec("CREATE TABLE project(id, worktree, time_created, time_updated, sandboxes)");
        db.exec("CREATE TABLE session(id, project_id, parent_id, slug, directory, title, version, time_created, time_updated)");
        console.log(JSON.stringify(db.query(process.argv[3]).all()));
        db.close();
      `);
      const expected = seedOpenCode(process.execPath, init, work, env);
      expect(() => seedOpenCode(process.execPath, init, work, env)).toThrow("fresh OpenCode DB");
      const db = new Database(env.OPENCODE_DB!, { readonly: true });
      try {
        expect(db.query("SELECT count(*) AS n FROM session").get()).toEqual({ n: 500 });
        expect(db.query("SELECT count(*) AS n FROM session WHERE parent_id IS NOT NULL").get()).toEqual({ n: 100 });
        expect(db.query("SELECT count(*) AS n FROM session WHERE project_id <> 'global'").get()).toEqual({ n: 100 });
        const list = db.query(`SELECT id, title, time_updated AS updated, time_created AS created,
          project_id AS projectId, directory FROM session WHERE project_id = 'global' AND parent_id IS NULL
          ORDER BY time_updated DESC LIMIT 25`).all();
        expect(list).toHaveLength(25);
        expect(expected).toBe(JSON.stringify(list, null, 2) + "\n");
        expect(expected).toContain("café");
      } finally {
        db.close();
      }
    } finally {
      rmSync(work, { recursive: true, force: true });
    }
  });
});
