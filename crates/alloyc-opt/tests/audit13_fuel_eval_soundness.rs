use alloyc_mir::apply_text_edits;
use alloyc_opt::fuel_eval::run_fuel_eval_pass;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

fn run_fuel(src: &str) -> (String, usize, usize) {
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, src, SourceType::mjs()).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "parse failed: {:?}",
        parsed.diagnostics
    );
    let out = run_fuel_eval_pass(&parsed.program, src);
    (
        apply_text_edits(src, &out.edits),
        out.compiled_sites,
        out.comptime_sites,
    )
}

#[test]
fn r13_1_2_3_utf16_string_indexing_and_char_code_at() {
    let src = r#"
function testUtf16() {
  return {
    sliceEmoji: "😀a".slice(0, 2),
    sliceRejoin: "😀a".slice(0, 1) + "😀a".slice(1, 2),
    subSwap: "😀a".substring(2, 0),
    subNeg: "😀a".substring(-5, 2),
    charAtA: "😀a".charAt(2),
    charAtNeg: "😀a".charAt(-1),
    charAtOob: "😀a".charAt(99),
    idx2: "😀a"[2],
    idx01: "😀a"["01"],
    splitEmojiLen: "😀".split("").length,
    splitHi: "😀".split("")[0].charCodeAt(0),
    splitLo: "😀".split("")[1].charCodeAt(0),
    splitEmpty: "".split("").length,
    ccNeg: Number.isNaN("abc".charCodeAt(-1)),
    ccNegInf: Number.isNaN("abc".charCodeAt(-Infinity)),
    ccPosInf: Number.isNaN("abc".charCodeAt(Infinity)),
    ccHuge: Number.isNaN("abc".charCodeAt(1e30)),
    ccNegHalf: "abc".charCodeAt(-0.5),
    ccNaN: "abc".charCodeAt(NaN),
    ccEmoji0: "😀".charCodeAt(0),
    ccEmoji1: "😀".charCodeAt(1),
  };
}
export const OUT = testUtf16();
"#;
    let (out, sites, _) = run_fuel(src);
    assert_eq!(sites, 1, "expected testUtf16() to fold:\n{out}");
    assert!(out.contains("\"sliceEmoji\":\"😀\""), "{out}");
    assert!(out.contains("\"sliceRejoin\":\"😀\""), "{out}");
    assert!(out.contains("\"subSwap\":\"😀\""), "{out}");
    assert!(out.contains("\"subNeg\":\"😀\""), "{out}");
    assert!(out.contains("\"charAtA\":\"a\""), "{out}");
    assert!(out.contains("\"charAtNeg\":\"\""), "{out}");
    assert!(out.contains("\"charAtOob\":\"\""), "{out}");
    assert!(out.contains("\"idx2\":\"a\""), "{out}");
    assert!(out.contains("\"idx01\":(void 0)"), "{out}");
    assert!(out.contains("\"splitEmojiLen\":2"), "{out}");
    assert!(out.contains("\"splitHi\":55357"), "{out}");
    assert!(out.contains("\"splitLo\":56832"), "{out}");
    assert!(out.contains("\"splitEmpty\":0"), "{out}");
    assert!(out.contains("\"ccNeg\":true"), "{out}");
    assert!(out.contains("\"ccNegInf\":true"), "{out}");
    assert!(out.contains("\"ccPosInf\":true"), "{out}");
    assert!(out.contains("\"ccHuge\":true"), "{out}");
    assert!(out.contains("\"ccNegHalf\":97"), "{out}");
    assert!(out.contains("\"ccNaN\":97"), "{out}");
    assert!(out.contains("\"ccEmoji0\":55357"), "{out}");
    assert!(out.contains("\"ccEmoji1\":56832"), "{out}");
}

