//! Post-bundle Oxc AST analyzer for EffectTS (v4 & v3).
//!
//! Identifies bundled (minified or unminified) and imported Effect namespaces, separates
//! bundled `effect` library statements from user statements, and lowers user Services,
//! TaggedErrors, Layers, ManagedRuntimes, Effect helpers/thunks, `Effect.gen`, `Match`,
//! and `Effect.Schema` v4 expressions into pure `EffectIr` / `LayerIr` / `MatchIr`.

use crate::codegen::{emit_effect_body, CodegenContext};
use crate::ir::{
    AllRecordEntry, CatchTagCase, DeclKind, EffectCaps, EffectIr, EffectKind, GenStep, LayerIr,
    MatchCaseIr, MatchDefaultIr, MatchIr, RuntimeKey, UnsupportedEffect, ZipMode,
};
use crate::schema_v4::{emit_schema_validator, SchemaEmitConfig, SchemaParseEnv};
use alloyc_adapter::ProvenanceIndex;
pub use alloyc_mir::unwrap_parens;
use alloyc_mir::ScopeStack;
use oxc_ast::ast::{
    ArrowFunctionBody, AssignmentOperator, BindingPattern, CallExpression, Class, Expression,
    FormalParameters, Function, FunctionBody, ImportDeclarationSpecifier, LogicalOperator,
    ObjectPropertyKind, Program, PropertyKey, Statement, UnaryOperator, VariableDeclaration,
    VariableDeclarationKind, YieldExpression,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::{GetSpan, Span};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffectNamespace {
    Effect,
    Layer,
    Context,
    Data,
    Match,
    Schema,
    Exit,
    Cause,
    ManagedRuntime,
    Pipe,
}

/// Detected Effect namespaces and library statement classification for a bundle.
#[derive(Debug, Default)]
pub struct EffectBundleMap {
    /// Local identifier -> canonical Effect namespace
    pub bindings: FxHashMap<String, EffectNamespace>,
    /// Local identifiers bound to ambient fiber/runtime namespaces (`Fiber`, `Clock`, etc.)
    pub fiber_ambient: FxHashSet<String>,
    /// Local identifiers bound to `Equal` / `Hash`
    pub equal_hash: FxHashSet<String>,
    /// All recognized `Schema` namespace identifiers
    pub schema_namespaces: FxHashSet<String>,
    /// Every local identifier imported from `"effect"`, `"effect/testing"`, or `"effect/*"`
    pub all_effect_imports: FxHashSet<String>,
    /// True if a bare side-effect import (`import "effect/..."`) is present
    pub has_side_effect_import: bool,
    /// Top-level statement indices belonging to the bundled `effect` library itself
    pub lib_stmts: FxHashSet<usize>,
    /// Top-level `ExpressionStatement` indices that are internal `effect` library inits
    /// (e.g. `oA.prototype = ML;`, `If[61] = 0;`, `Object.defineProperty(vk, "partsUtc", ...)`)
    pub lib_init_stmts: FxHashSet<usize>,
    /// True if any Effect namespace or import was detected
    pub has_effect: bool,
    /// Exported top-level binding names (cannot be pruned)
    pub exported_names: FxHashSet<String>,
}

const FIBER_AMBIENT_NAMES: &[&str] = &[
    "Fiber",
    "Scheduler",
    "Supervisor",
    "Clock",
    "Random",
    "Tracer",
    "Logger",
    "References",
    "TestClock",
];

impl EffectBundleMap {
    pub fn detect(
        program: &Program<'_>,
        source: &str,
        provenance: Option<&ProvenanceIndex>,
    ) -> Self {
        let mut map = Self::default();
        collect_esm_imports(program, &mut map);
        if let Some(prov) = provenance {
            for (local, origin) in &prov.cross_chunk_imports().symbols {
                if origin.package != "effect" {
                    continue;
                }
                map.all_effect_imports.insert(local.clone());
                if let Some(orig) = origin.original_name.as_deref() {
                    if let Some(ns) = map_named_export(orig) {
                        if ns == EffectNamespace::Schema {
                            map.schema_namespaces.insert(local.clone());
                        }
                        map.bindings.insert(local.clone(), ns);
                    }
                    if FIBER_AMBIENT_NAMES.contains(&orig) {
                        map.fiber_ambient.insert(local.clone());
                    }
                    if matches!(orig, "Equal" | "Hash") {
                        map.equal_hash.insert(local.clone());
                    }
                    if orig == "pipe" {
                        map.bindings.insert(local.clone(), EffectNamespace::Pipe);
                    }
                }
            }
        }
        detect_bundled_namespaces(program, source, provenance, &mut map);
        map.has_effect = !map.bindings.is_empty();
        if map.has_effect {
            collect_exported_names(program, &mut map.exported_names);
        }
        map
    }

    pub fn first_ns_name(&self, ns: EffectNamespace) -> Option<&str> {
        let mut names: Vec<&str> = self
            .bindings
            .iter()
            .filter_map(|(k, &v)| (v == ns).then_some(k.as_str()))
            .collect();
        names.sort_unstable();
        names.first().copied()
    }
}

fn collect_exported_names(program: &Program<'_>, out: &mut FxHashSet<String>) {
    for stmt in &program.body {
        match stmt {
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    out.insert(spec.local.name().as_str().to_string());
                }
            }
            Statement::ExportDeclaration(exp) => {
                collect_decl_binding_names(&exp.declaration, out);
            }
            Statement::ExportDefaultDeclaration(exp) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::Identifier(id) =
                    &exp.declaration
                {
                    out.insert(id.name.as_str().to_string());
                }
            }
            _ => {}
        }
    }
}

fn collect_decl_binding_names(
    decl: &oxc_ast::ast::Declaration<'_>,
    out: &mut FxHashSet<String>,
) {
    match decl {
        oxc_ast::ast::Declaration::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_pattern_names(&d.id, out);
            }
        }
        oxc_ast::ast::Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        oxc_ast::ast::Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.insert(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
}

fn collect_esm_imports(program: &Program<'_>, map: &mut EffectBundleMap) {
    for stmt in &program.body {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        let Some(spec_str) = imp.source.value.as_str() else {
            continue;
        };
        let is_effect = spec_str == "effect"
            || spec_str == "effect/testing"
            || spec_str.starts_with("effect/");
        if !is_effect {
            continue;
        }
        let Some(specifiers) = &imp.specifiers else {
            map.has_side_effect_import = true;
            continue;
        };
        if specifiers.is_empty() {
            map.has_side_effect_import = true;
            continue;
        }
        for spec in specifiers {
            register_import_spec(spec_str, spec, map);
        }
    }
}

fn register_import_spec(
    module_spec: &str,
    spec: &ImportDeclarationSpecifier<'_>,
    map: &mut EffectBundleMap,
) {
    match spec {
        ImportDeclarationSpecifier::ImportSpecifier(s) => {
            let local = s.local.name.as_str().to_string();
            map.all_effect_imports.insert(local.clone());
            let imported = s.imported.name().as_str();
            if module_spec == "effect" || module_spec == "effect/testing" {
                if let Some(ns) = map_named_export(imported) {
                    if ns == EffectNamespace::Schema {
                        map.schema_namespaces.insert(local.clone());
                    }
                    map.bindings.insert(local.clone(), ns);
                }
                if FIBER_AMBIENT_NAMES.contains(&imported) {
                    map.fiber_ambient.insert(local.clone());
                }
                if matches!(imported, "Equal" | "Hash") {
                    map.equal_hash.insert(local);
                }
            } else if module_spec == "effect/Function" && imported == "pipe" {
                map.bindings.insert(local, EffectNamespace::Pipe);
            }
        }
        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
            let local = s.local.name.as_str().to_string();
            map.all_effect_imports.insert(local.clone());
            register_subpath_ns(module_spec, local, map);
        }
        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
            let local = s.local.name.as_str().to_string();
            map.all_effect_imports.insert(local.clone());
            register_subpath_ns(module_spec, local, map);
        }
    }
}

fn register_subpath_ns(module_spec: &str, local: String, map: &mut EffectBundleMap) {
    if let Some(ns) = map_subpath_ns(module_spec) {
        if ns == EffectNamespace::Schema {
            map.schema_namespaces.insert(local.clone());
        }
        map.bindings.insert(local, ns);
        return;
    }
    if let Some(sub) = module_spec.strip_prefix("effect/") {
        if FIBER_AMBIENT_NAMES.contains(&sub) {
            map.fiber_ambient.insert(local);
        } else if matches!(sub, "Equal" | "Hash") {
            map.equal_hash.insert(local);
        }
    }
}

fn map_named_export(name: &str) -> Option<EffectNamespace> {
    match name {
        "Effect" => Some(EffectNamespace::Effect),
        "Layer" => Some(EffectNamespace::Layer),
        "Context" | "ServiceMap" => Some(EffectNamespace::Context),
        "Data" => Some(EffectNamespace::Data),
        "Match" => Some(EffectNamespace::Match),
        "Schema" => Some(EffectNamespace::Schema),
        "Exit" => Some(EffectNamespace::Exit),
        "Cause" => Some(EffectNamespace::Cause),
        "ManagedRuntime" => Some(EffectNamespace::ManagedRuntime),
        "pipe" => Some(EffectNamespace::Pipe),
        _ => None,
    }
}

fn map_subpath_ns(spec: &str) -> Option<EffectNamespace> {
    match spec {
        "effect/Effect" => Some(EffectNamespace::Effect),
        "effect/Layer" => Some(EffectNamespace::Layer),
        "effect/Context" | "effect/ServiceMap" => Some(EffectNamespace::Context),
        "effect/Data" => Some(EffectNamespace::Data),
        "effect/Match" => Some(EffectNamespace::Match),
        "effect/Schema" => Some(EffectNamespace::Schema),
        "effect/Exit" => Some(EffectNamespace::Exit),
        "effect/Cause" => Some(EffectNamespace::Cause),
        "effect/ManagedRuntime" => Some(EffectNamespace::ManagedRuntime),
        _ => None,
    }
}

struct ExportCallMatch<'a> {
    helper_name: &'a str,
    target_ns: &'a str,
    keys: FxHashSet<&'a str>,
}

fn match_export_call<'a>(stmt: &'a Statement<'a>) -> Option<ExportCallMatch<'a>> {
    let Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    let Expression::CallExpression(call) = unwrap_parens(&es.expression) else {
        return None;
    };
    if call.arguments.len() != 2 {
        return None;
    }
    let Expression::Identifier(helper_id) = unwrap_parens(&call.callee) else {
        return None;
    };
    let Expression::Identifier(ns_id) = call.arguments[0].as_expression().map(unwrap_parens)?
    else {
        return None;
    };
    let Expression::ObjectExpression(obj) = call.arguments[1].as_expression().map(unwrap_parens)?
    else {
        return None;
    };
    if obj.properties.is_empty() {
        return None;
    }
    let mut keys = FxHashSet::default();
    for p in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(prop) = p else {
            return None;
        };
        let is_getter_thunk = matches!(
            unwrap_parens(&prop.value),
            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
        );
        if !is_getter_thunk {
            return None;
        }
        let k = match &prop.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(s) => s.value.as_str()?,
            _ => return None,
        };
        keys.insert(k);
    }
    Some(ExportCallMatch {
        helper_name: helper_id.name.as_str(),
        target_ns: ns_id.name.as_str(),
        keys,
    })
}

fn classify_export_keys(keys: &FxHashSet<&str>) -> Option<ExportClass> {
    if keys.contains("gen")
        && keys.contains("runSync")
        && keys.contains("succeed")
        && keys.contains("fail")
        && keys.contains("flatMap")
    {
        return Some(ExportClass::Namespace(EffectNamespace::Effect));
    }
    if keys.contains("succeed")
        && keys.contains("effect")
        && keys.contains("merge")
        && keys.contains("provide")
        && (keys.contains("provideMerge")
            || keys.contains("buildWithScope")
            || keys.contains("CurrentMemoMap")
            || keys.contains("empty"))
    {
        return Some(ExportClass::Namespace(EffectNamespace::Layer));
    }
    if (keys.contains("Service")
        && (keys.contains("ServiceTypeId")
            || keys.contains("Reference")
            || keys.contains("addOrOmit")
            || keys.contains("getOrUndefined")))
        || (keys.contains("Tag") && keys.contains("empty") && keys.contains("make"))
    {
        return Some(ExportClass::Namespace(EffectNamespace::Context));
    }
    if keys.contains("Struct")
        && keys.contains("String")
        && (keys.contains("decodeUnknownEffect")
            || keys.contains("decodeUnknownSync")
            || keys.contains("is"))
    {
        return Some(ExportClass::Namespace(EffectNamespace::Schema));
    }
    if keys.contains("TaggedError")
        && !keys.contains("Struct")
        && (keys.contains("TaggedClass")
            || keys.contains("taggedEnum")
            || keys.contains("Class"))
    {
        return Some(ExportClass::Namespace(EffectNamespace::Data));
    }
    if keys.contains("isSuccess")
        && keys.contains("isFailure")
        && keys.contains("succeed")
        && keys.contains("fail")
        && keys.contains("die")
        && !keys.contains("gen")
    {
        return Some(ExportClass::Namespace(EffectNamespace::Exit));
    }
    if keys.contains("value")
        && keys.contains("tag")
        && (keys.contains("exhaustive") || keys.contains("orElse"))
    {
        return Some(ExportClass::Namespace(EffectNamespace::Match));
    }
    if keys.contains("isManagedRuntime") && keys.contains("make") {
        return Some(ExportClass::Namespace(EffectNamespace::ManagedRuntime));
    }
    if keys.contains("join")
        && keys.contains("interrupt")
        && (keys.contains("await") || keys.contains("awaitAll") || keys.contains("getCurrent"))
    {
        return Some(ExportClass::FiberAmbient);
    }
    if keys.contains("equals") && keys.contains("symbol") && keys.len() <= 10 {
        return Some(ExportClass::EqualHash);
    }
    None
}

enum ExportClass {
    Namespace(EffectNamespace),
    FiberAmbient,
    EqualHash,
}

fn detect_bundled_namespaces(
    program: &Program<'_>,
    source: &str,
    provenance: Option<&ProvenanceIndex>,
    map: &mut EffectBundleMap,
) {
    let mut export_helpers: FxHashSet<String> = FxHashSet::default();
    let mut effect_export_indices: Vec<usize> = Vec::new();
    let mut effect_ns_vars: FxHashSet<String> = FxHashSet::default();

    for (idx, stmt) in program.body.iter().enumerate() {
        if let Some(m) = match_export_call(stmt) {
            if let Some(cls) = classify_export_keys(&m.keys) {
                export_helpers.insert(m.helper_name.to_string());
                effect_export_indices.push(idx);
                effect_ns_vars.insert(m.target_ns.to_string());
                match cls {
                    ExportClass::Namespace(ns) => {
                        if ns == EffectNamespace::Schema {
                            map.schema_namespaces.insert(m.target_ns.to_string());
                        }
                        map.bindings.insert(m.target_ns.to_string(), ns);
                    }
                    ExportClass::FiberAmbient => {
                        map.fiber_ambient.insert(m.target_ns.to_string());
                    }
                    ExportClass::EqualHash => {
                        map.equal_hash.insert(m.target_ns.to_string());
                    }
                }
            }
        }
        // Detect bundled `pipe` function via provenance or signature
        if let Some(prov) = provenance {
            let sp = stmt.span();
            let pkg = prov.pkg_at(sp.start as usize);
            if pkg == "effect" || pkg.starts_with("@effect/") {
                map.lib_stmts.insert(idx);
                if let Statement::FunctionDeclaration(f) = stmt {
                    if let Some(id) = &f.id {
                        if prov
                            .lookup_symbol(id.span.start as usize)
                            .and_then(|(_, orig)| orig)
                            == Some("pipe")
                        {
                            map.bindings
                                .insert(id.name.as_str().to_string(), EffectNamespace::Pipe);
                        }
                    }
                }
            }
        }
    }

    if effect_export_indices.is_empty() && map.lib_stmts.is_empty() {
        return;
    }

    mark_effect_library_stmts(
        program,
        source,
        provenance,
        &export_helpers,
        &effect_export_indices,
        &effect_ns_vars,
        map,
    );
}

