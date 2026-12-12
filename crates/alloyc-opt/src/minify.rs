use crate::error::CompileError;
use crate::sourcemap::{compose_source_maps, ChainedSourceContext};
use oxc_allocator::Allocator;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{CompressOptions, MangleOptions, Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_sourcemap::OwnedSourceMap;
use oxc_span::SourceType;
use std::path::PathBuf;

/// Output of the Oxc minifier / codegen stage.
#[derive(Debug, Clone)]
pub struct MinifyOutput {
    pub code: String,
    pub source_map: Option<String>,
}

/// Options for running Oxc codegen + optional minification + chained Source Map V3 emission.
#[derive(Debug, Clone, Copy)]
pub struct MinifyOptions<'a> {
    pub file_path: &'a str,
    pub mangle: bool,
    pub input_map_json: Option<&'a str>,
}

/// Run Oxc's native in-process dead-code elimination, syntax compression,
/// identifier mangling, and codegen (ZERO `esbuild`, ZERO Node/Bun!).
pub fn minify_js(source: &str, mangle: bool) -> Result<String, CompileError> {
    let out = minify_js_with_chain(
        source,
        &MinifyOptions {
            file_path: "bundle.mjs",
            mangle,
            input_map_json: None,
        },
        None,
    )?;
    Ok(out.code)
}

/// Run Oxc codegen (+ optional minification) and emit a chained Source Map V3 JSON when
/// `input_map_json` is provided.
pub fn minify_js_with_map(
    source: &str,
    file_path: &str,
    mangle: bool,
    input_map_json: Option<&str>,
) -> Result<MinifyOutput, CompileError> {
    minify_js_with_chain(
        source,
        &MinifyOptions {
            file_path,
            mangle,
            input_map_json,
        },
        None,
    )
}

/// Run Oxc codegen (+ optional minification) and compose a multi-pass Source Map V3 JSON
/// translating post-edit spans back through `chain_ctx` to the original input bundle.
pub fn minify_js_with_chain(
    source: &str,
    options: &MinifyOptions<'_>,
    chain_ctx: Option<&ChainedSourceContext<'_>>,
) -> Result<MinifyOutput, CompileError> {
    let allocator = Allocator::default();
    let source_type = SourceType::mjs();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(CompileError::Parse {
            stage: "minify",
            message: parsed.diagnostics[0].to_string(),
        });
    }
    let mut program = parsed.program;

    let scoping = if options.mangle {
        let min_opts = MinifierOptions {
            mangle: Some(MangleOptions::default()),
            compress: Some(CompressOptions::smallest()),
            ..MinifierOptions::default()
        };
        Some(Minifier::new(min_opts).minify(&allocator, &mut program).scoping)
    } else {
        None
    };

    let emit_map = options.input_map_json.is_some();
    let codegen_opts = CodegenOptions {
        minify: options.mangle,
        source_map_path: emit_map.then(|| PathBuf::from(options.file_path)),
        ..CodegenOptions::default()
    };
    let mut cg = Codegen::new()
        .with_options(codegen_opts)
        .with_source_text(source);
    if let Some(sc) = scoping {
        cg = cg.with_scoping(sc);
    }
    let printed = cg.build(&program);

    let out_map = match (printed.map, options.input_map_json) {
        (Some(gen_map), Some(in_json)) => {
            let in_map = OwnedSourceMap::from_json_string(in_json)?;
            Some(compose_source_maps(
                &in_map,
                &gen_map,
                options.file_path,
                chain_ctx,
            ))
        }
        (Some(gen_map), None) => Some(gen_map.to_json_string()),
        (None, Some(in_json)) => Some(in_json.to_string()),
        (None, None) => None,
    };

    Ok(MinifyOutput {
        code: printed.code,
        source_map: out_map,
    })
}
