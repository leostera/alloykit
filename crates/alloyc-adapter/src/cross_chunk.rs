pub use crate::provenance::{
    ChunkImportProvenance, DiscoveredSymbol, ExportOrigin, NamespaceOrigin,
};
use crate::provenance::BundleProvenanceIndex;
use alloyc_mir::{get_static_string, unwrap_parens};
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, Expression,
    ImportDeclarationSpecifier, ModuleExportName, Program, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry;
use std::sync::Arc;

/// An ESM export item extracted from a single chunk during Pass 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkExport {
    Local {
        exported_name: String,
        local_name: Option<String>,
        decl_offset: usize,
        stmt_offset: usize,
    },
    ReExport {
        exported_name: String,
        from_chunk: String,
        imported_name: String,
    },
    ReExportAll {
        from_chunk: String,
    },
    ReExportNamespace {
        exported_name: String,
        from_chunk: String,
    },
    DirectOrigin {
        exported_name: String,
        origin: ExportOrigin,
    },
}

/// A relative cross-chunk ESM import extracted from a single chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkImport {
    Named {
        from_chunk: String,
        imported_name: String,
        local_name: String,
    },
    Namespace {
        from_chunk: String,
        local_name: String,
    },
    SideEffect {
        from_chunk: String,
    },
}

/// Export/import summary extracted from one JS chunk in Pass 1.
#[derive(Debug, Clone, Default)]
pub struct ChunkModuleInfo {
    pub chunk_path: String,
    pub exports: Vec<ChunkExport>,
    pub imports: Vec<ChunkImport>,
    pub dynamic_import_targets: Vec<String>,
    pub has_dynamic_unknown_import: bool,
    pub direct_origins: FxHashMap<String, ExportOrigin>,
}

/// Lightweight Pass 3 usage snapshot extracted from a post-compilation chunk AST.
#[derive(Debug, Clone, Default)]
pub struct ChunkUsageSnapshot {
    /// `(target_chunk, exported_name)` pairs actively imported or re-exported by this chunk.
    pub imported_names: Vec<(String, String)>,
    /// Target chunks imported via namespace (`import * as`), `export *`, or dynamic `import(...)`.
    pub namespace_or_star_targets: Vec<String>,
    /// `true` if this chunk contains a dynamic `import(non_literal)` expression.
    pub has_dynamic_unknown_import: bool,
    /// Surviving exported names declared by this chunk.
    pub exported_names: FxHashSet<String>,
}

/// Normalize a relative chunk path to clean POSIX form (no leading `./`, `/` separators).
pub fn normalize_chunk_path(path: &str) -> String {
    let slash = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in slash.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Resolve an ESM import/export specifier relative to `from_chunk` (POSIX relative path).
/// Returns `None` for bare package specifiers (e.g. `"zod"`, `"@trpc/server"`, `"node:fs"`).
pub fn resolve_relative_specifier(from_chunk: &str, specifier: &str) -> Option<String> {
    // Audit #17 (`cross_chunk.rs`): strip URL query/hash suffixes (`import("./lazy.js?v=1")`)
    // so relative chunk resolution finds the actual chunk on disk.
    let clean = specifier.split(['?', '#']).next().unwrap_or(specifier);
    if clean.starts_with("./") || clean.starts_with("../") {
        let base_dir = match from_chunk.rfind('/') {
            Some(idx) => &from_chunk[..idx],
            None => "",
        };
        let combined = if base_dir.is_empty() {
            clean.to_string()
        } else {
            format!("{base_dir}/{clean}")
        };
        return Some(normalize_chunk_path(&combined));
    }
    if let Some(stripped) = clean.strip_prefix('/') {
        return Some(normalize_chunk_path(stripped));
    }
    None
}

/// Extract the root npm package name from a bare ESM specifier (e.g. `"zod/v4"` -> `"zod"`,
/// `"@hono/zod-validator"` -> `"@hono/zod-validator"`). Returns `None` for relative or URL
/// / protocol specifiers (`./x`, `node:fs`, `https://...`).
pub fn extract_package_from_bare_specifier(specifier: &str) -> Option<String> {
    if specifier.is_empty()
        || specifier.starts_with('.')
        || specifier.starts_with('/')
        || specifier.contains(':')
    {
        return None;
    }
    let mut parts = specifier.split('/');
    let first = parts.next()?;
    if first.starts_with('@') {
        let second = parts.next()?;
        Some(format!("{first}/{second}"))
    } else {
        Some(first.to_string())
    }
}

pub fn module_export_name_str<'a>(name: &'a ModuleExportName<'a>) -> Option<&'a str> {
    match name {
        ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
        ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
        ModuleExportName::StringLiteral(s) => s.value.as_str(),
    }
}

struct DynamicImportScanner<'a> {
    from_chunk: &'a str,
    targets: Vec<String>,
    has_unknown: bool,
}

impl<'a> Visit<'a> for DynamicImportScanner<'_> {
    fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
        if let Some(spec) = get_static_string(&it.source) {
            if let Some(target) = resolve_relative_specifier(self.from_chunk, &spec) {
                self.targets.push(target);
            }
        } else {
            self.has_unknown = true;
        }
        walk::walk_import_expression(self, it);
    }
}

struct LocalDeclInfo {
    id_offset: usize,
    stmt_offset: usize,
}

fn is_real_package(pkg: &str) -> bool {
    !pkg.is_empty() && pkg != "<user>" && pkg != "<unmapped>" && pkg != "<unknown>"
}

