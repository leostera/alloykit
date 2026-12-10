/**
 * Pure intermediate representation and hierarchical-to-flat FSM lowering
 * for @alloykit/xstate.
 *
 * ZERO dependency on TypeScript, XState, or any bundler (enforced by semguard).
 */

export class AlloyXStateUnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AlloyXStateUnsupportedError";
  }
}

export type StateNodeKind = "atomic" | "compound" | "final";

/**
 * Scalarized or raw JS function representation extracted by analyze.ts.
 * When `kind === "scalar"`, codegen can inline or emit a direct `(ctx, ev)` call
 * with ZERO `{ context, event }` wrapper allocation.
 */
export type CompiledFnExpr =
  | {
      readonly kind: "scalar";
      readonly ctxParam?: string;
      readonly evParam?: string;
      readonly paramsParam?: string;
      readonly bodyJs: string;
      readonly isBlock: boolean;
    }
  | {
      readonly kind: "raw";
      readonly fnJs: string;
    };

export type ParamsMode = "expr" | "fn" | "dynamic";

export interface AssignEntryIR {
  readonly key: string;
  readonly value:
    | { readonly kind: "expr"; readonly exprJs: string }
    | { readonly kind: "fn"; readonly fn: CompiledFnExpr }
    | { readonly kind: "dynamic"; readonly exprJs: string };
}

export type ActionIR =
  | {
      readonly kind: "assignObject";
      readonly entries: ReadonlyArray<AssignEntryIR>;
      readonly paramsJs?: string;
      readonly paramsMode?: ParamsMode;
    }
  | {
      readonly kind: "assignFn";
      readonly fn: CompiledFnExpr;
      readonly paramsJs?: string;
      readonly paramsMode?: ParamsMode;
    }
  | {
      readonly kind: "effectFn";
      readonly fn: CompiledFnExpr;
      readonly paramsJs?: string;
      readonly paramsMode?: ParamsMode;
    }
  | {
      readonly kind: "namedAction";
      readonly name: string;
      readonly paramsJs?: string;
      readonly paramsMode?: ParamsMode;
    };

export type ResolvedActionIR = Exclude<ActionIR, { readonly kind: "namedAction" }>;

export type GuardIR =
  | {
      readonly kind: "fn";
      readonly fn: CompiledFnExpr;
      readonly paramsJs?: string;
      readonly paramsMode?: ParamsMode;
    }
  | {
      readonly kind: "named";
      readonly name: string;
      readonly paramsJs?: string;
      readonly paramsMode?: ParamsMode;
    }
  | { readonly kind: "not"; readonly guard: GuardIR }
  | { readonly kind: "and"; readonly guards: ReadonlyArray<GuardIR> }
  | { readonly kind: "or"; readonly guards: ReadonlyArray<GuardIR> };

export type ResolvedGuardIR =
  | {
      readonly kind: "fn";
      readonly fn: CompiledFnExpr;
      readonly paramsJs?: string;
      readonly paramsMode?: ParamsMode;
    }
  | { readonly kind: "not"; readonly guard: ResolvedGuardIR }
  | { readonly kind: "and"; readonly guards: ReadonlyArray<ResolvedGuardIR> }
  | { readonly kind: "or"; readonly guards: ReadonlyArray<ResolvedGuardIR> };

export interface RawTransitionIR {
  readonly target?: string;
  readonly reenter: boolean;
  readonly guard?: GuardIR;
  readonly actions: ReadonlyArray<ActionIR>;
}

export interface EventTransitionGroupIR {
  readonly eventType: string;
  readonly transitions: ReadonlyArray<RawTransitionIR>;
}

export type OutputSpecIR =
  | { readonly kind: "expr"; readonly exprJs: string }
  | { readonly kind: "fn"; readonly fn: CompiledFnExpr }
  | { readonly kind: "dynamic"; readonly exprJs: string };