fn mark_effect_library_stmts(
    program: &Program<'_>,
    source: &str,
    provenance: Option<&ProvenanceIndex>,
    export_helpers: &FxHashSet<String>,
    effect_export_indices: &[usize],
    effect_ns_vars: &FxHashSet<String>,
    map: &mut EffectBundleMap,
) {
    // Build symbol -> declaring stmt index map for top-level declarations
    let mut def_by_name: FxHashMap<String, usize> = FxHashMap::default();
    let mut stmt_decls: Vec<Vec<String>> = Vec::with_capacity(program.body.len());

    for (idx, stmt) in program.body.iter().enumerate() {
        let mut names = Vec::new();
        collect_top_stmt_decls(stmt, &mut names);
        for n in &names {
            def_by_name.insert(n.clone(), idx);
        }
        stmt_decls.push(names);
    }

    // Seed library statements from Effect __export calls & ~effect/ marker statements
    let mut queue: Vec<usize> = Vec::new();
    for &idx in effect_export_indices {
        if map.lib_stmts.insert(idx) {
            queue.push(idx);
        }
    }
    for (idx, stmt) in program.body.iter().enumerate() {
        let sp = stmt.span();
        let text = &source[sp.start as usize..sp.end as usize];
        if has_effect_marker(text) {
            if map.lib_stmts.insert(idx) {
                queue.push(idx);
            }
        } else if let Some(m) = match_export_call(stmt) {
            // Any sibling __export call sharing the same helper inside the library region
            if export_helpers.contains(m.helper_name)
                && !map.exported_names.contains(m.target_ns)
            {
                if map.lib_stmts.insert(idx) {
                    queue.push(idx);
                }
            }
        }
    }
    for ns in effect_ns_vars {
        if let Some(&def_idx) = def_by_name.get(ns) {
            if map.lib_stmts.insert(def_idx) {
                queue.push(def_idx);
            }
        }
    }

    // Reverse-BFS: every declaration referenced by a library statement is also a library statement
    while let Some(idx) = queue.pop() {
        let refs = collect_free_refs_stmt(&program.body[idx]);
        for r in refs {
            if let Some(&def_idx) = def_by_name.get(&r) {
                if !is_user_export_stmt(&program.body[def_idx]) && map.lib_stmts.insert(def_idx) {
                    queue.push(def_idx);
                }
            }
        }
    }

    // Identify library-internal side-effect ExpressionStatements (e.g. `oA.prototype = ML;`,
    // `If[61] = 0;`, `Object.defineProperty(vk, "partsUtc", ...)`) whose target is a library var
    let mut lib_defined_names: FxHashSet<String> = FxHashSet::default();
    for &idx in &map.lib_stmts {
        for n in &stmt_decls[idx] {
            lib_defined_names.insert(n.clone());
        }
    }

    for (idx, stmt) in program.body.iter().enumerate() {
        let is_prov_effect = provenance.is_some_and(|p| {
            let pkg = p.pkg_at(stmt.span().start as usize);
            pkg == "effect" || pkg.starts_with("@effect/")
        });
        match stmt {
            Statement::ExpressionStatement(es) => {
                if map.lib_stmts.contains(&idx) {
                    map.lib_init_stmts.insert(idx);
                    continue;
                }
                if is_prov_effect || is_lib_mutator_expr(&es.expression, &lib_defined_names) {
                    map.lib_stmts.insert(idx);
                    map.lib_init_stmts.insert(idx);
                }
            }
            Statement::ForStatement(fs) => {
                if is_prov_effect || is_lib_init_for_loop(fs, &lib_defined_names) {
                    map.lib_stmts.insert(idx);
                    map.lib_init_stmts.insert(idx);
                }
            }
            _ => {}
        }
    }
}

/// Detect internal `effect` lookup-table init loops like
/// `for (let i = 0; i < base64.length; i++) lookup[base64.charCodeAt(i)] = i;`
/// where the loop body only assigns into a known `effect` library variable.
fn is_lib_init_for_loop(
    fs: &oxc_ast::ast::ForStatement<'_>,
    lib_names: &FxHashSet<String>,
) -> bool {
    let body_expr = match &fs.body {
        Statement::ExpressionStatement(es) => &es.expression,
        Statement::BlockStatement(b) if b.body.len() == 1 => {
            if let Statement::ExpressionStatement(es) = &b.body[0] {
                &es.expression
            } else {
                return false;
            }
        }
        _ => return false,
    };
    is_lib_mutator_expr(body_expr, lib_names)
}

fn has_effect_marker(text: &str) -> bool {
    text.contains("~effect/")
        || text.contains("effect/Fiber/")
        || text.contains("effect/ManagedRuntime/")
        || text.contains("effect/schema/")
}

fn is_user_export_stmt(stmt: &Statement<'_>) -> bool {
    matches!(
        stmt,
        Statement::ExportNamedDeclaration(_)
            | Statement::ExportDefaultDeclaration(_)
            | Statement::ExportAllDeclaration(_)
    )
}

fn is_lib_mutator_expr(expr: &Expression<'_>, lib_names: &FxHashSet<String>) -> bool {
    match unwrap_parens(expr) {
        Expression::AssignmentExpression(assign) => {
            if let Some(target_ident) = extract_assignment_root_ident(&assign.left) {
                return lib_names.contains(target_ident);
            }
            false
        }
        Expression::StaticMemberExpression(me) => {
            if let Expression::Identifier(obj) = unwrap_parens(&me.object) {
                return lib_names.contains(obj.name.as_str());
            }
            false
        }
        Expression::CallExpression(call) => {
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
                if let Expression::Identifier(obj) = unwrap_parens(&me.object) {
                    if obj.name.as_str() == "Object"
                        && matches!(
                            me.property.name.as_str(),
                            "defineProperty" | "defineProperties" | "setPrototypeOf" | "assign"
                        )
                    {
                        if let Some(Expression::Identifier(target)) =
                            call.arguments.first().and_then(|a| a.as_expression()).map(unwrap_parens)
                        {
                            return lib_names.contains(target.name.as_str());
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn extract_assignment_root_ident<'a>(
    left: &'a oxc_ast::ast::AssignmentTarget<'a>,
) -> Option<&'a str> {
    match left {
        oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me) => {
            if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                Some(id.name.as_str())
            } else {
                None
            }
        }
        oxc_ast::ast::AssignmentTarget::ComputedMemberExpression(me) => {
            if let Expression::Identifier(id) = unwrap_parens(&me.object) {
                Some(id.name.as_str())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn collect_top_stmt_decls(stmt: &Statement<'_>, out: &mut Vec<String>) {
    match stmt {
        Statement::VariableDeclaration(vd) => {
            let mut set = FxHashSet::default();
            for d in &vd.declarations {
                collect_pattern_names(&d.id, &mut set);
            }
            out.extend(set);
        }
        Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.as_str().to_string());
            }
        }
        Statement::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
}

pub fn collect_pattern_names(pat: &BindingPattern<'_>, out: &mut FxHashSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.as_str().to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                collect_pattern_names(&p.value, out);
            }
            if let Some(r) = &obj.rest {
                collect_pattern_names(&r.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    collect_pattern_names(bp, out);
                }
            }
            if let Some(r) = &arr.rest {
                collect_pattern_names(&r.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_pattern_names(&a.left, out),
    }
}

struct FreeRefCollector<'a> {
    refs: FxHashSet<String>,
    scope: ScopeStack<'a>,
}

impl<'a> Visit<'a> for FreeRefCollector<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        push_params_to_scope(&func.params, &mut self.scope);
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mark = self.scope.mark();
        push_params_to_scope(&arrow.params, &mut self.scope);
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let mark = self.scope.mark();
        push_stmts_to_scope(&body.statements, &mut self.scope);
        walk::walk_function_body(self, body);
        self.scope.pop_to(mark);
    }

    fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
        let mark = self.scope.mark();
        push_stmts_to_scope(&block.body, &mut self.scope);
        walk::walk_block_statement(self, block);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if !self.scope.is_shadowed(name) {
            self.refs.insert(name.to_string());
        }
    }
}

pub fn collect_free_refs_stmt(stmt: &Statement<'_>) -> FxHashSet<String> {
    let mut c = FreeRefCollector {
        refs: FxHashSet::default(),
        scope: ScopeStack::new(),
    };
    c.visit_statement(stmt);
    c.refs
}

fn push_pat_to_scope<'a>(pat: &BindingPattern<'a>, scope: &mut ScopeStack<'a>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => scope.push(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for p in &obj.properties {
                push_pat_to_scope(&p.value, scope);
            }
            if let Some(r) = &obj.rest {
                push_pat_to_scope(&r.argument, scope);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in &arr.elements {
                if let Some(bp) = el.as_binding_pattern() {
                    push_pat_to_scope(bp, scope);
                }
            }
            if let Some(r) = &arr.rest {
                push_pat_to_scope(&r.argument, scope);
            }
        }
        BindingPattern::AssignmentPattern(a) => push_pat_to_scope(&a.left, scope),
    }
}

fn push_params_to_scope<'a>(params: &FormalParameters<'a>, scope: &mut ScopeStack<'a>) {
    for p in &params.items {
        push_pat_to_scope(&p.pattern, scope);
    }
    if let Some(r) = &params.rest {
        push_pat_to_scope(&r.rest.argument, scope);
    }
}

fn push_stmts_to_scope<'a>(stmts: &[Statement<'a>], scope: &mut ScopeStack<'a>) {
    for s in stmts {
        match s {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    push_pat_to_scope(&d.id, scope);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    scope.push(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    scope.push(id.name.as_str());
                }
            }
            _ => {}
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Module & Effect IR Analysis Context
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct CompiledServiceMethod {
    pub caps: EffectCaps,
}

#[derive(Debug, Clone)]
pub struct CompiledHelper {
    pub name: String,
    pub compiled_name: String,
    pub params: Vec<String>,
    pub body_ir: EffectIr,
    pub is_thunk: bool,
}

#[derive(Debug, Clone)]
pub struct ManagedRuntimeInfo {
    pub layer: LayerIr,
    pub provided: BTreeSet<String>,
    pub is_async_layer: bool,
    pub compiled_var: String,
}

#[derive(Debug, Clone)]
pub struct LocalCompiledBinding {
    pub var_name: String,
    pub is_thunk: bool,
    pub caps: EffectCaps,
}

#[derive(Debug, Clone)]
pub struct AnalyzeExtra {
    pub service_impl_tag: Option<String>,
    pub local_compiled: FxHashMap<String, LocalCompiledBinding>,
    pub disallow_self_name: Option<String>,
}

impl Default for AnalyzeExtra {
    fn default() -> Self {
        Self {
            service_impl_tag: None,
            local_compiled: FxHashMap::default(),
            disallow_self_name: None,
        }
    }
}

pub struct AnalysisEnv<'a> {
    pub source: &'a str,
    pub bundle_map: &'a EffectBundleMap,
    pub schema_exprs: FxHashMap<String, &'a Expression<'a>>,
    pub services: FxHashMap<String, String>,
    pub service_methods: FxHashMap<String, FxHashMap<String, CompiledServiceMethod>>,
    pub layers: FxHashMap<String, LayerIr>,
    pub helpers: FxHashMap<String, CompiledHelper>,
    pub managed_runtimes: FxHashMap<String, ManagedRuntimeInfo>,
    pub layer_id_counter: usize,
    pub anf_counter: usize,
}

impl<'a> AnalysisEnv<'a> {
    pub fn new(source: &'a str, bundle_map: &'a EffectBundleMap) -> Self {
        Self {
            source,
            bundle_map,
            schema_exprs: FxHashMap::default(),
            services: FxHashMap::default(),
            service_methods: FxHashMap::default(),
            layers: FxHashMap::default(),
            helpers: FxHashMap::default(),
            managed_runtimes: FxHashMap::default(),
            layer_id_counter: 0,
            anf_counter: 0,
        }
    }

    pub fn clone_for_fn(&self) -> Self {
        Self {
            source: self.source,
            bundle_map: self.bundle_map,
            schema_exprs: self.schema_exprs.clone(),
            services: self.services.clone(),
            service_methods: self.service_methods.clone(),
            layers: self.layers.clone(),
            helpers: self.helpers.clone(),
            managed_runtimes: self.managed_runtimes.clone(),
            layer_id_counter: self.layer_id_counter,
            anf_counter: self.anf_counter,
        }
    }

    pub fn slice(&self, span: Span) -> &'a str {
        &self.source[span.start as usize..span.end as usize]
    }

    pub fn is_ns_member(
        &self,
        expr: &Expression<'_>,
        expected_ns: EffectNamespace,
        expected_member: &str,
        shadowed: &FxHashSet<String>,
    ) -> bool {
        self.get_ns_member(expr, expected_ns, shadowed) == Some(expected_member)
    }

    pub fn get_ns_member<'b>(
        &self,
        expr: &'b Expression<'b>,
        expected_ns: EffectNamespace,
        shadowed: &FxHashSet<String>,
    ) -> Option<&'b str> {
        let Expression::StaticMemberExpression(me) = unwrap_parens(expr) else {
            return None;
        };
        let Expression::Identifier(obj) = unwrap_parens(&me.object) else {
            return None;
        };
        let name = obj.name.as_str();
        if shadowed.contains(name) {
            return None;
        }
        if self.bundle_map.bindings.get(name) == Some(&expected_ns) {
            Some(me.property.name.as_str())
        } else {
            None
        }
    }

    pub fn is_pipe_ident(&self, expr: &Expression<'_>, shadowed: &FxHashSet<String>) -> bool {
        let Expression::Identifier(id) = unwrap_parens(expr) else {
            return false;
        };
        let name = id.name.as_str();
        !shadowed.contains(name)
            && self.bundle_map.bindings.get(name) == Some(&EffectNamespace::Pipe)
    }

    pub fn compile_schema_expr<'b>(
        &self,
        schema_expr: &'b Expression<'a>,
        cg: &mut CodegenContext,
        throw_on_fail: bool,
        validate_only: bool,
    ) -> Result<String, UnsupportedEffect> {
        let mut parse_env =
            SchemaParseEnv::new(&self.bundle_map.schema_namespaces, &self.schema_exprs);
        let ast = parse_env.parse_schema(schema_expr)?;
        let branch_fail_fn = cg.use_rt(RuntimeKey::SchemaFail);
        let fail_fn = if throw_on_fail {
            cg.use_rt(RuntimeKey::SchemaThrow)
        } else {
            branch_fail_fn.clone()
        };
        let is_fail_fn = cg.use_rt(RuntimeKey::IsFail);
        let cfg = SchemaEmitConfig {
            fail_fn: &fail_fn,
            branch_fail_fn: &branch_fail_fn,
            is_fail_fn: &is_fail_fn,
            validate_only,
        };
        Ok(emit_schema_validator(&ast, &cfg))
    }

    pub fn looks_like_schema_expr(&self, expr: &Expression<'_>) -> bool {
        let u = unwrap_parens(expr);
        if self.get_ns_member(u, EffectNamespace::Schema, &FxHashSet::default()).is_some() {
            return true;
        }
        if let Expression::CallExpression(call) = u {
            if self
                .get_ns_member(&call.callee, EffectNamespace::Schema, &FxHashSet::default())
                .is_some()
            {
                return true;
            }
            if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
                if matches!(me.property.name.as_str(), "check" | "pipe") {
                    return self.looks_like_schema_expr(&me.object);
                }
            }
        }
        false
    }
}



pub fn get_string_lit(expr: &Expression<'_>) -> Option<String> {
    match unwrap_parens(expr) {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .and_then(|c| c.as_str())
            .map(str::to_string),
        _ => None,
    }
}

fn eval_bool_lit(expr: &Expression<'_>) -> Option<bool> {
    match unwrap_parens(expr) {
        Expression::BooleanLiteral(b) => Some(b.value),
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
            if let Expression::NumericLiteral(n) = unwrap_parens(&u.argument) {
                return Some(n.value == 0.0);
            }
            None
        }
        _ => None,
    }
}

fn prop_key_str(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_string()),
        PropertyKey::StringLiteral(s) => s.value.as_str().map(str::to_string),
        _ => None,
    }
}

pub fn extend_shadowed_params(
    params: &FormalParameters<'_>,
    shadowed: &FxHashSet<String>,
) -> FxHashSet<String> {
    let mut next = shadowed.clone();
    for p in &params.items {
        collect_pattern_names(&p.pattern, &mut next);
    }
    if let Some(r) = &params.rest {
        collect_pattern_names(&r.rest.argument, &mut next);
    }
    next
}

pub fn extend_shadowed_stmts(
    stmts: &[Statement<'_>],
    shadowed: &FxHashSet<String>,
) -> FxHashSet<String> {
    let mut next = shadowed.clone();
    for s in stmts {
        match s {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_pattern_names(&d.id, &mut next);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    next.insert(id.name.as_str().to_string());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    next.insert(id.name.as_str().to_string());
                }
            }
            _ => {}
        }
    }
    next
}

/// Match `class X extends Context.Service()("Tag") {}` or `Context.Tag("Tag")()`.
pub fn match_service_class(class: &Class<'_>, fallback_name: &str, env: &AnalysisEnv<'_>) -> Option<String> {
    let super_cls = &class.heritage.as_ref()?.expression;
    let expr = unwrap_parens(super_cls);
    let empty = FxHashSet::default();
    if let Expression::CallExpression(outer) = expr {
        if let Expression::CallExpression(inner) = unwrap_parens(&outer.callee) {
            if env.is_ns_member(&inner.callee, EffectNamespace::Context, "Service", &empty) {
                let tag = outer
                    .arguments
                    .first()
                    .and_then(|a| a.as_expression())
                    .and_then(get_string_lit)
                    .unwrap_or_else(|| fallback_name.to_string());
                return Some(tag);
            }
            if env.is_ns_member(&inner.callee, EffectNamespace::Context, "Tag", &empty) {
                let tag = inner
                    .arguments
                    .first()
                    .and_then(|a| a.as_expression())
                    .and_then(get_string_lit)
                    .unwrap_or_else(|| fallback_name.to_string());
                return Some(tag);
            }
        }
        if env.is_ns_member(&outer.callee, EffectNamespace::Context, "Service", &empty) {
            let tag = outer
                .arguments
                .first()
                .and_then(|a| a.as_expression())
                .and_then(get_string_lit)
                .unwrap_or_else(|| fallback_name.to_string());
            return Some(tag);
        }
    }
    None
}