fn collect_binding_offsets(
    pat: &BindingPattern<'_>,
    stmt_offset: usize,
    out: &mut FxHashMap<String, LocalDeclInfo>,
) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(
                id.name.as_str().to_string(),
                LocalDeclInfo {
                    id_offset: id.span.start as usize,
                    stmt_offset,
                },
            );
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_offsets(&prop.value, stmt_offset, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_offsets(&rest.argument, stmt_offset, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    collect_binding_offsets(bp, stmt_offset, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_binding_offsets(&rest.argument, stmt_offset, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_offsets(&assign.left, stmt_offset, out);
        }
    }
}

fn collect_decl_offsets_and_aliases(
    program: &Program<'_>,
) -> (FxHashMap<String, LocalDeclInfo>, FxHashMap<String, String>) {
    let mut decls = FxHashMap::default();
    let mut aliases = FxHashMap::default();
    for stmt in &program.body {
        let stmt_offset = stmt.span().start as usize;
        match stmt {
            Statement::VariableDeclaration(vd) => {
                for d in &vd.declarations {
                    collect_binding_offsets(&d.id, stmt_offset, &mut decls);
                    if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init)
                        && let Expression::Identifier(rhs) = unwrap_parens(init)
                    {
                        aliases.insert(lhs.name.as_str().to_string(), rhs.name.as_str().to_string());
                    }
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    decls.insert(
                        id.name.as_str().to_string(),
                        LocalDeclInfo {
                            id_offset: id.span.start as usize,
                            stmt_offset,
                        },
                    );
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    decls.insert(
                        id.name.as_str().to_string(),
                        LocalDeclInfo {
                            id_offset: id.span.start as usize,
                            stmt_offset,
                        },
                    );
                }
            }
            Statement::ExportDeclaration(exp) => {
                record_exported_decl_offsets(&exp.declaration, stmt_offset, &mut decls, &mut aliases);
            }
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        decls.insert(
                            id.name.as_str().to_string(),
                            LocalDeclInfo {
                                id_offset: id.span.start as usize,
                                stmt_offset,
                            },
                        );
                    }
                }
                ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        decls.insert(
                            id.name.as_str().to_string(),
                            LocalDeclInfo {
                                id_offset: id.span.start as usize,
                                stmt_offset,
                            },
                        );
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    (decls, aliases)
}

fn record_exported_decl_offsets(
    decl: &Declaration<'_>,
    stmt_offset: usize,
    decls: &mut FxHashMap<String, LocalDeclInfo>,
    aliases: &mut FxHashMap<String, String>,
) {
    match decl {
        Declaration::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_binding_offsets(&d.id, stmt_offset, decls);
                if let (BindingPattern::BindingIdentifier(lhs), Some(init)) = (&d.id, &d.init)
                    && let Expression::Identifier(rhs) = unwrap_parens(init)
                {
                    aliases.insert(lhs.name.as_str().to_string(), rhs.name.as_str().to_string());
                }
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                decls.insert(
                    id.name.as_str().to_string(),
                    LocalDeclInfo {
                        id_offset: id.span.start as usize,
                        stmt_offset,
                    },
                );
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                decls.insert(
                    id.name.as_str().to_string(),
                    LocalDeclInfo {
                        id_offset: id.span.start as usize,
                        stmt_offset,
                    },
                );
            }
        }
        _ => {}
    }
}

fn follow_alias<'a>(mut name: &'a str, aliases: &'a FxHashMap<String, String>) -> &'a str {
    for _ in 0..4 {
        let Some(next) = aliases.get(name) else {
            break;
        };
        if next == name {
            break;
        }
        name = next.as_str();
    }
    name
}

fn lookup_sourcemap_origin(
    provenance: &BundleProvenanceIndex,
    id_offset: usize,
    stmt_offset: usize,
    local_name: Option<&str>,
) -> Option<ExportOrigin> {
    if !provenance.has_sourcemap() {
        return None;
    }
    let found = provenance
        .lookup_symbol_with_source(id_offset)
        .filter(|(pkg, _, _)| is_real_package(pkg))
        .or_else(|| {
            provenance
                .lookup_symbol_with_source(stmt_offset)
                .filter(|(pkg, _, _)| is_real_package(pkg))
        })?;
    let (pkg, orig_name, src_path) = found;
    let resolved_name = orig_name
        .map(str::to_string)
        .or_else(|| local_name.map(str::to_string));
    let is_namespace = local_name.is_some_and(|n| n.ends_with("_exports"));
    Some(ExportOrigin {
        package: pkg.to_string(),
        original_name: resolved_name,
        source_path: src_path.map(str::to_string),
        is_namespace,
    })
}

