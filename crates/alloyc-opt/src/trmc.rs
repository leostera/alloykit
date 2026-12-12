use alloyc_mir::{apply_text_edits, pick_safe_prefix, TextEdit};
use oxc_ast::ast::{
    ArrayExpressionElement, BinaryOperator, BindingPattern, CallExpression, Expression, Function,
    LogicalOperator, Program, ReturnStatement, Statement, UnaryOperator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct TrmcOutput {
    pub edits: Vec<TextEdit>,
    pub compiled_sites: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrmcMode {
    ConstIntAdd,
    BitOr,
    BitAnd,
    BitXor,
    ArrayCons,
}

/// Self-tail-call elimination + OCaml-style `[@tail_mod_cons]` (TRMC) pass:
/// lowers self-tail-recursive and JS-exact TRMC `FunctionDeclaration`s into
/// labeled `while (true)` loops with parallel temp-variable parameter swaps:
///   - Direct self-tail calls: `return f(args)` & nested ternary `return c ? base : f(args)`
///   - Short-circuit logical tail calls: `return lhs && f(args)` / `||` / `??`
///   - Array cons TRMC: `return [h0, ..., ...f(args)]`
///   - Constant-integer addition TRMC: `return K + f(args)` / `return f(args) + K`
///     (bit-exact safe-int fast path + iterative unwind fallback for floats/strings/NaN/-0)
///   - Guaranteed primitive-number bitwise TRMC: `return expr | f(args)` / `&` / `^`
pub fn run_trmc_pass(program: &Program<'_>, source: &str) -> TrmcOutput {
    let prefix = pick_safe_prefix(source, "__ak_tc");
    let mut edits = Vec::new();
    let mut compiled_sites = 0usize;
    let mut uid = 0usize;

    for stmt in &program.body {
        let func = match stmt {
            Statement::FunctionDeclaration(f) => Some(f.as_ref()),
            Statement::ExportDeclaration(exp) => match &exp.declaration {
                oxc_ast::ast::Declaration::FunctionDeclaration(f) => Some(f.as_ref()),
                _ => None,
            },
            _ => None,
        };
        if let Some(f) = func {
            if let Some(rewritten_body) = try_lower_self_tail_call(f, source, &prefix, uid) {
                if let Some(body) = &f.body {
                    edits.push(TextEdit::new(
                        body.span.start as usize,
                        body.span.end as usize,
                        rewritten_body,
                    ));
                    compiled_sites += 1;
                    uid += 1;
                }
            }
        }
    }

    TrmcOutput {
        edits,
        compiled_sites,
    }
}

fn unwrap_parens<'p, 'a>(mut expr: &'p Expression<'a>) -> &'p Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn extract_small_int_literal(expr: &Expression<'_>) -> Option<i64> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => {
            let v = n.value;
            if v.is_finite() && v.fract() == 0.0 && v.abs() <= 1_000_000.0 {
                Some(v as i64)
            } else {
                None
            }
        }
        Expression::UnaryExpression(u) => match u.operator {
            UnaryOperator::UnaryNegation => extract_small_int_literal(&u.argument).map(|x| -x),
            UnaryOperator::UnaryPlus => extract_small_int_literal(&u.argument),
            _ => None,
        },
        _ => None,
    }
}

struct BigIntCheck {
    found: bool,
}
impl<'a> Visit<'a> for BigIntCheck {
    fn visit_big_int_literal(&mut self, _it: &oxc_ast::ast::BigIntLiteral<'a>) {
        self.found = true;
    }
}

fn contains_bigint(expr: &Expression<'_>) -> bool {
    let mut c = BigIntCheck { found: false };
    c.visit_expression(expr);
    c.found
}

