use alloyc_air::{JsonResponseSpec, StringDispatchMode, StringDispatchTable, TargetProfile};

/// Target-specific JS codegen hooks implemented by `alloyc-target-{workerd,v8,jsc,bun}`.
/// Framework adapters call these generic lowering primitives rather than hardcoding engine idioms.
pub trait TargetCodegen: Send + Sync {
    fn profile(&self) -> TargetProfile;

    /// Emit a JS expression constructing a JSON `Response` tuned for this runtime.
    fn emit_json_response(&self, spec: &JsonResponseSpec) -> String {
        emit_json_response_for_profile(spec, &self.profile())
    }

    /// Emit a JS statement dispatching `table.scrutinee_js` across `table.arms` tuned for this engine.
    fn emit_string_dispatch(&self, table: &StringDispatchTable, table_var: &str) -> String {
        emit_string_dispatch_for_profile(table, table_var, &self.profile())
    }
}

/// Safe JSON-escaped JavaScript string literal.
pub fn js_string_literal(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{}\"", s.replace('"', "\\\"")))
}

/// Default `TargetProfile`-driven JSON response lowering.
pub fn emit_json_response_for_profile(spec: &JsonResponseSpec, profile: &TargetProfile) -> String {
    let status = spec.status_js.as_deref().unwrap_or("200");
    if profile.use_fast_json_response && spec.headers_js.is_none() {
        if status == "200" {
            return format!("Response.json({})", spec.payload_js);
        }
        return format!("Response.json({},{{status:{status}}})", spec.payload_js);
    }
    match &spec.headers_js {
        Some(h) => format!(
            "new Response(JSON.stringify({}),{{status:{status},headers:{h}}})",
            spec.payload_js
        ),
        None => format!(
            "new Response(JSON.stringify({}),{{status:{status},headers:{{\"content-type\":\"application/json\"}}}})",
            spec.payload_js
        ),
    }
}

/// Default `TargetProfile`-driven string dispatch lowering (inline `if` chain below threshold,
/// or `Object.create(null)` / `Map` integer jump table above threshold).
pub fn emit_string_dispatch_for_profile(
    table: &StringDispatchTable,
    table_var: &str,
    profile: &TargetProfile,
) -> String {
    let mut out = String::new();
    if table.arms.len() < profile.string_dispatch_threshold {
        for (i, arm) in table.arms.iter().enumerate() {
            let kw = if i == 0 { "if" } else { "else if" };
            out.push_str(&format!(
                "{kw}({}==={}){{{}}}",
                table.scrutinee_js,
                js_string_literal(&arm.key),
                arm.body_js
            ));
        }
        if let Some(def) = &table.default_js {
            if table.arms.is_empty() {
                out.push_str(def);
            } else {
                out.push_str(&format!("else{{{def}}}"));
            }
        }
        return out;
    }

    match profile.string_dispatch_mode {
        StringDispatchMode::NullProtoIntSwitch => {
            let entries: Vec<String> = table
                .arms
                .iter()
                .enumerate()
                .map(|(i, a)| format!("{}:{i}", js_string_literal(&a.key)))
                .collect();
            out.push_str(&format!(
                "const {table_var}=Object.assign(Object.create(null),{{{}}});",
                entries.join(",")
            ));
            out.push_str(&format!("switch({table_var}[{}]){{", table.scrutinee_js));
        }
        StringDispatchMode::MapIntSwitch => {
            let entries: Vec<String> = table
                .arms
                .iter()
                .enumerate()
                .map(|(i, a)| format!("[{},{i}]", js_string_literal(&a.key)))
                .collect();
            out.push_str(&format!(
                "const {table_var}=new Map([{}]);",
                entries.join(",")
            ));
            out.push_str(&format!(
                "switch({table_var}.get({})){{",
                table.scrutinee_js
            ));
        }
    }
    for (i, arm) in table.arms.iter().enumerate() {
        out.push_str(&format!("case {i}:{{{}}}break;", arm.body_js));
    }
    if let Some(def) = &table.default_js {
        out.push_str(&format!("default:{{{def}}}"));
    }
    out.push('}');
    out
}
