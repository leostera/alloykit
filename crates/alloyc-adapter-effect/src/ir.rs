//! Pure EffectTS intermediate representation (IR) and static capability lattice.
//!
//! All Effect-specific IR types live strictly inside `alloyc-adapter-effect`
//! so shared `alloyc-*` crates remain 100% framework-agnostic.

use std::collections::BTreeSet;

/// Error returned when an Effect construct requires native fiber/runtime semantics
/// and must safely fall back to native `effect`.
#[derive(Debug, Clone)]
pub struct UnsupportedEffect {
    pub reason: String,
}

impl UnsupportedEffect {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for UnsupportedEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Static effect capability summary inferred for every IR node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectCaps {
    /// True if evaluation may suspend on a Promise.
    pub is_async: bool,
    /// True if evaluation may return `_Fail(e)`.
    pub can_fail: bool,
    /// True if evaluation may throw a defect (`_Die`).
    pub can_die: bool,
    /// Service tag names yielded via `yield* ServiceTag`.
    pub services: BTreeSet<String>,
    /// True if evaluation registers finalizers requiring an enclosing `Effect.scoped`.
    pub needs_scope: bool,
}

impl EffectCaps {
    pub fn pure() -> Self {
        Self::default()
    }

    pub fn merge(&self, other: &Self) -> Self {
        let mut services = self.services.clone();
        services.extend(other.services.iter().cloned());
        Self {
            is_async: self.is_async || other.is_async,
            can_fail: self.can_fail || other.can_fail,
            can_die: self.can_die || other.can_die,
            services,
            needs_scope: self.needs_scope || other.needs_scope,
        }
    }

    pub fn without_services(&self, provided: &BTreeSet<String>) -> Self {
        if provided.is_empty() || self.services.is_empty() {
            return self.clone();
        }
        let services = self
            .services
            .iter()
            .filter(|s| !provided.contains(*s))
            .cloned()
            .collect();
        Self {
            services,
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone)]
pub enum LayerIr {
    Empty {
        id: String,
        caps: EffectCaps,
    },
    Succeed {
        id: String,
        tag: String,
        impl_expr: String,
        caps: EffectCaps,
    },
    Sync {
        id: String,
        tag: String,
        thunk_expr: String,
        caps: EffectCaps,
    },
    Effect {
        id: String,
        tag: String,
        effect: Box<EffectIr>,
        caps: EffectCaps,
    },
    Merge {
        id: String,
        layers: Vec<LayerIr>,
        caps: EffectCaps,
    },
    Provide {
        id: String,
        target: Box<LayerIr>,
        dependency: Box<LayerIr>,
        caps: EffectCaps,
    },
    ProvideMerge {
        id: String,
        target: Box<LayerIr>,
        dependency: Box<LayerIr>,
        caps: EffectCaps,
    },
}

impl LayerIr {
    pub fn id(&self) -> &str {
        match self {
            Self::Empty { id, .. }
            | Self::Succeed { id, .. }
            | Self::Sync { id, .. }
            | Self::Effect { id, .. }
            | Self::Merge { id, .. }
            | Self::Provide { id, .. }
            | Self::ProvideMerge { id, .. } => id,
        }
    }

    pub fn caps(&self) -> &EffectCaps {
        match self {
            Self::Empty { caps, .. }
            | Self::Succeed { caps, .. }
            | Self::Sync { caps, .. }
            | Self::Effect { caps, .. }
            | Self::Merge { caps, .. }
            | Self::Provide { caps, .. }
            | Self::ProvideMerge { caps, .. } => caps,
        }
    }

    pub fn with_id(self, new_id: String) -> Self {
        match self {
            Self::Empty { caps, .. } => Self::Empty { id: new_id, caps },
            Self::Succeed {
                tag,
                impl_expr,
                caps,
                ..
            } => Self::Succeed {
                id: new_id,
                tag,
                impl_expr,
                caps,
            },
            Self::Sync {
                tag,
                thunk_expr,
                caps,
                ..
            } => Self::Sync {
                id: new_id,
                tag,
                thunk_expr,
                caps,
            },
            Self::Effect {
                tag, effect, caps, ..
            } => Self::Effect {
                id: new_id,
                tag,
                effect,
                caps,
            },
            Self::Merge { layers, caps, .. } => Self::Merge {
                id: new_id,
                layers,
                caps,
            },
            Self::Provide {
                target,
                dependency,
                caps,
                ..
            } => Self::Provide {
                id: new_id,
                target,
                dependency,
                caps,
            },
            Self::ProvideMerge {
                target,
                dependency,
                caps,
                ..
            } => Self::ProvideMerge {
                id: new_id,
                target,
                dependency,
                caps,
            },
        }
    }