/// Audit #6 T7: True ONLY when `expr` is syntactically guaranteed to produce a primitive JS number
/// (no custom `valueOf()` whose coercion order could flip from LIFO to FIFO!).
fn is_guaranteed_prim_number(expr: &Expression<'_>) -> bool {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(_) => true,
        Expression::UnaryExpression(u) => matches!(
            u.operator,
            UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus | UnaryOperator::BitwiseNot
        ),
        Expression::BinaryExpression(b) => {
            matches!(
                b.operator,
                BinaryOperator::ShiftLeft
                    | BinaryOperator::ShiftRight
                    | BinaryOperator::ShiftRightZeroFill
                    | BinaryOperator::BitwiseOR
                    | BinaryOperator::BitwiseAnd
                    | BinaryOperator::BitwiseXOR
                    | BinaryOperator::Subtraction
                    | BinaryOperator::Multiplication
                    | BinaryOperator::Division
                    | BinaryOperator::Remainder
            ) && !contains_bigint(expr)
        }
        _ => false,
    }
}

#[derive(Clone)]
enum ReturnPlan {
    Direct {
        arg_spans: Vec<(usize, usize)>,
    },
    Logical {
        op: &'static str,
        lhs_span: (usize, usize),
        arg_spans: Vec<(usize, usize)>,
    },
    TrmcConstAdd {
        arg_spans: Vec<(usize, usize)>,
    },
    TrmcBit {
        op: &'static str,
        operand_span: (usize, usize),
        arg_spans: Vec<(usize, usize)>,
    },
    TrmcCons {
        prefix_spans: Vec<(usize, usize)>,
        arg_spans: Vec<(usize, usize)>,
    },
    Ternary {
        cond_span: (usize, usize),
        when_true: Box<ReturnPlan>,
        when_false: Box<ReturnPlan>,
    },
    Base {
        expr_span: Option<(usize, usize)>,
    },
}

struct TrmcAnalyzer<'a> {
    fn_name: &'a str,
    param_count: usize,
    params_set: FxHashSet<&'a str>,
    in_try: usize,
    in_nested_fn: usize,
    plans: FxHashMap<(usize, usize), ReturnPlan>,
    tail_call_spans: FxHashSet<(usize, usize)>,
    trmc_mode: Option<TrmcMode>,
    const_add_k: Option<i64>,
    const_add_side_left: Option<bool>,
    has_tail_call: bool,
    unsafe_fn: bool,
}

impl<'a> TrmcAnalyzer<'a> {
    fn set_mode(&mut self, mode: TrmcMode) -> bool {
        if let Some(prev) = self.trmc_mode {
            return prev == mode;
        }
        self.trmc_mode = Some(mode);
        true
    }

