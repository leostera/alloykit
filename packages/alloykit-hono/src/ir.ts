/**
 * Pure intermediate representation for @alloykit/hono.
 * Zero dependency on TypeScript, Hono, or any bundler.
 */

export class AlloyHonoUnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AlloyHonoUnsupportedError";
  }
}

export type HttpMethod = "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "OPTIONS" | "ALL";

export type PathSegment =
  | { readonly kind: "static"; readonly value: string }
  | { readonly kind: "param"; readonly name: string; readonly regex?: string }
  | { readonly kind: "wildcard" };

export interface ParsedPath {
  readonly raw: string;
  readonly segments: ReadonlyArray<PathSegment>;
  readonly paramNames: ReadonlyArray<string>;
  readonly isStatic: boolean;
  readonly hasWildcard: boolean;
  readonly wildcardPrefix?: string; // e.g., "/api/" for "/api/*", or "" for "*" / "/*"
}

export interface CompiledHandlerIR {
  /** Original handler source (for ctx-based dispatch or non-scalarizable handlers). */
  readonly rawFnSource: string;
  /** Scalarized body JS (returns Response | Promise<Response>), present ONLY when handler is scalarizable. */
  readonly scalarBodyJs?: string;
  readonly scalarIsAsync: boolean;
  readonly scalarUsesQuery: boolean;
  readonly scalarUsesEnv: boolean;
  readonly scalarUsesExecCtx: boolean;
  readonly needsFullCtx: boolean;
  /** True if handler takes a 2nd `next` parameter or is an opaque function/factory reference. */
  readonly usesNext?: boolean;
}

export interface RouteEntryIR {
  readonly kind: "route" | "middleware";
  readonly methods: ReadonlyArray<HttpMethod>;
  readonly path: ParsedPath;
  readonly handlers: ReadonlyArray<CompiledHandlerIR>;
  /** Index into app's `registrationStmts` (-1 if chained directly on `new Hono()`). */
  readonly stmtIdx?: number;
}

export interface HonoAppIR {
  readonly varName: string;
  readonly entries: ReadonlyArray<RouteEntryIR>;
  readonly notFoundHandler?: CompiledHandlerIR & { readonly stmtIdx?: number };
  readonly onErrorHandler?: {
    readonly rawFnSource: string;
    readonly stmtIdx?: number;
  };
}

/** Join basePath and subPath following Hono's exact path-joining rules. */
export function joinHonoPaths(basePath: string, subPath: string): string {
  const b = basePath.trim();
  const s = subPath.trim();
  if (!b || b === "/") {
    if (!s) return "/";
    return s === "*" ? "*" : s.startsWith("/") ? s : `/${s}`;
  }
  const cleanB = b.endsWith("/") ? b.slice(0, -1) : b;
  if (!s || s === "/") return cleanB || "/";
  if (s === "*") return `${cleanB}/*`;
  const cleanS = s.startsWith("/") ? s : `/${s}`;
  return `${cleanB}${cleanS}`;
}

/**
 * Parse a static Hono route/middleware pattern into structured segments.
 * Supports:
 *   - Exact static paths: "/", "/health", "/api/v1/users"
 *   - Named params: "/users/:id", "/orders/:tenant/items/:itemId"
 *   - Regex-constrained params: "/posts/:id{[0-9]+}"
 *   - Trailing wildcards: "*", "/*", "/api/*"
 * Rejects unsupported patterns (optional params ":id?", mid-path wildcards "/a/ * /b")
 * so the app safely falls back to native Hono.
 */
export function parseHonoPath(rawPath: string): ParsedPath {
  if (rawPath === "*" || rawPath === "/*") {
    return {
      raw: rawPath,
      segments: [{ kind: "wildcard" }],
      paramNames: [],
      isStatic: false,
      hasWildcard: true,
      wildcardPrefix: "",
    };
  }
  if (!rawPath.startsWith("/")) {
    throw new AlloyHonoUnsupportedError(`Unsupported relative Hono path: ${rawPath}`);
  }
  if (rawPath === "/") {
    return {
      raw: "/",
      segments: [],
      paramNames: [],
      isStatic: true,
      hasWildcard: false,
    };
  }

  const trimmed = rawPath.slice(1);
  const rawParts = trimmed.split("/");
  const segments: PathSegment[] = [];
  const paramNames: string[] = [];
  let isStatic = true;
  let hasWildcard = false;

  for (let i = 0; i < rawParts.length; i++) {
    const part = rawParts[i]!;
    if (part === "*") {
      if (i !== rawParts.length - 1) {
        throw new AlloyHonoUnsupportedError(`Unsupported mid-path wildcard: ${rawPath}`);
      }
      segments.push({ kind: "wildcard" });
      isStatic = false;
      hasWildcard = true;
      break;
    }
    if (part.includes("*")) {
      throw new AlloyHonoUnsupportedError(`Unsupported inline wildcard segment: ${rawPath}`);
    }
    if (part.startsWith(":")) {
      if (part.endsWith("?")) {
        throw new AlloyHonoUnsupportedError(`Optional param unsupported (falling back): ${rawPath}`);
      }
      const braceIdx = part.indexOf("{");
      if (braceIdx !== -1) {
        if (!part.endsWith("}")) {
          throw new AlloyHonoUnsupportedError(`Malformed regex param: ${rawPath}`);
        }
        const name = part.slice(1, braceIdx);
        const regex = part.slice(braceIdx + 1, -1);
        if (!name || !regex) {
          throw new AlloyHonoUnsupportedError(`Empty regex param: ${rawPath}`);
        }
        segments.push({ kind: "param", name, regex });
        paramNames.push(name);
      } else {
        const name = part.slice(1);
        if (!name) throw new AlloyHonoUnsupportedError(`Empty param name: ${rawPath}`);
        segments.push({ kind: "param", name });
        paramNames.push(name);
      }
      isStatic = false;
    } else if (part.includes(":")) {
      throw new AlloyHonoUnsupportedError(`Unsupported inline param syntax: ${rawPath}`);
    } else {
      segments.push({ kind: "static", value: part });
    }
  }

  const wildcardPrefix =
    hasWildcard && segments.slice(0, -1).every((s) => s.kind === "static")
      ? "/" +
        segments
          .slice(0, -1)
          .map((s) => (s.kind === "static" ? s.value : ""))
          .join("/")
      : undefined;

  return {
    raw: rawPath,
    segments,
    paramNames,
    isStatic,
    hasWildcard,
    ...(wildcardPrefix !== undefined ? { wildcardPrefix } : {}),
  };
}