/// Match `class X extends Data.TaggedError("Tag") {}` and return `(tag, super_class_span)`.
pub fn match_tagged_error_class(
    class: &Class<'_>,
    env: &AnalysisEnv<'_>,
) -> Option<(String, Span)> {
    let super_cls = &class.heritage.as_ref()?.expression;
    let expr = unwrap_parens(super_cls);
    let empty = FxHashSet::default();
    let Expression::CallExpression(call) = expr else {
        return None;
    };
    if !env.is_ns_member(&call.callee, EffectNamespace::Data, "TaggedError", &empty) {
        return None;
    }
    let tag = call
        .arguments
        .first()
        .and_then(|a| a.as_expression())
        .and_then(get_string_lit)?;
    Some((tag, super_cls.span()))
}

struct CallbackInfo<'b, 'a> {
    params: Vec<String>,
    body_expr: &'b Expression<'a>,
    shadowed: FxHashSet<String>,
}

fn extract_callback_expr<'b, 'a>(
    expr: &'b Expression<'a>,
    max_params: usize,
    env: &AnalysisEnv<'a>,
    outer_shadowed: &FxHashSet<String>,
) -> Option<CallbackInfo<'b, 'a>> {
    match unwrap_parens(expr) {
        Expression::ArrowFunctionExpression(arrow) => {
            if arrow.r#async || arrow.params.items.len() > max_params || arrow.params.rest.is_some()
            {
                return None;
            }
            let body_expr = extract_arrow_body_expr(&arrow.body)?;
            let params = arrow
                .params
                .items
                .iter()
                .map(|p| env.slice(p.pattern.span()).to_string())
                .collect();
            let shadowed = extend_shadowed_params(&arrow.params, outer_shadowed);
            Some(CallbackInfo {
                params,
                body_expr,
                shadowed,
            })
        }
        Expression::FunctionExpression(func) => {
            extract_function_cb(func, max_params, env, outer_shadowed)
        }
        _ => None,
    }
}

fn extract_function_cb<'b, 'a>(
    func: &'b Function<'a>,
    max_params: usize,
    env: &AnalysisEnv<'a>,
    outer_shadowed: &FxHashSet<String>,
) -> Option<CallbackInfo<'b, 'a>> {
    if func.r#async
        || func.generator
        || func.params.items.len() > max_params
        || func.params.rest.is_some()
    {
        return None;
    }
    let body = func.body.as_ref()?;
    let body_expr = extract_fn_body_expr(body)?;
    let params = func
        .params
        .items
        .iter()
        .map(|p| env.slice(p.pattern.span()).to_string())
        .collect();
    let mut shadowed = extend_shadowed_params(&func.params, outer_shadowed);
    if let Some(id) = &func.id {
        shadowed.insert(id.name.as_str().to_string());
    }
    Some(CallbackInfo {
        params,
        body_expr,
        shadowed,
    })
}

pub fn extract_arrow_body_expr<'b, 'a>(body: &'b ArrowFunctionBody<'a>) -> Option<&'b Expression<'a>> {
    match body {
        ArrowFunctionBody::FunctionBody(fb) => extract_fn_body_expr(fb),
        other => other.as_expression(),
    }
}

pub fn extract_fn_body_expr<'b, 'a>(body: &'b FunctionBody<'a>) -> Option<&'b Expression<'a>> {
    if body.statements.len() == 1 {
        if let Statement::ReturnStatement(ret) = &body.statements[0] {
            return ret.argument.as_ref();
        }
    }
    None
}

fn extract_prop_callback_expr<'b, 'a>(
    prop_kind: &'b ObjectPropertyKind<'a>,
    max_params: usize,
    env: &AnalysisEnv<'a>,
    outer_shadowed: &FxHashSet<String>,
) -> Option<(String, CallbackInfo<'b, 'a>)> {
    match prop_kind {
        ObjectPropertyKind::ObjectProperty(prop) => {
            let key = prop_key_str(&prop.key)?;
            let cb = extract_callback_expr(&prop.value, max_params, env, outer_shadowed)?;
            Some((key, cb))
        }
        ObjectPropertyKind::MethodProperty(m) => {
            let key = prop_key_str(&m.key)?;
            let cb = extract_function_cb(&m.value, max_params, env, outer_shadowed)?;
            Some((key, cb))
        }
        ObjectPropertyKind::SpreadProperty(_) => None,
    }
}

/// Try to parse `Match.value(x).pipe(Match.tag(...), Match.tags(...), Match.orElse(...), Match.exhaustive)`.
pub fn try_analyze_match_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &AnalysisEnv<'a>,
    shadowed: &FxHashSet<String>,
) -> Option<MatchIr> {
    let (value_node, pipe_args): (&'b Expression<'a>, Vec<&'b Expression<'a>>) =
        if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
            if me.property.name.as_str() != "pipe" {
                return None;
            }
            let Expression::CallExpression(base) = unwrap_parens(&me.object) else {
                return None;
            };
            if !env.is_ns_member(&base.callee, EffectNamespace::Match, "value", shadowed)
                || base.arguments.len() != 1
            {
                return None;
            }
            let val = base.arguments[0].as_expression()?;
            let args: Option<Vec<_>> = call.arguments.iter().map(|a| a.as_expression()).collect();
            (val, args?)
        } else if env.is_pipe_ident(&call.callee, shadowed) && call.arguments.len() >= 2 {
            let first = call.arguments[0].as_expression().map(unwrap_parens)?;
            let Expression::CallExpression(base) = first else {
                return None;
            };
            if !env.is_ns_member(&base.callee, EffectNamespace::Match, "value", shadowed)
                || base.arguments.len() != 1
            {
                return None;
            }
            let val = base.arguments[0].as_expression()?;
            let args: Option<Vec<_>> = call.arguments[1..]
                .iter()
                .map(|a| a.as_expression())
                .collect();
            (val, args?)
        } else {
            return None;
        };

    let mut cases = Vec::new();
    let mut default_case = None;
    let mut closed = false;

    for arg in pipe_args {
        let a = unwrap_parens(arg);
        if env.is_ns_member(a, EffectNamespace::Match, "exhaustive", shadowed) {
            closed = true;
            continue;
        }
        let Expression::CallExpression(step) = a else {
            return None;
        };
        let member = env.get_ns_member(&step.callee, EffectNamespace::Match, shadowed)?;
        match member {
            "tag" if step.arguments.len() == 2 => {
                let tag = step.arguments[0]
                    .as_expression()
                    .and_then(get_string_lit)?;
                let cb_expr = step.arguments[1].as_expression()?;
                let cb = extract_callback_expr(cb_expr, 1, env, shadowed)?;
                cases.push(MatchCaseIr {
                    tag,
                    param: cb.params.into_iter().next(),
                    body_expr: env.slice(cb.body_expr.span()).to_string(),
                });
            }
            "tags" if step.arguments.len() == 1 => {
                let Expression::ObjectExpression(obj) =
                    step.arguments[0].as_expression().map(unwrap_parens)?
                else {
                    return None;
                };
                for p in &obj.properties {
                    let (tag, cb) = extract_prop_callback_expr(p, 1, env, shadowed)?;
                    cases.push(MatchCaseIr {
                        tag,
                        param: cb.params.into_iter().next(),
                        body_expr: env.slice(cb.body_expr.span()).to_string(),
                    });
                }
            }
            "orElse" if step.arguments.len() == 1 => {
                let cb_expr = step.arguments[0].as_expression()?;
                let cb = extract_callback_expr(cb_expr, 1, env, shadowed)?;
                default_case = Some(MatchDefaultIr {
                    param: cb.params.into_iter().next(),
                    body_expr: env.slice(cb.body_expr.span()).to_string(),
                });
                closed = true;
            }
            _ => return None,
        }
    }

    if !closed || cases.is_empty() {
        return None;
    }
    Some(MatchIr {
        value_expr: env.slice(value_node.span()).to_string(),
        cases,
        default_case,
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// Layer Analysis
// ──────────────────────────────────────────────────────────────────────────────

pub fn analyze_layer_expr<'b, 'a>(
    expr: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    named_id: Option<&str>,
) -> Result<LayerIr, UnsupportedEffect> {
    let u = unwrap_parens(expr);

    if env.is_ns_member(u, EffectNamespace::Layer, "empty", shadowed) {
        let id = alloc_layer_id(env, named_id);
        return Ok(LayerIr::Empty {
            id,
            caps: EffectCaps::pure(),
        });
    }

    if let Expression::Identifier(id) = u {
        let name = id.name.as_str();
        if !shadowed.contains(name) {
            if let Some(existing) = env.layers.get(name) {
                return Ok(existing.clone());
            }
        }
        return Err(UnsupportedEffect::new(format!(
            "Unknown Layer identifier: {name}"
        )));
    }

    let Expression::CallExpression(call) = u else {
        return Err(UnsupportedEffect::new("Unsupported Layer expression"));
    };

    // Pipe form: `layer.pipe(Layer.provide(dep))`
    if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
        if me.property.name.as_str() == "pipe" {
            let mut cur = analyze_layer_expr(&me.object, env, cg, shadowed, local_svc_vars, None)?;
            for arg in &call.arguments {
                let step = arg
                    .as_expression()
                    .ok_or_else(|| UnsupportedEffect::new("Spread in Layer.pipe"))?;
                cur = apply_layer_pipe_step(cur, step, env, cg, shadowed, local_svc_vars)?;
            }
            return Ok(match named_id {
                Some(nid) => cur.with_id(nid.to_string()),
                None => cur,
            });
        }
    }

    // Function pipe: `pipe(layer, Layer.provide(dep))`
    if env.is_pipe_ident(&call.callee, shadowed) && call.arguments.len() >= 2 {
        let first = call.arguments[0]
            .as_expression()
            .ok_or_else(|| UnsupportedEffect::new("Spread in pipe(Layer)"))?;
        let mut cur = analyze_layer_expr(first, env, cg, shadowed, local_svc_vars, None)?;
        for arg in &call.arguments[1..] {
            let step = arg
                .as_expression()
                .ok_or_else(|| UnsupportedEffect::new("Spread in pipe(Layer)"))?;
            cur = apply_layer_pipe_step(cur, step, env, cg, shadowed, local_svc_vars)?;
        }
        return Ok(match named_id {
            Some(nid) => cur.with_id(nid.to_string()),
            None => cur,
        });
    }

    let Some(member) = env.get_ns_member(&call.callee, EffectNamespace::Layer, shadowed) else {
        return Err(UnsupportedEffect::new("Unsupported Layer call"));
    };
    let id = alloc_layer_id(env, named_id);

    match member {
        "succeed" if call.arguments.len() == 2 => {
            let a0 = arg_expr(call, 0)?;
            let a1 = arg_expr(call, 1)?;
            let tag = resolve_service_tag(a0, env, shadowed)?;
            let impl_expr =
                compile_service_obj_expr(&tag, a1, env, cg, shadowed, local_svc_vars)?;
            Ok(LayerIr::Succeed {
                id,
                tag,
                impl_expr,
                caps: EffectCaps::pure(),
            })
        }
        "sync" if call.arguments.len() == 2 => {
            let a0 = arg_expr(call, 0)?;
            let a1 = arg_expr(call, 1)?;
            let tag = resolve_service_tag(a0, env, shadowed)?;
            let thunk_expr = compile_layer_sync_thunk(&tag, a1, env, cg, shadowed, local_svc_vars)?;
            Ok(LayerIr::Sync {
                id,
                tag,
                thunk_expr,
                caps: EffectCaps {
                    can_die: true,
                    ..EffectCaps::pure()
                },
            })
        }
        "effect" if call.arguments.len() == 2 => {
            let a0 = arg_expr(call, 0)?;
            let a1 = arg_expr(call, 1)?;
            let tag = resolve_service_tag(a0, env, shadowed)?;
            let extra = AnalyzeExtra {
                service_impl_tag: Some(tag.clone()),
                ..AnalyzeExtra::default()
            };
            let eff_ir = analyze_effect_expr(a1, env, cg, shadowed, local_svc_vars, &extra)?;
            let caps = eff_ir.caps.clone();
            Ok(LayerIr::Effect {
                id,
                tag,
                effect: Box::new(eff_ir),
                caps,
            })
        }
        "merge" | "mergeAll" if !call.arguments.is_empty() => {
            let mut layers = Vec::with_capacity(call.arguments.len());
            let mut caps = EffectCaps::pure();
            for i in 0..call.arguments.len() {
                let arg = arg_expr(call, i)?;
                let l = analyze_layer_expr(arg, env, cg, shadowed, local_svc_vars, None)?;
                caps = caps.merge(l.caps());
                layers.push(l);
            }
            Ok(LayerIr::Merge { id, layers, caps })
        }
        "provide" | "provideMerge" if call.arguments.len() == 2 => {
            let target =
                analyze_layer_expr(arg_expr(call, 0)?, env, cg, shadowed, local_svc_vars, None)?;
            let dep =
                analyze_layer_expr(arg_expr(call, 1)?, env, cg, shadowed, local_svc_vars, None)?;
            let provided = dep.provided_tags();
            let caps = dep.caps().merge(&target.caps().without_services(&provided));
            if member == "provideMerge" {
                Ok(LayerIr::ProvideMerge {
                    id,
                    target: Box::new(target),
                    dependency: Box::new(dep),
                    caps,
                })
            } else {
                Ok(LayerIr::Provide {
                    id,
                    target: Box::new(target),
                    dependency: Box::new(dep),
                    caps,
                })
            }
        }
        other => Err(UnsupportedEffect::new(format!(
            "Unsupported Layer operation: Layer.{other}"
        ))),
    }
}

fn alloc_layer_id(env: &mut AnalysisEnv<'_>, named_id: Option<&str>) -> String {
    if let Some(n) = named_id {
        return n.to_string();
    }
    let id = env.layer_id_counter;
    env.layer_id_counter += 1;
    format!("L{id}")
}

fn compile_layer_sync_thunk<'b, 'a>(
    tag: &str,
    thunk: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
) -> Result<String, UnsupportedEffect> {
    if let Some(cb) = extract_callback_expr(thunk, 0, env, shadowed) {
        if matches!(unwrap_parens(cb.body_expr), Expression::ObjectExpression(_)) {
            let compiled_obj =
                compile_service_obj_expr(tag, cb.body_expr, env, cg, &cb.shadowed, local_svc_vars)?;
            return Ok(format!("() => ({compiled_obj})"));
        }
    }
    Ok(env.slice(thunk.span()).to_string())
}

fn apply_layer_pipe_step<'b, 'a>(
    target: LayerIr,
    step: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
) -> Result<LayerIr, UnsupportedEffect> {
    let Expression::CallExpression(call) = unwrap_parens(step) else {
        return Err(UnsupportedEffect::new("Unsupported Layer pipe step"));
    };
    let Some(member) = env.get_ns_member(&call.callee, EffectNamespace::Layer, shadowed) else {
        return Err(UnsupportedEffect::new("Unsupported non-Layer pipe step"));
    };
    if matches!(member, "provide" | "provideMerge") && call.arguments.len() == 1 {
        let dep =
            analyze_layer_expr(arg_expr(call, 0)?, env, cg, shadowed, local_svc_vars, None)?;
        let provided = dep.provided_tags();
        let caps = dep.caps().merge(&target.caps().without_services(&provided));
        let id = alloc_layer_id(env, None);
        return if member == "provideMerge" {
            Ok(LayerIr::ProvideMerge {
                id,
                target: Box::new(target),
                dependency: Box::new(dep),
                caps,
            })
        } else {
            Ok(LayerIr::Provide {
                id,
                target: Box::new(target),
                dependency: Box::new(dep),
                caps,
            })
        };
    }
    Err(UnsupportedEffect::new(format!(
        "Unsupported Layer pipe op: Layer.{member}"
    )))
}

fn compile_service_obj_expr<'b, 'a>(
    tag: &str,
    impl_node: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
) -> Result<String, UnsupportedEffect> {
    let Expression::ObjectExpression(obj) = unwrap_parens(impl_node) else {
        return Ok(env.slice(impl_node.span()).to_string());
    };
    let mut parts = Vec::with_capacity(obj.properties.len());
    let empty_extra = AnalyzeExtra::default();

    for prop_kind in &obj.properties {
        if let Some((m_name, cb)) = extract_prop_callback_expr(prop_kind, 16, env, shadowed) {
            if let Ok(body_ir) = analyze_effect_expr(
                cb.body_expr,
                env,
                cg,
                &cb.shadowed,
                local_svc_vars,
                &empty_extra,
            ) {
                env.service_methods
                    .entry(tag.to_string())
                    .or_default()
                    .insert(
                        m_name.clone(),
                        CompiledServiceMethod {
                            caps: body_ir.caps.clone(),
                        },
                    );
                let async_kw = if body_ir.caps.is_async { "async " } else { "" };
                let body_js = emit_effect_body(&body_ir, cg, "_env");
                let key_text = match prop_kind {
                    ObjectPropertyKind::ObjectProperty(p) => env.slice(p.key.span()),
                    ObjectPropertyKind::MethodProperty(m) => env.slice(m.key.span()),
                    ObjectPropertyKind::SpreadProperty(_) => unreachable!(),
                };
                parts.push(format!(
                    "{key_text}: {async_kw}({}) => {{\n{body_js}\n}}",
                    cb.params.join(", ")
                ));
                continue;
            }
        }
        parts.push(env.slice(prop_kind.span()).to_string());
    }
    Ok(format!("{{ {} }}", parts.join(", ")))
}

fn resolve_service_tag(
    expr: &Expression<'_>,
    env: &AnalysisEnv<'_>,
    shadowed: &FxHashSet<String>,
) -> Result<String, UnsupportedEffect> {
    if let Expression::Identifier(id) = unwrap_parens(expr) {
        let name = id.name.as_str();
        if !shadowed.contains(name) {
            if let Some(tag) = env.services.get(name) {
                return Ok(tag.clone());
            }
        }
    }
    Err(UnsupportedEffect::new(format!(
        "Unknown Service tag: {}",
        env.slice(expr.span())
    )))
}

// ──────────────────────────────────────────────────────────────────────────────
// Effect Expression Analysis
// ──────────────────────────────────────────────────────────────────────────────

struct AmbientRefChecker<'a> {
    ambient: &'a FxHashSet<String>,
    scope: ScopeStack<'a>,
    found: Option<String>,
}