    fn match_self_call<'b>(&self, expr: &'b Expression<'a>) -> Option<&'b CallExpression<'a>> {
        let Expression::CallExpression(call) = unwrap_parens(expr) else {
            return None;
        };
        if call.optional || call.arguments.len() != self.param_count {
            return None;
        }
        if call.arguments.iter().any(|a| a.as_expression().is_none()) {
            return None;
        }
        let Expression::Identifier(id) = unwrap_parens(&call.callee) else {
            return None;
        };
        (id.name.as_str() == self.fn_name).then_some(call)
    }

    fn arg_spans(call: &CallExpression<'_>) -> Vec<(usize, usize)> {
        call.arguments
            .iter()
            .filter_map(|a| a.as_expression().map(|e| {
                let s = e.span();
                (s.start as usize, s.end as usize)
            }))
            .collect()
    }

    fn classify_return(&mut self, expr: &Expression<'a>, allow_ternary: bool) -> ReturnPlan {
        let u = unwrap_parens(expr);

        // 1. Direct self-tail call
        if let Some(call) = self.match_self_call(u) {
            self.has_tail_call = true;
            self.tail_call_spans
                .insert((call.span.start as usize, call.span.end as usize));
            return ReturnPlan::Direct {
                arg_spans: Self::arg_spans(call),
            };
        }

        // 2. Short-circuit logical tail call: `lhs && f(args)` / `||` / `??`
        if let Expression::LogicalExpression(l) = u {
            if let Some(call) = self.match_self_call(&l.right) {
                self.has_tail_call = true;
                self.tail_call_spans
                    .insert((call.span.start as usize, call.span.end as usize));
                let op = match l.operator {
                    LogicalOperator::And => "&&",
                    LogicalOperator::Or => "||",
                    LogicalOperator::Coalesce => "??",
                };
                let ls = l.left.span();
                return ReturnPlan::Logical {
                    op,
                    lhs_span: (ls.start as usize, ls.end as usize),
                    arg_spans: Self::arg_spans(call),
                };
            }
        }

        // 3. Binary TRMC: constant-int `+` or guaranteed-primitive-number `|`/`&`/`^`
        if let Expression::BinaryExpression(b) = u {
            let right_call = self.match_self_call(&b.right);
            let left_call = if right_call.is_none() {
                self.match_self_call(&b.left)
            } else {
                None
            };
            if let Some(call) = right_call.or(left_call) {
                let side_left = right_call.is_some();
                let operand = if side_left { &b.left } else { &b.right };
                match b.operator {
                    BinaryOperator::Addition => {
                        if let Some(k) = extract_small_int_literal(operand) {
                            let ok_k = self.const_add_k.is_none_or(|prev| prev == k);
                            let ok_side =
                                self.const_add_side_left.is_none_or(|prev| prev == side_left);
                            if ok_k && ok_side && self.set_mode(TrmcMode::ConstIntAdd) {
                                self.const_add_k = Some(k);
                                self.const_add_side_left = Some(side_left);
                                self.has_tail_call = true;
                                self.tail_call_spans
                                    .insert((call.span.start as usize, call.span.end as usize));
                                return ReturnPlan::TrmcConstAdd {
                                    arg_spans: Self::arg_spans(call),
                                };
                            }
                        }
                    }
                    BinaryOperator::BitwiseOR
                    | BinaryOperator::BitwiseAnd
                    | BinaryOperator::BitwiseXOR
                        if is_guaranteed_prim_number(operand) =>
                    {
                        let (mode, op) = match b.operator {
                            BinaryOperator::BitwiseOR => (TrmcMode::BitOr, "|"),
                            BinaryOperator::BitwiseAnd => (TrmcMode::BitAnd, "&"),
                            _ => (TrmcMode::BitXor, "^"),
                        };
                        if self.set_mode(mode) {
                            self.has_tail_call = true;
                            self.tail_call_spans
                                .insert((call.span.start as usize, call.span.end as usize));
                            let os = operand.span();
                            return ReturnPlan::TrmcBit {
                                op,
                                operand_span: (os.start as usize, os.end as usize),
                                arg_spans: Self::arg_spans(call),
                            };
                        }
                    }
                    _ => {}
                }
            }
        }

        // 4. Array cons TRMC: `[h0, h1, ...f(args)]`
        if let Expression::ArrayExpression(arr) = u {
            if let Some(ArrayExpressionElement::SpreadElement(last_sp)) = arr.elements.last() {
                if let Some(call) = self.match_self_call(&last_sp.argument) {
                    let prefix_elems: Option<Vec<(usize, usize)>> = arr.elements
                        [..arr.elements.len() - 1]
                        .iter()
                        .map(|el| {
                            el.as_expression().map(|e| {
                                let s = e.span();
                                (s.start as usize, s.end as usize)
                            })
                        })
                        .collect();
                    if let Some(prefix_spans) = prefix_elems {
                        if !prefix_spans.is_empty() && self.set_mode(TrmcMode::ArrayCons) {
                            self.has_tail_call = true;
                            self.tail_call_spans
                                .insert((call.span.start as usize, call.span.end as usize));
                            return ReturnPlan::TrmcCons {
                                prefix_spans,
                                arg_spans: Self::arg_spans(call),
                            };
                        }
                    }
                }
            }
        }

        // 5. Ternary with tail calls in branch(es)
        if allow_ternary {
            if let Expression::ConditionalExpression(c) = u {
                let wt = self.classify_return(&c.consequent, true);
                let wf = self.classify_return(&c.alternate, true);
                if !matches!(wt, ReturnPlan::Base { .. }) || !matches!(wf, ReturnPlan::Base { .. }) {
                    let cs = c.test.span();
                    return ReturnPlan::Ternary {
                        cond_span: (cs.start as usize, cs.end as usize),
                        when_true: Box::new(wt),
                        when_false: Box::new(wf),
                    };
                }
            }
        }

        let sp = expr.span();
        ReturnPlan::Base {
            expr_span: Some((sp.start as usize, sp.end as usize)),
        }
    }
}