/// Extract all ESM exports, relative imports, dynamic imports, and directly resolved export
/// origins for a single chunk during Pass 1.
pub fn extract_chunk_module_info(
    chunk_path: &str,
    program: &Program<'_>,
    provenance: Option<&BundleProvenanceIndex>,
    discovered_symbols: &[DiscoveredSymbol],
) -> ChunkModuleInfo {
    let norm_path = normalize_chunk_path(chunk_path);
    let mut info = ChunkModuleInfo {
        chunk_path: norm_path.clone(),
        ..ChunkModuleInfo::default()
    };

    let (decls, aliases) = collect_decl_offsets_and_aliases(program);
    let mut discovered_map: FxHashMap<&str, &ExportOrigin> = FxHashMap::default();
    for sym in discovered_symbols {
        discovered_map
            .entry(sym.local_name.as_str())
            .or_insert(&sym.origin);
    }

    // Track local bindings introduced by `import` declarations so `import { a } from "./x"; export { a as b }`
    // and `import { object as o } from "zod"; export { o as y }` resolve cleanly!
    let mut imported_rel_named: FxHashMap<String, (String, String)> = FxHashMap::default();
    let mut imported_rel_ns: FxHashMap<String, String> = FxHashMap::default();
    let mut imported_bare_origins: FxHashMap<String, ExportOrigin> = FxHashMap::default();

    for stmt in &program.body {
        if let Statement::ImportDeclaration(imp) = stmt {
            let Some(spec_str) = imp.source.value.as_str() else {
                continue;
            };
            if let Some(target) = resolve_relative_specifier(&norm_path, spec_str) {
                extract_relative_import(
                    imp,
                    target,
                    &mut info.imports,
                    &mut imported_rel_named,
                    &mut imported_rel_ns,
                );
            } else if let Some(pkg) = extract_package_from_bare_specifier(spec_str) {
                extract_bare_import(imp, &pkg, spec_str, &mut imported_bare_origins);
            }
        }
    }

    for stmt in &program.body {
        match stmt {
            Statement::ExportDeclaration(exp) => {
                extract_export_decl(exp, &decls, &mut info.exports);
            }
            Statement::ExportNamedDeclaration(exp) => {
                extract_export_named(
                    exp,
                    &decls,
                    &aliases,
                    &imported_rel_named,
                    &imported_rel_ns,
                    &mut info.exports,
                );
            }
            Statement::ExportFromDeclaration(exp) => {
                extract_export_from(exp, &norm_path, &mut info.exports);
            }
            Statement::ExportDefaultDeclaration(exp) => {
                extract_export_default(
                    exp,
                    &decls,
                    &aliases,
                    &imported_rel_named,
                    &imported_rel_ns,
                    &mut info.exports,
                );
            }
            Statement::ExportAllDeclaration(exp) => {
                extract_export_all(exp, &norm_path, &mut info.exports);
            }
            _ => {}
        }
    }

    // Resolve direct origins for `Local` and `DirectOrigin` exports.
    for exp in &info.exports {
        match exp {
            ChunkExport::DirectOrigin {
                exported_name,
                origin,
            } => {
                info.direct_origins
                    .entry(exported_name.clone())
                    .or_insert_with(|| origin.clone());
            }
            ChunkExport::Local {
                exported_name,
                local_name,
                decl_offset,
                stmt_offset,
            } => {
                let canon_local = local_name
                    .as_deref()
                    .map(|n| follow_alias(n, &aliases));
                let sm_origin = provenance.and_then(|p| {
                    lookup_sourcemap_origin(p, *decl_offset, *stmt_offset, canon_local)
                });
                let disc_origin = canon_local
                    .and_then(|n| discovered_map.get(n).copied())
                    .cloned();
                let bare_origin = canon_local
                    .and_then(|n| imported_bare_origins.get(n))
                    .cloned();

                let merged = match (disc_origin, sm_origin, bare_origin) {
                    (Some(mut d), Some(sm), _) => {
                        if d.source_path.is_none() {
                            d.source_path = sm.source_path;
                        }
                        Some(d)
                    }
                    (Some(mut d), None, _) => {
                        if d.source_path.is_none() {
                            d.source_path = Some(norm_path.clone());
                        }
                        Some(d)
                    }
                    (None, Some(sm), _) => Some(sm),
                    (None, None, Some(b)) => Some(b),
                    (None, None, None) => None,
                };

                if let Some(origin) = merged {
                    info.direct_origins.insert(exported_name.clone(), origin);
                }
            }
            ChunkExport::ReExport { .. }
            | ChunkExport::ReExportAll { .. }
            | ChunkExport::ReExportNamespace { .. } => {}
        }
    }

    let mut dyn_scan = DynamicImportScanner {
        from_chunk: &norm_path,
        targets: Vec::new(),
        has_unknown: false,
    };
    dyn_scan.visit_program(program);
    info.dynamic_import_targets = dyn_scan.targets;
    info.has_dynamic_unknown_import = dyn_scan.has_unknown;

    info
}

fn extract_relative_import(
    imp: &oxc_ast::ast::ImportDeclaration<'_>,
    target: String,
    out: &mut Vec<ChunkImport>,
    rel_named: &mut FxHashMap<String, (String, String)>,
    rel_ns: &mut FxHashMap<String, String>,
) {
    let Some(specs) = &imp.specifiers else {
        out.push(ChunkImport::SideEffect { from_chunk: target });
        return;
    };
    if specs.is_empty() {
        out.push(ChunkImport::SideEffect { from_chunk: target });
        return;
    }
    for spec in specs {
        match spec {
            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                if let Some(imported) = module_export_name_str(&s.imported) {
                    let local = s.local.name.as_str().to_string();
                    rel_named.insert(local.clone(), (target.clone(), imported.to_string()));
                    out.push(ChunkImport::Named {
                        from_chunk: target.clone(),
                        imported_name: imported.to_string(),
                        local_name: local,
                    });
                }
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                let local = s.local.name.as_str().to_string();
                rel_named.insert(local.clone(), (target.clone(), "default".to_string()));
                out.push(ChunkImport::Named {
                    from_chunk: target.clone(),
                    imported_name: "default".to_string(),
                    local_name: local,
                });
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                let local = s.local.name.as_str().to_string();
                rel_ns.insert(local.clone(), target.clone());
                out.push(ChunkImport::Namespace {
                    from_chunk: target.clone(),
                    local_name: local,
                });
            }
        }
    }
}

fn extract_bare_import(
    imp: &oxc_ast::ast::ImportDeclaration<'_>,
    pkg: &str,
    raw_spec: &str,
    out: &mut FxHashMap<String, ExportOrigin>,
) {
    let Some(specs) = &imp.specifiers else {
        return;
    };
    for spec in specs {
        match spec {
            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                if let Some(imported) = module_export_name_str(&s.imported) {
                    out.insert(
                        s.local.name.as_str().to_string(),
                        ExportOrigin {
                            package: pkg.to_string(),
                            original_name: Some(imported.to_string()),
                            source_path: Some(raw_spec.to_string()),
                            is_namespace: false,
                        },
                    );
                }
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                out.insert(
                    s.local.name.as_str().to_string(),
                    ExportOrigin {
                        package: pkg.to_string(),
                        original_name: Some("default".to_string()),
                        source_path: Some(raw_spec.to_string()),
                        is_namespace: false,
                    },
                );
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                out.insert(
                    s.local.name.as_str().to_string(),
                    ExportOrigin {
                        package: pkg.to_string(),
                        original_name: None,
                        source_path: Some(raw_spec.to_string()),
                        is_namespace: true,
                    },
                );
            }
        }
    }
}