#[test]
fn r13_4_5_6_second_arg_string_and_array_methods() {
    let src = r#"
function testSecondArgs() {
  return {
    starts: "hello".startsWith("ell", 1),
    startsUtf16: "😀abc".startsWith("a", 2),
    ends: "hello".endsWith("hel", 3),
    endsNeg: "hello".endsWith("h", -1),
    incl: "hello".includes("he", 2),
    idxOf: "😀a".indexOf("a"),
    idxOfPos: "banana".indexOf("na", 3),
    lastIdx: "banana".lastIndexOf("na", 3),
    lastIdxNaN: "banana".lastIndexOf("na", NaN),
    lastIdxNeg: "banana".lastIndexOf("ba", -1),
    arrIncl: [1, 2, 3].includes(1, 1),
    arrInclNeg: [1, 2, 3].includes(3, -1),
    arrInclNaN: [1, NaN, 3].includes(NaN, 1),
    arrIdx: [1, 2, 1].indexOf(1, 1),
    arrIdxHole: [, 2].indexOf(undefined),
    arrLast: [1, 2, 1].lastIndexOf(1, 1),
    arrLastUndef: [1, 2, 1].lastIndexOf(1, undefined),
    arrLastOmit: [1, 2, 1].lastIndexOf(1),
    splitLim: "a,b,c".split(",", 2),
    splitZero: "a,b,c".split(",", 0),
    splitNeg: "a,b,c".split(",", -1),
    splitUndef: "a,b".split(undefined, 1),
  };
}
export const OUT = testSecondArgs();
"#;
    let (out, sites, _) = run_fuel(src);
    assert_eq!(sites, 1, "expected testSecondArgs() to fold:\n{out}");
    assert!(out.contains("\"starts\":true"), "{out}");
    assert!(out.contains("\"startsUtf16\":true"), "{out}");
    assert!(out.contains("\"ends\":true"), "{out}");
    assert!(out.contains("\"endsNeg\":false"), "{out}");
    assert!(out.contains("\"incl\":false"), "{out}");
    assert!(out.contains("\"idxOf\":2"), "{out}");
    assert!(out.contains("\"idxOfPos\":4"), "{out}");
    assert!(out.contains("\"lastIdx\":2"), "{out}");
    assert!(out.contains("\"lastIdxNaN\":4"), "{out}");
    assert!(out.contains("\"lastIdxNeg\":0"), "{out}");
    assert!(out.contains("\"arrIncl\":false"), "{out}");
    assert!(out.contains("\"arrInclNeg\":true"), "{out}");
    assert!(out.contains("\"arrInclNaN\":true"), "{out}");
    assert!(out.contains("\"arrIdx\":2"), "{out}");
    assert!(out.contains("\"arrIdxHole\":-1"), "{out}");
    assert!(out.contains("\"arrLast\":0"), "{out}");
    assert!(out.contains("\"arrLastUndef\":0"), "{out}");
    assert!(out.contains("\"arrLastOmit\":2"), "{out}");
    assert!(out.contains("\"splitLim\":[\"a\",\"b\"]"), "{out}");
    assert!(out.contains("\"splitZero\":[]"), "{out}");
    assert!(out.contains("\"splitNeg\":[\"a\",\"b\",\"c\"]"), "{out}");
    assert!(out.contains("\"splitUndef\":[\"a,b\"]"), "{out}");
}

#[test]
fn r13_7_ecma_trim_bom_and_whitespace() {
    let src = r#"
function testTrim() {
  return {
    bom: "\uFEFFabc\uFEFF".trim(),
    start: "\uFEFF\u00A0\u2028\u3000hi\uFEFF".trimStart(),
    end: "\uFEFFhi\u2029\u2003\uFEFF".trimEnd(),
    nelKept: "\u0085x\u0085".trim().length,
  };
}
export const OUT = testTrim();
"#;
    let (out, sites, _) = run_fuel(src);
    assert_eq!(sites, 1, "expected testTrim() to fold:\n{out}");
    assert!(out.contains("\"bom\":\"abc\""), "{out}");
    assert!(out.contains("\"start\":\"hi\u{feff}\""), "{out}");
    assert!(out.contains("\"end\":\"\u{feff}hi\""), "{out}");
    assert!(out.contains("\"nelKept\":3"), "{out}");
}