impl<'a> Visit<'a> for TrmcAnalyzer<'a> {
    fn visit_try_statement(&mut self, it: &oxc_ast::ast::TryStatement<'a>) {
        // Tail calls inside try/catch/finally are NOT safe to convert to loop jumps!
        self.in_try += 1;
        walk::walk_try_statement(self, it);
        self.in_try -= 1;
    }

    fn visit_function(&mut self, func: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.in_nested_fn += 1;
        walk::walk_function(self, func, flags);
        self.in_nested_fn -= 1;
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.in_nested_fn += 1;
        walk::walk_arrow_function_expression(self, arrow);
        self.in_nested_fn -= 1;
    }

    fn visit_this_expression(&mut self, _it: &oxc_ast::ast::ThisExpression) {
        if self.in_nested_fn == 0 {
            self.unsafe_fn = true;
        }
    }

    fn visit_super(&mut self, _it: &oxc_ast::ast::Super) {
        self.unsafe_fn = true;
    }

    fn visit_with_statement(&mut self, _it: &oxc_ast::ast::WithStatement<'a>) {
        self.unsafe_fn = true;
    }

    fn visit_variable_declaration(&mut self, vd: &oxc_ast::ast::VariableDeclaration<'a>) {
        // Audit #5 F4: Function-scoped `var` resets to `undefined` on each recursive call frame,
        // whereas in a `while (true)` loop it would retain its previous iteration's value!
        if self.in_nested_fn == 0 && vd.kind == oxc_ast::ast::VariableDeclarationKind::Var {
            self.unsafe_fn = true;
            return;
        }
        walk::walk_variable_declaration(self, vd);
    }

    fn visit_return_statement(&mut self, ret: &ReturnStatement<'a>) {
        if self.in_nested_fn > 0 {
            walk::walk_return_statement(self, ret);
            return;
        }
        if self.in_try > 0 {
            // Check if return contains a self-call inside try -> abort!
            if ret.argument.is_some() {
                self.unsafe_fn = true;
            }
            return;
        }
        let plan = match &ret.argument {
            Some(arg) => self.classify_return(arg, true),
            None => ReturnPlan::Base { expr_span: None },
        };
        self.plans
            .insert((ret.span.start as usize, ret.span.end as usize), plan);
        walk::walk_return_statement(self, ret);
    }

    fn visit_identifier_reference(&mut self, it: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = it.name.as_str();
        if name == "arguments" || name == "eval" {
            self.unsafe_fn = true;
            return;
        }
        // If a nested closure captures a loop-mutated parameter, parameter reassignment would alias!
        if self.in_nested_fn > 0 && self.params_set.contains(name) {
            self.unsafe_fn = true;
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        // Any non-tail self call aborts TCO/TRMC (e.g. `fib(n-1) + fib(n-2)`)!
        if let Expression::Identifier(id) = unwrap_parens(&call.callee) {
            if id.name.as_str() == self.fn_name {
                let key = (call.span.start as usize, call.span.end as usize);
                if !self.tail_call_spans.contains(&key) {
                    self.unsafe_fn = true;
                }
            }
        }
        walk::walk_call_expression(self, call);
    }
}