fn extract_export_decl(
    exp: &oxc_ast::ast::ExportDeclaration<'_>,
    decls: &FxHashMap<String, LocalDeclInfo>,
    out: &mut Vec<ChunkExport>,
) {
    let stmt_offset = exp.span.start as usize;
    let mut names = Vec::new();
    collect_declaration_binding_names(&exp.declaration, &mut names);
    for name in names {
        let decl_offset = decls.get(&name).map_or(stmt_offset, |d| d.id_offset);
        let s_offset = decls.get(&name).map_or(stmt_offset, |d| d.stmt_offset);
        out.push(ChunkExport::Local {
            exported_name: name.clone(),
            local_name: Some(name),
            decl_offset,
            stmt_offset: s_offset,
        });
    }
}

fn extract_export_from(
    exp: &oxc_ast::ast::ExportFromDeclaration<'_>,
    norm_path: &str,
    out: &mut Vec<ChunkExport>,
) {
    let Some(spec_str) = exp.source.value.as_str() else {
        return;
    };
    if let Some(target) = resolve_relative_specifier(norm_path, spec_str) {
        for spec in &exp.specifiers {
            if let (Some(local), Some(exported)) = (
                module_export_name_str(&spec.local),
                module_export_name_str(&spec.exported),
            ) {
                out.push(ChunkExport::ReExport {
                    exported_name: exported.to_string(),
                    from_chunk: target.clone(),
                    imported_name: local.to_string(),
                });
            }
        }
    } else if let Some(pkg) = extract_package_from_bare_specifier(spec_str) {
        for spec in &exp.specifiers {
            if let (Some(local), Some(exported)) = (
                module_export_name_str(&spec.local),
                module_export_name_str(&spec.exported),
            ) {
                out.push(ChunkExport::DirectOrigin {
                    exported_name: exported.to_string(),
                    origin: ExportOrigin {
                        package: pkg.clone(),
                        original_name: Some(local.to_string()),
                        source_path: Some(spec_str.to_string()),
                        is_namespace: false,
                    },
                });
            }
        }
    }
}

fn extract_export_named(
    exp: &oxc_ast::ast::ExportNamedDeclaration<'_>,
    decls: &FxHashMap<String, LocalDeclInfo>,
    aliases: &FxHashMap<String, String>,
    rel_named: &FxHashMap<String, (String, String)>,
    rel_ns: &FxHashMap<String, String>,
    out: &mut Vec<ChunkExport>,
) {
    let stmt_offset = exp.span.start as usize;
    for spec in &exp.specifiers {
        let (Some(local), Some(exported)) = (
            module_export_name_str(&spec.local),
            module_export_name_str(&spec.exported),
        ) else {
            continue;
        };
        let canon = follow_alias(local, aliases);
        if let Some((from_chunk, imported_name)) = rel_named.get(canon) {
            out.push(ChunkExport::ReExport {
                exported_name: exported.to_string(),
                from_chunk: from_chunk.clone(),
                imported_name: imported_name.clone(),
            });
        } else if let Some(from_chunk) = rel_ns.get(canon) {
            out.push(ChunkExport::ReExportNamespace {
                exported_name: exported.to_string(),
                from_chunk: from_chunk.clone(),
            });
        } else {
            let info = decls.get(canon).or_else(|| decls.get(local));
            let decl_offset = info.map_or(spec.local.span().start as usize, |d| d.id_offset);
            let s_offset = info.map_or(stmt_offset, |d| d.stmt_offset);
            out.push(ChunkExport::Local {
                exported_name: exported.to_string(),
                local_name: Some(canon.to_string()),
                decl_offset,
                stmt_offset: s_offset,
            });
        }
    }
}

fn extract_export_default(
    exp: &oxc_ast::ast::ExportDefaultDeclaration<'_>,
    decls: &FxHashMap<String, LocalDeclInfo>,
    aliases: &FxHashMap<String, String>,
    rel_named: &FxHashMap<String, (String, String)>,
    rel_ns: &FxHashMap<String, String>,
    out: &mut Vec<ChunkExport>,
) {
    let stmt_offset = exp.span.start as usize;
    match &exp.declaration {
        ExportDefaultDeclarationKind::Identifier(id) => {
            let canon = follow_alias(id.name.as_str(), aliases);
            if let Some((from_chunk, imported_name)) = rel_named.get(canon) {
                out.push(ChunkExport::ReExport {
                    exported_name: "default".to_string(),
                    from_chunk: from_chunk.clone(),
                    imported_name: imported_name.clone(),
                });
            } else if let Some(from_chunk) = rel_ns.get(canon) {
                out.push(ChunkExport::ReExportNamespace {
                    exported_name: "default".to_string(),
                    from_chunk: from_chunk.clone(),
                });
            } else {
                let info = decls.get(canon);
                out.push(ChunkExport::Local {
                    exported_name: "default".to_string(),
                    local_name: Some(canon.to_string()),
                    decl_offset: info.map_or(id.span.start as usize, |d| d.id_offset),
                    stmt_offset: info.map_or(stmt_offset, |d| d.stmt_offset),
                });
            }
        }
        ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
            let local_name = f.id.as_ref().map(|i| i.name.as_str().to_string());
            let decl_offset = f
                .id
                .as_ref()
                .map_or(f.span.start as usize, |i| i.span.start as usize);
            out.push(ChunkExport::Local {
                exported_name: "default".to_string(),
                local_name,
                decl_offset,
                stmt_offset,
            });
        }
        ExportDefaultDeclarationKind::ClassDeclaration(c) => {
            let local_name = c.id.as_ref().map(|i| i.name.as_str().to_string());
            let decl_offset = c
                .id
                .as_ref()
                .map_or(c.span.start as usize, |i| i.span.start as usize);
            out.push(ChunkExport::Local {
                exported_name: "default".to_string(),
                local_name,
                decl_offset,
                stmt_offset,
            });
        }
        _ => {
            out.push(ChunkExport::Local {
                exported_name: "default".to_string(),
                local_name: None,
                decl_offset: exp.declaration.span().start as usize,
                stmt_offset,
            });
        }
    }
}

