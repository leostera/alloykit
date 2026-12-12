//! Pure intermediate representation for `alloyc-adapter-angular`.
//! Zero dependency on Oxc, `@angular/core`, or any bundler.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Source byte span `(start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ByteSpan {
    pub start: usize,
    pub end: usize,
}

impl ByteSpan {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub fn as_tuple(self) -> (usize, usize) {
        (self.start, self.end)
    }

    /// Returns `true` if `other` is strictly or non-strictly contained inside `self`.
    pub fn contains(self, other: ByteSpan) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

/// Typed reason why a candidate `providedIn: "root"` service cannot use the static DI fast path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StaticServiceRejectReason {
    #[error("service extends a superclass")]
    ExtendsSuperclass,
    #[error("class has static initialization block")]
    StaticBlock,
    #[error("constructor declares parameters")]
    ConstructorParams,
    #[error("constructor body has side effects or DI calls")]
    ImpureConstructor,
    #[error("service implements ngOnDestroy lifecycle hook")]
    ImplementsNgOnDestroy,
    #[error("field initializer is not pure constant")]
    ImpureFieldInitializer,
    #[error("missing ɵfac factory definition")]
    MissingFactory,
    #[error("factory injects dependencies")]
    FactoryInjectsDeps,
    #[error("factory is not a simple zero-arg constructor wrapper")]
    ComplexFactory,
    #[error("factory does not return `new Service()`")]
    NonNewFactory,
    #[error("factory passes arguments to constructor")]
    FactoryPassesArgs,
    #[error("factory constructs a different class")]
    FactoryWrongClass,
}

impl StaticServiceRejectReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExtendsSuperclass => "service extends a superclass",
            Self::StaticBlock => "class has static initialization block",
            Self::ConstructorParams => "constructor declares parameters",
            Self::ImpureConstructor => "constructor body has side effects or DI calls",
            Self::ImplementsNgOnDestroy => "service implements ngOnDestroy lifecycle hook",
            Self::ImpureFieldInitializer => "field initializer is not pure constant",
            Self::MissingFactory => "missing ɵfac factory definition",
            Self::FactoryInjectsDeps => "factory injects dependencies",
            Self::ComplexFactory => "factory is not a simple zero-arg constructor wrapper",
            Self::NonNewFactory => "factory does not return `new Service()`",
            Self::FactoryPassesArgs => "factory passes arguments to constructor",
            Self::FactoryWrongClass => "factory constructs a different class",
        }
    }
}

/// Structured fallback / bailout error for Angular Ivy static analysis.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AngularFallbackError {
    #[error("pure function at {site} is not closed or may throw: {reason}")]
    ImpurePureFunction {
        site: String,
        reason: &'static str,
        span: Option<ByteSpan>,
    },

    #[error("template `{component}` update mode cannot be statically tracked: {reason}")]
    DynamicTemplateUpdate {
        component: String,
        reason: &'static str,
        span: Option<ByteSpan>,
    },

    #[error("creation-mode text slot {slot} in `{component}` cannot be safely folded: {reason}")]
    UnsafeTextSlot {
        component: String,
        slot: usize,
        reason: &'static str,
        span: Option<ByteSpan>,
    },

    #[error("service `{service}` cannot use static DI fast path: {reason}")]
    UnsafeStaticService {
        service: String,
        reason: &'static str,
        span: Option<ByteSpan>,
    },

    #[error("ngDevMode is explicitly enabled in module; preserving dev assertions")]
    DevModeExplicitlyEnabled { span: Option<ByteSpan> },
}

impl AngularFallbackError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ImpurePureFunction { .. } => "angular.pure_fn.fallback",
            Self::DynamicTemplateUpdate { .. } => "angular.template.fallback",
            Self::UnsafeTextSlot { .. } => "angular.text_slot.fallback",
            Self::UnsafeStaticService { .. } => "angular.di.fallback",
            Self::DevModeExplicitlyEnabled { .. } => "angular.dev_mode.fallback",
        }
    }

    pub fn span(&self) -> Option<ByteSpan> {
        match self {
            Self::ImpurePureFunction { span, .. }
            | Self::DynamicTemplateUpdate { span, .. }
            | Self::UnsafeTextSlot { span, .. }
            | Self::UnsafeStaticService { span, .. }
            | Self::DevModeExplicitlyEnabled { span } => *span,
        }
    }
}

