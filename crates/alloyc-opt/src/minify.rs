use oxc_allocator::Allocator;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_minifier::{CompressOptions, MangleOptions, Minifier, MinifierOptions};
use oxc_parser::Parser;
use oxc_span::SourceType;

/// Run Oxc's native in-process dead-code elimination, syntax compression,
/// identifier mangling, and codegen (ZERO `esbuild`, ZERO Node/Bun!).
pub fn minify_js(source: &str, mangle: bool) -> Result<String, String> {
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

    let min_opts = MinifierOptions {
        mangle: mangle.then(MangleOptions::default),
        compress: Some(CompressOptions::smallest()),
        ..MinifierOptions::default()
    };
    let ret = Minifier::new(min_opts).minify(&allocator, &mut program);

    let codegen_opts = CodegenOptions {
        minify: mangle,
        ..CodegenOptions::default()
    };
    let printed = Codegen::new()
        .with_options(codegen_opts)
        .with_scoping(ret.scoping)
        .build(&program);
    Ok(printed.code)
}