fn extract_export_all(
    exp: &oxc_ast::ast::ExportAllDeclaration<'_>,
    norm_path: &str,
    out: &mut Vec<ChunkExport>,
) {
    let Some(spec_str) = exp.source.value.as_str() else {
        return;
    };
    if let Some(target) = resolve_relative_specifier(norm_path, spec_str) {
        if let Some(exported) = &exp.exported {
            if let Some(name) = module_export_name_str(exported) {
                out.push(ChunkExport::ReExportNamespace {
                    exported_name: name.to_string(),
                    from_chunk: target,
                });
            }
        } else {
            out.push(ChunkExport::ReExportAll { from_chunk: target });
        }
    } else if let Some(pkg) = extract_package_from_bare_specifier(spec_str)
        && let Some(exported) = &exp.exported
        && let Some(name) = module_export_name_str(exported)
    {
        out.push(ChunkExport::DirectOrigin {
            exported_name: name.to_string(),
            origin: ExportOrigin {
                package: pkg,
                original_name: None,
                source_path: Some(spec_str.to_string()),
                is_namespace: true,
            },
        });
    }
}

fn collect_declaration_binding_names(decl: &Declaration<'_>, out: &mut Vec<String>) {
    match decl {
        Declaration::VariableDeclaration(vd) => {
            for d in &vd.declarations {
                collect_pattern_names(&d.id, out);
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.as_str().to_string());
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push(id.name.as_str().to_string());
            }
        }
        _ => {}
    }
}

fn collect_pattern_names(pat: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str().to_string()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_pattern_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(bp) = elem.as_binding_pattern() {
                    collect_pattern_names(bp, out);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => collect_pattern_names(&assign.left, out),
    }
}

/// Return the raw relative import specifiers (e.g. `"./vendor.js"`) in `program` whose
/// resolved target chunk is in `empty_chunks` and which have no remaining import bindings.
pub fn find_bare_empty_import_specifiers(
    chunk_path: &str,
    program: &Program<'_>,
    empty_chunks: &FxHashSet<String>,
) -> FxHashSet<String> {
    let mut specs = FxHashSet::default();
    if empty_chunks.is_empty() {
        return specs;
    }
    let norm_path = normalize_chunk_path(chunk_path);
    for stmt in &program.body {
        let Statement::ImportDeclaration(imp) = stmt else {
            continue;
        };
        let has_bindings = imp.specifiers.as_ref().is_some_and(|s| !s.is_empty());
        if has_bindings {
            continue;
        }
        if let Some(raw) = imp.source.value.as_str()
            && let Some(target) = resolve_relative_specifier(&norm_path, raw)
            && empty_chunks.contains(&target)
        {
            specs.insert(raw.to_string());
        }
    }
    specs
}

/// Scan a post-Pass-2 chunk AST for surviving cross-chunk imports, re-exports, dynamic imports,
/// and exported names (used by Pass 3 dead-export sweeping).
pub fn scan_chunk_import_usage(chunk_path: &str, program: &Program<'_>) -> ChunkUsageSnapshot {
    let norm_path = normalize_chunk_path(chunk_path);
    let mut snap = ChunkUsageSnapshot::default();

    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                let Some(spec_str) = imp.source.value.as_str() else {
                    continue;
                };
                let Some(target) = resolve_relative_specifier(&norm_path, spec_str) else {
                    continue;
                };
                if let Some(specs) = &imp.specifiers {
                    for spec in specs {
                        match spec {
                            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                                if let Some(imported) = module_export_name_str(&s.imported) {
                                    snap.imported_names
                                        .push((target.clone(), imported.to_string()));
                                }
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                                snap.imported_names
                                    .push((target.clone(), "default".to_string()));
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                                snap.namespace_or_star_targets.push(target.clone());
                            }
                        }
                    }
                }
            }
            Statement::ExportDeclaration(exp) => {
                let mut names = Vec::new();
                collect_declaration_binding_names(&exp.declaration, &mut names);
                snap.exported_names.extend(names);
            }
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    if let Some(exported) = module_export_name_str(&spec.exported) {
                        snap.exported_names.insert(exported.to_string());
                    }
                }
            }
            Statement::ExportFromDeclaration(exp) => {
                if let Some(spec_str) = exp.source.value.as_str()
                    && let Some(target) = resolve_relative_specifier(&norm_path, spec_str)
                {
                    for spec in &exp.specifiers {
                        if let Some(local) = module_export_name_str(&spec.local) {
                            snap.imported_names
                                .push((target.clone(), local.to_string()));
                        }
                        if let Some(exported) = module_export_name_str(&spec.exported) {
                            snap.exported_names.insert(exported.to_string());
                        }
                    }
                }
            }
            Statement::ExportDefaultDeclaration(_) => {
                snap.exported_names.insert("default".to_string());
            }
            Statement::ExportAllDeclaration(exp) => {
                if let Some(spec_str) = exp.source.value.as_str()
                    && let Some(target) = resolve_relative_specifier(&norm_path, spec_str)
                {
                    snap.namespace_or_star_targets.push(target);
                }
                if let Some(exported) = &exp.exported
                    && let Some(name) = module_export_name_str(exported)
                {
                    snap.exported_names.insert(name.to_string());
                }
            }
            _ => {}
        }
    }

    let mut dyn_scan = DynamicImportScanner {
        from_chunk: &norm_path,
        targets: Vec::new(),
        has_unknown: false,
    };
    dyn_scan.visit_program(program);
    snap.namespace_or_star_targets.extend(dyn_scan.targets);
    snap.has_dynamic_unknown_import = dyn_scan.has_unknown;

    snap
}