impl<'a> Visit<'a> for AmbientRefChecker<'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if self.found.is_some() {
            return;
        }
        let mark = self.scope.mark();
        if let Some(id) = &func.id {
            self.scope.push(id.name.as_str());
        }
        push_params_to_scope(&func.params, &mut self.scope);
        walk::walk_function(self, func, flags);
        self.scope.pop_to(mark);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if self.found.is_some() {
            return;
        }
        let mark = self.scope.mark();
        push_params_to_scope(&arrow.params, &mut self.scope);
        walk::walk_arrow_function_expression(self, arrow);
        self.scope.pop_to(mark);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.found.is_some() {
            return;
        }
        let name = it.name.as_str();
        if self.ambient.contains(name) && !self.scope.is_shadowed(name) {
            self.found = Some(name.to_string());
        }
    }
}

fn assert_no_fiber_ambient_refs<'a>(
    expr: &Expression<'a>,
    env: &AnalysisEnv<'a>,
    shadowed: &FxHashSet<String>,
) -> Result<(), UnsupportedEffect> {
    if env.bundle_map.fiber_ambient.is_empty() {
        return Ok(());
    }
    let mut checker = AmbientRefChecker {
        ambient: &env.bundle_map.fiber_ambient,
        scope: ScopeStack::new(),
        found: None,
    };
    // Push shadowed names into a quick lookup check: we check shadowed separately via a small wrapper
    checker.visit_expression(expr);
    if let Some(name) = checker.found {
        if !shadowed.contains(&name) {
            return Err(UnsupportedEffect::new(format!(
                "References ambient fiber/runtime namespace: {name}"
            )));
        }
    }
    Ok(())
}

fn arg_expr<'b, 'a>(call: &'b CallExpression<'a>, idx: usize) -> Result<&'b Expression<'a>, UnsupportedEffect> {
    call.arguments
        .get(idx)
        .and_then(|a| a.as_expression())
        .ok_or_else(|| UnsupportedEffect::new("Missing or spread argument in Effect call"))
}

pub fn analyze_effect_expr<'b, 'a>(
    expr: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    assert_no_fiber_ambient_refs(expr, env, shadowed)?;
    let u = unwrap_parens(expr);
    if contains_yield_expr(u) {
        return Err(UnsupportedEffect::new(
            "Nested yield* inside Effect expression unsupported",
        ));
    }

    // 0. Static constant: Effect.void
    if env.is_ns_member(u, EffectNamespace::Effect, "void", shadowed) {
        return Ok(EffectIr {
            kind: EffectKind::Succeed {
                expr: "undefined".to_string(),
            },
            caps: EffectCaps::pure(),
        });
    }

    // 1. Identifier: local thunk, service tag, or module-level compiled thunk
    if let Expression::Identifier(id) = u {
        let name = id.name.as_str();
        if let Some(lt) = extra.local_compiled.get(name) {
            if lt.is_thunk {
                return Ok(EffectIr {
                    kind: EffectKind::CallCompiled {
                        callee_expr: lt.var_name.clone(),
                        args: Vec::new(),
                        pass_env: false,
                    },
                    caps: lt.caps.clone(),
                });
            }
        }
        if !shadowed.contains(name) {
            if extra.disallow_self_name.as_deref() == Some(name) {
                return Err(UnsupportedEffect::new(format!(
                    "Direct self-recursion in {name} requires trampolined runtime"
                )));
            }
            if let Some(tag) = env.services.get(name) {
                let mut services = BTreeSet::new();
                services.insert(tag.clone());
                return Ok(EffectIr {
                    kind: EffectKind::Service { tag: tag.clone() },
                    caps: EffectCaps {
                        services,
                        ..EffectCaps::pure()
                    },
                });
            }
            if let Some(helper) = env.helpers.get(name) {
                if helper.is_thunk {
                    return Ok(EffectIr {
                        kind: EffectKind::CallCompiled {
                            callee_expr: helper.compiled_name.clone(),
                            args: Vec::new(),
                            pass_env: !helper.body_ir.caps.services.is_empty(),
                        },
                        caps: helper.body_ir.caps.clone(),
                    });
                }
            }
        }
        return Err(UnsupportedEffect::new(format!(
            "Unsupported Effect identifier: {name}"
        )));
    }

    // 2. Conditional expression: `cond ? effA : effB`
    if let Expression::ConditionalExpression(cond) = u {
        let then_ir =
            analyze_effect_expr(&cond.consequent, env, cg, shadowed, local_svc_vars, extra)?;
        let else_ir =
            analyze_effect_expr(&cond.alternate, env, cg, shadowed, local_svc_vars, extra)?;
        let caps = then_ir.caps.merge(&else_ir.caps);
        return Ok(EffectIr {
            kind: EffectKind::Gen {
                steps: vec![GenStep::If {
                    cond: env.slice(cond.test.span()).to_string(),
                    then_steps: vec![GenStep::YieldReturn { effect: then_ir }],
                    else_steps: Some(vec![GenStep::YieldReturn { effect: else_ir }]),
                }],
            },
            caps,
        });
    }

    let Expression::CallExpression(call) = u else {
        return Err(UnsupportedEffect::new("Unsupported Effect expression"));
    };

    analyze_effect_call(call, env, cg, shadowed, local_svc_vars, extra)
}

fn analyze_effect_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    // 3. Method pipe: `eff.pipe(op1, op2, ...)`
    if let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) {
        if me.property.name.as_str() == "pipe" {
            let mut cur =
                analyze_effect_expr(&me.object, env, cg, shadowed, local_svc_vars, extra)?;
            for i in 0..call.arguments.len() {
                cur = apply_effect_pipe_step(
                    cur,
                    arg_expr(call, i)?,
                    env,
                    cg,
                    shadowed,
                    local_svc_vars,
                    extra,
                )?;
            }
            return Ok(cur);
        }
    }

    // 4. Function pipe: `pipe(eff, op1, op2, ...)`
    if env.is_pipe_ident(&call.callee, shadowed) && call.arguments.len() >= 2 {
        let mut cur =
            analyze_effect_expr(arg_expr(call, 0)?, env, cg, shadowed, local_svc_vars, extra)?;
        for i in 1..call.arguments.len() {
            cur = apply_effect_pipe_step(
                cur,
                arg_expr(call, i)?,
                env,
                cg,
                shadowed,
                local_svc_vars,
                extra,
            )?;
        }
        return Ok(cur);
    }

    // 5. Schema.decodeUnknownEffect(S)(raw) / Schema.decodeUnknown(S)(raw)
    if let Expression::CallExpression(outer) = unwrap_parens(&call.callee) {
        if call.arguments.len() == 1 && outer.arguments.len() == 1 {
            if let Some(m) = env.get_ns_member(&outer.callee, EffectNamespace::Schema, shadowed) {
                if matches!(m, "decodeUnknownEffect" | "decodeUnknown") {
                    let schema_arg = arg_expr(outer, 0)?;
                    let input_arg = arg_expr(call, 0)?;
                    let validator_code = env.compile_schema_expr(schema_arg, cg, false, false)?;
                    return Ok(EffectIr {
                        kind: EffectKind::SchemaDecode {
                            validator_code,
                            input_expr: env.slice(input_arg.span()).to_string(),
                        },
                        caps: EffectCaps {
                            can_fail: true,
                            ..EffectCaps::pure()
                        },
                    });
                }
            }
        }
    }

    // 6. Calling compiled local or module-level Effect helper function
    let callee = unwrap_parens(&call.callee);
    if let Expression::Identifier(id) = callee {
        let name = id.name.as_str();
        if extra.disallow_self_name.as_deref() == Some(name) {
            return Err(UnsupportedEffect::new(format!(
                "Direct self-recursion in {name}() requires trampolined runtime"
            )));
        }
        if let Some(lfn) = extra.local_compiled.get(name) {
            if !lfn.is_thunk {
                let args = call
                    .arguments
                    .iter()
                    .map(|a| env.slice(a.span()).to_string())
                    .collect();
                return Ok(EffectIr {
                    kind: EffectKind::CallCompiled {
                        callee_expr: lfn.var_name.clone(),
                        args,
                        pass_env: false,
                    },
                    caps: lfn.caps.clone(),
                });
            }
        }
        if !shadowed.contains(name) {
            if let Some(helper) = env.helpers.get(name) {
                if !helper.is_thunk {
                    let args = call
                        .arguments
                        .iter()
                        .map(|a| env.slice(a.span()).to_string())
                        .collect();
                    return Ok(EffectIr {
                        kind: EffectKind::CallCompiled {
                            callee_expr: helper.compiled_name.clone(),
                            args,
                            pass_env: !helper.body_ir.caps.services.is_empty(),
                        },
                        caps: helper.body_ir.caps.clone(),
                    });
                }
            }
        }
    }

    // 7. Calling a compiled method on a yielded Service variable: `db.get(id)`
    if let Expression::StaticMemberExpression(me) = callee {
        if let Expression::Identifier(recv) = unwrap_parens(&me.object) {
            if let Some(svc_tag) = local_svc_vars.get(recv.name.as_str()) {
                let m_name = me.property.name.as_str();
                if let Some(m_info) = env.service_methods.get(svc_tag).and_then(|m| m.get(m_name)) {
                    let args = call
                        .arguments
                        .iter()
                        .map(|a| env.slice(a.span()).to_string())
                        .collect();
                    return Ok(EffectIr {
                        kind: EffectKind::CallServiceMethod {
                            recv_expr: recv.name.as_str().to_string(),
                            method: m_name.to_string(),
                            args,
                        },
                        caps: m_info.caps.clone(),
                    });
                }
            }
        }
    }

    // 8. Direct Effect.<op>(...) constructor or data-first combinator
    let Some(member) = env.get_ns_member(&call.callee, EffectNamespace::Effect, shadowed) else {
        return Err(UnsupportedEffect::new("Unsupported non-Effect call"));
    };
    analyze_direct_effect_op(member, call, env, cg, shadowed, local_svc_vars, extra)
}

fn analyze_direct_effect_op<'b, 'a>(
    member: &str,
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    match member {
        "succeed" if call.arguments.len() == 1 => Ok(EffectIr {
            kind: EffectKind::Succeed {
                expr: env.slice(arg_expr(call, 0)?.span()).to_string(),
            },
            caps: EffectCaps::pure(),
        }),
        "fail" if call.arguments.len() == 1 => Ok(EffectIr {
            kind: EffectKind::Fail {
                expr: env.slice(arg_expr(call, 0)?.span()).to_string(),
            },
            caps: EffectCaps {
                can_fail: true,
                ..EffectCaps::pure()
            },
        }),
        "failSync" if call.arguments.len() == 1 => Ok(EffectIr {
            kind: EffectKind::Fail {
                expr: format!("({})()", env.slice(arg_expr(call, 0)?.span())),
            },
            caps: EffectCaps {
                can_fail: true,
                can_die: true,
                ..EffectCaps::pure()
            },
        }),
        "die" if call.arguments.len() == 1 => Ok(EffectIr {
            kind: EffectKind::Die {
                expr: env.slice(arg_expr(call, 0)?.span()).to_string(),
            },
            caps: EffectCaps {
                can_die: true,
                ..EffectCaps::pure()
            },
        }),
        "dieSync" if call.arguments.len() == 1 => Ok(EffectIr {
            kind: EffectKind::Die {
                expr: format!("({})()", env.slice(arg_expr(call, 0)?.span())),
            },
            caps: EffectCaps {
                can_die: true,
                ..EffectCaps::pure()
            },
        }),
        "sync" if call.arguments.len() == 1 => Ok(EffectIr {
            kind: EffectKind::Sync {
                thunk_expr: env.slice(arg_expr(call, 0)?.span()).to_string(),
            },
            caps: EffectCaps {
                can_die: true,
                ..EffectCaps::pure()
            },
        }),
        "promise" if call.arguments.len() == 1 => Ok(EffectIr {
            kind: EffectKind::Promise {
                thunk_expr: env.slice(arg_expr(call, 0)?.span()).to_string(),
            },
            caps: EffectCaps {
                is_async: true,
                can_die: true,
                ..EffectCaps::pure()
            },
        }),
        "try" => analyze_try_call(call, false, env),
        "tryPromise" => analyze_try_call(call, true, env),
        "suspend" if call.arguments.len() == 1 => {
            let cb = extract_callback_expr(arg_expr(call, 0)?, 0, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.suspend expects thunk"))?;
            let body =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let caps = body.caps.clone();
            Ok(EffectIr {
                kind: EffectKind::Suspend {
                    body: Box::new(body),
                },
                caps,
            })
        }
        "gen" => analyze_gen_call(call, env, cg, shadowed, local_svc_vars, extra),
        "all" => analyze_all_call(call, env, cg, shadowed, local_svc_vars, extra),
        "forEach" => analyze_for_each_call(call, env, cg, shadowed, local_svc_vars, extra),
        "filter" => analyze_filter_or_partition(call, false, env, cg, shadowed, local_svc_vars, extra),
        "partition" => {
            analyze_filter_or_partition(call, true, env, cg, shadowed, local_svc_vars, extra)
        }
        "acquireRelease" => {
            analyze_acquire_release_call(call, env, cg, shadowed, local_svc_vars, extra)
        }
        "addFinalizer" => {
            analyze_add_finalizer_call(call, env, cg, shadowed, local_svc_vars, extra)
        }
        "acquireUseRelease" => {
            analyze_acquire_use_release_call(call, env, cg, shadowed, local_svc_vars, extra)
        }
        "scoped" | "exit" | "flip" | "asVoid" | "orDie" | "ignore"
            if call.arguments.len() == 1 =>
        {
            let target =
                analyze_effect_expr(arg_expr(call, 0)?, env, cg, shadowed, local_svc_vars, extra)?;
            apply_effect_op(target, member, &[], env, cg, shadowed, local_svc_vars, extra)
        }
        "map" | "mapEager" | "flatMap" | "flatMapEager" | "andThen" | "tap" | "tapError"
        | "tapErrorTag" | "mapError" | "mapErrorEager" | "mapBoth" | "mapBothEager" | "match"
        | "matchEffect" | "as" | "catch" | "catchEager" | "catchAll" | "catchTag"
        | "catchTags" | "catchDefect" | "catchIf" | "orElse" | "orElseSucceed" | "orElseFail"
        | "orDieWith" | "zip" | "zipLeft" | "zipRight" | "ensuring" | "provide"
        | "provideService"
            if call.arguments.len() >= 2 =>
        {
            let target =
                analyze_effect_expr(arg_expr(call, 0)?, env, cg, shadowed, local_svc_vars, extra)?;
            let mut rest = Vec::with_capacity(call.arguments.len() - 1);
            for i in 1..call.arguments.len() {
                rest.push(arg_expr(call, i)?);
            }
            apply_effect_op(target, member, &rest, env, cg, shadowed, local_svc_vars, extra)
        }
        other => Err(UnsupportedEffect::new(format!(
            "Unsupported Effect operation (requires fiber/runtime): Effect.{other}"
        ))),
    }
}

fn analyze_try_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    is_async: bool,
    env: &AnalysisEnv<'a>,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.len() != 1 {
        return Err(UnsupportedEffect::new("Effect.try expects 1 argument"));
    }
    let arg = unwrap_parens(arg_expr(call, 0)?);
    let caps = EffectCaps {
        is_async,
        can_fail: true,
        ..EffectCaps::pure()
    };
    let (try_expr, catch_expr) = if let Expression::ObjectExpression(obj) = arg {
        let mut t = None;
        let mut c = None;
        for prop_kind in &obj.properties {
            let (key, val_code) = match prop_kind {
                ObjectPropertyKind::ObjectProperty(prop) => {
                    let key = prop_key_str(&prop.key)
                        .ok_or_else(|| UnsupportedEffect::new("Unsupported Effect.try key"))?;
                    (key, env.slice(prop.value.span()).to_string())
                }
                ObjectPropertyKind::MethodProperty(m) => {
                    let key = prop_key_str(&m.key)
                        .ok_or_else(|| UnsupportedEffect::new("Unsupported Effect.try key"))?;
                    let body_src = env.slice(m.value.span);
                    let fn_src = if body_src.trim_start().starts_with("function") {
                        body_src.to_string()
                    } else {
                        format!("function{body_src}")
                    };
                    (key, fn_src)
                }
                ObjectPropertyKind::SpreadProperty(_) => {
                    return Err(UnsupportedEffect::new("Unsupported Effect.try property"));
                }
            };
            if key == "try" {
                t = Some(val_code);
            } else if key == "catch" {
                c = Some(val_code);
            } else {
                return Err(UnsupportedEffect::new(format!(
                    "Unsupported Effect.try option: {key}"
                )));
            }
        }
        (
            t.ok_or_else(|| UnsupportedEffect::new("Effect.try missing try thunk"))?,
            c,
        )
    } else {
        (env.slice(arg.span()).to_string(), None)
    };
    let kind = if is_async {
        EffectKind::TryPromise {
            try_expr,
            catch_expr,
        }
    } else {
        EffectKind::Try {
            try_expr,
            catch_expr,
        }
    };
    Ok(EffectIr { kind, caps })
}

