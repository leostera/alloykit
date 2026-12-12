import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { REPO, requireThat } from "./model";

export function credentialPaths(temp: string) {
  requireThat(temp.length > 0 && !/[\r\n]/.test(temp), "invalid runner temp");
  return {
    cargo: resolve(temp, "alloykit-publish-cargo"),
    npmUser: resolve(temp, "alloykit-publish.npmrc"),
    npmGlobal: resolve(temp, "alloykit-publish-global.npmrc"),
  };
}

/** New ephemeral public-registry configuration, never the workstation's credentials. */
export function isolateCredentials(): void {
  requireThat(Bun.env.GITHUB_ACTIONS === "true" && Bun.env.GITHUB_REPOSITORY === REPO
    && Bun.env.RUNNER_TEMP && Bun.env.GITHUB_ENV, "credential isolation is restricted to repository CI");
  const paths = credentialPaths(Bun.env.RUNNER_TEMP);
  mkdirSync(paths.cargo, { recursive: true });
  requireThat(!existsSync(join(paths.cargo, "credentials")) && !existsSync(join(paths.cargo, "credentials.toml")),
    "unexpected persisted Cargo credentials");
  writeFileSync(paths.npmUser, "registry=https://registry.npmjs.org/\n", { flag: "wx", mode: 0o600 });
  writeFileSync(paths.npmGlobal, "# No global credential fallback.\n", { flag: "wx", mode: 0o600 });
  appendFileSync(Bun.env.GITHUB_ENV,
    `CARGO_HOME=${paths.cargo}\nNPM_CONFIG_USERCONFIG=${paths.npmUser}\nNPM_CONFIG_GLOBALCONFIG=${paths.npmGlobal}\n`);
}

export function assertCredentialIsolation(env: Record<string, string | undefined>): void {
  requireThat(env.RUNNER_TEMP, "runner temp missing");
  const paths = credentialPaths(env.RUNNER_TEMP);
  requireThat(env.CARGO_HOME === paths.cargo && env.NPM_CONFIG_USERCONFIG === paths.npmUser
    && env.NPM_CONFIG_GLOBALCONFIG === paths.npmGlobal, "isolated registry configuration missing");
  requireThat(!existsSync(join(paths.cargo, "credentials")) && !existsSync(join(paths.cargo, "credentials.toml")),
    "persisted Cargo credentials forbidden");
  requireThat(!existsSync(join(paths.cargo, "config")) && !existsSync(join(paths.cargo, "config.toml")),
    "unexpected global Cargo configuration");
  requireThat(!env.CARGO_REGISTRIES_CRATES_IO_TOKEN && !env.CARGO_REGISTRY_CREDENTIAL_PROVIDER
    && !env.CARGO_REGISTRIES_CRATES_IO_CREDENTIAL_PROVIDER && !env.CARGO_REGISTRIES_CRATES_IO_INDEX
    && (!env.CARGO_REGISTRY_DEFAULT || env.CARGO_REGISTRY_DEFAULT === "crates-io")
    && !env.NODE_AUTH_TOKEN && !env.NPM_TOKEN
    && !Object.entries(env).some(([key, value]) => value && /^npm_config_.*(?:auth|token|password|username)/i.test(key)),
    "global/legacy registry authentication fallback forbidden");
  requireThat(!existsSync(".npmrc"), "project npmrc may override isolated publication configuration");
  requireThat(readFileSync(paths.npmUser, "utf8") === "registry=https://registry.npmjs.org/\n"
    && readFileSync(paths.npmGlobal, "utf8") === "# No global credential fallback.\n",
    "isolated npm configuration changed");
}