/// Canonical `@angular/core` Ivy runtime instructions recognized by the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum IvyInstruction {
    DefineComponent,
    DefineInjectable,
    DefinePipe,
    ElementStart,
    ElementEnd,
    Element,
    Text,
    TextInterpolate(u8),
    TextInterpolateV,
    Property,
    PropertyInterpolate(u8),
    PropertyInterpolateV,
    Advance,
    Select,
    Inject,
    DirectiveInject,
    PureFunction(u8),
    PureFunctionV,
    ClassProp,
    StyleProp,
    ClassMap,
    StyleMap,
    Attribute,
    HostProperty,
    DomProperty,
    AriaProperty,
    TwoWayProperty,
    Pipe,
    PipeBind,
    Template,
    Listener,
    ElementContainer,
    ElementContainerStart,
    ElementContainerEnd,
    Projection,
    ProjectionDef,
    NextContext,
    SetClassDebugInfo,
    SetClassMetadata,
    SetClassMetadataAsync,
}

impl IvyInstruction {
    /// Parse a canonical `@angular/core` Ivy export name into an `IvyInstruction`.
    pub fn from_canonical_name(name: &str) -> Option<Self> {
        match name {
            "ɵɵdefineComponent" => Some(Self::DefineComponent),
            "ɵɵdefineInjectable" => Some(Self::DefineInjectable),
            "ɵɵdefinePipe" => Some(Self::DefinePipe),
            "ɵɵelementStart" => Some(Self::ElementStart),
            "ɵɵelementEnd" => Some(Self::ElementEnd),
            "ɵɵelement" => Some(Self::Element),
            "ɵɵtext" => Some(Self::Text),
            "ɵɵtextInterpolate" => Some(Self::TextInterpolate(0)),
            "ɵɵtextInterpolate1" => Some(Self::TextInterpolate(1)),
            "ɵɵtextInterpolate2" => Some(Self::TextInterpolate(2)),
            "ɵɵtextInterpolate3" => Some(Self::TextInterpolate(3)),
            "ɵɵtextInterpolate4" => Some(Self::TextInterpolate(4)),
            "ɵɵtextInterpolate5" => Some(Self::TextInterpolate(5)),
            "ɵɵtextInterpolate6" => Some(Self::TextInterpolate(6)),
            "ɵɵtextInterpolate7" => Some(Self::TextInterpolate(7)),
            "ɵɵtextInterpolate8" => Some(Self::TextInterpolate(8)),
            "ɵɵtextInterpolateV" => Some(Self::TextInterpolateV),
            "ɵɵproperty" => Some(Self::Property),
            "ɵɵpropertyInterpolate" => Some(Self::PropertyInterpolate(0)),
            "ɵɵpropertyInterpolate1" => Some(Self::PropertyInterpolate(1)),
            "ɵɵpropertyInterpolate2" => Some(Self::PropertyInterpolate(2)),
            "ɵɵpropertyInterpolate3" => Some(Self::PropertyInterpolate(3)),
            "ɵɵpropertyInterpolate4" => Some(Self::PropertyInterpolate(4)),
            "ɵɵpropertyInterpolate5" => Some(Self::PropertyInterpolate(5)),
            "ɵɵpropertyInterpolate6" => Some(Self::PropertyInterpolate(6)),
            "ɵɵpropertyInterpolate7" => Some(Self::PropertyInterpolate(7)),
            "ɵɵpropertyInterpolate8" => Some(Self::PropertyInterpolate(8)),
            "ɵɵpropertyInterpolateV" => Some(Self::PropertyInterpolateV),
            "ɵɵadvance" => Some(Self::Advance),
            "ɵɵselect" => Some(Self::Select),
            "ɵɵinject" => Some(Self::Inject),
            "ɵɵdirectiveInject" => Some(Self::DirectiveInject),
            "ɵɵpureFunction0" => Some(Self::PureFunction(0)),
            "ɵɵpureFunction1" => Some(Self::PureFunction(1)),
            "ɵɵpureFunction2" => Some(Self::PureFunction(2)),
            "ɵɵpureFunction3" => Some(Self::PureFunction(3)),
            "ɵɵpureFunction4" => Some(Self::PureFunction(4)),
            "ɵɵpureFunction5" => Some(Self::PureFunction(5)),
            "ɵɵpureFunction6" => Some(Self::PureFunction(6)),
            "ɵɵpureFunction7" => Some(Self::PureFunction(7)),
            "ɵɵpureFunction8" => Some(Self::PureFunction(8)),
            "ɵɵpureFunctionV" => Some(Self::PureFunctionV),
            "ɵɵclassProp" => Some(Self::ClassProp),
            "ɵɵstyleProp" => Some(Self::StyleProp),
            "ɵɵclassMap" => Some(Self::ClassMap),
            "ɵɵstyleMap" => Some(Self::StyleMap),
            "ɵɵattribute" => Some(Self::Attribute),
            "ɵɵhostProperty" => Some(Self::HostProperty),
            "ɵɵdomProperty" => Some(Self::DomProperty),
            "ɵɵariaProperty" => Some(Self::AriaProperty),
            "ɵɵtwoWayProperty" => Some(Self::TwoWayProperty),
            "ɵɵpipe" => Some(Self::Pipe),
            "ɵɵpipeBind1" | "ɵɵpipeBind2" | "ɵɵpipeBind3" | "ɵɵpipeBind4" | "ɵɵpipeBindV" => {
                Some(Self::PipeBind)
            }
            "ɵɵtemplate" => Some(Self::Template),
            "ɵɵlistener" => Some(Self::Listener),
            "ɵɵelementContainer" => Some(Self::ElementContainer),
            "ɵɵelementContainerStart" => Some(Self::ElementContainerStart),
            "ɵɵelementContainerEnd" => Some(Self::ElementContainerEnd),
            "ɵɵprojection" => Some(Self::Projection),
            "ɵɵprojectionDef" => Some(Self::ProjectionDef),
            "ɵɵnextContext" => Some(Self::NextContext),
            "ɵsetClassDebugInfo" => Some(Self::SetClassDebugInfo),
            "ɵsetClassMetadata" => Some(Self::SetClassMetadata),
            "ɵsetClassMetadataAsync" => Some(Self::SetClassMetadataAsync),
            _ => None,
        }
    }