fn analyze_all_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.is_empty() || call.arguments.len() > 2 {
        return Err(UnsupportedEffect::new("Effect.all expects 1-2 args"));
    }
    let mut concurrent = false;
    if call.arguments.len() == 2 {
        let Expression::ObjectExpression(opts) = unwrap_parens(arg_expr(call, 1)?) else {
            return Err(UnsupportedEffect::new(
                "Effect.all options must be object literal",
            ));
        };
        for pk in &opts.properties {
            let ObjectPropertyKind::ObjectProperty(p) = pk else {
                return Err(UnsupportedEffect::new("Unsupported Effect.all option"));
            };
            if prop_key_str(&p.key).as_deref() == Some("concurrency") {
                concurrent = parse_concurrency_opt(&p.value)?;
            } else {
                return Err(UnsupportedEffect::new("Unsupported Effect.all option"));
            }
        }
    }
    let first = unwrap_parens(arg_expr(call, 0)?);
    if let Expression::ArrayExpression(arr) = first {
        let mut items = Vec::with_capacity(arr.elements.len());
        let mut caps = EffectCaps::pure();
        for el in &arr.elements {
            let expr = el
                .as_expression()
                .ok_or_else(|| UnsupportedEffect::new("Effect.all spread unsupported"))?;
            let ir = analyze_effect_expr(expr, env, cg, shadowed, local_svc_vars, extra)?;
            caps = caps.merge(&ir.caps);
            items.push(ir);
        }
        return Ok(EffectIr {
            kind: EffectKind::All { items, concurrent },
            caps,
        });
    }
    if let Expression::ObjectExpression(obj) = first {
        let mut entries = Vec::with_capacity(obj.properties.len());
        let mut caps = EffectCaps::pure();
        for pk in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = pk else {
                return Err(UnsupportedEffect::new("Effect.all record spread unsupported"));
            };
            let key = prop_key_str(&p.key)
                .ok_or_else(|| UnsupportedEffect::new("Effect.all record requires static keys"))?;
            let eff = analyze_effect_expr(&p.value, env, cg, shadowed, local_svc_vars, extra)?;
            caps = caps.merge(&eff.caps);
            entries.push(AllRecordEntry { key, effect: eff });
        }
        return Ok(EffectIr {
            kind: EffectKind::AllRecord {
                entries,
                concurrent,
            },
            caps,
        });
    }
    Err(UnsupportedEffect::new(
        "Effect.all requires array or object literal",
    ))
}

fn parse_concurrency_opt(val: &Expression<'_>) -> Result<bool, UnsupportedEffect> {
    // Audit #17 P0.9: Finite numeric concurrency limits (e.g. `{ concurrency: 2 }`) MUST NOT
    // be silently promoted to unbounded `Promise.all`! Only allow `"unbounded"` or `1`.
    match unwrap_parens(val) {
        Expression::StringLiteral(s) if s.value.as_str() == Some("unbounded") => Ok(true),
        Expression::NumericLiteral(n) if n.value == 1.0 => Ok(false),
        _ => Err(UnsupportedEffect::new("Unsupported concurrency option")),
    }
}

fn analyze_for_each_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.len() < 2 || call.arguments.len() > 3 {
        return Err(UnsupportedEffect::new("Effect.forEach expects 2-3 args"));
    }
    let items_expr = env.slice(arg_expr(call, 0)?.span()).to_string();
    let cb = extract_callback_expr(arg_expr(call, 1)?, 2, env, shadowed)
        .ok_or_else(|| UnsupportedEffect::new("Effect.forEach expects callback"))?;
    let body = analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
    let mut concurrent = false;
    let mut discard = false;
    if call.arguments.len() == 3 {
        let Expression::ObjectExpression(opts) = unwrap_parens(arg_expr(call, 2)?) else {
            return Err(UnsupportedEffect::new("Effect.forEach options must be object"));
        };
        for pk in &opts.properties {
            let ObjectPropertyKind::ObjectProperty(p) = pk else {
                return Err(UnsupportedEffect::new("Unsupported Effect.forEach option"));
            };
            match prop_key_str(&p.key).as_deref() {
                Some("concurrency") => concurrent = parse_concurrency_opt(&p.value)?,
                Some("discard") => {
                    discard = eval_bool_lit(&p.value)
                        .ok_or_else(|| UnsupportedEffect::new("discard must be boolean"))?;
                }
                _ => return Err(UnsupportedEffect::new("Unsupported Effect.forEach option")),
            }
        }
    }
    let caps = body.caps.clone();
    Ok(EffectIr {
        kind: EffectKind::ForEach {
            items_expr,
            item_param: cb.params.first().cloned(),
            index_param: cb.params.get(1).cloned(),
            body: Box::new(body),
            concurrent,
            discard,
        },
        caps,
    })
}

fn analyze_filter_or_partition<'b, 'a>(
    call: &'b CallExpression<'a>,
    is_partition: bool,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.len() != 2 {
        return Err(UnsupportedEffect::new(
            "Effect.filter/partition expects 2 args",
        ));
    }
    let items_expr = env.slice(arg_expr(call, 0)?.span()).to_string();
    let cb = extract_callback_expr(arg_expr(call, 1)?, 2, env, shadowed)
        .ok_or_else(|| UnsupportedEffect::new("Effect.filter/partition expects callback"))?;
    let body = analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
    let mut caps = body.caps.clone();
    if is_partition {
        caps.can_fail = false;
        Ok(EffectIr {
            kind: EffectKind::Partition {
                items_expr,
                item_param: cb.params.first().cloned(),
                index_param: cb.params.get(1).cloned(),
                body: Box::new(body),
            },
            caps,
        })
    } else {
        Ok(EffectIr {
            kind: EffectKind::Filter {
                items_expr,
                item_param: cb.params.first().cloned(),
                index_param: cb.params.get(1).cloned(),
                pred: Box::new(body),
            },
            caps,
        })
    }
}

fn analyze_acquire_release_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.len() != 2 {
        return Err(UnsupportedEffect::new("Effect.acquireRelease expects 2 args"));
    }
    let acquire =
        analyze_effect_expr(arg_expr(call, 0)?, env, cg, shadowed, local_svc_vars, extra)?;
    let rel_cb = extract_callback_expr(arg_expr(call, 1)?, 2, env, shadowed)
        .ok_or_else(|| UnsupportedEffect::new("Effect.acquireRelease expects release callback"))?;
    let release = analyze_effect_expr(
        rel_cb.body_expr,
        env,
        cg,
        &rel_cb.shadowed,
        local_svc_vars,
        extra,
    )?;
    if release.caps.can_fail || matches!(release.kind, EffectKind::Die { .. }) {
        return Err(UnsupportedEffect::new(
            "Effect.acquireRelease with failable/die release falls back",
        ));
    }
    let mut caps = acquire.caps.merge(&release.caps);
    caps.can_fail = acquire.caps.can_fail;
    caps.needs_scope = true;
    Ok(EffectIr {
        kind: EffectKind::AcquireRelease {
            acquire: Box::new(acquire),
            release_param: rel_cb.params.first().cloned(),
            release_exit_param: rel_cb.params.get(1).cloned(),
            release: Box::new(release),
        },
        caps,
    })
}

fn analyze_add_finalizer_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.len() != 1 {
        return Err(UnsupportedEffect::new("Effect.addFinalizer expects 1 arg"));
    }
    let fin_cb = extract_callback_expr(arg_expr(call, 0)?, 1, env, shadowed)
        .ok_or_else(|| UnsupportedEffect::new("Effect.addFinalizer expects callback"))?;
    let finalizer = analyze_effect_expr(
        fin_cb.body_expr,
        env,
        cg,
        &fin_cb.shadowed,
        local_svc_vars,
        extra,
    )?;
    if finalizer.caps.can_fail || matches!(finalizer.kind, EffectKind::Die { .. }) {
        return Err(UnsupportedEffect::new(
            "Effect.addFinalizer with failable/die finalizer falls back",
        ));
    }
    let mut caps = finalizer.caps.clone();
    caps.can_fail = false;
    caps.needs_scope = true;
    Ok(EffectIr {
        kind: EffectKind::AddFinalizer {
            exit_param: fin_cb.params.into_iter().next(),
            finalizer: Box::new(finalizer),
        },
        caps,
    })
}

fn analyze_acquire_use_release_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.len() != 3 {
        return Err(UnsupportedEffect::new(
            "Effect.acquireUseRelease expects 3 args",
        ));
    }
    let acquire =
        analyze_effect_expr(arg_expr(call, 0)?, env, cg, shadowed, local_svc_vars, extra)?;
    let use_cb = extract_callback_expr(arg_expr(call, 1)?, 1, env, shadowed)
        .ok_or_else(|| UnsupportedEffect::new("Effect.acquireUseRelease use must be callback"))?;
    let use_body = analyze_effect_expr(
        use_cb.body_expr,
        env,
        cg,
        &use_cb.shadowed,
        local_svc_vars,
        extra,
    )?;
    let rel_cb = extract_callback_expr(arg_expr(call, 2)?, 2, env, shadowed)
        .ok_or_else(|| UnsupportedEffect::new("Effect.acquireUseRelease release must be callback"))?;
    let release_body = analyze_effect_expr(
        rel_cb.body_expr,
        env,
        cg,
        &rel_cb.shadowed,
        local_svc_vars,
        extra,
    )?;
    if release_body.caps.can_fail && (use_body.caps.can_fail || use_body.caps.can_die) {
        return Err(UnsupportedEffect::new(
            "acquireUseRelease with failable release and failable use requires Cause.combine",
        ));
    }
    let caps = acquire.caps.merge(&use_body.caps).merge(&release_body.caps);
    Ok(EffectIr {
        kind: EffectKind::AcquireUseRelease {
            acquire: Box::new(acquire),
            use_param: use_cb.params.into_iter().next(),
            use_body: Box::new(use_body),
            release_res_param: rel_cb.params.first().cloned(),
            release_exit_param: rel_cb.params.get(1).cloned(),
            release_body: Box::new(release_body),
        },
        caps,
    })
}

fn apply_effect_pipe_step<'b, 'a>(
    target: EffectIr,
    step: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    let s = unwrap_parens(step);
    if let Some(bare) = env.get_ns_member(s, EffectNamespace::Effect, shadowed) {
        if matches!(
            bare,
            "scoped" | "exit" | "flip" | "asVoid" | "orDie" | "ignore"
        ) {
            return apply_effect_op(target, bare, &[], env, cg, shadowed, local_svc_vars, extra);
        }
    }
    let Expression::CallExpression(call) = s else {
        return Err(UnsupportedEffect::new("Unsupported Effect pipe step"));
    };
    let Some(member) = env.get_ns_member(&call.callee, EffectNamespace::Effect, shadowed) else {
        return Err(UnsupportedEffect::new("Unsupported non-Effect pipe step"));
    };
    let mut args = Vec::with_capacity(call.arguments.len());
    for i in 0..call.arguments.len() {
        args.push(arg_expr(call, i)?);
    }
    apply_effect_op(target, member, &args, env, cg, shadowed, local_svc_vars, extra)
}

fn apply_effect_op<'b, 'a>(
    target: EffectIr,
    op: &str,
    args: &[&'b Expression<'a>],
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    match op {
        "map" | "mapEager" if args.len() == 1 => {
            let mut caps = target.caps.clone();
            caps.can_die = true;
            Ok(EffectIr {
                kind: EffectKind::Map {
                    inner: Box::new(target),
                    fn_expr: env.slice(args[0].span()).to_string(),
                },
                caps,
            })
        }
        "mapError" | "mapErrorEager" if args.len() == 1 => {
            let mut caps = target.caps.clone();
            caps.can_die = caps.can_die || caps.can_fail;
            Ok(EffectIr {
                kind: EffectKind::MapError {
                    inner: Box::new(target),
                    fn_expr: env.slice(args[0].span()).to_string(),
                },
                caps,
            })
        }
        "mapBoth" | "mapBothEager" if args.len() == 1 => {
            let (on_s, on_f) = extract_success_failure_exprs(args[0], env)?;
            let mut caps = target.caps.clone();
            caps.can_die = true;
            Ok(EffectIr {
                kind: EffectKind::MapBoth {
                    inner: Box::new(target),
                    on_success_expr: on_s,
                    on_failure_expr: on_f,
                },
                caps,
            })
        }
        "match" if args.len() == 1 => {
            let (on_s, on_f) = extract_success_failure_exprs(args[0], env)?;
            let mut caps = target.caps.clone();
            caps.can_fail = false;
            caps.can_die = true;
            Ok(EffectIr {
                kind: EffectKind::Match {
                    inner: Box::new(target),
                    on_success_expr: on_s,
                    on_failure_expr: on_f,
                },
                caps,
            })
        }
        "matchEffect" if args.len() == 1 => {
            apply_match_effect_op(target, args[0], env, cg, shadowed, local_svc_vars, extra)
        }
        "as" if args.len() == 1 => {
            let caps = target.caps.clone();
            Ok(EffectIr {
                kind: EffectKind::As {
                    inner: Box::new(target),
                    value_expr: env.slice(args[0].span()).to_string(),
                },
                caps,
            })
        }
        "asVoid" => {
            let caps = target.caps.clone();
            Ok(EffectIr {
                kind: EffectKind::As {
                    inner: Box::new(target),
                    value_expr: "undefined".to_string(),
                },
                caps,
            })
        }
        "scoped" => {
            let mut caps = target.caps.clone();
            caps.needs_scope = false;
            Ok(EffectIr {
                kind: EffectKind::Scoped {
                    body: Box::new(target),
                },
                caps,
            })
        }
        "exit" => {
            let mut caps = target.caps.clone();
            caps.can_fail = false;
            caps.can_die = false;
            Ok(EffectIr {
                kind: EffectKind::ExitWrap {
                    inner: Box::new(target),
                },
                caps,
            })
        }
        "flip" => {
            let mut caps = target.caps.clone();
            caps.can_fail = true;
            Ok(EffectIr {
                kind: EffectKind::Flip {
                    inner: Box::new(target),
                },
                caps,
            })
        }
        "orDie" => {
            let mut caps = target.caps.clone();
            caps.can_die = caps.can_die || caps.can_fail;
            caps.can_fail = false;
            Ok(EffectIr {
                kind: EffectKind::OrDie {
                    inner: Box::new(target),
                    map_fn_expr: None,
                },
                caps,
            })
        }
        "orDieWith" if args.len() == 1 => {
            let mut caps = target.caps.clone();
            caps.can_die = caps.can_die || caps.can_fail;
            caps.can_fail = false;
            Ok(EffectIr {
                kind: EffectKind::OrDie {
                    inner: Box::new(target),
                    map_fn_expr: Some(env.slice(args[0].span()).to_string()),
                },
                caps,
            })
        }
        "ignore" => {
            let mut caps = target.caps.clone();
            caps.can_fail = false;
            Ok(EffectIr {
                kind: EffectKind::Ignore {
                    inner: Box::new(target),
                },
                caps,
            })
        }
        "flatMap" | "flatMapEager" | "andThen" | "tap" | "zip" | "zipLeft" | "zipRight"
        | "ensuring" => apply_chaining_op(target, op, args, env, cg, shadowed, local_svc_vars, extra),
        "catch" | "catchEager" | "catchAll" | "catchTag" | "catchTags" | "catchDefect"
        | "catchIf" | "orElse" | "orElseSucceed" | "orElseFail" | "tapError" | "tapErrorTag" => {
            apply_error_op(target, op, args, env, cg, shadowed, local_svc_vars, extra)
        }
        "provideService" if args.len() == 2 => {
            let tag = resolve_service_tag(args[0], env, shadowed)?;
            let impl_expr =
                compile_service_obj_expr(&tag, args[1], env, cg, shadowed, local_svc_vars)?;
            let mut prov = BTreeSet::new();
            prov.insert(tag.clone());
            let caps = target.caps.without_services(&prov);
            Ok(EffectIr {
                kind: EffectKind::ProvideService {
                    inner: Box::new(target),
                    tag,
                    impl_expr,
                },
                caps,
            })
        }
        "provide" if args.len() == 1 => {
            let layer = analyze_layer_expr(args[0], env, cg, shadowed, local_svc_vars, None)?;
            let provided = layer.provided_tags();
            let caps = layer
                .caps()
                .merge(&target.caps.without_services(&provided));
            Ok(EffectIr {
                kind: EffectKind::ProvideLayer {
                    inner: Box::new(target),
                    layer,
                },
                caps,
            })
        }
        other => Err(UnsupportedEffect::new(format!(
            "Unsupported Effect pipe op: Effect.{other}"
        ))),
    }
}