export interface StateNodeIR {
  readonly key: string;
  readonly path: ReadonlyArray<string>;
  readonly customId?: string;
  readonly kind: StateNodeKind;
  readonly initial?: string;
  readonly entry: ReadonlyArray<ActionIR>;
  readonly exit: ReadonlyArray<ActionIR>;
  readonly on: ReadonlyArray<EventTransitionGroupIR>;
  readonly always: ReadonlyArray<RawTransitionIR>;
  readonly onDone: ReadonlyArray<RawTransitionIR>;
  readonly tags: ReadonlyArray<string>;
  readonly output?: OutputSpecIR;
  readonly states: ReadonlyArray<StateNodeIR>;
}

export type ContextInitIR =
  | { readonly kind: "none" }
  | { readonly kind: "expr"; readonly exprJs: string }
  | { readonly kind: "factory"; readonly fnJs: string }
  | { readonly kind: "dynamic"; readonly exprJs: string };

export interface MachineIR {
  readonly id: string;
  readonly varName: string;
  readonly contextInit: ContextInitIR;
  readonly output?: OutputSpecIR;
  readonly namedGuards: ReadonlyMap<string, CompiledFnExpr>;
  readonly namedActions: ReadonlyMap<string, ActionIR>;
  readonly root: StateNodeIR;
}

/** A single flattened, fully resolved transition edge in the integer-tagged FSM. */
export interface FlatTransitionIR {
  readonly guard?: ResolvedGuardIR;
  readonly exitActions: ReadonlyArray<ResolvedActionIR>;
  readonly transitionActions: ReadonlyArray<ResolvedActionIR>;
  readonly entryActions: ReadonlyArray<ResolvedActionIR>;
  readonly targetStateId: number;
  readonly isTargetless: boolean;
  /** True iff the transition actually enters the target leaf state (triggers nested onDone). */
  readonly entersTargetLeaf: boolean;
}

export interface FlatEventCaseIR {
  readonly eventType: string;
  readonly branches: ReadonlyArray<FlatTransitionIR>;
}

export interface FlatOnDoneIR {
  readonly doneEventType: string;
  readonly output?: OutputSpecIR;
  readonly branches: ReadonlyArray<FlatTransitionIR>;
}

export interface FlatStateIR {
  readonly id: number;
  readonly path: ReadonlyArray<string>;
  /** Exact XState v5 snapshot value (e.g. "idle" or { parent: "child" }). */
  readonly value: unknown;
  /** All dot-paths matched by this state (e.g. ["parent", "parent.child"]). */
  readonly matchPaths: ReadonlyArray<string>;
  readonly tags: ReadonlyArray<string>;
  readonly isTopLevelFinal: boolean;
  readonly finalOutput?: OutputSpecIR;
  /** Exit actions executed bottom-up (final leaf -> root) upon reaching a top-level final state. */
  readonly finalExitActions: ReadonlyArray<ResolvedActionIR>;
  readonly eventCases: ReadonlyArray<FlatEventCaseIR>;
  readonly wildcardBranches: ReadonlyArray<FlatTransitionIR>;
  readonly alwaysBranches: ReadonlyArray<FlatTransitionIR>;
  readonly onDone?: FlatOnDoneIR;
}

export interface FlatFsmIR {
  readonly id: string;
  readonly contextInit: ContextInitIR;
  readonly machineOutput?: OutputSpecIR;
  readonly initialStateId: number;
  readonly initialEntryActions: ReadonlyArray<ResolvedActionIR>;
  readonly states: ReadonlyArray<FlatStateIR>;
  readonly hasAlwaysOrNestedDone: boolean;
}

interface TreeNode {
  readonly ir: StateNodeIR;
  readonly parent: TreeNode | null;
  readonly depth: number;
  readonly fullId: string;
  readonly children: Map<string, TreeNode>;
  ancestorsTopDown: ReadonlyArray<TreeNode>;
  leafId: number;
}

function buildStateValue(path: ReadonlyArray<string>): unknown {
  if (path.length === 0) return {};
  const last = path[path.length - 1];
  if (last === undefined) return {};
  if (path.length === 1) return last;
  let cur: unknown = last;
  for (let i = path.length - 2; i >= 0; i--) {
    const seg = path[i];
    if (seg !== undefined) {
      cur = { [seg]: cur };
    }
  }
  return cur;
}

