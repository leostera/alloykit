/**
 * Pure intermediate representation for @alloykit/trpc.
 * Zero dependency on TypeScript, @trpc/server, or any bundler.
 */

export class AlloyTrpcUnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AlloyTrpcUnsupportedError";
  }
}

export type ProcedureKind = "query" | "mutation";

export type ProcedureStageIR =
  | { readonly kind: "middleware"; readonly fnExprSrc: string }
  | { readonly kind: "input"; readonly schemaExprSrc: string }
  | { readonly kind: "output"; readonly schemaExprSrc: string };

export interface ProcedureIR {
  /** Flattened dot-delimited procedure path, e.g. "users.byId". */
  readonly path: string;
  /** Segment list for constructing nested caller objects, e.g. ["users", "byId"]. */
  readonly pathSegments: ReadonlyArray<string>;
  readonly kind: ProcedureKind;
  /** Interleaved middleware, input, and output stages in exact registration order. */
  readonly stages: ReadonlyArray<ProcedureStageIR>;
  /** Source expression of the resolver function passed to .query(fn) or .mutation(fn). */
  readonly resolverExprSrc: string;
  readonly hasMiddleware: boolean;
  readonly hasInput: boolean;
  readonly hasOutput: boolean;
}

export type RouterTreeNode =
  | {
      readonly kind: "procedure";
      readonly procKind: ProcedureKind;
      readonly stages: ReadonlyArray<ProcedureStageIR>;
      readonly resolverExprSrc: string;
    }
  | {
      readonly kind: "router";
      readonly entries: ReadonlyArray<readonly [string, RouterTreeNode]>;
    }
  | {
      readonly kind: "merge";
      readonly routers: ReadonlyArray<RouterTreeNode>;
    };

export interface TrpcRouterIR {
  readonly varName: string;
  /** Static isDev setting: boolean if explicitly passed to initTRPC.create({ isDev }), else "env". */
  readonly isDev: boolean | "env";
  readonly procedures: ReadonlyArray<ProcedureIR>;
}

/** Join a router prefix path and a child key using tRPC's dot separator. */
export function joinTrpcPath(prefix: string, segment: string): string {
  return prefix.length === 0 ? segment : `${prefix}.${segment}`;
}

/** Concatenate middleware/schema stage lists when deriving procedures via .use()/.input()/.output(). */
export function composeProcedureStages(
  base: ReadonlyArray<ProcedureStageIR>,
  extra: ReadonlyArray<ProcedureStageIR>,
): ReadonlyArray<ProcedureStageIR> {
  if (base.length === 0) return extra;
  if (extra.length === 0) return base;
  return [...base, ...extra];
}

/**
 * Flatten a hierarchical tRPC router tree (nested routers & mergeRouters) into a
 * deduplicated list of dotted procedures where later keys override earlier ones
 * (matching JavaScript object spread / tRPC mergeRouters semantics).
 */
export function flattenRouterTree(root: RouterTreeNode): ReadonlyArray<ProcedureIR> {
  const orderedKeys: string[] = [];
  const byPath = new Map<string, ProcedureIR>();

  function visit(node: RouterTreeNode, prefix: string, segments: ReadonlyArray<string>): void {
    if (node.kind === "procedure") {
      if (segments.length === 0) {
        throw new AlloyTrpcUnsupportedError("Procedure cannot appear at the root of a router");
      }
      const hasMiddleware = node.stages.some((s) => s.kind === "middleware");
      const hasInput = node.stages.some((s) => s.kind === "input");
      const hasOutput = node.stages.some((s) => s.kind === "output");
      const proc: ProcedureIR = {
        path: prefix,
        pathSegments: segments,
        kind: node.procKind,
        stages: node.stages,
        resolverExprSrc: node.resolverExprSrc,
        hasMiddleware,
        hasInput,
        hasOutput,
      };
      if (!byPath.has(prefix)) {
        orderedKeys.push(prefix);
      }
      byPath.set(prefix, proc);
      return;
    }

    if (node.kind === "merge") {
      for (const child of node.routers) {
        visit(child, prefix, segments);
      }
      return;
    }

    for (const [key, child] of node.entries) {
      visit(child, joinTrpcPath(prefix, key), [...segments, key]);
    }
  }

  visit(root, "", []);
  return orderedKeys.map((k) => byPath.get(k)!);
}
