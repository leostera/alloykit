/**
 * Pure EffectTS intermediate representation (IR) and static capability lattice.
 *
 * Invariant: this module has ZERO imports from TypeScript, Effect, or any bundler
 * (enforced by `.semguard/rules/compiler-pure.dl`).
 */

export class AlloyEffectUnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AlloyEffectUnsupportedError";
  }
}

/** Static effect capability summary inferred for every IR node. */
export interface EffectCaps {
  /** True if evaluation may suspend on a Promise. */
  readonly isAsync: boolean;
  /** True if evaluation may return `_Fail(e)`. */
  readonly canFail: boolean;
  /** True if evaluation may throw a defect (`_Die`). */
  readonly canDie: boolean;
  /** Service tag names yielded via `yield* ServiceTag`. */
  readonly services: ReadonlySet<string>;
  /** True if evaluation registers finalizers requiring an enclosing `Effect.scoped`. */
  readonly needsScope?: boolean;
}

export const PURE_CAPS: EffectCaps = {
  isAsync: false,
  canFail: false,
  canDie: false,
  services: new Set(),
  needsScope: false,
};

export function mergeCaps(a: EffectCaps, b: EffectCaps): EffectCaps {
  const services = new Set<string>(a.services);
  for (const s of b.services) services.add(s);
  return {
    isAsync: a.isAsync || b.isAsync,
    canFail: a.canFail || b.canFail,
    canDie: a.canDie || b.canDie,
    services,
    needsScope: Boolean(a.needsScope || b.needsScope),
  };
}

export function removeServices(caps: EffectCaps, provided: ReadonlySet<string>): EffectCaps {
  if (provided.size === 0 || caps.services.size === 0) return caps;
  const services = new Set<string>();
  for (const s of caps.services) {
    if (!provided.has(s)) services.add(s);
  }
  return { ...caps, services };
}

export type LayerIR =
  | { readonly kind: "LayerEmpty"; readonly id: string; readonly caps: EffectCaps }
  | { readonly kind: "LayerSucceed"; readonly id: string; readonly tag: string; readonly implExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "LayerSync"; readonly id: string; readonly tag: string; readonly thunkExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "LayerEffect"; readonly id: string; readonly tag: string; readonly effect: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "LayerMerge"; readonly id: string; readonly layers: ReadonlyArray<LayerIR>; readonly caps: EffectCaps }
  | { readonly kind: "LayerProvide"; readonly id: string; readonly target: LayerIR; readonly dependency: LayerIR; readonly caps: EffectCaps }
  | { readonly kind: "LayerProvideMerge"; readonly id: string; readonly target: LayerIR; readonly dependency: LayerIR; readonly caps: EffectCaps };

export type GenStep =
  | { readonly kind: "YieldBind"; readonly declKind: "const" | "let" | "var"; readonly pattern: string; readonly effect: EffectIR }
  | { readonly kind: "YieldAssign"; readonly target: string; readonly op: string; readonly effect: EffectIR }
  | { readonly kind: "YieldExpr"; readonly effect: EffectIR }
  | { readonly kind: "YieldReturn"; readonly effect: EffectIR }
  | { readonly kind: "RawStmt"; readonly code: string }
  | { readonly kind: "ReturnExpr"; readonly expr: string | null }
  | { readonly kind: "If"; readonly cond: string; readonly thenSteps: ReadonlyArray<GenStep>; readonly elseSteps: ReadonlyArray<GenStep> | null }
  | { readonly kind: "Loop"; readonly header: string; readonly bodySteps: ReadonlyArray<GenStep> }
  | {
      readonly kind: "TryBlock";
      readonly trySteps: ReadonlyArray<GenStep>;
      readonly catchParam: string | null;
      readonly catchSteps: ReadonlyArray<GenStep> | null;
      readonly finallySteps: ReadonlyArray<GenStep> | null;
    }
  | {
      readonly kind: "LocalThunk";
      readonly varName: string;
      readonly params: ReadonlyArray<string>;
      readonly effect: EffectIR;
    };