fn extract_success_failure_exprs<'b, 'a>(
    arg: &'b Expression<'a>,
    env: &AnalysisEnv<'a>,
) -> Result<(String, String), UnsupportedEffect> {
    let Expression::ObjectExpression(obj) = unwrap_parens(arg) else {
        return Err(UnsupportedEffect::new(
            "Effect.match/mapBoth expects object literal",
        ));
    };
    let mut on_s = None;
    let mut on_f = None;
    for pk in &obj.properties {
        let (k, val) = match pk {
            ObjectPropertyKind::ObjectProperty(p) => {
                let Some(k) = prop_key_str(&p.key) else {
                    continue;
                };
                (k, env.slice(p.value.span()).to_string())
            }
            ObjectPropertyKind::MethodProperty(m) => {
                let Some(k) = prop_key_str(&m.key) else {
                    continue;
                };
                let body_src = env.slice(m.value.span);
                let fn_src = if body_src.trim_start().starts_with("function") {
                    body_src.to_string()
                } else {
                    format!("function{body_src}")
                };
                (k, fn_src)
            }
            ObjectPropertyKind::SpreadProperty(_) => continue,
        };
        if k == "onSuccess" {
            on_s = Some(val);
        } else if k == "onFailure" {
            on_f = Some(val);
        }
    }
    match (on_s, on_f) {
        (Some(s), Some(f)) => Ok((s, f)),
        _ => Err(UnsupportedEffect::new(
            "Effect.match/mapBoth requires onSuccess & onFailure",
        )),
    }
}

fn apply_match_effect_op<'b, 'a>(
    target: EffectIr,
    arg: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    let Expression::ObjectExpression(obj) = unwrap_parens(arg) else {
        return Err(UnsupportedEffect::new("Effect.matchEffect expects object"));
    };
    let mut ok_cb = None;
    let mut err_cb = None;
    for pk in &obj.properties {
        if let Some((k, cb)) = extract_prop_callback_expr(pk, 1, env, shadowed) {
            if k == "onSuccess" {
                ok_cb = Some(cb);
            } else if k == "onFailure" {
                err_cb = Some(cb);
            }
        }
    }
    let (Some(ok_cb), Some(err_cb)) = (ok_cb, err_cb) else {
        return Err(UnsupportedEffect::new(
            "Effect.matchEffect requires onSuccess & onFailure callbacks",
        ));
    };
    let ok_body = analyze_effect_expr(
        ok_cb.body_expr,
        env,
        cg,
        &ok_cb.shadowed,
        local_svc_vars,
        extra,
    )?;
    let err_body = analyze_effect_expr(
        err_cb.body_expr,
        env,
        cg,
        &err_cb.shadowed,
        local_svc_vars,
        extra,
    )?;
    let mut base_caps = target.caps.clone();
    base_caps.can_fail = false;
    let caps = base_caps.merge(&ok_body.caps).merge(&err_body.caps);
    Ok(EffectIr {
        kind: EffectKind::MatchEffect {
            inner: Box::new(target),
            ok_param: ok_cb.params.into_iter().next(),
            ok_body: Box::new(ok_body),
            err_param: err_cb.params.into_iter().next(),
            err_body: Box::new(err_body),
        },
        caps,
    })
}

fn apply_chaining_op<'b, 'a>(
    target: EffectIr,
    op: &str,
    args: &[&'b Expression<'a>],
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if args.len() != 1 {
        return Err(UnsupportedEffect::new(format!("Effect.{op} expects 1 arg")));
    }
    match op {
        "flatMap" | "flatMapEager" | "andThen" => {
            if let Some(cb) = extract_callback_expr(args[0], 1, env, shadowed) {
                let body = analyze_effect_expr(
                    cb.body_expr,
                    env,
                    cg,
                    &cb.shadowed,
                    local_svc_vars,
                    extra,
                )?;
                let caps = target.caps.merge(&body.caps);
                return Ok(EffectIr {
                    kind: EffectKind::FlatMap {
                        inner: Box::new(target),
                        param: cb.params.into_iter().next(),
                        body: Box::new(body),
                    },
                    caps,
                });
            }
            if op == "andThen" {
                let body =
                    analyze_effect_expr(args[0], env, cg, shadowed, local_svc_vars, extra)?;
                let caps = target.caps.merge(&body.caps);
                return Ok(EffectIr {
                    kind: EffectKind::FlatMap {
                        inner: Box::new(target),
                        param: None,
                        body: Box::new(body),
                    },
                    caps,
                });
            }
            Err(UnsupportedEffect::new(format!(
                "Effect.{op} callback must return analyzable Effect"
            )))
        }
        "tap" => {
            let cb = extract_callback_expr(args[0], 1, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.tap expects callback"))?;
            let body =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&body.caps);
            Ok(EffectIr {
                kind: EffectKind::Tap {
                    inner: Box::new(target),
                    param: cb.params.into_iter().next(),
                    body: Box::new(body),
                },
                caps,
            })
        }
        "zip" | "zipLeft" | "zipRight" => {
            let right = analyze_effect_expr(args[0], env, cg, shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&right.caps);
            let mode = match op {
                "zip" => ZipMode::Both,
                "zipLeft" => ZipMode::Left,
                _ => ZipMode::Right,
            };
            Ok(EffectIr {
                kind: EffectKind::Zip {
                    left: Box::new(target),
                    right: Box::new(right),
                    mode,
                },
                caps,
            })
        }
        "ensuring" => {
            let fin = analyze_effect_expr(args[0], env, cg, shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&fin.caps);
            Ok(EffectIr {
                kind: EffectKind::Ensuring {
                    inner: Box::new(target),
                    finalizer: Box::new(fin),
                },
                caps,
            })
        }
        _ => unreachable!(),
    }
}