fn emit_parallel_swap(
    params: &[&str],
    arg_spans: &[(usize, usize)],
    source: &str,
    prefix: &str,
    uid: usize,
) -> String {
    let mut out = String::new();
    for (idx, &(s, e)) in arg_spans.iter().enumerate() {
        out.push_str(&format!(
            "const {prefix}t{uid}_{idx}=({});",
            &source[s..e]
        ));
    }
    for (idx, p) in params.iter().enumerate() {
        out.push_str(&format!("{p}={prefix}t{uid}_{idx};"));
    }
    out
}

fn emit_base_return(
    expr_span: Option<(usize, usize)>,
    trmc_mode: Option<TrmcMode>,
    const_add: Option<(i64, bool)>,
    source: &str,
    acc: &str,
    has: &str,
) -> String {
    let base_src = expr_span.map_or("void 0", |(s, e)| &source[s..e]);
    match trmc_mode {
        None => format!("return ({base_src});"),
        Some(TrmcMode::ArrayCons) => format!("return {acc}.concat({base_src});"),
        Some(TrmcMode::BitOr) => format!("return {has}?({acc}|({base_src})):({base_src});"),
        Some(TrmcMode::BitAnd) => format!("return {has}?({acc}&({base_src})):({base_src});"),
        Some(TrmcMode::BitXor) => format!("return {has}?({acc}^({base_src})):({base_src});"),
        Some(TrmcMode::ConstIntAdd) => {
            let (k, side_left) = const_add.unwrap_or((1, true));
            let step = if side_left {
                format!("__r=({k})+__r")
            } else {
                format!("__r=__r+({k})")
            };
            format!(
                "{{let __r=({base_src});if({acc}===0)return __r;if(typeof __r===\"number\"&&Number.isSafeInteger(__r)&&Number.isSafeInteger(__r+{acc}*({k})))return __r+{acc}*({k});for(let __i=0;__i<{acc};__i++){step};return __r;}}"
            )
        }
    }
}

fn emit_return_plan(
    plan: &ReturnPlan,
    params: &[&str],
    trmc_mode: Option<TrmcMode>,
    const_add: Option<(i64, bool)>,
    source: &str,
    prefix: &str,
    uid: usize,
    label: &str,
    acc: &str,
    has: &str,
) -> String {
    match plan {
        ReturnPlan::Direct { arg_spans } => {
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!("{{{swap}continue {label};}}")
        }
        ReturnPlan::Logical {
            op,
            lhs_span,
            arg_spans,
        } => {
            let lhs = &source[lhs_span.0..lhs_span.1];
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            let lv = format!("{prefix}l{uid}");
            let base_ret = emit_base_return(None, trmc_mode, const_add, source, acc, has)
                .replace("(void 0)", &lv);
            let cond = match *op {
                "&&" => format!("if(!{lv}){base_ret}"),
                "||" => format!("if({lv}){base_ret}"),
                _ => format!("if({lv}!=null){base_ret}"),
            };
            format!("{{const {lv}=({lhs});{cond}{swap}continue {label};}}")
        }
        ReturnPlan::TrmcConstAdd { arg_spans, .. } => {
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!("{{{acc}++;{swap}continue {label};}}")
        }
        ReturnPlan::TrmcBit {
            op,
            operand_span,
            arg_spans,
        } => {
            let op_src = &source[operand_span.0..operand_span.1];
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!(
                "{{{acc}={has}?({acc}{op}({op_src})):(({op_src})|0);{has}=true;{swap}continue {label};}}"
            )
        }
        ReturnPlan::TrmcCons {
            prefix_spans,
            arg_spans,
        } => {
            let elems: Vec<&str> = prefix_spans.iter().map(|&(s, e)| &source[s..e]).collect();
            let swap = emit_parallel_swap(params, arg_spans, source, prefix, uid);
            format!("{{{acc}.push({});{swap}continue {label};}}", elems.join(","))
        }
        ReturnPlan::Ternary {
            cond_span,
            when_true,
            when_false,
        } => {
            let cond = &source[cond_span.0..cond_span.1];
            let t_code = emit_return_plan(
                when_true, params, trmc_mode, const_add, source, prefix, uid, label, acc, has,
            );
            let f_code = emit_return_plan(
                when_false, params, trmc_mode, const_add, source, prefix, uid, label, acc, has,
            );
            format!("if({cond}){t_code}else {f_code}")
        }
        ReturnPlan::Base { expr_span } => {
            emit_base_return(*expr_span, trmc_mode, const_add, source, acc, has)
        }
    }
}

