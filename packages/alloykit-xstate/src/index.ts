export {
  transformXStateSource,
  xstateAdapter,
  type XStateTransformOptions,
  type XStateTransformResult,
} from "./transform.js";
export {
  AlloyXStateUnsupportedError,
  lowerMachineToFlatFsm,
  type ActionIR,
  type AssignEntryIR,
  type CompiledFnExpr,
  type ContextInitIR,
  type EventTransitionGroupIR,
  type FlatEventCaseIR,
  type FlatFsmIR,
  type FlatOnDoneIR,
  type FlatStateIR,
  type FlatTransitionIR,
  type GuardIR,
  type MachineIR,
  type RawTransitionIR,
  type ResolvedActionIR,
  type ResolvedGuardIR,
  type StateNodeIR,
  type StateNodeKind,
} from "./ir.js";
export { emitFlatFsm, type EmittedFsm, type XStateRuntimeRefs } from "./codegen.js";