function buildMatchPaths(path: ReadonlyArray<string>): ReadonlyArray<string> {
  const out: string[] = [];
  for (let i = 1; i <= path.length; i++) {
    out.push(path.slice(0, i).join("."));
  }
  return out;
}

function isDescendant(node: TreeNode, ancestor: TreeNode): boolean {
  let cur = node.parent;
  while (cur !== null) {
    if (cur === ancestor) return true;
    cur = cur.parent;
  }
  return false;
}

function findLCA(a: TreeNode, b: TreeNode): TreeNode | null {
  let ca: TreeNode | null = a.parent;
  while (ca !== null) {
    if (isDescendant(b, ca)) return ca;
    ca = ca.parent;
  }
  return null;
}

function resolveGuard(
  guard: GuardIR,
  namedGuards: ReadonlyMap<string, CompiledFnExpr>,
): ResolvedGuardIR {
  switch (guard.kind) {
    case "fn":
      return guard;
    case "named": {
      const fn = namedGuards.get(guard.name);
      if (!fn) {
        throw new AlloyXStateUnsupportedError(`Unresolved named guard "${guard.name}"`);
      }
      return {
        kind: "fn",
        fn,
        ...(guard.paramsJs !== undefined ? { paramsJs: guard.paramsJs } : {}),
        ...(guard.paramsMode !== undefined ? { paramsMode: guard.paramsMode } : {}),
      };
    }
    case "not":
      return { kind: "not", guard: resolveGuard(guard.guard, namedGuards) };
    case "and":
      return { kind: "and", guards: guard.guards.map((g) => resolveGuard(g, namedGuards)) };
    case "or":
      return { kind: "or", guards: guard.guards.map((g) => resolveGuard(g, namedGuards)) };
  }
}

function resolveAction(
  action: ActionIR,
  namedActions: ReadonlyMap<string, ActionIR>,
  depth = 0,
): ResolvedActionIR {
  if (depth > 8) {
    throw new AlloyXStateUnsupportedError("Cyclic named action reference");
  }
  if (action.kind !== "namedAction") return action;
  const target = namedActions.get(action.name);
  if (!target) {
    throw new AlloyXStateUnsupportedError(`Unresolved named action "${action.name}"`);
  }
  const resolved = resolveAction(target, namedActions, depth + 1);
  if (action.paramsJs === undefined) return resolved;
  return {
    ...resolved,
    paramsJs: action.paramsJs,
    ...(action.paramsMode !== undefined ? { paramsMode: action.paramsMode } : {}),
  };
}

function resolveActions(
  actions: ReadonlyArray<ActionIR>,
  namedActions: ReadonlyMap<string, ActionIR>,
): ReadonlyArray<ResolvedActionIR> {
  return actions.map((a) => resolveAction(a, namedActions));
}

/**
 * Lower a hierarchical XState v5 MachineIR into a flat integer-tagged FlatFsmIR.
 *
 * Preserves exact SCXML / XState v5 semantics:
 *   - Bottom-up child-before-parent event resolution (specific before "*" at each level)
 *   - Guard evaluation in declaration order with fallthrough on failure
 *   - Exact SCXML transition domain / LCA exit & entry sets
 *   - Exit (bottom-up) -> Transition actions (in-order) -> Entry (top-down)
 *   - Initial entry + eventless `always` + nested `onDone` microsteps
 */