fn try_lower_self_tail_call(
    func: &Function<'_>,
    source: &str,
    prefix: &str,
    uid: usize,
) -> Option<String> {
    if func.r#async || func.generator {
        return None;
    }
    let fn_name = func.id.as_ref()?.name.as_str();
    let body = func.body.as_ref()?;
    if func.params.rest.is_some() || func.params.items.is_empty() {
        return None;
    }
    let mut params = Vec::with_capacity(func.params.items.len());
    let mut params_set = FxHashSet::default();
    for p in &func.params.items {
        if p.initializer.is_some() {
            return None;
        }
        let BindingPattern::BindingIdentifier(id) = &p.pattern else {
            return None;
        };
        let pname = id.name.as_str();
        if pname == fn_name || !params_set.insert(pname) {
            return None;
        }
        params.push(pname);
    }

    let mut analyzer = TrmcAnalyzer {
        fn_name,
        param_count: params.len(),
        params_set,
        in_try: 0,
        in_nested_fn: 0,
        plans: FxHashMap::default(),
        tail_call_spans: FxHashSet::default(),
        trmc_mode: None,
        const_add_k: None,
        const_add_side_left: None,
        has_tail_call: false,
        unsafe_fn: false,
    };
    analyzer.visit_function_body(body);

    if analyzer.unsafe_fn || !analyzer.has_tail_call {
        return None;
    }

    // Rewrite every `return` statement inside `body` relative to `body.span.start`!
    let body_start = body.span.start as usize;
    let body_end = body.span.end as usize;
    let body_src = &source[body_start..body_end];
    // Strip outer `{` and `}`
    let inner_start = body_start + 1;
    let inner_end = body_end - 1;
    let inner_src = &source[inner_start..inner_end];

    let label = format!("{prefix}L{uid}");
    let acc = format!("{prefix}a{uid}");
    let has = format!("{prefix}h{uid}");
    let const_add = analyzer
        .const_add_k
        .zip(analyzer.const_add_side_left);

    let mut inner_edits = Vec::with_capacity(analyzer.plans.len());
    for ((rs, re), plan) in &analyzer.plans {
        let repl = emit_return_plan(
            plan,
            &params,
            analyzer.trmc_mode,
            const_add,
            source,
            prefix,
            uid,
            &label,
            &acc,
            &has,
        );
        inner_edits.push(TextEdit::new(rs - inner_start, re - inner_start, repl));
    }
    let rewritten_inner = apply_text_edits(inner_src, &inner_edits);

    let preamble = match analyzer.trmc_mode {
        None => String::new(),
        Some(TrmcMode::ArrayCons) => format!("const {acc}=[];"),
        Some(TrmcMode::ConstIntAdd) => format!("let {acc}=0;"),
        Some(TrmcMode::BitOr | TrmcMode::BitAnd | TrmcMode::BitXor) => {
            format!("let {acc}=0,{has}=false;")
        }
    };
    let implicit_fallthrough = match analyzer.trmc_mode {
        None => "return;".to_string(),
        _ => emit_base_return(None, analyzer.trmc_mode, const_add, source, &acc, &has),
    };
    let _ = body_src;

    Some(format!(
        "{{{preamble}{label}:while(true){{{rewritten_inner};{implicit_fallthrough}}}}}"
    ))
}