fn apply_error_op<'b, 'a>(
    target: EffectIr,
    op: &str,
    args: &[&'b Expression<'a>],
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    match op {
        "catch" | "catchEager" | "catchAll" if args.len() == 1 => {
            let cb = extract_callback_expr(args[0], 1, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new(format!("Effect.{op} expects callback")))?;
            let handler =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let mut base = target.caps.clone();
            base.can_fail = false;
            let caps = base.merge(&handler.caps);
            Ok(EffectIr {
                kind: EffectKind::CatchAll {
                    inner: Box::new(target),
                    param: cb.params.into_iter().next(),
                    handler: Box::new(handler),
                },
                caps,
            })
        }
        "catchTag" if args.len() == 2 => {
            let tag = get_string_lit(args[0])
                .ok_or_else(|| UnsupportedEffect::new("Effect.catchTag expects string tag"))?;
            let cb = extract_callback_expr(args[1], 1, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.catchTag expects callback"))?;
            let handler =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&handler.caps);
            Ok(EffectIr {
                kind: EffectKind::CatchTag {
                    inner: Box::new(target),
                    tag,
                    param: cb.params.into_iter().next(),
                    handler: Box::new(handler),
                },
                caps,
            })
        }
        "catchTags" if args.len() == 1 => {
            let Expression::ObjectExpression(obj) = unwrap_parens(args[0]) else {
                return Err(UnsupportedEffect::new("Effect.catchTags expects object"));
            };
            let mut cases = Vec::with_capacity(obj.properties.len());
            let mut caps = target.caps.clone();
            for pk in &obj.properties {
                let (tag, cb) = extract_prop_callback_expr(pk, 1, env, shadowed)
                    .ok_or_else(|| UnsupportedEffect::new("Unsupported catchTags property"))?;
                let handler = analyze_effect_expr(
                    cb.body_expr,
                    env,
                    cg,
                    &cb.shadowed,
                    local_svc_vars,
                    extra,
                )?;
                caps = caps.merge(&handler.caps);
                cases.push(CatchTagCase {
                    tag,
                    param: cb.params.into_iter().next(),
                    handler,
                });
            }
            Ok(EffectIr {
                kind: EffectKind::CatchTags {
                    inner: Box::new(target),
                    cases,
                },
                caps,
            })
        }
        "catchDefect" if args.len() == 1 => {
            let cb = extract_callback_expr(args[0], 1, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.catchDefect expects callback"))?;
            let handler =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&handler.caps);
            Ok(EffectIr {
                kind: EffectKind::CatchDefect {
                    inner: Box::new(target),
                    param: cb.params.into_iter().next(),
                    handler: Box::new(handler),
                },
                caps,
            })
        }
        "catchIf" if args.len() == 2 => {
            let cb = extract_callback_expr(args[1], 1, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.catchIf expects callback"))?;
            let handler =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&handler.caps);
            Ok(EffectIr {
                kind: EffectKind::CatchIf {
                    inner: Box::new(target),
                    pred_expr: env.slice(args[0].span()).to_string(),
                    param: cb.params.into_iter().next(),
                    handler: Box::new(handler),
                },
                caps,
            })
        }
        "orElse" if args.len() == 1 => {
            let cb = extract_callback_expr(args[0], 0, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.orElse expects thunk"))?;
            let handler =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let mut base = target.caps.clone();
            base.can_fail = false;
            let caps = base.merge(&handler.caps);
            Ok(EffectIr {
                kind: EffectKind::CatchAll {
                    inner: Box::new(target),
                    param: None,
                    handler: Box::new(handler),
                },
                caps,
            })
        }
        "orElseSucceed" if args.len() == 1 => {
            let handler = EffectIr {
                kind: EffectKind::Sync {
                    thunk_expr: env.slice(args[0].span()).to_string(),
                },
                caps: EffectCaps {
                    can_die: true,
                    ..EffectCaps::pure()
                },
            };
            let mut base = target.caps.clone();
            base.can_fail = false;
            let caps = base.merge(&handler.caps);
            Ok(EffectIr {
                kind: EffectKind::CatchAll {
                    inner: Box::new(target),
                    param: None,
                    handler: Box::new(handler),
                },
                caps,
            })
        }
        "orElseFail" if args.len() == 1 => {
            let handler = EffectIr {
                kind: EffectKind::Fail {
                    expr: format!("({})()", env.slice(args[0].span())),
                },
                caps: EffectCaps {
                    can_fail: true,
                    can_die: true,
                    ..EffectCaps::pure()
                },
            };
            let mut base = target.caps.clone();
            base.can_fail = false;
            let caps = base.merge(&handler.caps);
            Ok(EffectIr {
                kind: EffectKind::CatchAll {
                    inner: Box::new(target),
                    param: None,
                    handler: Box::new(handler),
                },
                caps,
            })
        }
        "tapError" if args.len() == 1 => {
            let cb = extract_callback_expr(args[0], 1, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.tapError expects callback"))?;
            let body =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&body.caps);
            Ok(EffectIr {
                kind: EffectKind::TapError {
                    inner: Box::new(target),
                    tag: None,
                    param: cb.params.into_iter().next(),
                    body: Box::new(body),
                },
                caps,
            })
        }
        "tapErrorTag" if args.len() == 2 => {
            let tag = get_string_lit(args[0])
                .ok_or_else(|| UnsupportedEffect::new("Effect.tapErrorTag expects tag"))?;
            let cb = extract_callback_expr(args[1], 1, env, shadowed)
                .ok_or_else(|| UnsupportedEffect::new("Effect.tapErrorTag expects callback"))?;
            let body =
                analyze_effect_expr(cb.body_expr, env, cg, &cb.shadowed, local_svc_vars, extra)?;
            let caps = target.caps.merge(&body.caps);
            Ok(EffectIr {
                kind: EffectKind::TapError {
                    inner: Box::new(target),
                    tag: Some(tag),
                    param: cb.params.into_iter().next(),
                    body: Box::new(body),
                },
                caps,
            })
        }
        _ => Err(UnsupportedEffect::new(format!(
            "Unsupported Effect error op: Effect.{op}"
        ))),
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Effect.gen Statement Analysis (with SequenceExpression + ANF inline yield* hoisting)
// ──────────────────────────────────────────────────────────────────────────────

struct YieldDetector {
    found: bool,
}

impl<'a> Visit<'a> for YieldDetector {
    fn visit_function(&mut self, _f: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {}
    fn visit_arrow_function_expression(
        &mut self,
        _a: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
    fn visit_yield_expression(&mut self, _y: &YieldExpression<'a>) {
        self.found = true;
    }
}

fn contains_yield_expr(expr: &Expression<'_>) -> bool {
    let mut d = YieldDetector { found: false };
    d.visit_expression(expr);
    d.found
}

fn contains_yield_stmt(stmt: &Statement<'_>) -> bool {
    let mut d = YieldDetector { found: false };
    d.visit_statement(stmt);
    d.found
}

fn as_yield_star<'b, 'a>(expr: &'b Expression<'a>) -> Option<&'b Expression<'a>> {
    let Expression::YieldExpression(y) = unwrap_parens(expr) else {
        return None;
    };
    if y.delegate {
        y.argument.as_ref()
    } else {
        None
    }
}

fn analyze_gen_call<'b, 'a>(
    call: &'b CallExpression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if call.arguments.len() != 1 {
        return Err(UnsupportedEffect::new(
            "Effect.gen with self/this arg not supported",
        ));
    }
    let Expression::FunctionExpression(gen_fn) = unwrap_parens(arg_expr(call, 0)?) else {
        return Err(UnsupportedEffect::new(
            "Effect.gen expects a generator function* () { ... }",
        ));
    };
    if !gen_fn.generator {
        return Err(UnsupportedEffect::new("Effect.gen expects function*"));
    }
    let body = gen_fn
        .body
        .as_ref()
        .ok_or_else(|| UnsupportedEffect::new("Effect.gen missing body"))?;
    let mut next_shadowed = extend_shadowed_params(&gen_fn.params, shadowed);
    if let Some(id) = &gen_fn.id {
        next_shadowed.insert(id.name.as_str().to_string());
    }
    analyze_gen_body(&body.statements, env, cg, &next_shadowed, local_svc_vars, extra)
}

struct LexicalBindingLeakScanner {
    found: bool,
}

impl<'a> Visit<'a> for LexicalBindingLeakScanner {
    fn visit_function(
        &mut self,
        _func: &oxc_ast::ast::Function<'a>,
        _flags: oxc_syntax::scope::ScopeFlags,
    ) {
        // Nested non-arrow functions bind their own `this` / `arguments` / `new.target`.
    }

    fn visit_this_expression(&mut self, _t: &oxc_ast::ast::ThisExpression) {
        self.found = true;
    }

    fn visit_super(&mut self, _s: &oxc_ast::ast::Super) {
        self.found = true;
    }

    fn visit_new_target(&mut self, _nt: &oxc_ast::ast::NewTarget) {
        self.found = true;
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name.as_str() == "arguments" {
            self.found = true;
        }
    }
}

fn gen_body_uses_lexical_this_or_arguments(stmts: &[Statement<'_>]) -> bool {
    let mut scanner = LexicalBindingLeakScanner { found: false };
    for stmt in stmts {
        scanner.visit_statement(stmt);
        if scanner.found {
            return true;
        }
    }
    false
}

pub fn analyze_gen_body<'b, 'a>(
    stmts: &'b [Statement<'a>],
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    outer_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
) -> Result<EffectIr, UnsupportedEffect> {
    if gen_body_uses_lexical_this_or_arguments(stmts) {
        return Err(UnsupportedEffect::new(
            "Effect.gen references lexical this/arguments/new.target",
        ));
    }
    let mut local_svc_vars = outer_svc_vars.clone();
    let (steps, caps) =
        analyze_gen_stmts(stmts, env, cg, shadowed, &mut local_svc_vars, extra)?;
    Ok(EffectIr {
        kind: EffectKind::Gen { steps },
        caps,
    })
}

fn hoist_inline_yields<'b, 'a>(
    root: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
    out_steps: &mut Vec<GenStep>,
) -> Result<(String, EffectCaps), UnsupportedEffect> {
    let mut nodes: Vec<(Span, &'b Expression<'a>)> = Vec::new();
    let mut saw_impure_prefix = false;
    collect_inline_yields_rec(root, false, &mut saw_impure_prefix, &mut nodes)?;
    if nodes.is_empty() {
        return Ok((env.slice(root.span()).to_string(), EffectCaps::pure()));
    }

    let base_start = root.span().start as usize;
    let full_text = env.slice(root.span());
    let mut caps = EffectCaps::pure();
    let mut reps: Vec<(usize, usize, String)> = Vec::with_capacity(nodes.len());

    for (span, inner) in nodes {
        let eff_ir = analyze_effect_expr(inner, env, cg, shadowed, local_svc_vars, extra)?;
        caps = caps.merge(&eff_ir.caps);
        let id = env.anf_counter;
        env.anf_counter += 1;
        let tmp = format!("__ak_anf{id}");
        out_steps.push(GenStep::YieldBind {
            decl_kind: DeclKind::Const,
            pattern: tmp.clone(),
            effect: eff_ir,
        });
        reps.push((span.start as usize - base_start, span.end as usize - base_start, tmp));
    }

    reps.sort_by_key(|r| r.0);
    let mut rebuilt = String::new();
    let mut cursor = 0;
    for (s, e, name) in reps {
        rebuilt.push_str(&full_text[cursor..s]);
        rebuilt.push_str(&name);
        cursor = e;
    }
    rebuilt.push_str(&full_text[cursor..]);
    Ok((rebuilt, caps))
}

/// True when an expression evaluated before a hoisted inline `yield*` cannot have
/// observable side effects or observe mutations performed by the yielded Effect.
fn is_pure_hoist_prefix_expr(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::UnaryExpression(u) => {
            matches!(
                u.operator,
                UnaryOperator::LogicalNot
                    | UnaryOperator::Void
                    | UnaryOperator::UnaryPlus
                    | UnaryOperator::UnaryNegation
                    | UnaryOperator::BitwiseNot
            ) && is_pure_hoist_prefix_expr(&u.argument)
        }
        Expression::ArrayExpression(a) => a
            .elements
            .iter()
            .all(|el| el.as_expression().is_some_and(is_pure_hoist_prefix_expr)),
        Expression::ObjectExpression(o) => o.properties.iter().all(|pk| match pk {
            ObjectPropertyKind::ObjectProperty(p) => {
                !p.key.is_expression() && is_pure_hoist_prefix_expr(&p.value)
            }
            ObjectPropertyKind::SpreadProperty(_) | ObjectPropertyKind::MethodProperty(_) => false,
        }),
        _ => false,
    }
}

fn collect_inline_yields_rec<'b, 'a>(
    expr: &'b Expression<'a>,
    conditional: bool,
    saw_impure_prefix: &mut bool,
    out: &mut Vec<(Span, &'b Expression<'a>)>,
) -> Result<(), UnsupportedEffect> {
    if !contains_yield_expr(expr) {
        if !is_pure_hoist_prefix_expr(expr) {
            *saw_impure_prefix = true;
        }
        return Ok(());
    }
    match expr {
        Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_) => Ok(()),
        Expression::YieldExpression(y) => {
            let Some(inner) = y.argument.as_ref() else {
                return Err(UnsupportedEffect::new("Bare yield inside expression"));
            };
            if conditional || !y.delegate {
                return Err(UnsupportedEffect::new(
                    "Conditional or non-delegating yield inside expression unsupported",
                ));
            }
            if *saw_impure_prefix {
                return Err(UnsupportedEffect::new(
                    "Cannot hoist inline yield* past preceding observable expression",
                ));
            }
            if contains_yield_expr(inner) {
                return Err(UnsupportedEffect::new(
                    "Nested yield* inside yield* argument unsupported",
                ));
            }
            out.push((y.span, inner));
            Ok(())
        }
        Expression::ParenthesizedExpression(p) => {
            collect_inline_yields_rec(&p.expression, conditional, saw_impure_prefix, out)
        }
        Expression::ConditionalExpression(c) => {
            collect_inline_yields_rec(&c.test, conditional, saw_impure_prefix, out)?;
            collect_inline_yields_rec(&c.consequent, true, saw_impure_prefix, out)?;
            collect_inline_yields_rec(&c.alternate, true, saw_impure_prefix, out)
        }
        Expression::LogicalExpression(l) => {
            collect_inline_yields_rec(&l.left, conditional, saw_impure_prefix, out)?;
            let rhs_cond = conditional
                || matches!(
                    l.operator,
                    LogicalOperator::And | LogicalOperator::Or | LogicalOperator::Coalesce
                );
            collect_inline_yields_rec(&l.right, rhs_cond, saw_impure_prefix, out)
        }
        Expression::BinaryExpression(b) => {
            collect_inline_yields_rec(&b.left, conditional, saw_impure_prefix, out)?;
            collect_inline_yields_rec(&b.right, conditional, saw_impure_prefix, out)
        }
        Expression::UnaryExpression(u) => {
            collect_inline_yields_rec(&u.argument, conditional, saw_impure_prefix, out)
        }
        Expression::CallExpression(c) => {
            collect_inline_yields_rec(&c.callee, conditional, saw_impure_prefix, out)?;
            for a in &c.arguments {
                if let Some(e) = a.as_expression() {
                    collect_inline_yields_rec(e, conditional, saw_impure_prefix, out)?;
                } else {
                    *saw_impure_prefix = true;
                }
            }
            Ok(())
        }
        Expression::NewExpression(n) => {
            collect_inline_yields_rec(&n.callee, conditional, saw_impure_prefix, out)?;
            for a in &n.arguments {
                if let Some(e) = a.as_expression() {
                    collect_inline_yields_rec(e, conditional, saw_impure_prefix, out)?;
                } else {
                    *saw_impure_prefix = true;
                }
            }
            Ok(())
        }
        Expression::StaticMemberExpression(m) => {
            collect_inline_yields_rec(&m.object, conditional, saw_impure_prefix, out)
        }
        Expression::ComputedMemberExpression(m) => {
            collect_inline_yields_rec(&m.object, conditional, saw_impure_prefix, out)?;
            collect_inline_yields_rec(&m.expression, conditional, saw_impure_prefix, out)
        }
        Expression::ObjectExpression(o) => {
            for pk in &o.properties {
                match pk {
                    ObjectPropertyKind::ObjectProperty(p) => {
                        if let Some(ke) = p.key.as_expression() {
                            collect_inline_yields_rec(ke, conditional, saw_impure_prefix, out)?;
                        }
                        collect_inline_yields_rec(&p.value, conditional, saw_impure_prefix, out)?;
                    }
                    ObjectPropertyKind::SpreadProperty(s) => {
                        collect_inline_yields_rec(&s.argument, conditional, saw_impure_prefix, out)?;
                        // Spread copies enumerable props before subsequent properties evaluate.
                        *saw_impure_prefix = true;
                    }
                    ObjectPropertyKind::MethodProperty(_) => {}
                }
            }
            Ok(())
        }
        Expression::ArrayExpression(a) => {
            for el in &a.elements {
                if let Some(e) = el.as_expression() {
                    collect_inline_yields_rec(e, conditional, saw_impure_prefix, out)?;
                } else {
                    *saw_impure_prefix = true;
                }
            }
            Ok(())
        }
        Expression::TemplateLiteral(t) => {
            for e in &t.expressions {
                collect_inline_yields_rec(e, conditional, saw_impure_prefix, out)?;
            }
            Ok(())
        }
        Expression::SequenceExpression(s) => {
            for e in &s.expressions {
                collect_inline_yields_rec(e, conditional, saw_impure_prefix, out)?;
            }
            Ok(())
        }
        Expression::AssignmentExpression(a) => {
            // Simple identifier assignment (`x = yield* e` or `sum += yield* e`):
            // member/destructuring LHS evaluates target references before RHS, so mark impure.
            match &a.left {
                oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(_) => {
                    if a.operator != oxc_ast::ast::AssignmentOperator::Assign {
                        // Compound assignment reads LHS before evaluating RHS; safe only when
                        // RHS is a pure Effect.succeed/literal that cannot mutate LHS.
                        if let Expression::YieldExpression(y) = unwrap_parens(&a.right) {
                            if let Some(arg) = &y.argument
                                && !is_simple_succeed_expr(arg)
                            {
                                *saw_impure_prefix = true;
                            }
                        } else {
                            *saw_impure_prefix = true;
                        }
                    }
                }
                _ => {
                    *saw_impure_prefix = true;
                }
            }
            collect_inline_yields_rec(&a.right, conditional, saw_impure_prefix, out)
        }
        _ => Err(UnsupportedEffect::new(
            "Unsupported inline yield* inside expression",
        )),
    }
}

fn is_simple_succeed_expr(expr: &Expression<'_>) -> bool {
    let Expression::CallExpression(call) = unwrap_parens(expr) else {
        return false;
    };
    let Expression::StaticMemberExpression(me) = unwrap_parens(&call.callee) else {
        return false;
    };
    me.property.name.as_str() == "succeed"
        && call.arguments.len() == 1
        && call.arguments[0].as_expression().is_some_and(|e| !expr_has_call_or_assign(e))
}

fn expr_has_call_or_assign(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::Identifier(_) => false,
        Expression::BinaryExpression(b) => {
            expr_has_call_or_assign(&b.left) || expr_has_call_or_assign(&b.right)
        }
        Expression::UnaryExpression(u) => expr_has_call_or_assign(&u.argument),
        _ => true,
    }
}

fn analyze_gen_stmts<'b, 'a>(
    stmts: &'b [Statement<'a>],
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &mut FxHashMap<String, String>,
    outer_extra: &AnalyzeExtra,
) -> Result<(Vec<GenStep>, EffectCaps), UnsupportedEffect> {
    let mut steps = Vec::new();
    let mut caps = EffectCaps::pure();
    let mut extra = outer_extra.clone();

    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(vd) => {
                let c = analyze_gen_var_stmt(
                    vd,
                    env,
                    cg,
                    shadowed,
                    local_svc_vars,
                    &mut extra,
                    &mut steps,
                )?;
                caps = caps.merge(&c);
            }
            Statement::ExpressionStatement(es) => {
                let c = analyze_gen_expr_step(
                    &es.expression,
                    env,
                    cg,
                    shadowed,
                    local_svc_vars,
                    &extra,
                    &mut steps,
                )?;
                caps = caps.merge(&c);
            }
            Statement::ReturnStatement(ret) => {
                let c = analyze_gen_return_stmt(
                    ret.argument.as_ref(),
                    env,
                    cg,
                    shadowed,
                    local_svc_vars,
                    &extra,
                    &mut steps,
                )?;
                caps = caps.merge(&c);
            }
            Statement::IfStatement(ifs) => {
                let c = analyze_gen_if_stmt(
                    ifs,
                    env,
                    cg,
                    shadowed,
                    local_svc_vars,
                    &extra,
                    &mut steps,
                )?;
                caps = caps.merge(&c);
            }
            Statement::ForStatement(_)
            | Statement::ForOfStatement(_)
            | Statement::ForInStatement(_)
            | Statement::WhileStatement(_) => {
                let c = analyze_gen_loop_stmt(
                    stmt,
                    env,
                    cg,
                    shadowed,
                    local_svc_vars,
                    &extra,
                    &mut steps,
                )?;
                caps = caps.merge(&c);
            }
            Statement::TryStatement(ts) => {
                let c = analyze_gen_try_stmt(
                    ts,
                    env,
                    cg,
                    shadowed,
                    local_svc_vars,
                    &extra,
                    &mut steps,
                )?;
                caps = caps.merge(&c);
            }
            Statement::BlockStatement(blk) => {
                let blk_shadowed = extend_shadowed_stmts(&blk.body, shadowed);
                let mut inner_svcs = local_svc_vars.clone();
                let (b_steps, b_caps) = analyze_gen_stmts(
                    &blk.body,
                    env,
                    cg,
                    &blk_shadowed,
                    &mut inner_svcs,
                    &extra,
                )?;
                caps = caps.merge(&b_caps);
                steps.extend(b_steps);
            }
            _ => {
                if contains_yield_stmt(stmt) {
                    return Err(UnsupportedEffect::new(
                        "Unsupported yield* inside statement in Effect.gen",
                    ));
                }
                steps.push(GenStep::RawStmt {
                    code: env.slice(stmt.span()).to_string(),
                });
            }
        }
    }
    Ok((steps, caps))
}

fn analyze_gen_var_stmt<'b, 'a>(
    vd: &'b VariableDeclaration<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &mut FxHashMap<String, String>,
    extra: &mut AnalyzeExtra,
    steps: &mut Vec<GenStep>,
) -> Result<EffectCaps, UnsupportedEffect> {
    let decl_kind = match vd.kind {
        VariableDeclarationKind::Const => DeclKind::Const,
        VariableDeclarationKind::Let => DeclKind::Let,
        _ => DeclKind::Var,
    };
    let has_any_yield = vd
        .declarations
        .iter()
        .any(|d| d.init.as_ref().is_some_and(|e| contains_yield_expr(e)));

    if !has_any_yield {
        // Check for gen-local Effect thunk / Effect-returning arrow (even in minified multi-decl `let`)
        if vd.declarations.len() == 1 && matches!(decl_kind, DeclKind::Const | DeclKind::Let) {
            if let Some(step) =
                try_analyze_gen_local_thunk(&vd.declarations[0], env, cg, shadowed, local_svc_vars, extra)
            {
                steps.push(step);
                return Ok(EffectCaps::pure());
            }
        }
        steps.push(GenStep::RawStmt {
            code: env.slice(vd.span).to_string(),
        });
        return Ok(EffectCaps::pure());
    }

    let mut caps = EffectCaps::pure();
    for decl in &vd.declarations {
        let Some(init) = &decl.init else {
            steps.push(GenStep::RawStmt {
                code: format!("{} {};", decl_kind.as_str(), env.slice(decl.id.span())),
            });
            continue;
        };
        if let Some(y_expr) = as_yield_star(init) {
            let eff_ir = analyze_effect_expr(y_expr, env, cg, shadowed, local_svc_vars, extra)?;
            caps = caps.merge(&eff_ir.caps);
            if let EffectKind::Service { ref tag } = eff_ir.kind {
                if let BindingPattern::BindingIdentifier(id) = &decl.id {
                    local_svc_vars.insert(id.name.as_str().to_string(), tag.clone());
                }
            }
            steps.push(GenStep::YieldBind {
                decl_kind,
                pattern: env.slice(decl.id.span()).to_string(),
                effect: eff_ir,
            });
        } else if contains_yield_expr(init) {
            let (rewritten, hc) =
                hoist_inline_yields(init, env, cg, shadowed, local_svc_vars, extra, steps)?;
            caps = caps.merge(&hc);
            steps.push(GenStep::RawStmt {
                code: format!(
                    "{} {} = {rewritten};",
                    decl_kind.as_str(),
                    env.slice(decl.id.span())
                ),
            });
        } else {
            // Even in a multi-declarator `let` where another declarator has `yield*`,
            // check if this non-yielding declarator is a local Effect thunk!
            if let Some(step) =
                try_analyze_gen_local_thunk(decl, env, cg, shadowed, local_svc_vars, extra)
            {
                steps.push(step);
            } else {
                steps.push(GenStep::RawStmt {
                    code: format!(
                        "{} {} = {};",
                        decl_kind.as_str(),
                        env.slice(decl.id.span()),
                        env.slice(init.span())
                    ),
                });
            }
        }
    }
    Ok(caps)
}

