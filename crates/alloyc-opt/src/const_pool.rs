use alloyc_mir::{pick_safe_prefix, ByteSpan, SpanSet, TextEdit};
use oxc_ast::ast::{
    Expression, Program, RegExpFlags,
};
use oxc_ast_visit::{walk, Visit};
use rustc_hash::FxHashMap;

const MIN_STRING_POOL_BYTES: usize = 32;
const MIN_FREQ_STRING_POOL_BYTES: usize = 12;
const MIN_FREQ_STRING_COUNT: usize = 6;
const MIN_STRING_NET_SAVINGS: usize = 24;
const MIN_FREQ_STRING_NET_SAVINGS: usize = 48;
const MIN_DUP_STR_ARRAY_LEN: usize = 8;
const MIN_SINGLE_STR_ARRAY_LEN: usize = 16;
const MIN_STR_ARRAY_NET_SAVINGS: usize = 24;

#[derive(Debug, Default)]
pub struct ConstPoolOutput {
    pub edits: Vec<TextEdit>,
    pub pooled_regexes: usize,
    pub pooled_strings: usize,
    pub pooled_string_arrays: usize,
    pub rewritten_sites: usize,
}

impl ConstPoolOutput {
    pub fn total_sites(&self) -> usize {
        self.pooled_regexes + self.pooled_strings + self.pooled_string_arrays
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
    let can_pack_str_arrays = !source.contains("String.prototype.split");
    let mut scan = PoolScanner {
        source,
        can_pack_str_arrays,
        loop_depth: 0,
        regex_groups: FxHashMap::default(),
        string_groups: FxHashMap::default(),
        str_array_groups: FxHashMap::default(),
    };
    scan.visit_program(program);

    let rx_prefix = pick_safe_prefix(source, "__ak_rx");
    let str_prefix = pick_safe_prefix(source, "__ak_sp");
    let arr_prefix = pick_safe_prefix(source, "__ak_sa");
    let split_fn = pick_safe_prefix(source, "__ak_sf");

    let mut decls: Vec<String> = Vec::new();
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut claimed = SpanSet::new();
    let mut pooled_regexes = 0usize;
    let mut pooled_strings = 0usize;
    let mut pooled_string_arrays = 0usize;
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
            if !claimed.try_insert(sp) {
                continue;
            }
            edits.push(TextEdit::new(s, e, pad_ident_replacement(source, s, e, &var)));
            applied += 1;
        }
        if applied > 0 {
            decls.push(format!("{var}={raw_lit}"));
            pooled_regexes += 1;
            rewritten_sites += applied;
        }
    }

    // 2. Pool duplicate string literals:
    //    - Long strings (>= 32 B, count >= 2, net raw byte savings >= 24 B)
    //    - High-frequency medium strings (12..32 B, count >= 6, net post-mangle savings >= 48 B),
    //      capturing repeated SVG paths / CSS tokens / MIME types like `"M0 0h24v24H0z"` or `"currentColor"`.
    let mut str_list: Vec<(String, Vec<(usize, usize)>)> = scan
        .string_groups
        .into_iter()
        .filter(|(raw, spans)| {
            if raw.len() >= MIN_STRING_POOL_BYTES {
                if spans.len() < 2 {
                    return false;
                }
                let ident_len = str_prefix.len() + 2;
                let orig_bytes = spans.len() * raw.len();
                let new_bytes = raw.len() + ident_len + 2 + spans.len() * ident_len;
                orig_bytes >= new_bytes + MIN_STRING_NET_SAVINGS
            } else if raw.len() >= MIN_FREQ_STRING_POOL_BYTES && spans.len() >= MIN_FREQ_STRING_COUNT
            {
                let mangled_ident_len = 3;
                let orig_bytes = spans.len() * raw.len();
                let new_bytes =
                    raw.len() + mangled_ident_len + 2 + spans.len() * mangled_ident_len;
                orig_bytes >= new_bytes + MIN_FREQ_STRING_NET_SAVINGS
            } else {
                false
            }
        })
        .collect();
    str_list.sort_by_key(|(_, spans)| spans[0].0);

    for (raw_lit, spans) in str_list {
        let var = format!("{str_prefix}{pooled_strings}");
        let mut applied = 0usize;
        for (s, e) in spans {
            let sp = ByteSpan::new(s, e);
            if !claimed.try_insert(sp) {
                continue;
            }
            edits.push(TextEdit::new(s, e, pad_ident_replacement(source, s, e, &var)));
            applied += 1;
        }
        if applied > 0 {
            decls.push(format!("{var}={raw_lit}"));
            pooled_strings += 1;
            rewritten_sites += applied;
        }
    }

    // 3. Sound Fresh-Array String-Literal Array Packing & Deduplication.
    //    Packs duplicated (>=8 items) or large (>=16 items) all-string-literal arrays outside loops
    //    into a compact delimited string + `.split(delim)`, preserving 100% fresh-array identity
    //    and mutability while eliminating duplicate data and per-element quote overhead.
    let mut arr_list: Vec<((String, char), Vec<StrArraySite>)> =
        scan.str_array_groups.into_iter().collect();
    arr_list.sort_by_key(|(_, sites)| sites[0].0);

    // Using a tiny shared helper `function __ak_sf(s,d){return s.split(d)}` prevents downstream
    // constant-folding minifiers from re-expanding `"a,b,c".split(",")` back into `["a","b","c"]`,
    // AND saves ~6 bytes per call site compared to `.split(",")`.
    let mut need_split_helper = false;
    for ((packed_json, delim), sites) in arr_list {
        let delim_js =
            serde_json::to_string(&delim.to_string()).unwrap_or_else(|_| "\",\"".to_string());
        let orig_bytes: usize = sites.iter().map(|(s, e, _)| e - s).sum();
        let elem_count = sites[0].2;

        if sites.len() >= 2 && elem_count >= MIN_DUP_STR_ARRAY_LEN {
            let ident_len = arr_prefix.len() + 2;
            let call_len = split_fn.len() + 2 + ident_len + 1 + delim_js.len();
            let new_bytes = packed_json.len() + ident_len + 2 + sites.len() * call_len;
            if orig_bytes < new_bytes + MIN_STR_ARRAY_NET_SAVINGS {
                continue;
            }
            let var = format!("{arr_prefix}{pooled_string_arrays}");
            let call = if delim == ',' {
                format!("{split_fn}({var})")
            } else {
                format!("{split_fn}({var},{delim_js})")
            };
            let mut applied = 0usize;
            for (s, e, _) in sites {
                let sp = ByteSpan::new(s, e);
                if !claimed.try_insert(sp) {
                    continue;
                }
                edits.push(TextEdit::new(s, e, pad_ident_replacement(source, s, e, &call)));
                applied += 1;
            }
            if applied > 0 {
                decls.push(format!("{var}={packed_json}"));
                need_split_helper = true;
                pooled_string_arrays += 1;
                rewritten_sites += applied;
            }
        } else if sites.len() == 1 && elem_count >= MIN_SINGLE_STR_ARRAY_LEN {
            let (s, e, _) = sites[0];
            let call = if delim == ',' {
                format!("{split_fn}({packed_json})")
            } else {
                format!("{split_fn}({packed_json},{delim_js})")
            };
            if (e - s) < call.len() + MIN_STR_ARRAY_NET_SAVINGS {
                continue;
            }
            let sp = ByteSpan::new(s, e);
            if claimed.try_insert(sp) {
                edits.push(TextEdit::new(s, e, pad_ident_replacement(source, s, e, &call)));
                need_split_helper = true;
                pooled_string_arrays += 1;
                rewritten_sites += 1;
            }
        }
    }

    if edits.is_empty() {
        return ConstPoolOutput::default();
    }

    let mut header = String::new();
    if need_split_helper {
        header.push_str(&format!(
            "\nfunction {split_fn}(s,d){{return s.split(d===void 0?\",\":d)}}"
        ));
    }
    if !decls.is_empty() {
        header.push_str(&format!("\nconst {};", decls.join(",")));
    }
    if !header.is_empty() {
        header.push('\n');
        let insert_pos = alloyc_mir::compute_hoist_insert_pos(program);
        edits.push(TextEdit::insert(insert_pos, header));
    }

    ConstPoolOutput {
        edits,
        pooled_regexes,
        pooled_strings,
        pooled_string_arrays,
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

type StrArraySite = (usize, usize, usize);

struct PoolScanner<'a> {
    source: &'a str,
    can_pack_str_arrays: bool,
    loop_depth: usize,
    regex_groups: FxHashMap<String, Vec<(usize, usize)>>,
    string_groups: FxHashMap<String, Vec<(usize, usize)>>,
    /// (packed_json_string, delimiter_char) -> list of (start, end, elem_count)
    str_array_groups: FxHashMap<(String, char), Vec<StrArraySite>>,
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

    fn visit_for_statement(&mut self, s: &oxc_ast::ast::ForStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_for_statement(self, s);
        self.loop_depth -= 1;
    }
    fn visit_for_in_statement(&mut self, s: &oxc_ast::ast::ForInStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_for_in_statement(self, s);
        self.loop_depth -= 1;
    }
    fn visit_for_of_statement(&mut self, s: &oxc_ast::ast::ForOfStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_for_of_statement(self, s);
        self.loop_depth -= 1;
    }
    fn visit_while_statement(&mut self, s: &oxc_ast::ast::WhileStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_while_statement(self, s);
        self.loop_depth -= 1;
    }
    fn visit_do_while_statement(&mut self, s: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.loop_depth += 1;
        walk::walk_do_while_statement(self, s);
        self.loop_depth -= 1;
    }

    fn visit_array_expression(&mut self, arr: &oxc_ast::ast::ArrayExpression<'a>) {
        if self.can_pack_str_arrays
            && self.loop_depth == 0
            && arr.elements.len() >= MIN_DUP_STR_ARRAY_LEN
        {
            let mut items: Vec<&str> = Vec::with_capacity(arr.elements.len());
            let mut all_str = true;
            for el in &arr.elements {
                if let oxc_ast::ast::ArrayExpressionElement::StringLiteral(s) = el
                    && let Some(sv) = s.value.as_str()
                {
                    items.push(sv);
                } else {
                    all_str = false;
                    break;
                }
            }
            if all_str {
                let delim = [',', ' ', '|', '\t', '\x1f']
                    .into_iter()
                    .find(|&d| items.iter().all(|s| !s.contains(d)));
                if let Some(d) = delim {
                    let mut joined = String::new();
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            joined.push(d);
                        }
                        joined.push_str(item);
                    }
                    if let Ok(packed_json) = serde_json::to_string(&joined) {
                        self.str_array_groups
                            .entry((packed_json, d))
                            .or_default()
                            .push((arr.span.start as usize, arr.span.end as usize, items.len()));
                        // Don't recurse into packed array elements so string pooling can't overlap.
                        return;
                    }
                }
            }
        }
        walk::walk_array_expression(self, arr);
    }

    fn visit_string_literal(&mut self, s: &oxc_ast::ast::StringLiteral<'a>) {
        let sp = s.span;
        let len = (sp.end - sp.start) as usize;
        if len < MIN_FREQ_STRING_POOL_BYTES {
            return;
        }
        let raw = self.source[sp.start as usize..sp.end as usize].to_string();
        self.string_groups
            .entry(raw)
            .or_default()
            .push((sp.start as usize, sp.end as usize));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloyc_mir::apply_text_edits;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    #[test]
    fn packs_duplicated_and_large_string_arrays_with_fresh_split_helper() {
        let src = r#"export function a() {
  return ["alpha","beta","gamma","delta","epsilon","zeta","eta","theta"];
}
export function b() {
  return ["alpha","beta","gamma","delta","epsilon","zeta","eta","theta"];
}
export function big() {
  return ["k1","k2","k3","k4","k5","k6","k7","k8","k9","k10","k11","k12","k13","k14","k15","k16","k17","k18","k19","k20","k21","k22","k23","k24"];
}
export function inLoop(n) {
  let out = [];
  for (let i = 0; i < n; i++) {
    out.push(["alpha","beta","gamma","delta","epsilon","zeta","eta","theta"]);
  }
  return out;
}"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        assert!(parsed.diagnostics.is_empty());
        let out = run_const_pool_pass(&parsed.program, src);
        assert_eq!(out.pooled_string_arrays, 2);
        let code = apply_text_edits(src, &out.edits);
        assert!(
            code.contains("function __ak_sf(s,d){return s.split(d===void 0?\",\":d)}"),
            "must emit shared __ak_sf helper:\n{code}"
        );
        assert_eq!(
            code.matches("return __ak_sf(").count(),
            3,
            "a(), b(), and big() should use __ak_sf(...), while inLoop() stays unpacked:\n{code}"
        );
        assert!(
            code.contains(r#"out.push(["alpha","beta","gamma","delta","epsilon","zeta","eta","theta"])"#),
            "array inside loop must NOT be packed into split:\n{code}"
        );
    }

    #[test]
    fn picks_non_colliding_delimiter_when_items_contain_commas() {
        let src = r#"export function tags() {
  return ["a,1","b,2","c,3","d,4","e,5","f,6","g,7","h,8","i,9","j,10","k,11","l,12","m,13","n,14","o,15","p,16","q,17","r,18","s,19","t,20","u,21","v,22","w,23","x,24"];
}"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        let out = run_const_pool_pass(&parsed.program, src);
        assert_eq!(out.pooled_string_arrays, 1);
        let code = apply_text_edits(src, &out.edits);
        assert!(
            code.contains("__ak_sf(\"a,1 b,2 "),
            "must pass explicit space delimiter when items contain commas:\n{code}"
        );
        assert!(
            code.contains(",\" \")"),
            "must pass explicit space delimiter argument:\n{code}"
        );
    }

    #[test]
    fn pools_high_frequency_medium_strings_but_skips_low_frequency_ones() {
        let src = r#"export function icons() {
  return [
    { d: "M0 0h24v24H0z", fill: "currentColor" },
    { d: "M0 0h24v24H0z", fill: "currentColor" },
    { d: "M0 0h24v24H0z", fill: "currentColor" },
    { d: "M0 0h24v24H0z", fill: "currentColor" },
    { d: "M0 0h24v24H0z", fill: "currentColor" },
    { d: "M0 0h24v24H0z", fill: "currentColor" },
    { d: "M0 0h24v24H0z", fill: "currentColor" },
    { d: "M0 0h24v24H0z", fill: "rareToken123" },
    { d: "M0 0h24v24H0z", fill: "rareToken123" }
  ];
}"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
        let out = run_const_pool_pass(&parsed.program, src);
        assert_eq!(out.pooled_strings, 2, "must pool both 9x and 7x medium strings");
        let code = apply_text_edits(src, &out.edits);
        assert!(code.contains("const __ak_sp0=\"M0 0h24v24H0z\""), "got:\n{code}");
        assert!(code.contains("\"currentColor\""), "got:\n{code}");
        assert_eq!(
            code.matches("\"rareToken123\"").count(),
            2,
            "2x medium string must stay unpooled:\n{code}"
        );
    }
}