export type EffectIR =
  | { readonly kind: "Succeed"; readonly expr: string; readonly caps: EffectCaps }
  | { readonly kind: "Fail"; readonly expr: string; readonly caps: EffectCaps }
  | { readonly kind: "Die"; readonly expr: string; readonly caps: EffectCaps }
  | { readonly kind: "Sync"; readonly thunkExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "Try"; readonly tryExpr: string; readonly catchExpr: string | null; readonly caps: EffectCaps }
  | { readonly kind: "Promise"; readonly thunkExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "TryPromise"; readonly tryExpr: string; readonly catchExpr: string | null; readonly caps: EffectCaps }
  | { readonly kind: "Suspend"; readonly body: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "Map"; readonly inner: EffectIR; readonly fnExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "FlatMap"; readonly inner: EffectIR; readonly param: string | null; readonly body: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "Tap"; readonly inner: EffectIR; readonly param: string | null; readonly body: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "MapError"; readonly inner: EffectIR; readonly fnExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "CatchAll"; readonly inner: EffectIR; readonly param: string | null; readonly handler: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "CatchTag"; readonly inner: EffectIR; readonly tag: string; readonly param: string | null; readonly handler: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "CatchTags"; readonly inner: EffectIR; readonly cases: ReadonlyArray<{ readonly tag: string; readonly param: string | null; readonly handler: EffectIR }>; readonly caps: EffectCaps }
  | { readonly kind: "CatchDefect"; readonly inner: EffectIR; readonly param: string | null; readonly handler: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "CatchIf"; readonly inner: EffectIR; readonly predExpr: string; readonly param: string | null; readonly handler: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "Ensuring"; readonly inner: EffectIR; readonly finalizer: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "ExitWrap"; readonly inner: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "Flip"; readonly inner: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "OrDie"; readonly inner: EffectIR; readonly mapFnExpr: string | null; readonly caps: EffectCaps }
  | { readonly kind: "Ignore"; readonly inner: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "As"; readonly inner: EffectIR; readonly valueExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "TapError"; readonly inner: EffectIR; readonly tag: string | null; readonly param: string | null; readonly body: EffectIR; readonly caps: EffectCaps }
  | { readonly kind: "MapBoth"; readonly inner: EffectIR; readonly onSuccessExpr: string; readonly onFailureExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "Match"; readonly inner: EffectIR; readonly onSuccessExpr: string; readonly onFailureExpr: string; readonly caps: EffectCaps }
  | {
      readonly kind: "MatchEffect";
      readonly inner: EffectIR;
      readonly okParam: string | null;
      readonly okBody: EffectIR;
      readonly errParam: string | null;
      readonly errBody: EffectIR;
      readonly caps: EffectCaps;
    }
  | { readonly kind: "Zip"; readonly left: EffectIR; readonly right: EffectIR; readonly mode: "both" | "left" | "right"; readonly caps: EffectCaps }
  | {
      readonly kind: "ForEach";
      readonly itemsExpr: string;
      readonly itemParam: string | null;
      readonly indexParam: string | null;
      readonly body: EffectIR;
      readonly concurrent: boolean;
      readonly discard: boolean;
      readonly caps: EffectCaps;
    }
  | {
      readonly kind: "AcquireUseRelease";
      readonly acquire: EffectIR;
      readonly useParam: string | null;
      readonly useBody: EffectIR;
      readonly releaseResParam: string | null;
      readonly releaseExitParam: string | null;
      readonly releaseBody: EffectIR;
      readonly caps: EffectCaps;
    }
  | { readonly kind: "All"; readonly items: ReadonlyArray<EffectIR>; readonly concurrent: boolean; readonly caps: EffectCaps }
  | {
      readonly kind: "AllRecord";
      readonly entries: ReadonlyArray<{ readonly key: string; readonly effect: EffectIR }>;
      readonly concurrent: boolean;
      readonly caps: EffectCaps;
    }
  | {
      readonly kind: "Filter";
      readonly itemsExpr: string;
      readonly itemParam: string | null;
      readonly indexParam: string | null;
      readonly pred: EffectIR;
      readonly caps: EffectCaps;
    }
  | {
      readonly kind: "Partition";
      readonly itemsExpr: string;
      readonly itemParam: string | null;
      readonly indexParam: string | null;
      readonly body: EffectIR;
      readonly caps: EffectCaps;
    }
  | { readonly kind: "Gen"; readonly steps: ReadonlyArray<GenStep>; readonly caps: EffectCaps }
  | { readonly kind: "Scoped"; readonly body: EffectIR; readonly caps: EffectCaps }
  | {
      readonly kind: "AcquireRelease";
      readonly acquire: EffectIR;
      readonly releaseParam: string | null;
      readonly releaseExitParam: string | null;
      readonly release: EffectIR;
      readonly caps: EffectCaps;
    }
  | {
      readonly kind: "AddFinalizer";
      readonly exitParam: string | null;
      readonly finalizer: EffectIR;
      readonly caps: EffectCaps;
    }
  | { readonly kind: "Service"; readonly tag: string; readonly caps: EffectCaps }
  | { readonly kind: "ProvideService"; readonly inner: EffectIR; readonly tag: string; readonly implExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "ProvideLayer"; readonly inner: EffectIR; readonly layer: LayerIR; readonly caps: EffectCaps }
  | { readonly kind: "SchemaDecode"; readonly validatorCode: string; readonly inputExpr: string; readonly caps: EffectCaps }
  | { readonly kind: "CallCompiled"; readonly calleeExpr: string; readonly args: ReadonlyArray<string>; readonly passEnv: boolean; readonly caps: EffectCaps }
  | { readonly kind: "CallServiceMethod"; readonly recvExpr: string; readonly method: string; readonly args: ReadonlyArray<string>; readonly caps: EffectCaps };

export interface MatchCaseIR {
  readonly tag: string;
  readonly param: string | null;
  readonly bodyExpr: string;
}

export interface MatchIR {
  readonly valueExpr: string;
  readonly cases: ReadonlyArray<MatchCaseIR>;
  readonly defaultCase: { readonly param: string | null; readonly bodyExpr: string } | null;
}

/** Collect all service tags directly provided by a LayerIR. */
export function layerProvidedTags(layer: LayerIR, out = new Set<string>()): Set<string> {
  switch (layer.kind) {
    case "LayerEmpty":
      return out;
    case "LayerSucceed":
    case "LayerSync":
    case "LayerEffect":
      out.add(layer.tag);
      return out;
    case "LayerMerge":
      for (const l of layer.layers) layerProvidedTags(l, out);
      return out;
    case "LayerProvide":
      layerProvidedTags(layer.target, out);
      return out;
    case "LayerProvideMerge":
      layerProvidedTags(layer.dependency, out);
      layerProvidedTags(layer.target, out);
      return out;
  }
}
