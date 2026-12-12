use oxc_allocator::Allocator;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{CompressOptions, MangleOptions, Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_sourcemap::{OwnedSourceMap, SourceMapBuilder};
use oxc_span::SourceType;
use std::path::PathBuf;

/// Run Oxc's native in-process dead-code elimination, syntax compression,
/// identifier mangling, and codegen (ZERO `esbuild`, ZERO Node/Bun!).
pub fn minify_js(source: &str, mangle: bool) -> Result<String, String> {
    let (code, _) = minify_js_with_map(source, "bundle.mjs", mangle, None)?;
    Ok(code)
}

/// Run Oxc codegen (+ optional minification) and emit a chained Source Map V3 JSON when
/// `input_map_json` is provided.
pub fn minify_js_with_map(
    source: &str,
    file_path: &str,
    mangle: bool,
    input_map_json: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let allocator = Allocator::default();
    let source_type = SourceType::mjs();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(format!(
            "oxc parse error during minify: {}",
            parsed.diagnostics[0]
        ));
    }
    let mut program = parsed.program;

    let scoping = if mangle {
        let min_opts = MinifierOptions {
            mangle: Some(MangleOptions::default()),
            compress: Some(CompressOptions::smallest()),
            ..MinifierOptions::default()
        };
        Some(Minifier::new(min_opts).minify(&allocator, &mut program).scoping)
    } else {
        None
    };

    let emit_map = input_map_json.is_some();
    let codegen_opts = CodegenOptions {
        minify: mangle,
        source_map_path: emit_map.then(|| PathBuf::from(file_path)),
        ..CodegenOptions::default()
    };
    let mut cg = Codegen::new().with_options(codegen_opts);
    if let Some(sc) = scoping {
        cg = cg.with_scoping(sc);
    }
    let printed = cg.build(&program);

    let out_map = match (printed.map, input_map_json) {
        (Some(gen_map), Some(in_json)) => {
            if let Ok(in_map) = OwnedSourceMap::from_json_string(in_json) {
                Some(compose_source_maps(&in_map, &gen_map, file_path))
            } else {
                Some(gen_map.to_json_string())
            }
        }
        (Some(gen_map), None) => Some(gen_map.to_json_string()),
        (None, Some(in_json)) => Some(in_json.to_string()),
        (None, None) => None,
    };

    Ok((printed.code, out_map))
}

/// Compose `in_map` (orig TS -> bundle JS) with `gen_map` (bundle JS -> optimized JS),
/// preserving original `sources`, `sourcesContent`, and `names`!
fn compose_source_maps(
    in_map: &OwnedSourceMap,
    gen_map: &oxc_sourcemap::SourceMap,
    file_path: &str,
) -> String {
    let lookup = in_map.generate_lookup_table();
    let mut builder = SourceMapBuilder::default();
    builder.set_file(file_path);

    let mut source_id_map: Vec<Option<u32>> = Vec::new();
    for (idx, src_opt) in in_map.get_sources().enumerate() {
        let mapped = src_opt.map(|src_name| {
            let content = in_map.get_source_content(idx as u32);
            builder.add_source_and_content(src_name, content.unwrap_or(""))
        });
        source_id_map.push(mapped);
    }
    let mut name_id_map: Vec<u32> = Vec::new();
    for name in in_map.get_names() {
        name_id_map.push(builder.add_name(name));
    }

    for tok in gen_map.get_tokens() {
        let dst_line = tok.get_dst_line();
        let dst_col = tok.get_dst_col();
        let src_line = tok.get_src_line();
        let src_col = tok.get_src_col();
        if let Some(orig) = in_map.lookup_token(&lookup, src_line, src_col) {
            let mapped_src = orig
                .get_source_id()
                .and_then(|sid| source_id_map.get(sid as usize).copied().flatten());
            let mapped_name = orig
                .get_name_id()
                .and_then(|nid| name_id_map.get(nid as usize).copied());
            builder.add_token(
                dst_line,
                dst_col,
                orig.get_src_line(),
                orig.get_src_col(),
                mapped_src,
                mapped_name,
            );
        }
    }

    builder.into_sourcemap().to_json_string()
}