/// Whole-directory Cross-Chunk ESM Export/Import Provenance Graph.
///
/// Built in Pass 1 across all JS chunks in a directory; resolves arbitrary re-export chains
/// (`chunk-a -> chunk-b -> chunk-c`, `export * from`, `export * as ns`, and `import`+`export`
/// relays) to a fixed point, then supplies per-chunk `ChunkImportProvenance` in Pass 2 and
/// original importer tracking in Pass 3 so entry-point public exports are never removed.
#[derive(Debug, Default)]
pub struct CrossChunkGraph {
    chunks: FxHashMap<String, ChunkModuleInfo>,
    export_origins: FxHashMap<String, Arc<FxHashMap<String, ExportOrigin>>>,
    /// Namespace re-exports (`export * as ns from "./vendor.js"`): `(chunk, export_name) -> target_chunk`
    namespace_reexports: FxHashMap<(String, String), String>,
    /// Tracks exports introduced by explicit declarations/re-exports (so `export * from` never
    /// overrides explicit exports, while explicit `export { x }` always overrides `export * from`).
    explicit_exports: FxHashSet<(String, String)>,
    originally_imported_names: FxHashMap<String, FxHashSet<String>>,
    originally_namespace_targets: FxHashSet<String>,
    dynamic_import_targets: FxHashSet<String>,
    has_dynamic_unknown_import: bool,
}

