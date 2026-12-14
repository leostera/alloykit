//! A dense identity input lets the assertions compare *actual* UTF-16
//! coordinates, including cases where the optimizer moves text across files.
use alloyc_air::target::NODEJS_NODE_V8;
use alloyc_opt::{CompileOptions, compile_bundle, minify_js_with_map};
use oxc_sourcemap::{OwnedSourceMap, SourceMapBuilder};

fn identity(code: &str) -> String {
    let mut builder = SourceMapBuilder::default();
    let helper = builder.add_source_and_content("helper.ts", code);
    let main = builder.add_source_and_content("main.ts", code);
    for (line, text) in code.lines().enumerate() {
        let file = if line < 2 { helper } else { main };
        let line = line as u32;
        for col in 0..text.encode_utf16().count() as u32 {
            builder.add_token(line, col, line, col, Some(file), None);
        }
    }
    builder.into_sourcemap().to_json_string()
}

fn position(code: &str, key: &str) -> (u32, u32) {
    let before = code
        .rsplit_once(key)
        .unwrap_or_else(|| panic!("missing {key} in {code}"))
        .0;
    let line = before.bytes().filter(|c| *c == b'\n').count();
    let column = before.rsplit('\n').next().unwrap().encode_utf16().count();
    (line as u32, column as u32)
}

fn lookup(map: &str, output: &str, key: &str) -> Option<(u32, u32, u32)> {
    let (line, col) = position(output, key);
    let map = OwnedSourceMap::from_json_string(map).unwrap();
    let token = map.lookup_token(&map.generate_lookup_table(), line, col)?;
    Some((
        token.get_source_id()?,
        token.get_src_line(),
        token.get_src_col(),
    ))
}

#[test]
fn moving_an_expression_preserves_the_original_file_line_and_column() {
    let cases = [
        "export function setup(i) {\nconst big={data:new Array(1000).fill(i),tag:'abc'};\nconst tag=big.tag.length;\nconst sum=[1,2,3].map(x=>x+big.data.length);\nreturn ()=>tag+sum.missing;\n}",
        "function pick(a,b){\nreturn a.missing+b;\n}\nexport function run(x){return pick(x,3)}",
        "export function run(x){\nreturn [x,2]\n.reduce((a,v)=>a+v.missing,0)}",
        "export function run(x){\nreturn Math.max(\n...[1,x,3].map(v=>v.missing))}",
        "export function run(x){\nreturn Object.entries({first:x})\n.map(([k,v])=>v.missing).join(',')}",
        "function walk(n,x){\nif(n<=0)\nreturn [x.missing];\nreturn [n,...walk(n-1,x)]}\nexport function run(x){return walk(2,x)}",
        "function walk(n,x){\nif(n<=0)\nreturn x.missing;\nreturn walk(n-1,x)}\nexport function run(x){return walk(2,x)}",
    ];
    for code in cases {
        let map = identity(code);
        let (line, column) = position(code, "missing");
        for minify in [false, true] {
            let res = compile_bundle(
                code,
                &[],
                &CompileOptions {
                    file_path: "bundle.mjs",
                    target: NODEJS_NODE_V8,
                    source_map_json: Some(&map),
                    enable_adapters: false,
                    enable_const_fold: true,
                    minify,
                    compute_gzip_stats: false,
                },
            )
            .unwrap();
            assert!(
                res.stats.const_fold_sites > 0,
                "rewrite did not fire for {code}"
            );
            assert_eq!(
                lookup(res.source_map.as_ref().unwrap(), &res.code, "missing"),
                Some((u32::from(line >= 2), line, column)),
                "{code} -> {}",
                res.code
            );
        }
    }
}

#[test]
fn gaps_end_the_previous_mapping_even_after_joining_lines() {
    let code = "first(\nunknown()\n);";
    for mappings in ["AAAA;;AAEA", "AAAA;A;AAEA"] {
        let map =
            format!(r#"{{"version":3,"sources":["x.ts"],"names":[],"mappings":"{mappings}"}}"#);
        let out = minify_js_with_map(code, "bundle.mjs", true, Some(&map)).unwrap();
        let json = out.source_map.unwrap();
        assert!(lookup(&json, &out.code, "first").is_some());
        assert_eq!(lookup(&json, &out.code, "unknown"), None);
    }
}

#[test]
fn import_requoting_preserves_following_utf16_positions() {
    let code = r#"import('a\nb');import('🚌"x');sentinel();"#;
    let out = minify_js_with_map(code, "bundle.mjs", true, Some(&identity(code))).unwrap();
    let (line, column) = position(code, "sentinel");
    assert_eq!(
        lookup(&out.source_map.unwrap(), &out.code, "sentinel"),
        Some((0, line, column))
    );
}

#[test]
fn repeated_sources_do_not_shift_content_or_ignore_indexes() {
    let code = "first();\nsecond();\nthird();";
    let input = r#"{"version":3,"sources":["a.ts","a.ts","c.ts"],"sourcesContent":["A","B","C"],"sourceRoot":"../src/","ignoreList":[1,2],"names":["one","one","three"],"mappings":"AAAAA;ACAAC;ACAAC"}"#;
    let out = minify_js_with_map(code, "bundle.mjs", true, Some(input)).unwrap();
    let json = out.source_map.unwrap();
    let map: serde_json::Value = serde_json::from_str(&json).unwrap();
    let original: serde_json::Value = serde_json::from_str(input).unwrap();
    for field in [
        "sources",
        "sourcesContent",
        "names",
        "ignoreList",
        "sourceRoot",
    ] {
        assert_eq!(map[field], original[field], "{field}");
    }
    assert_eq!(lookup(&json, &out.code, "third"), Some((2, 0, 0)));
}

#[test]
fn conditional_spacing_keeps_branch_locations() {
    let source = "export function title(route) {\n  return route === 'home' ?\n    'Landing page' :\n    'About page';\n}";
    let map = identity(source);
    let res = compile_bundle(
        source,
        &[],
        &CompileOptions {
            file_path: "bundle.mjs",
            target: NODEJS_NODE_V8,
            source_map_json: Some(&map),
            enable_adapters: false,
            enable_const_fold: true,
            minify: true,
            compute_gzip_stats: false,
        },
    )
    .unwrap();
    let json = res.source_map.unwrap();
    assert_eq!(lookup(&json, &res.code, "Landing page"), Some((1, 2, 4)));
    assert_eq!(lookup(&json, &res.code, "About page"), Some((1, 3, 4)));
}
