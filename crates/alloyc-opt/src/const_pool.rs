use alloyc_mir::{overlaps_any_span, pick_safe_prefix, ByteSpan, TextEdit};
use oxc_ast::ast::{
    Expression, Program, RegExpFlags,
};
use oxc_ast_visit::{walk, Visit};
use rustc_hash::FxHashMap;

const MIN_STRING_POOL_BYTES: usize = 32;
const MIN_STRING_NET_SAVINGS: usize = 24;

#[derive(Debug, Default)]
pub struct ConstPoolOutput {
    pub edits: Vec<TextEdit>,
    pub pooled_regexes: usize,
    pub pooled_strings: usize,
    pub rewritten_sites: usize,
}

impl ConstPoolOutput {
    pub fn total_sites(&self) -> usize {
        self.pooled_regexes + self.pooled_strings
    }
}

/// Track 2 P0: Stateless RegExp Literal & Long String Constant Pooling.
///
/// 1. **Stateless RegExp Deduplication (-10% Node RSS, -8.8% Deno RSS, 1.12x-1.17x CPU):**
///    Hoists any RegExp literal without `g` or `y` flags (immutable `.lastIndex`) occurring
///    `>= 2` times to a single module-level `const __ak_rxN = /pat/flags;`.
/// 2. **Long String Constant Pooling (-25.4% / -15.07 MB workerd 20-isolate RAM, -29% brotli):**
///    Hoists duplicate expression-position string literals (`>= 32 B`, `count >= 2`, net savings
///    `>= 24 B`) to a single module-level `const __ak_sN = "...";`, skipping object keys,
///    import/export specifiers, dynamic `import(...)`, and directive prologues.
pub fn run_const_pool_pass(program: &Program<'_>, source: &str) -> ConstPoolOutput {
    let mut scan = PoolScanner {
        source,
        regex_groups: FxHashMap::default(),
        string_groups: FxHashMap::default(),
    };
    scan.visit_program(program);

    let rx_prefix = pick_safe_prefix(source, "__ak_rx");
    let str_prefix = pick_safe_prefix(source, "__ak_sp");

    let mut decls: Vec<String> = Vec::new();
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut claimed: Vec<ByteSpan> = Vec::new();
    let mut pooled_regexes = 0usize;
    let mut pooled_strings = 0usize;
    let mut rewritten_sites = 0usize;

    // 1. Pool stateless RegExp literals (deterministic order by first occurrence).
    let mut rx_list: Vec<(String, Vec<(usize, usize)>)> = scan
        .regex_groups
        .into_iter()
        .filter(|(_, spans)| spans.len() >= 2)
        .collect();
    rx_list.sort_by_key(|(_, spans)| spans[0].0);

    for (raw_lit, spans) in rx_list {
        let var = format!("{rx_prefix}{pooled_regexes}");
        let mut applied = 0usize;
        for (s, e) in spans {
            let sp = ByteSpan::new(s, e);
            if overlaps_any_span(&claimed, sp) {
                continue;
            }
            claimed.push(sp);
            edits.push(TextEdit::new(s, e, pad_ident_replacement(source, s, e, &var)));
            applied += 1;
        }
        if applied > 0 {
            decls.push(format!("{var}={raw_lit}"));
            pooled_regexes += 1;
            rewritten_sites += applied;
        }
    }

    // 2. Pool long duplicate string literals (net raw byte savings >= 24 B).
    let mut str_list: Vec<(String, Vec<(usize, usize)>)> = scan
        .string_groups
        .into_iter()
        .filter(|(raw, spans)| {
            if spans.len() < 2 || raw.len() < MIN_STRING_POOL_BYTES {
                return false;
            }
            let ident_len = str_prefix.len() + 2;
            let orig_bytes = spans.len() * raw.len();
            let new_bytes = raw.len() + ident_len + 2 + spans.len() * ident_len;
            orig_bytes >= new_bytes + MIN_STRING_NET_SAVINGS
        })
        .collect();
    str_list.sort_by_key(|(_, spans)| spans[0].0);

    for (raw_lit, spans) in str_list {
        let var = format!("{str_prefix}{pooled_strings}");
        let mut applied = 0usize;
        for (s, e) in spans {
            let sp = ByteSpan::new(s, e);
            if overlaps_any_span(&claimed, sp) {
                continue;
            }
            claimed.push(sp);
            edits.push(TextEdit::new(s, e, pad_ident_replacement(source, s, e, &var)));
            applied += 1;
        }
        if applied > 0 {
            decls.push(format!("{var}={raw_lit}"));
            pooled_strings += 1;
            rewritten_sites += applied;
        }
    }

    if decls.is_empty() {
        return ConstPoolOutput::default();
    }

    let insert_pos = alloyc_mir::compute_hoist_insert_pos(program);
    edits.push(TextEdit::insert(
        insert_pos,
        format!("
const {};
", decls.join(",")),
    ));

    ConstPoolOutput {
        edits,
        pooled_regexes,
        pooled_strings,
        rewritten_sites,
    }
}

/// Pad an identifier replacement with spaces when adjacent to identifier characters in minified
/// source (e.g. `return"..."` -> `return __ak_sp0`, `"..."in obj` -> `__ak_sp0 in obj`).
fn pad_ident_replacement(source: &str, start: usize, end: usize, ident: &str) -> String {
    let bytes = source.as_bytes();
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let lead = if start > 0 && bytes.get(start - 1).is_some_and(|&b| is_id(b)) {
        " "
    } else {
        ""
    };
    let trail = if bytes.get(end).is_some_and(|&b| is_id(b)) {
        " "
    } else {
        ""
    };
    if lead.is_empty() && trail.is_empty() {
        ident.to_string()
    } else {
        format!("{lead}{ident}{trail}")
    }
}

struct PoolScanner<'a> {
    source: &'a str,
    regex_groups: FxHashMap<String, Vec<(usize, usize)>>,
    string_groups: FxHashMap<String, Vec<(usize, usize)>>,
}

