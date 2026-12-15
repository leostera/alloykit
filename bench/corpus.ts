import { parseArgs } from "node:util";
import { buildCorpus, CORPUS_DIR, HOLDOUT_DIR, loadRoster, readCorpus } from "./apps/corpus";
import { CORPUS_RECIPES } from "./apps/corpus-recipes";

export function corpusOptions(argv: string[]) {
  const { values } = parseArgs({ args: argv, options: {
    app: { type: "string" }, group: { type: "string" }, holdouts: { type: "boolean" },
    missing: { type: "boolean" }, "keep-work": { type: "boolean" }, list: { type: "boolean" }, help: { type: "boolean" },
  } });
  if (values.help) {
    console.log(`bun run bench:corpus [--app owner/repo,...] [--group cli|server|worker|frontend] [--missing] [--holdouts] [--list]

Builds a production JS bundle for each roster application at its pinned commit and
records sizes in .cache/postbundle/corpus.json. Failed builds are recorded too.
--holdouts builds only holdout applications, into .cache/postbundle-holdout, which
tuning tools never read. --missing skips apps that already have a bundled entry.`);
    process.exit(0);
  }
  const roster = loadRoster();
  const apps = values.app?.split(",");
  if (apps) {
    if (new Set(apps).size !== apps.length) throw new Error("Duplicate --app");
    for (const repo of apps) {
      if (!roster.has(repo)) throw new Error(`${repo} is not in the roster`);
      if (!CORPUS_RECIPES.some(r => r.repo === repo)) throw new Error(`${repo} has no corpus recipe yet`);
    }
  }
  const group = values.group;
  if (group && !["cli", "server", "worker", "frontend"].includes(group)) throw new Error(`Unknown group ${group}`);
  return {
    apps, group, holdouts: !!values.holdouts, missing: !!values.missing,
    keepWork: !!values["keep-work"], list: !!values.list,
  };
}

async function main() {
  const options = corpusOptions(process.argv.slice(2));
  const roster = loadRoster();
  const existing = readCorpus(options.holdouts ? HOLDOUT_DIR : CORPUS_DIR).entries;
  if (options.list) {
    for (const row of roster.values()) {
      const recipe = CORPUS_RECIPES.some(r => r.repo === row.repo) ? "recipe" : "-";
      const entry = existing[row.repo] ?? readCorpus(HOLDOUT_DIR).entries[row.repo];
      console.log([row.group, row.split, recipe, entry?.status ?? "-", row.repo].join("\t"));
    }
    return;
  }
  const recipes = CORPUS_RECIPES.filter(recipe => {
    const row = roster.get(recipe.repo)!;
    if (options.apps && !options.apps.includes(recipe.repo)) return false;
    if (options.group && row.group !== options.group) return false;
    if (options.missing && existing[recipe.repo]?.status === "bundled") return false;
    return true;
  });
  const results = await buildCorpus(recipes, {
    holdouts: options.holdouts, keepWork: options.keepWork, log: line => console.log(line),
  });
  const ok = results.filter(r => r.status === "bundled").length;
  console.log(`${ok} of ${results.length} selected builds bundled. Index: ${options.holdouts ? HOLDOUT_DIR : CORPUS_DIR}/corpus.json`);
  if (ok !== results.length) process.exitCode = 1;
}

if (import.meta.main) await main();