    /// Returns `true` if this Ivy instruction is guaranteed NOT to mutate the active
    /// `selectedIndex` cursor during update mode (`rf & 2`).
    pub fn preserves_selected_index(self) -> bool {
        matches!(
            self,
            Self::TextInterpolate(_)
                | Self::TextInterpolateV
                | Self::Property
                | Self::PropertyInterpolate(_)
                | Self::PropertyInterpolateV
                | Self::PureFunction(_)
                | Self::PureFunctionV
                | Self::ClassProp
                | Self::StyleProp
                | Self::ClassMap
                | Self::StyleMap
                | Self::Attribute
                | Self::HostProperty
                | Self::DomProperty
                | Self::AriaProperty
                | Self::TwoWayProperty
                | Self::PipeBind
        )
    }

    /// Returns `true` if this instruction is production-dead debug metadata.
    pub fn is_debug_metadata(self) -> bool {
        matches!(
            self,
            Self::SetClassDebugInfo | Self::SetClassMetadata | Self::SetClassMetadataAsync
        )
    }
}

/// Compile-time evaluated primitive value matching Angular's `renderStringify` semantics.
#[derive(Debug, Clone, PartialEq)]
pub enum IvyConstPrim {
    Str(String),
    Num(f64),
    Bool(bool),
    Null,
    Undefined,
}

impl IvyConstPrim {
    /// Convert to Angular's `renderStringify(value)` string representation.
    /// Returns `None` if numeric formatting could diverge across JS engines.
    pub fn render_stringify(&self) -> Option<String> {
        match self {
            Self::Str(s) => Some(s.clone()),
            Self::Null | Self::Undefined => Some(String::new()),
            Self::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
            Self::Num(n) => format_js_number(*n),
        }
    }

    /// Serialize as a JavaScript literal expression.
    pub fn to_js_literal(&self) -> Option<String> {
        match self {
            Self::Str(s) => Some(escape_js_string(s)),
            Self::Null => Some("null".to_string()),
            Self::Undefined => Some("void 0".to_string()),
            Self::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
            Self::Num(n) => {
                if *n == 0.0 && n.is_sign_negative() {
                    Some("-0".to_string())
                } else {
                    format_js_number(*n)
                }
            }
        }
    }
}

/// Format an `f64` identically to ECMAScript `Number.prototype.toString()` for safe finite/special values.
pub fn format_js_number(n: f64) -> Option<String> {
    if n.is_nan() {
        return Some("NaN".to_string());
    }
    if n.is_infinite() {
        return Some(if n.is_sign_positive() {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        });
    }
    if n == 0.0 {
        return Some("0".to_string());
    }
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_991.0 {
        return Some(format!("{}", n as i64));
    }
    // For non-integer finite numbers in standard decimal range, Rust's shortest round-trip
    // decimal representation matches ECMAScript Number::toString.
    let abs = n.abs();
    if (1e-6..1e15).contains(&abs) {
        let s = n.to_string();
        if !s.contains('e') && !s.contains('E') {
            return Some(s);
        }
    }
    None
}