fn try_analyze_gen_local_thunk<'b, 'a>(
    decl: &'b oxc_ast::ast::VariableDeclarator<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &mut AnalyzeExtra,
) -> Option<GenStep> {
    let BindingPattern::BindingIdentifier(id) = &decl.id else {
        return None;
    };
    let init = decl.init.as_ref()?;
    let local_name = id.name.as_str();
    let mut sub_extra = extra.clone();
    sub_extra.disallow_self_name = Some(local_name.to_string());

    // Case A: local Effect-returning arrow/function
    if let Some(cb) = extract_callback_expr(init, 16, env, shadowed) {
        if let Ok(fn_ir) = analyze_effect_expr(
            cb.body_expr,
            env,
            cg,
            &cb.shadowed,
            local_svc_vars,
            &sub_extra,
        ) {
            let cid = env.anf_counter;
            env.anf_counter += 1;
            let var_name = format!("__ak_lt_{local_name}_{cid}");
            extra.local_compiled.insert(
                local_name.to_string(),
                LocalCompiledBinding {
                    var_name: var_name.clone(),
                    is_thunk: false,
                    caps: fn_ir.caps.clone(),
                },
            );
            return Some(GenStep::LocalThunk {
                var_name,
                params: cb.params,
                effect: fn_ir,
            });
        }
    }

    // Case B: local lazy Effect thunk (`const step = Effect.succeed(10).pipe(...)`)
    if let Ok(eff_ir) = analyze_effect_expr(init, env, cg, shadowed, local_svc_vars, &sub_extra) {
        let cid = env.anf_counter;
        env.anf_counter += 1;
        let var_name = format!("__ak_lt_{local_name}_{cid}");
        extra.local_compiled.insert(
            local_name.to_string(),
            LocalCompiledBinding {
                var_name: var_name.clone(),
                is_thunk: true,
                caps: eff_ir.caps.clone(),
            },
        );
        return Some(GenStep::LocalThunk {
            var_name,
            params: Vec::new(),
            effect: eff_ir,
        });
    }
    None
}

fn analyze_gen_expr_step<'b, 'a>(
    expr: &'b Expression<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
    steps: &mut Vec<GenStep>,
) -> Result<EffectCaps, UnsupportedEffect> {
    let u = unwrap_parens(expr);
    // Unpack esbuild-minified SequenceExpression: `yield* a, yield* b;`
    if let Expression::SequenceExpression(seq) = u {
        let mut caps = EffectCaps::pure();
        for sub in &seq.expressions {
            let c = analyze_gen_expr_step(sub, env, cg, shadowed, local_svc_vars, extra, steps)?;
            caps = caps.merge(&c);
        }
        return Ok(caps);
    }
    if let Some(y_direct) = as_yield_star(u) {
        let eff_ir = analyze_effect_expr(y_direct, env, cg, shadowed, local_svc_vars, extra)?;
        let caps = eff_ir.caps.clone();
        steps.push(GenStep::YieldExpr { effect: eff_ir });
        return Ok(caps);
    }
    if let Expression::AssignmentExpression(assign) = u {
        if is_supported_assign_op(assign.operator) {
            if let Some(y_rhs) = as_yield_star(&assign.right) {
                let eff_ir =
                    analyze_effect_expr(y_rhs, env, cg, shadowed, local_svc_vars, extra)?;
                let caps = eff_ir.caps.clone();
                steps.push(GenStep::YieldAssign {
                    target: env.slice(assign.left.span()).to_string(),
                    op: assign.operator.as_str().to_string(),
                    effect: eff_ir,
                });
                return Ok(caps);
            }
        }
    }
    // Minified esbuild conditional expression containing yield*: `cond ? yield* a : yield* b`
    if let Expression::ConditionalExpression(cond) = u {
        if contains_yield_expr(&cond.consequent) || contains_yield_expr(&cond.alternate) {
            let (test_expr, mut caps) = if contains_yield_expr(&cond.test) {
                hoist_inline_yields(&cond.test, env, cg, shadowed, local_svc_vars, extra, steps)?
            } else {
                (env.slice(cond.test.span()).to_string(), EffectCaps::pure())
            };
            let mut then_steps = Vec::new();
            let tc = analyze_gen_expr_step(
                &cond.consequent,
                env,
                cg,
                shadowed,
                local_svc_vars,
                extra,
                &mut then_steps,
            )?;
            let mut else_steps = Vec::new();
            let ec = analyze_gen_expr_step(
                &cond.alternate,
                env,
                cg,
                shadowed,
                local_svc_vars,
                extra,
                &mut else_steps,
            )?;
            caps = caps.merge(&tc).merge(&ec);
            steps.push(GenStep::If {
                cond: test_expr,
                then_steps,
                else_steps: Some(else_steps),
            });
            return Ok(caps);
        }
    }
    // Minified esbuild short-circuit `if (a) yield* b;` -> `a && (yield* b)` / `a || (yield* b)`
    if let Expression::LogicalExpression(log) = u {
        if matches!(log.operator, LogicalOperator::And | LogicalOperator::Or)
            && contains_yield_expr(&log.right)
        {
            let (left_expr, mut caps) = if contains_yield_expr(&log.left) {
                hoist_inline_yields(&log.left, env, cg, shadowed, local_svc_vars, extra, steps)?
            } else {
                (env.slice(log.left.span()).to_string(), EffectCaps::pure())
            };
            let test_expr = if matches!(log.operator, LogicalOperator::And) {
                left_expr
            } else {
                format!("!({left_expr})")
            };
            let mut then_steps = Vec::new();
            let tc = analyze_gen_expr_step(
                &log.right,
                env,
                cg,
                shadowed,
                local_svc_vars,
                extra,
                &mut then_steps,
            )?;
            caps = caps.merge(&tc);
            steps.push(GenStep::If {
                cond: test_expr,
                then_steps,
                else_steps: None,
            });
            return Ok(caps);
        }
    }
    if contains_yield_expr(u) {
        let (rewritten, hc) =
            hoist_inline_yields(u, env, cg, shadowed, local_svc_vars, extra, steps)?;
        steps.push(GenStep::RawStmt {
            code: format!("{rewritten};"),
        });
        return Ok(hc);
    }
    steps.push(GenStep::RawStmt {
        code: format!("{};", env.slice(u.span())),
    });
    Ok(EffectCaps::pure())
}

fn is_supported_assign_op(op: AssignmentOperator) -> bool {
    matches!(
        op,
        AssignmentOperator::Assign
            | AssignmentOperator::Addition
            | AssignmentOperator::Subtraction
            | AssignmentOperator::Multiplication
            | AssignmentOperator::Division
            | AssignmentOperator::Remainder
    )
}

fn analyze_gen_return_stmt<'b, 'a>(
    arg: Option<&'b Expression<'a>>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
    steps: &mut Vec<GenStep>,
) -> Result<EffectCaps, UnsupportedEffect> {
    let Some(expr) = arg else {
        steps.push(GenStep::ReturnExpr { expr: None });
        return Ok(EffectCaps::pure());
    };
    let u = unwrap_parens(expr);

    // Minified esbuild sequence return: `return yield* a, { ... };`
    if let Expression::SequenceExpression(seq) = u {
        if let Some((last, init)) = seq.expressions.split_last() {
            let mut caps = EffectCaps::pure();
            for pre in init {
                let c =
                    analyze_gen_expr_step(pre, env, cg, shadowed, local_svc_vars, extra, steps)?;
                caps = caps.merge(&c);
            }
            let c_last = analyze_gen_return_stmt(
                Some(last),
                env,
                cg,
                shadowed,
                local_svc_vars,
                extra,
                steps,
            )?;
            return Ok(caps.merge(&c_last));
        }
    }

    if let Some(y_ret) = as_yield_star(u) {
        let eff_ir = analyze_effect_expr(y_ret, env, cg, shadowed, local_svc_vars, extra)?;
        let caps = eff_ir.caps.clone();
        steps.push(GenStep::YieldReturn { effect: eff_ir });
        return Ok(caps);
    }
    // Minified esbuild ternary return: `return x < 0 ? yield* fail("neg") : x === 0 ? yield* die("zero") : x * 2;`
    if let Expression::ConditionalExpression(cond) = u {
        if contains_yield_expr(&cond.consequent) || contains_yield_expr(&cond.alternate) {
            let (test_expr, mut caps) = if contains_yield_expr(&cond.test) {
                hoist_inline_yields(&cond.test, env, cg, shadowed, local_svc_vars, extra, steps)?
            } else {
                (env.slice(cond.test.span()).to_string(), EffectCaps::pure())
            };
            let mut then_steps = Vec::new();
            let tc = analyze_gen_return_stmt(
                Some(&cond.consequent),
                env,
                cg,
                shadowed,
                local_svc_vars,
                extra,
                &mut then_steps,
            )?;
            let mut else_steps = Vec::new();
            let ec = analyze_gen_return_stmt(
                Some(&cond.alternate),
                env,
                cg,
                shadowed,
                local_svc_vars,
                extra,
                &mut else_steps,
            )?;
            caps = caps.merge(&tc).merge(&ec);
            steps.push(GenStep::If {
                cond: test_expr,
                then_steps,
                else_steps: Some(else_steps),
            });
            return Ok(caps);
        }
    }
    if contains_yield_expr(u) {
        let (rewritten, hc) =
            hoist_inline_yields(u, env, cg, shadowed, local_svc_vars, extra, steps)?;
        steps.push(GenStep::ReturnExpr {
            expr: Some(rewritten),
        });
        return Ok(hc);
    }
    if let Some(ref svc_tag) = extra.service_impl_tag {
        let compiled_obj =
            compile_service_obj_expr(svc_tag, u, env, cg, shadowed, local_svc_vars)?;
        steps.push(GenStep::ReturnExpr {
            expr: Some(compiled_obj),
        });
        return Ok(EffectCaps::pure());
    }
    steps.push(GenStep::ReturnExpr {
        expr: Some(env.slice(u.span()).to_string()),
    });
    Ok(EffectCaps::pure())
}

fn stmt_slice<'b, 'a>(stmt: &'b Statement<'a>) -> &'b [Statement<'a>] {
    match stmt {
        Statement::BlockStatement(b) => &b.body,
        other => std::slice::from_ref(other),
    }
}

fn analyze_gen_if_stmt<'b, 'a>(
    ifs: &'b oxc_ast::ast::IfStatement<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
    steps: &mut Vec<GenStep>,
) -> Result<EffectCaps, UnsupportedEffect> {
    if contains_yield_expr(&ifs.test) {
        return Err(UnsupportedEffect::new(
            "yield* inside if condition not supported",
        ));
    }
    let then_stmts = stmt_slice(&ifs.consequent);
    let then_shadowed = extend_shadowed_stmts(then_stmts, shadowed);
    let mut then_svcs = local_svc_vars.clone();
    let (then_steps, mut caps) =
        analyze_gen_stmts(then_stmts, env, cg, &then_shadowed, &mut then_svcs, extra)?;

    let else_steps = if let Some(alt) = &ifs.alternate {
        let es = stmt_slice(alt);
        let else_shadowed = extend_shadowed_stmts(es, shadowed);
        let mut else_svcs = local_svc_vars.clone();
        let (e_steps, e_caps) =
            analyze_gen_stmts(es, env, cg, &else_shadowed, &mut else_svcs, extra)?;
        caps = caps.merge(&e_caps);
        Some(e_steps)
    } else {
        None
    };

    steps.push(GenStep::If {
        cond: env.slice(ifs.test.span()).to_string(),
        then_steps,
        else_steps,
    });
    Ok(caps)
}

fn analyze_gen_loop_stmt<'b, 'a>(
    stmt: &'b Statement<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
    steps: &mut Vec<GenStep>,
) -> Result<EffectCaps, UnsupportedEffect> {
    let (header_has_yield, body_stmt, loop_shadowed) = match stmt {
        Statement::ForStatement(f) => {
            let hy = f.init.as_ref().is_some_and(|i| match i {
                oxc_ast::ast::ForStatementInit::VariableDeclaration(vd) => vd
                    .declarations
                    .iter()
                    .any(|d| d.init.as_ref().is_some_and(|e| contains_yield_expr(e))),
                _ => i.as_expression().is_some_and(contains_yield_expr),
            }) || f.test.as_ref().is_some_and(contains_yield_expr)
                || f.update.as_ref().is_some_and(contains_yield_expr);
            let mut sh = shadowed.clone();
            if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(vd)) = &f.init {
                for d in &vd.declarations {
                    collect_pattern_names(&d.id, &mut sh);
                }
            }
            (hy, &f.body, sh)
        }
        Statement::ForOfStatement(f) => {
            let mut sh = shadowed.clone();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                for d in &vd.declarations {
                    collect_pattern_names(&d.id, &mut sh);
                }
            }
            (contains_yield_expr(&f.right), &f.body, sh)
        }
        Statement::ForInStatement(f) => {
            let mut sh = shadowed.clone();
            if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(vd) = &f.left {
                for d in &vd.declarations {
                    collect_pattern_names(&d.id, &mut sh);
                }
            }
            (contains_yield_expr(&f.right), &f.body, sh)
        }
        Statement::WhileStatement(w) => (contains_yield_expr(&w.test), &w.body, shadowed.clone()),
        _ => unreachable!(),
    };

    if header_has_yield {
        return Err(UnsupportedEffect::new(
            "yield* inside loop header not supported",
        ));
    }
    let header = env.source[stmt.span().start as usize..body_stmt.span().start as usize]
        .trim()
        .to_string();
    let body_stmts = stmt_slice(body_stmt);
    let body_shadowed = extend_shadowed_stmts(body_stmts, &loop_shadowed);
    let mut body_svcs = local_svc_vars.clone();
    let (body_steps, caps) =
        analyze_gen_stmts(body_stmts, env, cg, &body_shadowed, &mut body_svcs, extra)?;
    steps.push(GenStep::Loop { header, body_steps });
    Ok(caps)
}

fn gen_steps_contain_yield(steps: &[GenStep]) -> bool {
    steps.iter().any(|s| match s {
        GenStep::YieldBind { .. }
        | GenStep::YieldAssign { .. }
        | GenStep::YieldExpr { .. }
        | GenStep::YieldReturn { .. } => true,
        GenStep::If {
            then_steps,
            else_steps,
            ..
        } => {
            gen_steps_contain_yield(then_steps)
                || else_steps
                    .as_ref()
                    .is_some_and(|es| gen_steps_contain_yield(es))
        }
        GenStep::Loop { body_steps, .. } => gen_steps_contain_yield(body_steps),
        GenStep::TryBlock {
            try_steps,
            catch_steps,
            finally_steps,
            ..
        } => {
            gen_steps_contain_yield(try_steps)
                || catch_steps.as_ref().is_some_and(|c| gen_steps_contain_yield(c))
                || finally_steps
                    .as_ref()
                    .is_some_and(|f| gen_steps_contain_yield(f))
        }
        _ => false,
    })
}

fn analyze_gen_try_stmt<'b, 'a>(
    ts: &'b oxc_ast::ast::TryStatement<'a>,
    env: &mut AnalysisEnv<'a>,
    cg: &mut CodegenContext,
    shadowed: &FxHashSet<String>,
    local_svc_vars: &FxHashMap<String, String>,
    extra: &AnalyzeExtra,
    steps: &mut Vec<GenStep>,
) -> Result<EffectCaps, UnsupportedEffect> {
    let try_sh = extend_shadowed_stmts(&ts.block.body, shadowed);
    let mut try_svcs = local_svc_vars.clone();
    let (try_steps, mut caps) =
        analyze_gen_stmts(&ts.block.body, env, cg, &try_sh, &mut try_svcs, extra)?;

    // Audit #17 Round 3: In native `Effect.gen`, a defect thrown inside `yield* Effect.sync(...)`
    // (or any yielded effect) aborts the Effect fiber WITHOUT entering the generator's JS `catch`
    // or `finally` block! Inlining a yielded effect inside a JS `try/catch/finally` would catch
    // defects or run `finally` contrary to native Effect semantics.
    if gen_steps_contain_yield(&try_steps) {
        return Err(UnsupportedEffect::new(
            "try/catch/finally containing yield* requires native Effect.gen fiber suspension",
        ));
    }

    let mut catch_param = None;
    let mut catch_steps = None;
    if let Some(handler) = &ts.handler {
        let mut c_sh = shadowed.clone();
        if let Some(param) = &handler.param {
            catch_param = Some(env.slice(param.pattern.span()).to_string());
            collect_pattern_names(&param.pattern, &mut c_sh);
        }
        let c_sh = extend_shadowed_stmts(&handler.body.body, &c_sh);
        let mut c_svcs = local_svc_vars.clone();
        let (cs, c_caps) =
            analyze_gen_stmts(&handler.body.body, env, cg, &c_sh, &mut c_svcs, extra)?;
        caps = caps.merge(&c_caps);
        catch_steps = Some(cs);
    }

    let mut finally_steps = None;
    if let Some(fin) = &ts.finalizer {
        // Audit #7 D7-9: In native Effect.gen, `yield* Effect.fail(...)` suspends the generator
        // without calling `.return()`, so JS `finally` does NOT run on typed Failure!
        if caps.can_fail {
            return Err(UnsupportedEffect::new(
                "try/finally containing fallible yield* requires native Effect.gen suspension",
            ));
        }
        let f_sh = extend_shadowed_stmts(&fin.body, shadowed);
        let mut f_svcs = local_svc_vars.clone();
        let (fs, f_caps) =
            analyze_gen_stmts(&fin.body, env, cg, &f_sh, &mut f_svcs, extra)?;
        caps = caps.merge(&f_caps);
        finally_steps = Some(fs);
    }

    steps.push(GenStep::TryBlock {
        try_steps,
        catch_param,
        catch_steps,
        finally_steps,
    });
    Ok(caps)
}