    /// Collect all service tags directly provided by this `LayerIr`.
    pub fn provided_tags(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        self.collect_provided_tags(&mut out);
        out
    }

    fn collect_provided_tags(&self, out: &mut BTreeSet<String>) {
        match self {
            Self::Empty { .. } => {}
            Self::Succeed { tag, .. } | Self::Sync { tag, .. } | Self::Effect { tag, .. } => {
                out.insert(tag.clone());
            }
            Self::Merge { layers, .. } => {
                for l in layers {
                    l.collect_provided_tags(out);
                }
            }
            Self::Provide { target, .. } => {
                target.collect_provided_tags(out);
            }
            Self::ProvideMerge {
                target, dependency, ..
            } => {
                dependency.collect_provided_tags(out);
                target.collect_provided_tags(out);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclKind {
    Const,
    Let,
    Var,
}

impl DeclKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Const => "const",
            Self::Let => "let",
            Self::Var => "var",
        }
    }
}

#[derive(Debug, Clone)]
pub enum GenStep {
    YieldBind {
        decl_kind: DeclKind,
        pattern: String,
        effect: EffectIr,
    },
    YieldAssign {
        target: String,
        op: String,
        effect: EffectIr,
    },
    YieldExpr {
        effect: EffectIr,
    },
    YieldReturn {
        effect: EffectIr,
    },
    RawStmt {
        code: String,
    },
    ReturnExpr {
        expr: Option<String>,
    },
    If {
        cond: String,
        then_steps: Vec<GenStep>,
        else_steps: Option<Vec<GenStep>>,
    },
    Loop {
        header: String,
        body_steps: Vec<GenStep>,
    },
    TryBlock {
        try_steps: Vec<GenStep>,
        catch_param: Option<String>,
        catch_steps: Option<Vec<GenStep>>,
        finally_steps: Option<Vec<GenStep>>,
    },
    LocalThunk {
        var_name: String,
        params: Vec<String>,
        effect: EffectIr,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipMode {
    Both,
    Left,
    Right,
}

#[derive(Debug, Clone)]
pub struct CatchTagCase {
    pub tag: String,
    pub param: Option<String>,
    pub handler: EffectIr,
}

#[derive(Debug, Clone)]
pub struct AllRecordEntry {
    pub key: String,
    pub effect: EffectIr,
}

#[derive(Debug, Clone)]
pub struct EffectIr {
    pub kind: EffectKind,
    pub caps: EffectCaps,
}

impl EffectIr {
    /// Returns `true` if lowering this IR constructs an `Exit` value observable by user code
    /// (`Effect.exit`, `Effect.scoped` finalizer exit arg, or `Effect.acquireUseRelease` release exit arg).
    pub fn needs_native_exit(&self) -> bool {
        match &self.kind {
            EffectKind::ExitWrap { .. } | EffectKind::Scoped { .. } => true,
            EffectKind::AcquireUseRelease {
                acquire,
                use_body,
                release_exit_param,
                release_body,
                ..
            } => {
                release_exit_param.is_some()
                    || acquire.needs_native_exit()
                    || use_body.needs_native_exit()
                    || release_body.needs_native_exit()
            }
            EffectKind::Succeed { .. }
            | EffectKind::Fail { .. }
            | EffectKind::Die { .. }
            | EffectKind::Sync { .. }
            | EffectKind::Try { .. }
            | EffectKind::Promise { .. }
            | EffectKind::TryPromise { .. }
            | EffectKind::Service { .. }
            | EffectKind::SchemaDecode { .. }
            | EffectKind::CallCompiled { .. }
            | EffectKind::CallServiceMethod { .. } => false,
            EffectKind::Suspend { body }
            | EffectKind::Map { inner: body, .. }
            | EffectKind::MapError { inner: body, .. }
            | EffectKind::Flip { inner: body }
            | EffectKind::OrDie { inner: body, .. }
            | EffectKind::Ignore { inner: body }
            | EffectKind::As { inner: body, .. }
            | EffectKind::MapBoth { inner: body, .. }
            | EffectKind::Match { inner: body, .. }
            | EffectKind::ForEach { body, .. }
            | EffectKind::Filter { pred: body, .. }
            | EffectKind::Partition { body, .. }
            | EffectKind::AddFinalizer { finalizer: body, .. }
            | EffectKind::ProvideService { inner: body, .. } => body.needs_native_exit(),
            EffectKind::FlatMap { inner, body, .. }
            | EffectKind::Tap { inner, body, .. }
            | EffectKind::CatchAll {
                inner,
                handler: body,
                ..
            }
            | EffectKind::CatchTag {
                inner,
                handler: body,
                ..
            }
            | EffectKind::CatchDefect {
                inner,
                handler: body,
                ..
            }
            | EffectKind::CatchIf {
                inner,
                handler: body,
                ..
            }
            | EffectKind::Ensuring {
                inner,
                finalizer: body,
            }
            | EffectKind::TapError { inner, body, .. }
            | EffectKind::Zip {
                left: inner,
                right: body,
                ..
            }
            | EffectKind::AcquireRelease {
                acquire: inner,
                release: body,
                ..
            } => inner.needs_native_exit() || body.needs_native_exit(),
            EffectKind::CatchTags { inner, cases } => {
                inner.needs_native_exit() || cases.iter().any(|c| c.handler.needs_native_exit())
            }
            EffectKind::MatchEffect {
                inner,
                ok_body,
                err_body,
                ..
            } => {
                inner.needs_native_exit()
                    || ok_body.needs_native_exit()
                    || err_body.needs_native_exit()
            }
            EffectKind::All { items, .. } => items.iter().any(Self::needs_native_exit),
            EffectKind::AllRecord { entries, .. } => {
                entries.iter().any(|e| e.effect.needs_native_exit())
            }
            EffectKind::Gen { steps } => steps.iter().any(GenStep::needs_native_exit),
            EffectKind::ProvideLayer { inner, layer } => {
                inner.needs_native_exit() || layer.needs_native_exit()
            }
        }
    }
}

impl GenStep {
    fn needs_native_exit(&self) -> bool {
        match self {
            Self::YieldBind { effect, .. }
            | Self::YieldAssign { effect, .. }
            | Self::YieldExpr { effect }
            | Self::YieldReturn { effect }
            | Self::LocalThunk { effect, .. } => effect.needs_native_exit(),
            Self::RawStmt { .. } | Self::ReturnExpr { .. } => false,
            Self::If {
                then_steps,
                else_steps,
                ..
            } => {
                then_steps.iter().any(Self::needs_native_exit)
                    || else_steps
                        .as_ref()
                        .is_some_and(|s| s.iter().any(Self::needs_native_exit))
            }
            Self::Loop { body_steps, .. } => body_steps.iter().any(Self::needs_native_exit),
            Self::TryBlock {
                try_steps,
                catch_steps,
                finally_steps,
                ..
            } => {
                try_steps.iter().any(Self::needs_native_exit)
                    || catch_steps
                        .as_ref()
                        .is_some_and(|s| s.iter().any(Self::needs_native_exit))
                    || finally_steps
                        .as_ref()
                        .is_some_and(|s| s.iter().any(Self::needs_native_exit))
            }
        }
    }
}

impl LayerIr {
    fn needs_native_exit(&self) -> bool {
        match self {
            Self::Empty { .. } | Self::Succeed { .. } | Self::Sync { .. } => false,
            Self::Effect { effect, .. } => effect.needs_native_exit(),
            Self::Merge { layers, .. } => layers.iter().any(Self::needs_native_exit),
            Self::Provide {
                target, dependency, ..
            }
            | Self::ProvideMerge {
                target, dependency, ..
            } => target.needs_native_exit() || dependency.needs_native_exit(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum EffectKind {
    Succeed {
        expr: String,
    },
    Fail {
        expr: String,
    },
    Die {
        expr: String,
    },
    Sync {
        thunk_expr: String,
    },
    Try {
        try_expr: String,
        catch_expr: Option<String>,
    },
    Promise {
        thunk_expr: String,
    },
    TryPromise {
        try_expr: String,
        catch_expr: Option<String>,
    },
    Suspend {
        body: Box<EffectIr>,
    },
    Map {
        inner: Box<EffectIr>,
        fn_expr: String,
    },
    FlatMap {
        inner: Box<EffectIr>,
        param: Option<String>,
        body: Box<EffectIr>,
    },
    Tap {
        inner: Box<EffectIr>,
        param: Option<String>,
        body: Box<EffectIr>,
    },
    MapError {
        inner: Box<EffectIr>,
        fn_expr: String,
    },
    CatchAll {
        inner: Box<EffectIr>,
        param: Option<String>,
        handler: Box<EffectIr>,
    },
    CatchTag {
        inner: Box<EffectIr>,
        tag: String,
        param: Option<String>,
        handler: Box<EffectIr>,
    },
    CatchTags {
        inner: Box<EffectIr>,
        cases: Vec<CatchTagCase>,
    },
    CatchDefect {
        inner: Box<EffectIr>,
        param: Option<String>,
        handler: Box<EffectIr>,
    },
    CatchIf {
        inner: Box<EffectIr>,
        pred_expr: String,
        param: Option<String>,
        handler: Box<EffectIr>,
    },
    Ensuring {
        inner: Box<EffectIr>,
        finalizer: Box<EffectIr>,
    },
    ExitWrap {
        inner: Box<EffectIr>,
    },
    Flip {
        inner: Box<EffectIr>,
    },
    OrDie {
        inner: Box<EffectIr>,
        map_fn_expr: Option<String>,
    },
    Ignore {
        inner: Box<EffectIr>,
    },
    As {
        inner: Box<EffectIr>,
        value_expr: String,
    },
    TapError {
        inner: Box<EffectIr>,
        tag: Option<String>,
        param: Option<String>,
        body: Box<EffectIr>,
    },
    MapBoth {
        inner: Box<EffectIr>,
        on_success_expr: String,
        on_failure_expr: String,
    },
    Match {
        inner: Box<EffectIr>,
        on_success_expr: String,
        on_failure_expr: String,
    },
    MatchEffect {
        inner: Box<EffectIr>,
        ok_param: Option<String>,
        ok_body: Box<EffectIr>,
        err_param: Option<String>,
        err_body: Box<EffectIr>,
    },
    Zip {
        left: Box<EffectIr>,
        right: Box<EffectIr>,
        mode: ZipMode,
    },
    ForEach {
        items_expr: String,
        item_param: Option<String>,
        index_param: Option<String>,
        body: Box<EffectIr>,
        concurrent: bool,
        discard: bool,
    },
    AcquireUseRelease {
        acquire: Box<EffectIr>,
        use_param: Option<String>,
        use_body: Box<EffectIr>,
        release_res_param: Option<String>,
        release_exit_param: Option<String>,
        release_body: Box<EffectIr>,
    },
    All {
        items: Vec<EffectIr>,
        concurrent: bool,
    },
    AllRecord {
        entries: Vec<AllRecordEntry>,
        concurrent: bool,
    },
    Filter {
        items_expr: String,
        item_param: Option<String>,
        index_param: Option<String>,
        pred: Box<EffectIr>,
    },
    Partition {
        items_expr: String,
        item_param: Option<String>,
        index_param: Option<String>,
        body: Box<EffectIr>,
    },
    Gen {
        steps: Vec<GenStep>,
    },
    Scoped {
        body: Box<EffectIr>,
    },
    AcquireRelease {
        acquire: Box<EffectIr>,
        release_param: Option<String>,
        release_exit_param: Option<String>,
        release: Box<EffectIr>,
    },
    AddFinalizer {
        exit_param: Option<String>,
        finalizer: Box<EffectIr>,
    },
    Service {
        tag: String,
    },
    ProvideService {
        inner: Box<EffectIr>,
        tag: String,
        impl_expr: String,
    },
    ProvideLayer {
        inner: Box<EffectIr>,
        layer: LayerIr,
    },
    SchemaDecode {
        validator_code: String,
        input_expr: String,
    },
    CallCompiled {
        callee_expr: String,
        args: Vec<String>,
        pass_env: bool,
    },
    CallServiceMethod {
        recv_expr: String,
        method: String,
        args: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct MatchCaseIr {
    pub tag: String,
    pub param: Option<String>,
    pub body_expr: String,
}

#[derive(Debug, Clone)]
pub struct MatchDefaultIr {
    pub param: Option<String>,
    pub body_expr: String,
}

#[derive(Debug, Clone)]
pub struct MatchIr {
    pub value_expr: String,
    pub cases: Vec<MatchCaseIr>,
    pub default_case: Option<MatchDefaultIr>,
}

/// Minimal inline runtime helpers used by compiled Effect code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeKey {
    Fail,
    Die,
    IsFail,
    UnwrapDie,
    RunSync,
    RunSyncExit,
    RunPromise,
    RunPromiseExit,
    TaggedError,
    SchemaFail,
    SchemaThrow,
    UnknownError,
    MakeStandardSchema,
    ExitIsSuccess,
    ExitIsFailure,
}
