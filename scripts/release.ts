#!/usr/bin/env bun
import { main } from "./release/coordinator.ts";

export { HELP, applyEdits, approve, execute, main, parseOptions, type Options } from "./release/coordinator.ts";

if (import.meta.main) {
  main().catch(error => {
    console.error(`release: ${error instanceof Error ? error.message : String(error)}`);
    console.error("Stopped without rollback. Preserve the checkout and inspect before retrying.");
    process.exitCode = 1;
  });
}