/// Escape a Rust string into a valid double-quoted JavaScript string literal
/// (also escaping U+2028 and U+2029 line terminators).
pub fn escape_js_string(s: &str) -> String {
    let json = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    if json.contains('\u{2028}') || json.contains('\u{2029}') {
        json.replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029")
    } else {
        json
    }
}

/// A deduplicated constant `consts` array (or sub-array) hoisted to module scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoistedConstArrayIr {
    pub var_name: String,
    pub literal_js: String,
    pub target_spans: Vec<ByteSpan>,
}

/// A folded `ɵɵpureFunction0..8` call site.
#[derive(Debug, Clone, PartialEq)]
pub struct FoldedPureFnIr {
    pub call_span: ByteSpan,
    pub arity: u8,
    /// When `Some`, the pure function evaluated directly to a compile-time primitive literal.
    pub folded_prim: Option<IvyConstPrim>,
    /// Hoisted module-level variable name (used when `folded_prim` is `None`).
    pub var_name: String,
    /// Closed pure function source expression.
    pub fn_src: String,
    /// Static constant argument source expressions.
    pub arg_srcs: Vec<String>,
}

/// A creation-mode `ɵɵtext(slotIdx)` rewrite receiving a folded static string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreationTextFoldIr {
    pub call_span: ByteSpan,
    pub callee_src: String,
    pub slot_index: usize,
    pub folded_value: String,
}

/// How an `rf & 2` update block is represented in source so codegen preserves syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateBlockStyle {
    /// `if (rf & 2) { ... }` or `if (rf & 2) stmt;`
    IfStatement,
    /// `rf & 2 && (...);` standalone expression statement
    LogicalAndStmt,
    /// `rf & 2 && (...)` as one item inside a `SequenceExpression`
    LogicalAndSeqExpr,
}

/// A single item inside a straight-line update-mode (`rf & 2`) block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateItemIr {
    /// Static `ɵɵadvance(delta)` (coalesceable; `delta == 0` is a no-op).
    StaticAdvance {
        callee_src: String,
        delta: usize,
        span: ByteSpan,
    },
    /// Simplified `ɵɵproperty(name, folded_string)` lowered from `ɵɵpropertyInterpolate*`.
    SimplifiedProperty {
        property_callee_src: String,
        prop_name: String,
        folded_value: String,
        span: ByteSpan,
    },
    /// Preserved arbitrary statement/expression source (with inner spans for nested edits).
    Preserved {
        span: ByteSpan,
        /// Whether this item is an expression (vs a full statement with `;` or block).
        is_expr: bool,
    },
}

/// An optimized `rf & 2` update block inside a component template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateBlockOptIr {
    pub component_name: String,
    pub guard_span: ByteSpan,
    pub guard_test_src: String,
    pub body_span: ByteSpan,
    pub style: UpdateBlockStyle,
    /// Remaining items after deleting folded `ɵɵtextInterpolate*`, coalescing `ɵɵadvance`,
    /// and stripping dead trailing `ɵɵadvance`. Empty means the whole `rf & 2` block is dead!
    pub items: Vec<UpdateItemIr>,
    /// Number of static interpolations folded out of this block.
    pub folded_interpolations: usize,
    /// Number of `ɵɵadvance` calls coalesced or eliminated.
    pub coalesced_advances: usize,
    /// Number of `ɵɵpropertyInterpolate*` simplified to `ɵɵproperty`.
    pub simplified_properties: usize,
}

/// A dead metadata or `ngDevMode`-guarded statement/expression to strip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadMetadataEditIr {
    pub span: ByteSpan,
    /// Empty string to delete, or replacement text (e.g. `else` branch or `void 0`).
    pub replacement: String,
    pub kind: DeadMetadataKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeadMetadataKind {
    ClassDebugInfo,
    ClassMetadata,
    NgDevModeGuard,
}

/// Static DI optimization result for a `providedIn: "root"` pure zero-dep service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StaticServiceOptIr {
    /// Unreferenced non-exported pure service erased completely.
    DeadService {
        class_name: String,
        span: ByteSpan,
        delete_spans: Vec<ByteSpan>,
    },
    /// Closed-world singleton service given an O(1) lazy direct instantiation fast path.
    SingletonFastPath {
        class_name: String,
        span: ByteSpan,
        cache_var: String,
        getter_name: String,
        inject_call_spans: Vec<ByteSpan>,
    },
}