export function lowerMachineToFlatFsm(machine: MachineIR): FlatFsmIR {
  const byPath = new Map<string, TreeNode>();
  const byId = new Map<string, TreeNode>();
  const leaves: TreeNode[] = [];

  function buildTree(nodeIr: StateNodeIR, parent: TreeNode | null, depth: number): TreeNode {
    if (nodeIr.key === "__proto__") {
      throw new AlloyXStateUnsupportedError('State key "__proto__" is unsupported');
    }
    const fullId =
      nodeIr.path.length === 0 ? machine.id : `${machine.id}.${nodeIr.path.join(".")}`;
    const ancestorsTopDown = parent ? [...parent.ancestorsTopDown] : [];
    const node: TreeNode = {
      ir: nodeIr,
      parent,
      depth,
      fullId,
      children: new Map(),
      ancestorsTopDown: [],
      leafId: -1,
    };
    node.ancestorsTopDown = [...ancestorsTopDown, node];

    byPath.set(nodeIr.path.join("."), node);
    byId.set(fullId, node);
    if (nodeIr.customId) {
      byId.set(nodeIr.customId, node);
    }

    for (const childIr of nodeIr.states) {
      const child = buildTree(childIr, node, depth + 1);
      node.children.set(childIr.key, child);
    }

    if (nodeIr.kind === "atomic" || nodeIr.kind === "final") {
      if (node.children.size > 0) {
        throw new AlloyXStateUnsupportedError(
          `Atomic/final state "${fullId}" cannot have child states`,
        );
      }
      node.leafId = leaves.length;
      leaves.push(node);
    } else if (node.children.size === 0) {
      throw new AlloyXStateUnsupportedError(`Compound state "${fullId}" has no child states`);
    }

    return node;
  }

  const root = buildTree(machine.root, null, 0);
  if (leaves.length === 0) {
    throw new AlloyXStateUnsupportedError(`Machine "${machine.id}" has no leaf states`);
  }

  function descendToInitialLeaf(node: TreeNode): {
    readonly leaf: TreeNode;
    readonly chain: ReadonlyArray<TreeNode>;
  } {
    const chain: TreeNode[] = [];
    let cur = node;
    const seen = new Set<TreeNode>();
    while (cur.ir.kind === "compound") {
      if (seen.has(cur)) {
        throw new AlloyXStateUnsupportedError(`Cycle in initial states at "${cur.fullId}"`);
      }
      seen.add(cur);
      if (!cur.ir.initial) {
        throw new AlloyXStateUnsupportedError(`Compound state "${cur.fullId}" missing initial`);
      }
      const next = cur.children.get(cur.ir.initial);
      if (!next) {
        throw new AlloyXStateUnsupportedError(
          `Compound state "${cur.fullId}" initial "${cur.ir.initial}" not found`,
        );
      }
      chain.push(next);
      cur = next;
    }
    return { leaf: cur, chain };
  }

  function resolveTarget(declaring: TreeNode, rawTarget: string): TreeNode {
    if (rawTarget.startsWith("#")) {
      const ref = rawTarget.slice(1);
      const hit = byId.get(ref);
      if (!hit) {
        throw new AlloyXStateUnsupportedError(`Unresolved absolute target "${rawTarget}"`);
      }
      return hit;
    }
    if (rawTarget.startsWith(".")) {
      const parts = rawTarget.slice(1).split(".");
      let cur: TreeNode | undefined = declaring;
      for (const p of parts) {
        cur = cur?.children.get(p);
      }
      if (!cur) {
        throw new AlloyXStateUnsupportedError(
          `Unresolved child target "${rawTarget}" from "${declaring.fullId}"`,
        );
      }
      return cur;
    }
    const base = declaring.parent ?? root;
    const parts = rawTarget.split(".");
    let cur: TreeNode | undefined = base;
    for (const p of parts) {
      cur = cur?.children.get(p);
    }
    if (!cur) {
      throw new AlloyXStateUnsupportedError(
        `Unresolved target "${rawTarget}" from "${declaring.fullId}"`,
      );
    }
    return cur;
  }

  function lowerTransition(
    activeLeaf: TreeNode,
    declaring: TreeNode,
    tr: RawTransitionIR,
  ): FlatTransitionIR {
    const guard = tr.guard ? resolveGuard(tr.guard, machine.namedGuards) : undefined;
    const transitionActions = resolveActions(tr.actions, machine.namedActions);

    if (tr.target === undefined) {
      return {
        ...(guard !== undefined ? { guard } : {}),
        exitActions: [],
        transitionActions,
        entryActions: [],
        targetStateId: activeLeaf.leafId,
        isTargetless: true,
        entersTargetLeaf: false,
      };
    }

    const targetNode = resolveTarget(declaring, tr.target);
    const { leaf: targetLeaf, chain: initialChain } = descendToInitialLeaf(targetNode);

    // Exact XState v5 getTransitionDomain
    let domain: TreeNode | null;
    if (!tr.reenter && (targetNode === declaring || isDescendant(targetNode, declaring))) {
      domain = declaring;
    } else {
      const lca = findLCA(targetNode, declaring);
      if (lca !== null) {
        domain = lca;
      } else {
        domain = tr.reenter ? null : root;
      }
    }

    // Exact XState v5 computeExitSet (ordered bottom-up: deepest active leaf first)
    const exitNodes: TreeNode[] = [];
    for (let i = activeLeaf.ancestorsTopDown.length - 1; i >= 0; i--) {
      const n = activeLeaf.ancestorsTopDown[i];
      if (!n) continue;
      const shouldExit =
        domain === null ||
        isDescendant(n, domain) ||
        (tr.reenter && declaring === domain && n === domain);
      if (shouldExit) {
        exitNodes.push(n);
      }
    }

    // Exact XState v5 computeEntrySet (ordered top-down: shallowest first)
    const enterSet = new Set<TreeNode>();
    const enterTarget = declaring !== targetNode || declaring !== domain || tr.reenter;
    if (enterTarget) {
      for (const anc of targetNode.ancestorsTopDown) {
        if (domain === null || isDescendant(anc, domain)) {
          enterSet.add(anc);
        }
      }
      enterSet.add(targetNode);
    }
    for (const initNode of initialChain) {
      enterSet.add(initNode);
    }

    // Top-down order matches targetLeaf.ancestorsTopDown!
    const entryNodes: TreeNode[] = [];
    for (const anc of targetLeaf.ancestorsTopDown) {
      if (enterSet.has(anc)) {
        entryNodes.push(anc);
      }
    }

    const exitActions: ResolvedActionIR[] = [];
    for (const n of exitNodes) {
      for (const a of resolveActions(n.ir.exit, machine.namedActions)) {
        exitActions.push(a);
      }
    }
    const entryActions: ResolvedActionIR[] = [];
    for (const n of entryNodes) {
      for (const a of resolveActions(n.ir.entry, machine.namedActions)) {
        entryActions.push(a);
      }
    }

    return {
      ...(guard !== undefined ? { guard } : {}),
      exitActions,
      transitionActions,
      entryActions,
      targetStateId: targetLeaf.leafId,
      isTargetless: false,
      entersTargetLeaf: enterSet.has(targetLeaf),
    };
  }

  function pruneAfterUnconditional(
    branches: ReadonlyArray<FlatTransitionIR>,
  ): ReadonlyArray<FlatTransitionIR> {
    const out: FlatTransitionIR[] = [];
    for (const b of branches) {
      out.push(b);
      if (b.guard === undefined) break;
    }
    return out;
  }

  // Initial state + initial entry actions (top-down from root to initial leaf)
  const initialRes = descendToInitialLeaf(root);
  const initialEntryActions: ResolvedActionIR[] = [];
  for (const anc of initialRes.leaf.ancestorsTopDown) {
    for (const a of resolveActions(anc.ir.entry, machine.namedActions)) {
      initialEntryActions.push(a);
    }
  }

  let hasAlwaysOrNestedDone = false;
  const flatStates: FlatStateIR[] = [];

  for (const leaf of leaves) {
    // Collect all specific event types handled by leaf or any ancestor
    const specificEventOrder: string[] = [];
    const seenEvents = new Set<string>();
    for (let i = leaf.ancestorsTopDown.length - 1; i >= 0; i--) {
      const anc = leaf.ancestorsTopDown[i];
      if (!anc) continue;
      for (const grp of anc.ir.on) {
        if (grp.eventType !== "*" && !seenEvents.has(grp.eventType)) {
          seenEvents.add(grp.eventType);
          specificEventOrder.push(grp.eventType);
        }
      }
    }

    // For each specific event E: walk bottom-up; at each ancestor check specific E FIRST, then "*"
    const eventCases: FlatEventCaseIR[] = [];
    for (const evType of specificEventOrder) {
      const branches: FlatTransitionIR[] = [];
      for (let i = leaf.ancestorsTopDown.length - 1; i >= 0; i--) {
        const anc = leaf.ancestorsTopDown[i];
        if (!anc) continue;
        for (const grp of anc.ir.on) {
          if (grp.eventType === evType) {
            for (const tr of grp.transitions) {
              branches.push(lowerTransition(leaf, anc, tr));
            }
          }
        }
        for (const grp of anc.ir.on) {
          if (grp.eventType === "*") {
            for (const tr of grp.transitions) {
              branches.push(lowerTransition(leaf, anc, tr));
            }
          }
        }
      }
      const pruned = pruneAfterUnconditional(branches);
      if (pruned.length > 0) {
        eventCases.push({ eventType: evType, branches: pruned });
      }
    }

    // Wildcard branches for events NOT in specificEventOrder
    const wildRaw: FlatTransitionIR[] = [];
    for (let i = leaf.ancestorsTopDown.length - 1; i >= 0; i--) {
      const anc = leaf.ancestorsTopDown[i];
      if (!anc) continue;
      for (const grp of anc.ir.on) {
        if (grp.eventType === "*") {
          for (const tr of grp.transitions) {
            wildRaw.push(lowerTransition(leaf, anc, tr));
          }
        }
      }
    }
    const wildcardBranches = pruneAfterUnconditional(wildRaw);

    // Eventless `always` branches (bottom-up: child always before parent always)
    const alwaysRaw: FlatTransitionIR[] = [];
    for (let i = leaf.ancestorsTopDown.length - 1; i >= 0; i--) {
      const anc = leaf.ancestorsTopDown[i];
      if (!anc) continue;
      for (const tr of anc.ir.always) {
        alwaysRaw.push(lowerTransition(leaf, anc, tr));
      }
    }
    const alwaysBranches = pruneAfterUnconditional(alwaysRaw);
    if (alwaysBranches.length > 0) {
      hasAlwaysOrNestedDone = true;
    }

    // Nested final state -> triggers parent's `onDone`
    const isTopLevelFinal = leaf.ir.kind === "final" && leaf.parent === root;
    const finalExitActions: ResolvedActionIR[] = [];
    if (isTopLevelFinal) {
      // Upon reaching a top-level final state, XState v5 executes exit actions bottom-up (leaf -> root)
      for (let i = leaf.ancestorsTopDown.length - 1; i >= 0; i--) {
        const anc = leaf.ancestorsTopDown[i];
        if (!anc) continue;
        for (const a of resolveActions(anc.ir.exit, machine.namedActions)) {
          finalExitActions.push(a);
        }
      }
    }
    let onDone: FlatOnDoneIR | undefined;
    if (leaf.ir.kind === "final" && leaf.parent !== null && leaf.parent !== root) {
      const parent = leaf.parent;
      if (parent.ir.onDone.length > 0) {
        const doneBranches = pruneAfterUnconditional(
          parent.ir.onDone.map((tr) => lowerTransition(leaf, parent, tr)),
        );
        if (doneBranches.length > 0) {
          hasAlwaysOrNestedDone = true;
          onDone = {
            doneEventType: `xstate.done.state.${parent.fullId}`,
            ...(leaf.ir.output !== undefined ? { output: leaf.ir.output } : {}),
            branches: doneBranches,
          };
        }
      }
    }

    // Collect deduplicated tags along ancestorsTopDown
    const tagSet = new Set<string>();
    for (const anc of leaf.ancestorsTopDown) {
      for (const t of anc.ir.tags) tagSet.add(t);
    }

    flatStates.push({
      id: leaf.leafId,
      path: leaf.ir.path,
      value: buildStateValue(leaf.ir.path),
      matchPaths: buildMatchPaths(leaf.ir.path),
      tags: [...tagSet],
      isTopLevelFinal,
      ...(leaf.ir.output !== undefined ? { finalOutput: leaf.ir.output } : {}),
      finalExitActions,
      eventCases,
      wildcardBranches,
      alwaysBranches,
      ...(onDone !== undefined ? { onDone } : {}),
    });
  }

  return {
    id: machine.id,
    contextInit: machine.contextInit,
    ...(machine.output !== undefined ? { machineOutput: machine.output } : {}),
    initialStateId: initialRes.leaf.leafId,
    initialEntryActions,
    states: flatStates,
    hasAlwaysOrNestedDone,
  };
}