impl<'a> Visit<'a> for PoolScanner<'a> {
    // Skip import/export declarations and dynamic import(...) so module specifiers stay literal.
    fn visit_import_declaration(&mut self, _decl: &oxc_ast::ast::ImportDeclaration<'a>) {}
    fn visit_export_named_declaration(&mut self, _decl: &oxc_ast::ast::ExportNamedDeclaration<'a>) {}
    fn visit_export_all_declaration(&mut self, _decl: &oxc_ast::ast::ExportAllDeclaration<'a>) {}
    fn visit_import_expression(&mut self, _expr: &oxc_ast::ast::ImportExpression<'a>) {}
    fn visit_directive(&mut self, _dir: &oxc_ast::ast::Directive<'a>) {}

    // Skip static object property keys (only visit computed expression keys and values!).
    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        if let Some(e) = prop.key.as_expression()
            && !matches!(e, Expression::StringLiteral(_))
        {
            self.visit_expression(e);
        }
        self.visit_expression(&prop.value);
    }

    // Skip class property/method static keys.
    fn visit_property_definition(&mut self, def: &oxc_ast::ast::PropertyDefinition<'a>) {
        if let Some(e) = def.key.as_expression()
            && !matches!(e, Expression::StringLiteral(_))
        {
            self.visit_expression(e);
        }
        if let Some(v) = &def.value {
            self.visit_expression(v);
        }
    }

    fn visit_method_definition(&mut self, def: &oxc_ast::ast::MethodDefinition<'a>) {
        if let Some(e) = def.key.as_expression()
            && !matches!(e, Expression::StringLiteral(_))
        {
            self.visit_expression(e);
        }
        self.visit_function(&def.value, oxc_syntax::scope::ScopeFlags::empty());
    }

    // Skip bare expression-statement string literals (directive-like strings).
    fn visit_expression_statement(&mut self, stmt: &oxc_ast::ast::ExpressionStatement<'a>) {
        if matches!(&stmt.expression, Expression::StringLiteral(_)) {
            return;
        }
        walk::walk_expression_statement(self, stmt);
    }

    // Skip direct property write onto a regex literal (e.g. `(/a/).foo = 1`).
    fn visit_assignment_expression(&mut self, expr: &oxc_ast::ast::AssignmentExpression<'a>) {
        match &expr.left {
            oxc_ast::ast::AssignmentTarget::StaticMemberExpression(me)
                if matches!(&me.object, Expression::RegExpLiteral(_)) =>
            {
                self.visit_expression(&expr.right);
                return;
            }
            _ => {}
        }
        walk::walk_assignment_expression(self, expr);
    }

    // Audit #17 P0.6 (`rx`, `rx2`): ONLY pool a stateless (non-`g`/non-`y`) RegExp literal when it
    // is the direct, non-escaping receiver of `/pat/.test(...)` or `/pat/.exec(...)`!
    // Pooling arbitrary expression-position RegExp literals breaks identity (`/a/ === /a/`) and
    // allows user writes to `.lastIndex` (`const r = /a/; r.lastIndex = 7`) to leak across sites.
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        if !call.optional
            && let Expression::StaticMemberExpression(me) = alloyc_mir::unwrap_parens(&call.callee)
            && !me.optional
            && matches!(me.property.name.as_str(), "test" | "exec")
            && let Expression::RegExpLiteral(re) = alloyc_mir::unwrap_parens(&me.object)
            && !re.regex.flags.intersects(RegExpFlags::G | RegExpFlags::Y)
        {
            let sp = re.span;
            let raw = self.source[sp.start as usize..sp.end as usize].to_string();
            self.regex_groups
                .entry(raw)
                .or_default()
                .push((sp.start as usize, sp.end as usize));
            for arg in &call.arguments {
                self.visit_argument(arg);
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_reg_exp_literal(&mut self, _re: &oxc_ast::ast::RegExpLiteral<'a>) {
        // Non-callee RegExp literals may escape (identity comparison or `.lastIndex` mutation).
    }

    fn visit_string_literal(&mut self, s: &oxc_ast::ast::StringLiteral<'a>) {
        let sp = s.span;
        let len = (sp.end - sp.start) as usize;
        if len < MIN_STRING_POOL_BYTES {
            return;
        }
        let raw = self.source[sp.start as usize..sp.end as usize].to_string();
        self.string_groups
            .entry(raw)
            .or_default()
            .push((sp.start as usize, sp.end as usize));
    }
}