/// Complete analyzed optimization plan for a module/bundle.
#[derive(Debug, Default)]
pub struct AngularModuleIr {
    /// Byte offset where module-level hoisted declarations (`const`/`var`/`function`) should be inserted.
    pub prelude_insert_offset: usize,
    pub hoisted_consts: Vec<HoistedConstArrayIr>,
    pub folded_pure_fns: Vec<FoldedPureFnIr>,
    pub text_folds: Vec<CreationTextFoldIr>,
    pub update_blocks: Vec<UpdateBlockOptIr>,
    pub dead_metadata: Vec<DeadMetadataEditIr>,
    pub static_services: Vec<StaticServiceOptIr>,
    pub fallbacks: Vec<AngularFallbackError>,
}

/// Pure IR helper: coalesce consecutive `StaticAdvance` items, drop zero-delta advances,
/// and strip trailing `StaticAdvance` items when no update operation follows them.
/// Returns `(coalesced_items, eliminated_advance_count)`.
pub fn optimize_update_items(items: Vec<UpdateItemIr>) -> (Vec<UpdateItemIr>, usize) {
    let mut out: Vec<UpdateItemIr> = Vec::with_capacity(items.len());
    let mut saved = 0usize;

    for item in items {
        match item {
            UpdateItemIr::StaticAdvance {
                callee_src,
                delta,
                span,
            } => {
                if delta == 0 {
                    saved += 1;
                    continue;
                }
                if let Some(UpdateItemIr::StaticAdvance {
                    delta: prev_delta, ..
                }) = out.last_mut()
                {
                    *prev_delta += delta;
                    saved += 1;
                } else {
                    out.push(UpdateItemIr::StaticAdvance {
                        callee_src,
                        delta,
                        span,
                    });
                }
            }
            other => out.push(other),
        }
    }

    // Trailing `ɵɵadvance(...)` at the end of `rf & 2` has zero observable effect
    // because Ivy resets `selectedIndex` on every template invocation.
    while matches!(out.last(), Some(UpdateItemIr::StaticAdvance { .. })) {
        out.pop();
        saved += 1;
    }

    (out, saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ivy_instruction_canonical_lookup_covers_core_set() {
        assert_eq!(
            IvyInstruction::from_canonical_name("ɵɵdefineComponent"),
            Some(IvyInstruction::DefineComponent)
        );
        assert_eq!(
            IvyInstruction::from_canonical_name("ɵɵpureFunction8"),
            Some(IvyInstruction::PureFunction(8))
        );
        assert_eq!(
            IvyInstruction::from_canonical_name("ɵɵtextInterpolate1"),
            Some(IvyInstruction::TextInterpolate(1))
        );
        assert_eq!(
            IvyInstruction::from_canonical_name("ɵsetClassDebugInfo"),
            Some(IvyInstruction::SetClassDebugInfo)
        );
        assert_eq!(IvyInstruction::from_canonical_name("unknownFn"), None);
    }

    #[test]
    fn render_stringify_matches_angular_semantics() {
        assert_eq!(
            IvyConstPrim::Str("hi".into()).render_stringify().as_deref(),
            Some("hi")
        );
        assert_eq!(IvyConstPrim::Null.render_stringify().as_deref(), Some(""));
        assert_eq!(
            IvyConstPrim::Undefined.render_stringify().as_deref(),
            Some("")
        );
        assert_eq!(
            IvyConstPrim::Bool(true).render_stringify().as_deref(),
            Some("true")
        );
        assert_eq!(
            IvyConstPrim::Num(-0.0).render_stringify().as_deref(),
            Some("0")
        );
        assert_eq!(
            IvyConstPrim::Num(42.0).render_stringify().as_deref(),
            Some("42")
        );
        assert_eq!(
            IvyConstPrim::Num(12.75).render_stringify().as_deref(),
            Some("12.75")
        );
    }

    #[test]
    fn optimize_update_items_coalesces_and_strips_trailing_advances() {
        let items = vec![
            UpdateItemIr::StaticAdvance {
                callee_src: "i0.ɵɵadvance".into(),
                delta: 1,
                span: ByteSpan::new(0, 10),
            },
            UpdateItemIr::StaticAdvance {
                callee_src: "i0.ɵɵadvance".into(),
                delta: 1,
                span: ByteSpan::new(11, 21),
            },
            UpdateItemIr::Preserved {
                span: ByteSpan::new(22, 40),
                is_expr: true,
            },
            UpdateItemIr::StaticAdvance {
                callee_src: "i0.ɵɵadvance".into(),
                delta: 2,
                span: ByteSpan::new(41, 51),
            },
        ];
        let (out, saved) = optimize_update_items(items);
        assert_eq!(saved, 2);
        assert_eq!(out.len(), 2);
        assert!(matches!(
            &out[0],
            UpdateItemIr::StaticAdvance { delta: 2, .. }
        ));
    }
}