#[test]
fn r13_8_9_10_11_tonumber_tostring_loose_eq_and_pow() {
    let src = r#"
function testNumbers() {
  return {
    empty: Number(""),
    ws: Number(" \t\n\uFEFF "),
    infStr: Number.isNaN(Number("inf")),
    nanStr: Number.isNaN(Number("NaN")),
    posInf: Number("+Infinity") === Infinity,
    negInf: Number("-Infinity") === -Infinity,
    hex: Number("0x10"),
    signedHex: Number.isNaN(Number("+0x10")),
    bin: Number("0b101"),
    oct: Number("0o10"),
    decLeading0: Number("010"),
    bom: Number("\uFEFF42"),
    nel: Number.isNaN(Number("\u008542")),
    dotOnly: Number.isNaN(Number(".")),
    und: Number.isNaN(Number(undefined)),
    nul: Number(null),
    boolT: Number(true),
    strBig: "" + 1e21,
    strSmall: "" + 1e-7,
    strMidBig: "" + 1e20,
    strMidSmall: "" + 1e-6,
    eqFalseZero: false == "0",
    eqFalseEmpty: false == "",
    eqTrueHex: true == " 0x1 ",
    eqHex: "0x10" == 16,
    eqInf: "inf" == Infinity,
    eqNullArr: null == [1],
    pow1: Number.isNaN(1 ** Infinity),
    powNeg1: Number.isNaN((-1) ** Infinity),
    pow1NaN: Number.isNaN(1 ** NaN),
    powNaN0: NaN ** 0,
    mpow1: Number.isNaN(Math.pow(1, -Infinity)),
    mpowNeg1: Number.isNaN(Math.pow(-1, -Infinity)),
    bitLarge: 1e20 | 0,
  };
}
export const OUT = testNumbers();
"#;
    let (out, sites, _) = run_fuel(src);
    assert_eq!(sites, 1, "expected testNumbers() to fold:\n{out}");
    assert!(out.contains("\"empty\":0"), "{out}");
    assert!(out.contains("\"ws\":0"), "{out}");
    assert!(out.contains("\"infStr\":true"), "{out}");
    assert!(out.contains("\"nanStr\":true"), "{out}");
    assert!(out.contains("\"posInf\":true"), "{out}");
    assert!(out.contains("\"negInf\":true"), "{out}");
    assert!(out.contains("\"hex\":16"), "{out}");
    assert!(out.contains("\"signedHex\":true"), "{out}");
    assert!(out.contains("\"bin\":5"), "{out}");
    assert!(out.contains("\"oct\":8"), "{out}");
    assert!(out.contains("\"decLeading0\":10"), "{out}");
    assert!(out.contains("\"bom\":42"), "{out}");
    assert!(out.contains("\"nel\":true"), "{out}");
    assert!(out.contains("\"dotOnly\":true"), "{out}");
    assert!(out.contains("\"und\":true"), "{out}");
    assert!(out.contains("\"nul\":0"), "{out}");
    assert!(out.contains("\"boolT\":1"), "{out}");
    assert!(out.contains("\"strBig\":\"1e+21\""), "{out}");
    assert!(out.contains("\"strSmall\":\"1e-7\""), "{out}");
    assert!(out.contains("\"strMidBig\":\"100000000000000000000\""), "{out}");
    assert!(out.contains("\"strMidSmall\":\"0.000001\""), "{out}");
    assert!(out.contains("\"eqFalseZero\":true"), "{out}");
    assert!(out.contains("\"eqFalseEmpty\":true"), "{out}");
    assert!(out.contains("\"eqTrueHex\":true"), "{out}");
    assert!(out.contains("\"eqHex\":true"), "{out}");
    assert!(out.contains("\"eqInf\":false"), "{out}");
    assert!(out.contains("\"eqNullArr\":false"), "{out}");
    assert!(out.contains("\"pow1\":true"), "{out}");
    assert!(out.contains("\"powNeg1\":true"), "{out}");
    assert!(out.contains("\"pow1NaN\":true"), "{out}");
    assert!(out.contains("\"powNaN0\":1"), "{out}");
    assert!(out.contains("\"mpow1\":true"), "{out}");
    assert!(out.contains("\"mpowNeg1\":true"), "{out}");
    assert!(out.contains("\"bitLarge\":1661992960"), "{out}");
}

