/**
 * Minimal browser shim for Node built-ins used only for optional cross-file
 * module graph lookups in AlloyKit adapters. Single-file compilation runs at
 * 100% fidelity inside the browser playground Web Worker.
 */

export function existsSync(): boolean {
  return false;
}

export function readFileSync(): string {
  throw new Error("Cross-file filesystem reads are disabled in the browser playground");
}

export function statSync(): {
  mtimeMs: number;
  size: number;
  isFile: () => boolean;
  isDirectory: () => boolean;
  isSymbolicLink: () => boolean;
} {
  return {
    mtimeMs: 0,
    size: 0,
    isFile: () => false,
    isDirectory: () => false,
    isSymbolicLink: () => false,
  };
}

export function realpathSync(p: string): string {
  return p;
}

export async function readFile(): Promise<string> {
  throw new Error("Cross-file filesystem reads are disabled in the browser playground");
}

export async function writeFile(): Promise<void> {}
export async function rm(): Promise<void> {}

export function dirname(p: string): string {
  const idx = p.lastIndexOf("/");
  return idx <= 0 ? "/" : p.slice(0, idx);
}

export function resolve(...parts: string[]): string {
  return parts.join("/").replace(/\/+/g, "/");
}

export function join(...parts: string[]): string {
  return parts.join("/").replace(/\/+/g, "/");
}

export function tmpdir(): string {
  return "/tmp";
}

export function pathToFileURL(p: string): URL {
  return new URL("file://" + p);
}

export function createHash() {
  let acc = "";
  return {
    update(s: string) {
      acc += s;
      return this;
    },
    digest() {
      let h = 2166136261;
      for (let i = 0; i < acc.length; i++) {
        h ^= acc.charCodeAt(i);
        h = Math.imul(h, 16777619);
      }
      return (h >>> 0).toString(16).padStart(8, "0");
    },
  };
}

export const EOL = "\n";

export function platform(): string {
  return "linux";
}

export function homedir(): string {
  return "/tmp";
}

export function endianness(): string {
  return "LE";
}

export function release(): string {
  return "0.0.0";
}

export function type(): string {
  return "Linux";
}

export function arch(): string {
  return "x64";
}

export function cpus(): unknown[] {
  return [];
}

export const performance = globalThis.performance;

export function cwd(): string {
  return "/";
}

export default {
  EOL,
  platform,
  homedir,
  endianness,
  release,
  type,
  arch,
  cpus,
  performance,
  cwd,
  existsSync,
  readFileSync,
  statSync,
  realpathSync,
  readFile,
  writeFile,
  rm,
  dirname,
  resolve,
  join,
  tmpdir,
  pathToFileURL,
  createHash,
};