impl CrossChunkGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_chunk(&mut self, info: ChunkModuleInfo) {
        let path = info.chunk_path.clone();
        if !info.direct_origins.is_empty() {
            for k in info.direct_origins.keys() {
                self.explicit_exports.insert((path.clone(), k.clone()));
            }
            Arc::make_mut(self.export_origins.entry(path.clone()).or_default())
                .extend(info.direct_origins.clone());
        }
        for exp in &info.exports {
            match exp {
                ChunkExport::Local { exported_name, .. }
                | ChunkExport::DirectOrigin { exported_name, .. }
                | ChunkExport::ReExport { exported_name, .. }
                | ChunkExport::ReExportNamespace { exported_name, .. } => {
                    self.explicit_exports
                        .insert((path.clone(), exported_name.clone()));
                }
                ChunkExport::ReExportAll { .. } => {}
            }
        }
        self.chunks.insert(path, info);
    }

    /// Resolve all re-export chains across the directory to a fixed point and record the
    /// initial cross-chunk import graph (used in Pass 3 to preserve public entry exports).
    pub fn resolve_all(&mut self) {
        self.record_initial_importers();
        let max_iters = (self.chunks.len() + 2).min(64);
        let chunk_paths: Vec<String> = self.chunks.keys().cloned().collect();

        for _ in 0..max_iters {
            let mut changed = false;
            for path in &chunk_paths {
                let exports = match self.chunks.get(path) {
                    Some(info) => info.exports.clone(),
                    None => continue,
                };
                for exp in &exports {
                    changed |= self.propagate_single_export(path, exp);
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn record_initial_importers(&mut self) {
        self.originally_imported_names.clear();
        self.originally_namespace_targets.clear();
        self.dynamic_import_targets.clear();
        self.has_dynamic_unknown_import = false;

        for info in self.chunks.values() {
            if info.has_dynamic_unknown_import {
                self.has_dynamic_unknown_import = true;
            }
            for target in &info.dynamic_import_targets {
                self.dynamic_import_targets.insert(target.clone());
            }
            for imp in &info.imports {
                match imp {
                    ChunkImport::Named {
                        from_chunk,
                        imported_name,
                        ..
                    } => {
                        self.originally_imported_names
                            .entry(from_chunk.clone())
                            .or_default()
                            .insert(imported_name.clone());
                    }
                    ChunkImport::Namespace { from_chunk, .. } => {
                        self.originally_namespace_targets.insert(from_chunk.clone());
                    }
                    ChunkImport::SideEffect { .. } => {}
                }
            }
            for exp in &info.exports {
                match exp {
                    ChunkExport::ReExport {
                        from_chunk,
                        imported_name,
                        ..
                    } => {
                        self.originally_imported_names
                            .entry(from_chunk.clone())
                            .or_default()
                            .insert(imported_name.clone());
                    }
                    ChunkExport::ReExportAll { from_chunk }
                    | ChunkExport::ReExportNamespace { from_chunk, .. } => {
                        self.originally_namespace_targets.insert(from_chunk.clone());
                    }
                    ChunkExport::Local { .. } | ChunkExport::DirectOrigin { .. } => {}
                }
            }
        }
    }

    fn propagate_single_export(&mut self, chunk_path: &str, exp: &ChunkExport) -> bool {
        match exp {
            ChunkExport::ReExport {
                exported_name,
                from_chunk,
                imported_name,
            } => {
                let mut changed = false;
                if let Some(ns_target) = self
                    .namespace_reexports
                    .get(&(from_chunk.clone(), imported_name.clone()))
                    .cloned()
                {
                    let key = (chunk_path.to_string(), exported_name.clone());
                    if self.namespace_reexports.get(&key) != Some(&ns_target) {
                        self.namespace_reexports.insert(key, ns_target);
                        changed = true;
                    }
                }
                if let Some(origin) = self
                    .export_origins
                    .get(from_chunk)
                    .and_then(|m| m.get(imported_name))
                    .cloned()
                {
                    let entry = Arc::make_mut(
                        self.export_origins
                            .entry(chunk_path.to_string())
                            .or_default(),
                    );
                    if entry.get(exported_name) != Some(&origin) {
                        entry.insert(exported_name.clone(), origin);
                        changed = true;
                    }
                }
                changed
            }
            ChunkExport::ReExportAll { from_chunk } => {
                let Some(upstream) = self.export_origins.get(from_chunk).map(Arc::clone) else {
                    return false;
                };
                let entry = Arc::make_mut(
                    self.export_origins
                        .entry(chunk_path.to_string())
                        .or_default(),
                );
                let mut added = false;
                for (name, origin) in upstream.iter() {
                    if name == "default" {
                        continue;
                    }
                    // Audit #17 (`cross_chunk.rs:1149`): explicit exports ALWAYS take precedence
                    // over `export * from` (ECMA-262 ResolveExport).
                    if self
                        .explicit_exports
                        .contains(&(chunk_path.to_string(), name.clone()))
                    {
                        continue;
                    }
                    if let Entry::Vacant(slot) = entry.entry(name.clone()) {
                        slot.insert(origin.clone());
                        added = true;
                    }
                }
                added
            }
            ChunkExport::ReExportNamespace {
                exported_name,
                from_chunk,
            } => {
                let key = (chunk_path.to_string(), exported_name.clone());
                let mut changed = self.namespace_reexports.get(&key) != Some(from_chunk);
                if changed {
                    self.namespace_reexports.insert(key, from_chunk.clone());
                }
                let Some(sole_pkg) = self.sole_package_of_chunk(from_chunk) else {
                    return changed;
                };
                let entry = Arc::make_mut(
                    self.export_origins
                        .entry(chunk_path.to_string())
                        .or_default(),
                );
                let new_origin = ExportOrigin {
                    package: sole_pkg,
                    original_name: None,
                    source_path: Some(from_chunk.clone()),
                    is_namespace: true,
                };
                if entry.get(exported_name) != Some(&new_origin) {
                    entry.insert(exported_name.clone(), new_origin);
                    changed = true;
                }
                changed
            }
            ChunkExport::Local { .. } | ChunkExport::DirectOrigin { .. } => false,
        }
    }

    fn sole_package_of_chunk(&self, chunk_path: &str) -> Option<String> {
        let map = self.export_origins.get(chunk_path)?;
        let mut sole: Option<&str> = None;
        for origin in map.values() {
            match sole {
                None => sole = Some(origin.package.as_str()),
                Some(prev) if prev == origin.package.as_str() => {}
                Some(_) => return None,
            }
        }
        sole.map(str::to_string)
    }

    fn build_namespace_origin(&self, target_chunk: &str) -> Option<NamespaceOrigin> {
        let members = self.export_origins.get(target_chunk).map(Arc::clone)?;
        if members.is_empty() {
            return None;
        }
        let sole_package = self.sole_package_of_chunk(target_chunk);
        Some(NamespaceOrigin {
            source_chunk: target_chunk.to_string(),
            members,
            sole_package,
        })
    }

    pub fn export_origin(&self, chunk_path: &str, exported_name: &str) -> Option<&ExportOrigin> {
        let norm = normalize_chunk_path(chunk_path);
        self.export_origins
            .get(&norm)
            .and_then(|m| m.get(exported_name))
    }

    pub fn chunk_exports(&self, chunk_path: &str) -> Option<&FxHashMap<String, ExportOrigin>> {
        let norm = normalize_chunk_path(chunk_path);
        self.export_origins.get(&norm).map(Arc::as_ref)
    }

    /// Resolve Pass 2 cross-chunk import provenance for `chunk_path`.
    pub fn resolve_imports_for_chunk(&self, chunk_path: &str) -> ChunkImportProvenance {
        let norm = normalize_chunk_path(chunk_path);
        let Some(info) = self.chunks.get(&norm) else {
            return ChunkImportProvenance::default();
        };
        let mut resolved = ChunkImportProvenance::default();
        for imp in &info.imports {
            match imp {
                ChunkImport::Named {
                    from_chunk,
                    imported_name,
                    local_name,
                } => {
                    if let Some(origin) = self
                        .export_origins
                        .get(from_chunk)
                        .and_then(|m| m.get(imported_name))
                    {
                        resolved.symbols.insert(local_name.clone(), origin.clone());
                    }
                    if let Some(ns_target) = self
                        .namespace_reexports
                        .get(&(from_chunk.clone(), imported_name.clone()))
                        && let Some(ns) = self.build_namespace_origin(ns_target)
                    {
                        resolved.namespaces.insert(local_name.clone(), ns);
                    }
                }
                ChunkImport::Namespace {
                    from_chunk,
                    local_name,
                } => {
                    if let Some(ns) = self.build_namespace_origin(from_chunk) {
                        resolved.namespaces.insert(local_name.clone(), ns);
                    }
                }
                ChunkImport::SideEffect { .. } => {}
            }
        }
        resolved
    }

    /// Returns `true` if `(chunk_path, exported_name)` was imported by at least one chunk in the
    /// directory before Pass 2 (either directly or via a namespace/star import). Public entry-point
    /// exports with zero initial in-directory importers return `false` so Pass 3 never deletes them.
    pub fn was_originally_imported(&self, chunk_path: &str, exported_name: &str) -> bool {
        let norm = normalize_chunk_path(chunk_path);
        self.originally_namespace_targets.contains(&norm)
            || self
                .originally_imported_names
                .get(&norm)
                .is_some_and(|set| set.contains(exported_name))
    }

    pub fn is_dynamic_import_target(&self, chunk_path: &str) -> bool {
        let norm = normalize_chunk_path(chunk_path);
        self.dynamic_import_targets.contains(&norm)
    }

    pub fn has_unknown_dynamic_import(&self) -> bool {
        self.has_dynamic_unknown_import
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_sourcemap::SourceMapBuilder;
    use oxc_span::SourceType;

    fn parse_and_extract(
        chunk_path: &str,
        code: &str,
        map_json: Option<&str>,
        discovered: &[DiscoveredSymbol],
    ) -> ChunkModuleInfo {
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, code, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty(), "parse errors: {:?}", parsed.diagnostics);
        let prov = map_json.map(|j| BundleProvenanceIndex::from_json_str(code, j).expect("map"));
        extract_chunk_module_info(chunk_path, &parsed.program, prov.as_ref(), discovered)
    }

    #[test]
    fn resolves_relative_and_bare_specifiers() {
        assert_eq!(
            resolve_relative_specifier("assets/route.js", "./index-abc.js"),
            Some("assets/index-abc.js".to_string())
        );
        assert_eq!(
            resolve_relative_specifier("routes/users/page.js", "../../vendor/zod.js"),
            Some("vendor/zod.js".to_string())
        );
        assert_eq!(
            resolve_relative_specifier("assets/route.js", "/assets/index.js"),
            Some("assets/index.js".to_string())
        );
        assert_eq!(resolve_relative_specifier("index.js", "zod"), None);
        assert_eq!(
            extract_package_from_bare_specifier("zod/v4"),
            Some("zod".to_string())
        );
        assert_eq!(
            extract_package_from_bare_specifier("@trpc/server/adapters/fetch"),
            Some("@trpc/server".to_string())
        );
        assert_eq!(extract_package_from_bare_specifier("node:fs"), None);
    }

    #[test]
    fn sourcemap_v3_reexport_chain_and_namespace_resolution() {
        let vendor_code = "function o(s){return s}\nfunction s(){return 1}\nexport{o as a,s as b};\n";
        let mut smb = SourceMapBuilder::default();
        let sid = smb.add_source_and_content("node_modules/zod/v4/classic/schemas.js", "");
        let n_obj = smb.add_name("object");
        let n_str = smb.add_name("string");
        smb.add_token(0, 0, 0, 0, Some(sid), None);
        smb.add_token(0, 9, 0, 9, Some(sid), Some(n_obj));
        smb.add_token(1, 0, 1, 0, Some(sid), None);
        smb.add_token(1, 9, 1, 9, Some(sid), Some(n_str));
        let vendor_map = smb.into_sourcemap().to_json_string();

        let barrel_code = "export { a as obj, b as str } from \"./vendor.js\";\n";
        let consumer_code =
            "import { obj as F, str as j } from \"./barrel.js\";\nimport * as ns from \"./vendor.js\";\n";

        let mut graph = CrossChunkGraph::new();
        graph.add_chunk(parse_and_extract(
            "assets/vendor.js",
            vendor_code,
            Some(&vendor_map),
            &[],
        ));
        graph.add_chunk(parse_and_extract("assets/barrel.js", barrel_code, None, &[]));
        graph.add_chunk(parse_and_extract(
            "assets/consumer.js",
            consumer_code,
            None,
            &[],
        ));
        graph.resolve_all();

        let imp = graph.resolve_imports_for_chunk("assets/consumer.js");
        let f_orig = imp.imported_symbol("F").expect("F resolved");
        assert_eq!(f_orig.package, "zod");
        assert_eq!(f_orig.original_name.as_deref(), Some("object"));
        assert_eq!(
            f_orig.source_path.as_deref(),
            Some("node_modules/zod/v4/classic/schemas.js")
        );

        let j_orig = imp.imported_symbol("j").expect("j resolved");
        assert_eq!(j_orig.package, "zod");
        assert_eq!(j_orig.original_name.as_deref(), Some("string"));

        let ns = imp.imported_namespace("ns").expect("ns resolved");
        assert_eq!(ns.sole_package.as_deref(), Some("zod"));
        assert_eq!(
            imp.imported_namespace_member("ns", "a")
                .and_then(|o| o.original_name.as_deref()),
            Some("object")
        );
        assert!(graph.was_originally_imported("assets/vendor.js", "a"));
        assert!(graph.was_originally_imported("assets/barrel.js", "obj"));
        assert!(!graph.was_originally_imported("assets/consumer.js", "anything"));
    }

    #[test]
    fn circular_reexports_terminate_cleanly() {
        let a_code = "export { x } from \"./b.js\";\n";
        let b_code = "export { x } from \"./a.js\";\n";
        let mut graph = CrossChunkGraph::new();
        graph.add_chunk(parse_and_extract("a.js", a_code, None, &[]));
        graph.add_chunk(parse_and_extract("b.js", b_code, None, &[]));
        graph.resolve_all();
        assert!(graph.export_origin("a.js", "x").is_none());
    }

    #[test]
    fn dynamic_import_marks_target_chunk() {
        let entry = "export const load = () => import(\"./lazy.js\");\n";
        let lazy = "export function Page() { return 1; }\n";
        let mut graph = CrossChunkGraph::new();
        graph.add_chunk(parse_and_extract("entry.js", entry, None, &[]));
        graph.add_chunk(parse_and_extract("lazy.js", lazy, None, &[]));
        graph.resolve_all();
        assert!(graph.is_dynamic_import_target("lazy.js"));
        assert!(!graph.is_dynamic_import_target("entry.js"));
        assert!(!graph.has_unknown_dynamic_import());
    }
}