#[test]
fn r13_12_13_14_canonical_index_uint8_and_array_hof_live_snapshot() {
    let src = r#"
import { comptime } from "@alloykit/comptime";

function testIndicesAndHof() {
  const a1 = [1, 2, 3];
  const mapMut = a1.map((x, i, arr) => {
    arr[1] = 99;
    return x;
  });
  const a2 = [1, 2];
  const mapPush = a2.map((x, i, arr) => {
    arr.push(88);
    return x * 10;
  });
  const a3 = [1, 2, 3];
  const mapPop = a3.map((x, i, arr) => {
    arr.pop();
    return x;
  });
  const a4 = [1, 2, 3];
  const filtMut = a4.filter((x, i, arr) => {
    arr[2] = 0;
    return x > 0;
  });
  const a5 = [1, 2, 3];
  const redMut = a5.reduce((acc, x, i, arr) => {
    arr[2] = 100;
    return acc + x;
  }, 0);
  return {
    idx01: [10, 20]["01"],
    idxPlus1: [10, 20]["+1"],
    idxNeg0: [10, 20]["-0"],
    idxMax: [10, 20]["4294967295"],
    in01: "01" in [10, 20],
    in0: "0" in [10, 20],
    inHole: "0" in [, 20],
    mapMut,
    mapPush,
    mapPop,
    filtMut,
    redMut,
  };
}

function mutateNonCanonIndex() {
  const a = [10, 20];
  a["01"] = 99;
  return a[1];
}

export const HOF = testIndicesAndHof();
export const NON_CANON_WRITE = mutateNonCanonIndex();
export const U8 = comptime(() => {
  const b = new Uint8Array(6);
  b[0] = Infinity;
  b[1] = -Infinity;
  b[2] = NaN;
  b[3] = 1e20;
  b[4] = -1.9;
  b[5] = 257.9;
  const c = new Uint8Array([Infinity, -1e20, -257, 256]);
  return {
    b: [b[0], b[1], b[2], b[3], b[4], b[5]],
    c: [c[0], c[1], c[2], c[3]],
    nonCanon: b["01"],
  };
});
"#;
    let (out, sites, comptime_sites) = run_fuel(src);
    assert_eq!(sites, 2, "expected HOF and U8 to fold (not NON_CANON_WRITE):\n{out}");
    assert_eq!(comptime_sites, 1, "{out}");
    assert!(out.contains("\"idx01\":(void 0)"), "{out}");
    assert!(out.contains("\"idxPlus1\":(void 0)"), "{out}");
    assert!(out.contains("\"idxNeg0\":(void 0)"), "{out}");
    assert!(out.contains("\"idxMax\":(void 0)"), "{out}");
    assert!(out.contains("\"in01\":false"), "{out}");
    assert!(out.contains("\"in0\":true"), "{out}");
    assert!(out.contains("\"inHole\":false"), "{out}");
    assert!(out.contains("\"mapMut\":[1,99,3]"), "{out}");
    assert!(out.contains("\"mapPush\":[10,20]"), "{out}");
    assert!(out.contains("\"mapPop\":[1,2,,]"), "{out}");
    assert!(out.contains("\"filtMut\":[1,2]"), "{out}");
    assert!(out.contains("\"redMut\":103"), "{out}");
    assert!(
        out.contains("export const NON_CANON_WRITE = mutateNonCanonIndex();"),
        "non-canonical write must abort instead of mutating a[1]:\n{out}"
    );
    assert!(out.contains("\"b\":[0,0,0,0,255,1]"), "{out}");
    assert!(out.contains("\"c\":[0,0,255,0]"), "{out}");
    assert!(out.contains("\"nonCanon\":(void 0)"), "{out}");
}
