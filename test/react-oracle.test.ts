/**
 * Differential oracle tests for React 19 (`react` + `react/jsx-runtime` + `react-dom/server`)
 * vs native Rust post-bundle `alloyc`.
 *
 * Verifies exact semantic parity across:
 *   1. Static JSX hoisting & re-render identity stability (`React.memo` render counts)
 *   2. Intrinsic & component JSX devirtualization & React 19 element shape parity
 *   3. SSR `renderToString` & `renderToStaticMarkup` byte-for-byte HTML equivalence (32 edge cases)
 *   4. Adversarial soundness (mutated props, getters with side effects, shadowed bindings,
 *      `Symbol.for` React 18/19 version mismatch, spread bailout, Hooks/Context/Suspense/ErrorBoundary)
 *   5. Zero-eval invariant & ready-to-flip optimization assertions (`ALLOYKIT_ASSERT_REACT_OPT=1`)
 */

import { afterAll, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import * as fc from "fast-check";
import { compileNativeBundleWithOracle, type OracleCompileResult } from "./_alloyc-harness.ts";

const REPO_ROOT = resolve(import.meta.dir, "..");
const NODE_PATHS = [join(REPO_ROOT, "node_modules")];

/**
 * Flip to `true` (or set `ALLOYKIT_ASSERT_REACT_OPT=1`) once `alloyc-adapter-react`
 * lands on `main` to additionally assert static JSX hoisting identity, JSX devirtualization,
 * and SSR specialization metrics alongside 100% differential semantic parity.
 */
const ASSERT_REACT_OPT = process.env.ALLOYKIT_ASSERT_REACT_OPT === "1";

interface ReactPairResult<TMod> {
  readonly nativeCode: string;
  readonly compiledCode: string;
  readonly opt: OracleCompileResult;
  readonly nativeMod: TMod;
  readonly compiledMod: TMod;
  readonly cleanup: () => Promise<void>;
}

async function buildReactPair<TMod>(src: string): Promise<ReactPairResult<TMod>> {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-react-oracle-"));
  const entry = join(dir, "app.tsx");
  const nOut = join(dir, "native.mjs");
  const cOut = join(dir, "compiled.mjs");
  await writeFile(entry, src);

  await esbuild.build({
    entryPoints: [entry],
    bundle: true,
    format: "esm",
    platform: "neutral",
    mainFields: ["module", "main"],
    conditions: ["workerd", "browser", "import", "default"],
    define: {
      "process.env.NODE_ENV": '"production"',
    },
    jsx: "automatic",
    nodePaths: NODE_PATHS,
    sourcemap: true,
    outfile: nOut,
  });

  const nativeCode = await readFile(nOut, "utf8");
  const nativeMap = await readFile(`${nOut}.map`, "utf8");
  const opt = await compileNativeBundleWithOracle(nativeCode, {
    filePath: nOut,
    sourceMap: nativeMap,
    minify: true,
  });
  const compiledCode = opt.code;
  await writeFile(cOut, compiledCode);

  const nativeMod = (await import(pathToFileURL(nOut).href)) as TMod;
  const compiledMod = (await import(pathToFileURL(cOut).href)) as TMod;

  return {
    nativeCode,
    compiledCode,
    opt,
    nativeMod,
    compiledMod,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

function assertZeroEval(code: string): void {
  expect(code).not.toMatch(/\beval\s*\(/);
  expect(code).not.toMatch(/\bnew\s+Function\b/);
}

afterAll(async () => {
  await esbuild.stop();
});

// ─────────────────────────────────────────────────────────────────────────────
// 1. Static JSX hoisting & re-render identity stability (`React.memo`)
// ─────────────────────────────────────────────────────────────────────────────

interface MemoSuiteMod {
  readonly runMemoPrimitiveStable: () => { renders: number; htmls: string[] };
  readonly runMemoStaticJsxProp: () => {
    renders: number;
    propIdentityStable: boolean;
    htmls: string[];
  };
  readonly runMemoDynamicJsxProp: () => {
    renders: number;
    propIdentityStable: boolean;
    htmls: string[];
  };
  readonly runStaticWithRefNotHoisted: () => {
    distinctRefsOk: boolean;
    refAttached: boolean;
    html: string;
  };
  readonly runStaticWithKeyPreserved: () => {
    keys: Array<string | null>;
    keyInProps: boolean[];
    html: string;
    staticHtml: string;
  };
}

describe("React 19 differential oracle: static JSX hoisting & React.memo stability", () => {
  test("React.memo render counts, identity stability, dynamic capture bailout, ref & key preservation", async () => {
    const src = `
import React from "react";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

// Exact React shallowEqual implementation used by React.memo when compare === null
function shallowEqual(a: Record<string, unknown>, b: Record<string, unknown>): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== "object" || a === null || typeof b !== "object" || b === null) return false;
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  if (keysA.length !== keysB.length) return false;
  for (let i = 0; i < keysA.length; i++) {
    const k = keysA[i]!;
    if (!Object.prototype.hasOwnProperty.call(b, k) || !Object.is(a[k], b[k])) return false;
  }
  return true;
}

// Drives a React.memo component across multiple parent renders using React's exact
// memoization predicate (compare ?? shallowEqual) and renders each step via SSR.
function driveMemoReconciliation<P extends Record<string, unknown>>(
  renderParent: (tick: number) => React.ReactElement<P>,
  ticks: number[],
): { htmls: string[]; propsSeen: P[] } {
  let prevProps: P | null = null;
  let prevOut: React.ReactElement | null = null;
  const htmls: string[] = [];
  const propsSeen: P[] = [];

  for (const tick of ticks) {
    const el = renderParent(tick);
    const memoType = el.type as unknown as {
      $$typeof: symbol;
      type: (p: P) => React.ReactElement;
      compare: ((a: P, b: P) => boolean) | null;
    };
    const nextProps = el.props;
    propsSeen.push(nextProps);
    const cmp = memoType.compare ?? shallowEqual;
    if (prevProps !== null && prevOut !== null && cmp(prevProps, nextProps)) {
      htmls.push(renderToString(prevOut));
    } else {
      prevProps = nextProps;
      prevOut = memoType.type(nextProps);
      htmls.push(renderToString(prevOut));
    }
  }
  return { htmls, propsSeen };
}

export function runMemoPrimitiveStable() {
  let renders = 0;
  const Card = React.memo(function Card({ title }: { title: string }) {
    renders++;
    return <section className="card"><h2>{title}</h2></section>;
  });
  const { htmls } = driveMemoReconciliation((_tick) => <Card title="Static Title" />, [0, 1, 2]);
  return { renders, htmls };
}

export function runMemoStaticJsxProp() {
  let renders = 0;
  const Card = React.memo(function Card({ badge, title }: { badge: React.ReactNode; title: string }) {
    renders++;
    return <article data-card="1">{badge}<span>{title}</span></article>;
  });
  const { htmls, propsSeen } = driveMemoReconciliation(
    (_tick) => <Card title="Plan" badge={<em className="pro">PRO</em>} />,
    [0, 1, 2],
  );
  const propIdentityStable =
    Object.is(propsSeen[0]!.badge, propsSeen[1]!.badge) &&
    Object.is(propsSeen[1]!.badge, propsSeen[2]!.badge);
  return { renders, propIdentityStable, htmls };
}

export function runMemoDynamicJsxProp() {
  let renders = 0;
  const Card = React.memo(function Card({ badge }: { badge: React.ReactNode }) {
    renders++;
    return <article className="dyn">{badge}</article>;
  });
  const { htmls, propsSeen } = driveMemoReconciliation(
    (tick) => <Card badge={<strong>tick-{tick}</strong>} />,
    [1, 2, 3],
  );
  const propIdentityStable = Object.is(propsSeen[0]!.badge, propsSeen[1]!.badge);
  return { renders, propIdentityStable, htmls };
}

export function runStaticWithRefNotHoisted() {
  const r1 = React.createRef<HTMLInputElement>();
  const r2 = React.createRef<HTMLInputElement>();
  const make = (ref: React.RefObject<HTMLInputElement | null>) => (
    <input type="text" ref={ref} defaultValue="hello" />
  );
  const el1 = make(r1);
  const el2 = make(r2);
  return {
    distinctRefsOk: el1 !== el2 && el1.props.ref === r1 && el2.props.ref === r2,
    refAttached: el1.props.ref === r1,
    html: renderToString(el1),
  };
}

export function runStaticWithKeyPreserved() {
  const items = [0, 1, "two"];
  const els = items.map((k) => <li key={k} className="row">static-item</li>);
  const list = <ul>{els}</ul>;
  return {
    keys: els.map((e) => e.key),
    keyInProps: els.map((e) => "key" in (e.props as Record<string, unknown>)),
    html: renderToString(list),
    staticHtml: renderToStaticMarkup(list),
  };
}
`;
    const pair = await buildReactPair<MemoSuiteMod>(src);
    try {
      assertZeroEval(pair.compiledCode);

      // 1a. Primitive props: both native and compiled render React.memo exactly once
      const natPrim = pair.nativeMod.runMemoPrimitiveStable();
      const cmpPrim = pair.compiledMod.runMemoPrimitiveStable();
      expect(cmpPrim.htmls).toEqual(natPrim.htmls);
      expect(cmpPrim.renders).toBe(1);
      expect(natPrim.renders).toBe(1);

      // 1b. Inline static JSX prop: HTML exact match, compiled never renders MORE than native
      const natStatic = pair.nativeMod.runMemoStaticJsxProp();
      const cmpStatic = pair.compiledMod.runMemoStaticJsxProp();
      expect(cmpStatic.htmls).toEqual(natStatic.htmls);
      expect(cmpStatic.renders).toBeLessThanOrEqual(natStatic.renders);
      if (ASSERT_REACT_OPT || pair.opt.nativeStats.adapter_sites > 0) {
        // When static JSX hoisting is active, `<em className="pro">PRO</em>` is hoisted once
        // so React.memo sees stable prop identity and renders only once!
        expect(cmpStatic.propIdentityStable).toBe(true);
        expect(cmpStatic.renders).toBe(1);
      }

      // 1c. Dynamic JSX prop capturing `tick`: MUST NOT be hoisted!
      const natDyn = pair.nativeMod.runMemoDynamicJsxProp();
      const cmpDyn = pair.compiledMod.runMemoDynamicJsxProp();
      expect(cmpDyn.htmls).toEqual(natDyn.htmls);
      expect(cmpDyn.renders).toBe(3);
      expect(natDyn.renders).toBe(3);
      expect(cmpDyn.propIdentityStable).toBe(false);

      // 1d. Static JSX with ref: MUST NOT share element / clobber ref
      const natRef = pair.nativeMod.runStaticWithRefNotHoisted();
      const cmpRef = pair.compiledMod.runStaticWithRefNotHoisted();
      expect(cmpRef).toEqual(natRef);
      expect(cmpRef.distinctRefsOk).toBe(true);

      // 1e. Keyed static JSX: keys coerced to strings and stripped from props
      const natKey = pair.nativeMod.runStaticWithKeyPreserved();
      const cmpKey = pair.compiledMod.runStaticWithKeyPreserved();
      expect(cmpKey).toEqual(natKey);
      expect(cmpKey.keys).toEqual(["0", "1", "two"]);
      expect(cmpKey.keyInProps).toEqual([false, false, false]);
    } finally {
      await pair.cleanup();
    }
  });
});

// ─────────────────────────────────────────────────────────────────────────────
// 2. Intrinsic & Component JSX Devirtualization & React 19 Element Shape Parity
// ─────────────────────────────────────────────────────────────────────────────

interface ElementShapeSnapshot {
  readonly isTransitionalSymbol: boolean;
  readonly isLegacyV18Symbol: boolean;
  readonly isValidElement: boolean;
  readonly typeKind: string;
  readonly key: string | null;
  readonly keyInProps: boolean;
  readonly refInProps: boolean;
  readonly hasRefPropValue: boolean;
  readonly propKeys: string[];
  readonly html: string;
  readonly staticHtml: string;
}

interface DevirtSuiteMod {
  readonly inspectElements: () => Record<string, ElementShapeSnapshot>;
  readonly inspectSpreadBailout: () => Record<string, { html: string; staticHtml: string; key: string | null; refInProps: boolean }>;
  readonly inspectKeyPrecedence: () => {
    explicitKey: string | null;
    zeroKey: string | null;
    emptyKey: string | null;
    undefinedKey: string | null;
    configKeyStripped: boolean;
    configKeyOverridesMaybeKey: string | null;
  };
}

describe("React 19 differential oracle: JSX devirtualization & element shape parity", () => {
  test("intrinsic, component, Fragment, SVG, custom element, key/ref shape, and spread bailout", async () => {
    const src = `
import React from "react";
import { jsx, jsxs, Fragment } from "react/jsx-runtime";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

const REACT_TRANSITIONAL_ELEMENT = Symbol.for("react.transitional.element");
const REACT_LEGACY_ELEMENT = Symbol.for("react.element");

function Greeting({ name, children }: { name: string; children?: React.ReactNode }) {
  return <div className="greet">Hi {name}: {children}</div>;
}

const ForwardBox = React.forwardRef<HTMLDivElement, { label: string }>(function ForwardBox(
  { label },
  ref,
) {
  return <div ref={ref} data-fwd="1">{label}</div>;
});

class ClassBadge extends React.Component<{ text: string }> {
  override render() {
    return <span className="cls-badge">{this.props.text}</span>;
  }
}

function snapEl(el: React.ReactElement) {
  const props = el.props as Record<string, unknown>;
  const typeKind =
    typeof el.type === "string"
      ? el.type
      : el.type === Fragment
        ? "Fragment"
        : typeof el.type === "function"
          ? (el.type as { prototype?: { isReactComponent?: unknown } }).prototype?.isReactComponent
            ? "class-component"
            : "fn-component"
          : typeof el.type;
  return {
    isTransitionalSymbol: el.$$typeof === REACT_TRANSITIONAL_ELEMENT,
    isLegacyV18Symbol: el.$$typeof === REACT_LEGACY_ELEMENT,
    isValidElement: React.isValidElement(el),
    typeKind,
    key: el.key,
    keyInProps: "key" in props,
    refInProps: "ref" in props,
    hasRefPropValue: props.ref !== undefined && props.ref !== null,
    propKeys: Object.keys(props).sort(),
    html: renderToString(el),
    staticHtml: renderToStaticMarkup(el),
  };
}

export function inspectElements() {
  const cbRef = (_node: unknown) => {};
  const objRef = React.createRef<HTMLDivElement>();

  const intrinsicPlain = <div id="root" data-x="1">hello</div>;
  const intrinsicMulti = <section id="multi"><span>a</span><span>b</span>{0}</section>;
  const intrinsicWithRef = <div id="r1" ref={cbRef}>with-cb-ref</div>;
  const intrinsicWithObjRef = <div id="r2" ref={objRef} key="k-ref">with-obj-ref</div>;
  const compFn = <Greeting name="Ada" key={7}><em>ok</em></Greeting>;
  const compForward = <ForwardBox label="box" ref={objRef} />;
  const compClass = <ClassBadge text="v19" />;
  const fragShort = <><span>f1</span><span>f2</span></>;
  const fragKeyed = <React.Fragment key="fk"><p>one</p><p>two</p></React.Fragment>;
  const svgEl = (
    <svg viewBox="0 0 24 24" width={24} height={24} fill="none" stroke="currentColor" strokeWidth={2}>
      <path d="M4 12h16" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
  // Custom element (React 19 preserves standard attributes cleanly)
  const customEl = jsx("my-widget", {
    class: "custom-cls",
    "data-id": "42",
    role: "region",
    children: ["inside", " ", 99],
  });

  return {
    intrinsicPlain: snapEl(intrinsicPlain),
    intrinsicMulti: snapEl(intrinsicMulti),
    intrinsicWithRef: snapEl(intrinsicWithRef),
    intrinsicWithObjRef: snapEl(intrinsicWithObjRef),
    compFn: snapEl(compFn),
    compForward: snapEl(compForward),
    compClass: snapEl(compClass),
    fragShort: snapEl(fragShort),
    fragKeyed: snapEl(fragKeyed),
    svgEl: snapEl(svgEl),
    customEl: snapEl(customEl),
  };
}

export function inspectSpreadBailout() {
  const base: Record<string, unknown> = { id: "from-spread", className: "base", "data-a": "1" };
  const overrideAfter = <div {...base} id="explicit-wins" />;
  const spreadWins = <div id="explicit-loses" {...base} />;
  const refFn = () => {};
  const spreadWithRef = <div {...{ ref: refFn, title: "has-ref" }}>body</div>;
  const spreadDynamicKey = React.createElement("div", { ...{ key: "dyn-k", id: "dk" } }, "k-body");
  const spreadNested = <section {...base}>{jsxs("p", { children: ["a", "b"] })}</section>;

  const snap = (el: React.ReactElement) => ({
    html: renderToString(el),
    staticHtml: renderToStaticMarkup(el),
    key: el.key,
    refInProps: "ref" in (el.props as Record<string, unknown>),
  });

  return {
    overrideAfter: snap(overrideAfter),
    spreadWins: snap(spreadWins),
    spreadWithRef: snap(spreadWithRef),
    spreadDynamicKey: snap(spreadDynamicKey),
    spreadNested: snap(spreadNested),
  };
}

export function inspectKeyPrecedence() {
  const e1 = jsx("span", { id: "a" }, "explicit");
  const e2 = jsx("span", { id: "b" }, 0);
  const e3 = jsx("span", { id: "c" }, "");
  const e4 = jsx("span", { id: "d" }, undefined);
  const e5 = jsx("span", { id: "e", key: "from-config" }, "from-arg");
  return {
    explicitKey: e1.key,
    zeroKey: e2.key,
    emptyKey: e3.key,
    undefinedKey: e4.key,
    configKeyStripped: !("key" in (e5.props as Record<string, unknown>)),
    configKeyOverridesMaybeKey: e5.key,
  };
}
`;
    const pair = await buildReactPair<DevirtSuiteMod>(src);
    try {
      assertZeroEval(pair.compiledCode);

      const natEls = pair.nativeMod.inspectElements();
      const cmpEls = pair.compiledMod.inspectElements();
      expect(cmpEls).toEqual(natEls);

      // Explicitly assert React 19 shape invariants on every inspected element
      for (const [name, snap] of Object.entries(cmpEls)) {
        expect(snap.isTransitionalSymbol, `${name} must use react.transitional.element`).toBe(true);
        expect(snap.isLegacyV18Symbol, `${name} must NOT use legacy react.element`).toBe(false);
        expect(snap.isValidElement, `${name} must satisfy React.isValidElement`).toBe(true);
        expect(snap.keyInProps, `${name} must strip key from props`).toBe(false);
      }
      // React 19 keeps `ref` in `props`
      expect(cmpEls.intrinsicWithRef?.refInProps).toBe(true);
      expect(cmpEls.intrinsicWithRef?.hasRefPropValue).toBe(true);
      expect(cmpEls.intrinsicWithObjRef?.refInProps).toBe(true);
      expect(cmpEls.intrinsicWithObjRef?.key).toBe("k-ref");

      // Spread bailout parity
      expect(pair.compiledMod.inspectSpreadBailout()).toEqual(pair.nativeMod.inspectSpreadBailout());

      // Key precedence & coercion parity
      const natKeys = pair.nativeMod.inspectKeyPrecedence();
      const cmpKeys = pair.compiledMod.inspectKeyPrecedence();
      expect(cmpKeys).toEqual(natKeys);
      expect(cmpKeys.zeroKey).toBe("0");
      expect(cmpKeys.emptyKey).toBe("");
      expect(cmpKeys.undefinedKey).toBeNull();
      expect(cmpKeys.configKeyStripped).toBe(true);
      expect(cmpKeys.configKeyOverridesMaybeKey).toBe("from-config");
    } finally {
      await pair.cleanup();
    }
  });
});

// ─────────────────────────────────────────────────────────────────────────────
// 3. SSR `renderToString` & `renderToStaticMarkup` Byte-for-Byte Equivalence (32 cases)
// ─────────────────────────────────────────────────────────────────────────────

interface SsrCaseOutput {
  readonly str: string;
  readonly markup: string;
}

interface SsrMatrixMod {
  readonly runAllCases: () => Record<string, SsrCaseOutput>;
}

describe("React 19 differential oracle: SSR renderToString & renderToStaticMarkup (32 edge cases)", () => {
  test("byte-for-byte HTML parity across 32 tricky SSR edge cases", async () => {
    const src = `
import React, { createContext, useContext, useId, useMemo, useState, Suspense } from "react";
import { jsx } from "react/jsx-runtime";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

const ThemeCtx = createContext("light");
const LocaleCtx = createContext("en-US");

function Badge({ tone, label }: { tone: string; label: string }) {
  return <span className={"badge-" + tone}>{label}</span>;
}

function Card({ title, count, tags }: { title: string; count: number; tags: string[] }) {
  return (
    <article className="card" data-count={count}>
      <header>
        <h2>{title}</h2>
        <Badge tone={count > 0 ? "ok" : "zero"} label={"n=" + count} />
      </header>
      <ul>
        {tags.map((t, idx) => (
          <li key={idx}>{idx}: {t}</li>
        ))}
      </ul>
    </article>
  );
}

function NullableComp({ mode }: { mode: "null" | "false" | "str" | "num" | "arr" }) {
  if (mode === "null") return null;
  if (mode === "false") return false;
  if (mode === "str") return "raw-text";
  if (mode === "num") return 0;
  return [<i key="a">A</i>, "mid", <b key="b">B</b>];
}

function ThemedConsumer() {
  const theme = useContext(ThemeCtx);
  const locale = useContext(LocaleCtx);
  return <div data-theme={theme} lang={locale}>{theme}/{locale}</div>;
}

function HookedCounter({ initial }: { initial: number }) {
  const [val] = useState(() => initial * 2);
  const doubled = useMemo(() => val + 1, [val]);
  const id = useId();
  return <label htmlFor={id} data-v={doubled}>{val}:{doubled}</label>;
}

function both(el: React.ReactNode): { str: string; markup: string } {
  return {
    str: renderToString(el),
    markup: renderToStaticMarkup(el),
  };
}

export function runAllCases() {
  const dynName = "Alice";
  const zero = 0;
  const xssPayload = '<script>alert("xss" & \\'1\\')</script>';
  const attrXss = '"&<>\\' onmouseover="alert(1)"';

  return {
    // 1. Static nested hierarchy
    "01_static_nested": both(
      <main id="app" className="container">
        <h1>AlloyKit</h1>
        <p>Fast SSR</p>
      </main>,
    ),

    // 2. Adjacent text nodes ("<!-- -->" in renderToString, omitted in renderToStaticMarkup)
    "02_adjacent_text_nodes": both(<p>{"hello"}{" "}{"world"}{"!"}</p>),

    // 3. Mixed text + zero + negative + float numbers
    "03_text_and_numbers": both(<div>count: {zero} / {-42} / {3.14}</div>),

    // 4. Null / undefined / false / true children elided while 0 is rendered
    "04_falsy_and_boolean_children": both(
      <div>{null}{undefined}{false}{true}{""}{0}{"after"}</div>,
    ),

    // 5. Adjacent text separated by falsy/boolean children
    "05_text_separated_by_falsy": both(
      <p>{"left"}{false}{null}{undefined}{true}{"right"}</p>,
    ),

    // 6. XSS payload in text node
    "06_xss_text_escaping": both(<div className="comment">{xssPayload}</div>),

    // 7. XSS payload in attribute value
    "07_xss_attr_escaping": both(<div title={attrXss} data-raw={xssPayload}>safe</div>),

    // 8. XSS in href / aria / data attributes
    "08_xss_href_aria_data": both(
      <a href={'https://example.com/?a=1&b="2"&c=\\'3\\''} aria-label={'Say "hi" & <wave>'} data-q="<&>">
        link
      </a>,
    ),

    // 9. All HTML void tags
    "09_void_tags": both(
      <div>
        <area alt="a" shape="rect" coords="0,0,10,10" />
        <br />
        <hr className="sep" />
        <img src="/logo.png" alt='A "quoted" logo & mark' width={64} height={64} />
        <input type="email" name="u" placeholder="a@b.c" />
        <source srcSet="/a.webp 1x" type="image/webp" />
        <track kind="captions" src="/c.vtt" />
        <wbr />
      </div>,
    ),

    // 10. Boolean attributes (true emits attr="", false omits)
    "10_boolean_attrs": both(
      <form noValidate={true}>
        <input type="checkbox" disabled={true} readOnly={true} required={false} defaultChecked={true} />
        <button disabled={false} hidden={true}>Go</button>
        <details open={true}><summary>More</summary></details>
      </form>,
    ),

    // 11. Overloaded boolean attributes (download)
    "11_overloaded_boolean_attrs": both(
      <div>
        <a href="/f1" download={true}>d1</a>
        <a href="/f2" download="report.pdf">d2</a>
        <a href="/f3" download={false}>d3</a>
      </div>,
    ),

    // 12. HTML attribute name mapping (className, htmlFor, tabIndex, autoComplete)
    "12_html_attr_mapping": both(
      <div>
        <label htmlFor="email-in" className="lbl">Email</label>
        <input id="email-in" tabIndex={0} autoComplete="email" maxLength={120} spellCheck={false} />
      </div>,
    ),

    // 13. Style dimensional numeric values & zero (0 gets NO px!)
    "13_style_dimensions_and_zero": both(
      <div style={{ width: 120, height: 48, paddingTop: 12, margin: 0, borderRadius: 4, top: -8 }} />,
    ),

    // 14. Style unitless CSS numeric properties
    "14_style_unitless_numbers": both(
      <div
        style={{
          opacity: 0.75,
          zIndex: 100,
          flexGrow: 2,
          flexShrink: 0,
          fontWeight: 600,
          lineHeight: 1.4,
          order: 3,
          orphans: 2,
        }}
      />,
    ),

    // 15. Style CSS custom properties (--foo never kebab-cased or px-suffixed)
    "15_style_custom_properties": both(
      <div
        style={{
          ["--brandColor" as string]: "#0ea5e9",
          ["--cols" as string]: 4,
          backgroundColor: "var(--brandColor)",
        }}
      />,
    ),

    // 16. Style vendor prefixes & null/undefined/empty values skipped
    "16_style_vendor_and_empty": both(
      <div
        style={{
          WebkitTransform: "translateZ(0)",
          msTransition: "all 0.2s",
          color: undefined,
          background: "",
          padding: null as unknown as string,
          display: "flex",
        }}
      />,
    ),

    // 17. dangerouslySetInnerHTML raw HTML bypass
    "17_dangerously_set_inner_html": both(
      <section
        className="md"
        dangerouslySetInnerHTML={{ __html: '<b>raw &amp; <i>html</i></b><span data-x="1">!</span>' }}
      />,
    ),

    // 18. Controlled/uncontrolled textarea & select defaultValue
    "18_textarea_and_select": both(
      <div>
        <textarea defaultValue={'Line 1\\n<Line 2> & "3"'} rows={3} />
        <select defaultValue="b">
          <option value="a">Alpha</option>
          <option value="b">Beta</option>
          <option value="c">Gamma</option>
        </select>
      </div>,
    ),

    // 19. Input defaultValue & defaultChecked
    "19_input_defaults": both(
      <div>
        <input type="text" defaultValue='abc "def" <g>' />
        <input type="checkbox" defaultChecked={true} />
        <input type="radio" name="r" value="1" defaultChecked={false} />
      </div>,
    ),

    // 20. SVG attributes & nested shapes
    "20_svg_elements": both(
      <svg
        xmlns="http://www.w3.org/2000/svg"
        viewBox="0 0 100 100"
        preserveAspectRatio="xMidYMid meet"
        width={100}
        height={100}
      >
        <g fillRule="evenodd" clipPath="url(#clip0)">
          <circle cx={50} cy={50} r={40} stroke="#000" strokeWidth={3} strokeDasharray="4 2" fillOpacity={0.5} />
          <text x={50} y={55} textAnchor="middle">SVG</text>
        </g>
      </svg>,
    ),

    // 21. Custom elements
    "21_custom_elements": both(
      jsx("x-counter", {
        class: "pill",
        tabindex: "0",
        "data-step": "5",
        children: ["Count: ", 0],
      }),
    ),

    // 22. Fragment at root & nested across adjacent text boundaries
    "22_fragments_and_boundaries": both(
      <>
        <span>start</span>
        <>{"a"}{"b"}</>
        {"c"}
      </>,
    ),

    // 23. Dynamic arrays, empty arrays, and deeply nested arrays
    "23_dynamic_and_nested_arrays": both(
      <div>
        {[].map((x) => <span key={String(x)}>{String(x)}</span>)}
        {[[["deep", 0], "mid"], <em key="e">leaf</em>]}
      </div>,
    ),

    // 24. Nested components with dynamic props & lists
    "24_nested_components": both(
      <Card title={"Orders for " + dynName} count={0} tags={["urgent", "a & b", "<tag>"]} />,
    ),

    // 25. Components returning null / false / string / number 0 / array
    "25_component_return_kinds": both(
      <div>
        <NullableComp mode="null" />
        <NullableComp mode="false" />
        <NullableComp mode="str" />
        <NullableComp mode="num" />
        <NullableComp mode="arr" />
      </div>,
    ),

    // 26. Context default + nested React 19 Provider & <Ctx value={...}>
    "26_context_nested_providers": both(
      <div>
        <ThemedConsumer />
        <ThemeCtx value="dark">
          <LocaleCtx.Provider value="fr-FR">
            <ThemedConsumer />
          </LocaleCtx.Provider>
        </ThemeCtx>
      </div>,
    ),

    // 27. Hooks inside SSR (useState, useMemo, useId)
    "27_hooks_in_ssr": both(<HookedCounter initial={21} />),

    // 28. React.Suspense synchronous boundary ("<!--$-->" / "<!--/$-->" in renderToString)
    "28_suspense_sync_boundary": both(
      <Suspense fallback={<span>loading...</span>}>
        <p>ready-{dynName}</p>
      </Suspense>,
    ),

    // 29. Event handlers stripped during SSR
    "29_event_handlers_stripped": both(
      <button type="button" onClick={() => {}} onMouseEnter={() => {}} onKeyDown={() => {}}>
        Click
      </button>,
    ),

    // 30. React-internal & special attributes (key, ref, suppressHydrationWarning, data-*, aria-*)
    "30_special_and_internal_attrs": both(
      <div
        key="internal-k"
        ref={() => {}}
        suppressHydrationWarning={true}
        suppressContentEditableWarning={true}
        aria-hidden={false}
        aria-expanded={true}
        data-active={true}
        data-empty=""
      >
        ok
      </div>,
    ),

    // 31. Unicode, emoji, surrogate pairs, newlines, and <script>/<style> raw text
    "31_unicode_and_raw_text_tags": both(
      <div>
        <p>🚀 Café — 日本語 &amp; naïve</p>
        <style>{'.a > .b { content: "hi & bye"; }'}</style>
        <script>{'window.__DATA__ = {"a":"1 & 2"};'}</script>
      </div>,
    ),

    // 32. Table structure & colSpan / rowSpan / contentEditable
    "32_table_and_spans": both(
      <table>
        <thead>
          <tr><th colSpan={2} scope="col">Summary</th></tr>
        </thead>
        <tbody>
          <tr><td rowSpan={2}>A</td><td contentEditable={true} suppressContentEditableWarning={true}>B</td></tr>
          <tr><td>C</td></tr>
        </tbody>
      </table>,
    ),
  };
}
`;
    const pair = await buildReactPair<SsrMatrixMod>(src);
    try {
      assertZeroEval(pair.compiledCode);

      const natAll = pair.nativeMod.runAllCases();
      const cmpAll = pair.compiledMod.runAllCases();
      const caseNames = Object.keys(natAll);
      expect(caseNames.length).toBe(32);

      for (const name of caseNames) {
        const n = natAll[name];
        const c = cmpAll[name];
        expect(n, `missing native case ${name}`).toBeDefined();
        expect(c, `missing compiled case ${name}`).toBeDefined();
        if (!n || !c) continue;
        expect(c.str, `renderToString mismatch on ${name}`).toBe(n.str);
        expect(c.markup, `renderToStaticMarkup mismatch on ${name}`).toBe(n.markup);
      }

      // Sanity-check key React 19 SSR semantic contracts explicitly:
      expect(cmpAll["02_adjacent_text_nodes"]?.str).toContain("<!-- -->");
      expect(cmpAll["02_adjacent_text_nodes"]?.markup).not.toContain("<!-- -->");
      expect(cmpAll["04_falsy_and_boolean_children"]?.markup).toBe("<div>0after</div>");
      expect(cmpAll["06_xss_text_escaping"]?.str).not.toContain("<script>");
      expect(cmpAll["13_style_dimensions_and_zero"]?.str).toContain("margin:0");
      expect(cmpAll["13_style_dimensions_and_zero"]?.str).toContain("width:120px");
      expect(cmpAll["14_style_unitless_numbers"]?.str).toContain("opacity:0.75");
      expect(cmpAll["14_style_unitless_numbers"]?.str).toContain("z-index:100");
      expect(cmpAll["15_style_custom_properties"]?.str).toContain("--brandColor:#0ea5e9");
      expect(cmpAll["15_style_custom_properties"]?.str).toContain("--cols:4");
      expect(cmpAll["17_dangerously_set_inner_html"]?.str).toContain("<b>raw &amp; <i>html</i></b>");
      expect(cmpAll["28_suspense_sync_boundary"]?.str).toContain("<!--$-->");
      expect(cmpAll["28_suspense_sync_boundary"]?.markup).not.toContain("<!--$-->");
      expect(cmpAll["29_event_handlers_stripped"]?.str).not.toContain("onClick");
    } finally {
      await pair.cleanup();
    }
  });
});

// ─────────────────────────────────────────────────────────────────────────────
// 4. Adversarial Soundness Cases
// ─────────────────────────────────────────────────────────────────────────────

interface AdversarialSuiteMod {
  readonly testMutatedPropsIsolation: () => {
    firstIdAfterMutation: string;
    secondIdFresh: string;
    htmlSecond: string;
  };
  readonly testGetterSideEffects: () => {
    directHits: number;
    directHtml: string;
    spreadHits: number;
    spreadHtml: string;
  };
  readonly testShadowedBindings: () => {
    shadowJsx: string;
    shadowJsxs: string;
    shadowFragment: string;
    shadowRenderToString: string;
    shadowRenderToStaticMarkup: string;
    realRenderAfterShadow: string;
  };
  readonly testSymbolVersionMismatch: () => {
    v18Valid: boolean;
    v19Valid: boolean;
    v18SymbolPreserved: boolean;
    v19SymbolPreserved: boolean;
    v18RenderThrew: boolean;
    v19RenderHtml: string;
  };
  readonly testErrorBoundaryAndThrowInSsr: () => {
    directThrowMsg: string;
    boundaryThrowMsg: string;
    healthyBoundaryHtml: string;
  };
}

describe("React 19 differential oracle: adversarial soundness cases", () => {
  test("mutated props, getters with side effects, shadowed bindings, Symbol.for mismatch, and ErrorBoundary", async () => {
    const src = `
import React from "react";
import { jsx, jsxs, Fragment } from "react/jsx-runtime";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

// 1. Mutated props after creation must NOT leak across separate calls
export function testMutatedPropsIsolation() {
  const makeStatic = () => jsx("div", { id: "clean", className: "box", children: "hi" });
  const el1 = makeStatic();
  const mutableProps = el1.props as Record<string, unknown>;
  try {
    mutableProps.id = "mutated";
  } catch {
    // If frozen, mutation throws in strict mode; handle identically
  }
  const el2 = makeStatic();
  return {
    firstIdAfterMutation: String((el1.props as Record<string, unknown>).id),
    secondIdFresh: String((el2.props as Record<string, unknown>).id),
    htmlSecond: renderToString(el2),
  };
}

// 2. Getters on props with observable side effects
export function testGetterSideEffects() {
  let directHits = 0;
  const directEl = jsx("div", {
    get title() {
      directHits++;
      return "direct-" + directHits;
    },
    children: "body",
  });
  const directHtml = renderToString(directEl);

  let spreadHits = 0;
  const srcObj = {
    get "data-hit"() {
      spreadHits++;
      return "s-" + spreadHits;
    },
    className: "from-getter",
  };
  const spreadEl = <span {...srcObj}>spread</span>;
  const spreadHtml = renderToString(spreadEl);

  return { directHits, directHtml, spreadHits, spreadHtml };
}

// 3. Shadowed jsx / jsxs / Fragment / renderToString / renderToStaticMarkup bindings
export function testShadowedBindings() {
  function runWithShadowedJsx(
    jsx: (t: string, p: Record<string, unknown>) => string,
    jsxs: (t: string, p: Record<string, unknown>) => string,
    Fragment: string,
  ) {
    return {
      a: jsx("div", { id: "user-jsx" }),
      b: jsxs("ul", { count: 2 }),
      c: Fragment,
    };
  }
  const s = runWithShadowedJsx(
    (t, p) => "custom-jsx:" + t + ":" + String(p.id),
    (t, p) => "custom-jsxs:" + t + ":" + String(p.count),
    "custom-fragment-token",
  );

  let shadowRenderToString = "";
  let shadowRenderToStaticMarkup = "";
  {
    const renderToString = (x: unknown) => "shadow-rts:" + String(x);
    const renderToStaticMarkup = (x: unknown) => "shadow-rtsm:" + String(x);
    shadowRenderToString = renderToString(123);
    shadowRenderToStaticMarkup = renderToStaticMarkup(456);
  }

  // Real React imports outside the shadow block must still work cleanly
  const realRenderAfterShadow = renderToString(
    jsxs(Fragment, { children: [jsx("span", { children: "ok" }), jsx("b", { children: "!" })] }),
  );

  return {
    shadowJsx: s.a,
    shadowJsxs: s.b,
    shadowFragment: s.c,
    shadowRenderToString,
    shadowRenderToStaticMarkup,
    realRenderAfterShadow,
  };
}

// 4. Symbol.for React 18 vs React 19 element mismatch
export function testSymbolVersionMismatch() {
  const fakeV18 = {
    $$typeof: Symbol.for("react.element"),
    type: "div",
    key: null,
    ref: null,
    props: { id: "v18" },
  };
  const realV19 = <div id="v19">real</div>;
  let v18RenderThrew = false;
  try {
    renderToString(fakeV18 as unknown as React.ReactElement);
  } catch {
    v18RenderThrew = true;
  }
  return {
    v18Valid: React.isValidElement(fakeV18),
    v19Valid: React.isValidElement(realV19),
    v18SymbolPreserved: fakeV18.$$typeof === Symbol.for("react.element"),
    v19SymbolPreserved: realV19.$$typeof === Symbol.for("react.transitional.element"),
    v18RenderThrew,
    v19RenderHtml: renderToString(realV19),
  };
}

// 5. ErrorBoundary & throwing component during SSR
class SimpleErrorBoundary extends React.Component<
  { fallback: string; children: React.ReactNode },
  { hasError: boolean }
> {
  constructor(props: { fallback: string; children: React.ReactNode }) {
    super(props);
    this.state = { hasError: false };
  }
  static getDerivedStateFromError() {
    return { hasError: true };
  }
  override componentDidCatch() {
    // no-op
  }
  override render() {
    if (this.state.hasError) return <div className="err">{this.props.fallback}</div>;
    return <div className="ok">{this.props.children}</div>;
  }
}

function Exploding({ boom }: { boom: boolean }): React.ReactElement {
  if (boom) throw new Error("ssr-boom");
  return <span>calm</span>;
}

export function testErrorBoundaryAndThrowInSsr() {
  let directThrowMsg = "";
  try {
    renderToString(<Exploding boom={true} />);
  } catch (err) {
    directThrowMsg = err instanceof Error ? err.message : String(err);
  }

  let boundaryThrowMsg = "";
  try {
    // In React SSR, sync renderToString does NOT catch errors in class ErrorBoundary
    renderToString(
      <SimpleErrorBoundary fallback="caught">
        <Exploding boom={true} />
      </SimpleErrorBoundary>,
    );
  } catch (err) {
    boundaryThrowMsg = err instanceof Error ? err.message : String(err);
  }

  const healthyBoundaryHtml = renderToStaticMarkup(
    <SimpleErrorBoundary fallback="caught">
      <Exploding boom={false} />
    </SimpleErrorBoundary>,
  );

  return { directThrowMsg, boundaryThrowMsg, healthyBoundaryHtml };
}
`;
    const pair = await buildReactPair<AdversarialSuiteMod>(src);
    try {
      assertZeroEval(pair.compiledCode);

      // 4a. Mutated props isolation: second element MUST stay `"clean"`
      const natMut = pair.nativeMod.testMutatedPropsIsolation();
      const cmpMut = pair.compiledMod.testMutatedPropsIsolation();
      expect(cmpMut.secondIdFresh).toBe("clean");
      expect(cmpMut.htmlSecond).toBe(natMut.htmlSecond);
      expect(cmpMut.secondIdFresh).toBe(natMut.secondIdFresh);

      // 4b. Getter side effects: exact hit counts & rendered HTML
      const natGet = pair.nativeMod.testGetterSideEffects();
      const cmpGet = pair.compiledMod.testGetterSideEffects();
      expect(cmpGet).toEqual(natGet);
      expect(cmpGet.directHits).toBeGreaterThanOrEqual(1);
      expect(cmpGet.spreadHits).toBeGreaterThanOrEqual(1);

      // 4c. Shadowed bindings: NEVER miscompiled as React runtime
      const natShadow = pair.nativeMod.testShadowedBindings();
      const cmpShadow = pair.compiledMod.testShadowedBindings();
      expect(cmpShadow).toEqual(natShadow);
      expect(cmpShadow.shadowJsx).toBe("custom-jsx:div:user-jsx");
      expect(cmpShadow.shadowJsxs).toBe("custom-jsxs:ul:2");
      expect(cmpShadow.shadowFragment).toBe("custom-fragment-token");
      expect(cmpShadow.shadowRenderToString).toBe("shadow-rts:123");
      expect(cmpShadow.shadowRenderToStaticMarkup).toBe("shadow-rtsm:456");

      // 4d. Symbol.for React 18 vs 19 version mismatch
      const natSym = pair.nativeMod.testSymbolVersionMismatch();
      const cmpSym = pair.compiledMod.testSymbolVersionMismatch();
      expect(cmpSym).toEqual(natSym);
      expect(cmpSym.v18Valid).toBe(false);
      expect(cmpSym.v19Valid).toBe(true);
      expect(cmpSym.v18SymbolPreserved).toBe(true);
      expect(cmpSym.v19SymbolPreserved).toBe(true);
      expect(cmpSym.v18RenderThrew).toBe(true);

      // 4e. ErrorBoundary & throwing component parity
      const natErr = pair.nativeMod.testErrorBoundaryAndThrowInSsr();
      const cmpErr = pair.compiledMod.testErrorBoundaryAndThrowInSsr();
      expect(cmpErr).toEqual(natErr);
      expect(cmpErr.directThrowMsg).toBe("ssr-boom");
      expect(cmpErr.boundaryThrowMsg).toBe("ssr-boom");
      expect(cmpErr.healthyBoundaryHtml).toBe('<div class="ok"><span>calm</span></div>');
    } finally {
      await pair.cleanup();
    }
  });
});

// ─────────────────────────────────────────────────────────────────────────────
// 5. Compilation Readiness & SourceMap V3 Chaining
// ─────────────────────────────────────────────────────────────────────────────

interface ReadinessMod {
  readonly renderPage: (title: string, items: string[]) => { html: string; staticHtml: string };
}

describe("React 19 differential oracle: compilation readiness & SourceMap V3", () => {
  test("end-to-end SSR page compiles cleanly with valid chained SourceMap V3 and zero eval", async () => {
    const src = `
import React from "react";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

function Nav() {
  return (
    <nav aria-label="Primary">
      <a href="/">Home</a>
      <a href="/docs">Docs</a>
    </nav>
  );
}

function Page({ title, items }: { title: string; items: string[] }) {
  return (
    <html lang="en">
      <head>
        <meta charSet="utf-8" />
        <title>{title}</title>
      </head>
      <body>
        <Nav />
        <main>
          <h1>{title}</h1>
          <ul>
            {items.map((item, i) => (
              <li key={i} data-idx={i}>{item}</li>
            ))}
          </ul>
        </main>
      </body>
    </html>
  );
}

export function renderPage(title: string, items: string[]) {
  const tree = <Page title={title} items={items} />;
  return {
    html: renderToString(tree),
    staticHtml: renderToStaticMarkup(tree),
  };
}
`;
    const pair = await buildReactPair<ReadinessMod>(src);
    try {
      assertZeroEval(pair.compiledCode);
      expect(pair.opt.map).toBeDefined();
      expect(pair.opt.map?.version).toBe(3);

      const inputs: Array<[string, string[]]> = [
        ["AlloyKit <SSR>", ["Fast", "Sound & Safe", 'Quote "test"']],
        ["Empty", []],
        ["Numbers & Symbols", ["0", "a & b < c > d 'e'"]],
      ];

      for (const [title, items] of inputs) {
        expect(pair.compiledMod.renderPage(title, items)).toEqual(
          pair.nativeMod.renderPage(title, items),
        );
      }

      if (ASSERT_REACT_OPT) {
        // Flip check once `alloyc-adapter-react` merges:
        // Expect at least one compiled React adapter site and smaller output than native minified.
        expect(pair.opt.nativeStats.adapter_sites).toBeGreaterThan(0);
        expect(pair.compiledCode.length).toBeLessThan(pair.nativeCode.length);
      }
    } finally {
      await pair.cleanup();
    }
  });
});

// ─────────────────────────────────────────────────────────────────────────────
// 6. Property-Based Fuzzing: Dynamic Props, XSS Escaping, Styles & Lists
// ─────────────────────────────────────────────────────────────────────────────

interface FuzzMod {
  readonly renderDynamicCard: (input: {
    title: string;
    subtitle: string;
    count: number;
    disabled: boolean;
    width: number;
    opacity: number;
    tags: string[];
  }) => { str: string; markup: string };
}

describe("React 19 differential oracle: property-based SSR fuzzing", () => {
  test("50 adversarial dynamic inputs produce byte-for-byte identical renderToString & renderToStaticMarkup", async () => {
    const src = `
import React from "react";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

interface CardInput {
  title: string;
  subtitle: string;
  count: number;
  disabled: boolean;
  width: number;
  opacity: number;
  tags: string[];
}

export function renderDynamicCard(input: CardInput) {
  const tree = (
    <section
      className="fuzz-card"
      title={input.title}
      data-count={input.count}
      style={{ width: input.width, opacity: input.opacity, margin: 0 }}
    >
      <h2>{input.title}{" — "}{input.subtitle}</h2>
      <p>Items: {input.count}{input.disabled ? " (locked)" : false}</p>
      <button type="button" disabled={input.disabled}>Submit</button>
      <ul>
        {input.tags.map((tag, i) => (
          <li key={i}>{i}:{tag}</li>
        ))}
      </ul>
    </section>
  );
  return {
    str: renderToString(tree),
    markup: renderToStaticMarkup(tree),
  };
}
`;
    const pair = await buildReactPair<FuzzMod>(src);
    try {
      assertZeroEval(pair.compiledCode);

      const xssAlphabet = fc.oneof(
        fc.string({ minLength: 0, maxLength: 24 }),
        fc.constantFrom(
          '<script>alert("x")</script>',
          '"&<>\'',
          "<!-- -->",
          "",
          "0",
          "🚀 & naïve",
        ),
      );

      fc.assert(
        fc.property(
          fc.record({
            title: xssAlphabet,
            subtitle: xssAlphabet,
            count: fc.integer({ min: -10, max: 100 }),
            disabled: fc.boolean(),
            width: fc.integer({ min: 0, max: 500 }),
            opacity: fc.constantFrom(0, 0.25, 0.5, 1),
            tags: fc.array(xssAlphabet, { minLength: 0, maxLength: 5 }),
          }),
          (input) => {
            const nat = pair.nativeMod.renderDynamicCard(input);
            const cmp = pair.compiledMod.renderDynamicCard(input);
            expect(cmp.str).toBe(nat.str);
            expect(cmp.markup).toBe(nat.markup);
          },
        ),
        { numRuns: 50 },
      );
    } finally {
      await pair.cleanup();
    }
  });

  test("React.forwardRef (with ...props rest, ref stripping, ref defaults) & React.memo SSR byte-for-byte parity", async () => {
    const src = `
import React from "react";
import { renderToString, renderToStaticMarkup } from "react-dom/server";

const EmailButton = React.forwardRef<
  HTMLAnchorElement,
  React.AnchorHTMLAttributes<HTMLAnchorElement> & { target?: string }
>(({ children, target = "_blank", ...props }, ref) => (
  <a {...props} ref={ref} target={target}>{children}</a>
));

const RefProbe = React.forwardRef<HTMLSpanElement, { label: string }>((props, ref) => (
  <span ref={ref} data-ref={String(ref === null ? "null" : typeof ref)} data-has-ref={String("ref" in props)}>
    {props.label}
  </span>
));

const RefDefault = React.forwardRef<HTMLSpanElement, { label: string }>((props, ref = "DEF" as any) => (
  <span data-ref={String(ref)}>{props.label}</span>
));

const MemoCard = React.memo(
  React.forwardRef<HTMLDivElement, { title: string; id?: string }>(({ title, ...rest }, ref) => (
    <div {...rest} ref={ref}><h2>{title}</h2></div>
  )),
  () => { throw new Error("compare must never run on SSR"); },
);

export function runForwardRefMemoSsr(href: string, label: string) {
  const myRef = { current: null };
  return {
    btnStatic: renderToStaticMarkup(
      <EmailButton href={href} className="cta" data-track="hero">{label}</EmailButton>
    ),
    btnHydrated: renderToString(
      <EmailButton href={href} id="btn-1">{label}</EmailButton>
    ),
    probeNoRef: renderToString(<RefProbe label={label} />),
    probeWithRef: renderToString(<RefProbe label={label} ref={myRef} />),
    refDefault: renderToStaticMarkup(<RefDefault label={label} />),
    memoCard: renderToString(<MemoCard title={label} id="card-9" />),
  };
}
`;
    const pair = await buildReactPair<{
      runForwardRefMemoSsr: (href: string, label: string) => Record<string, string>;
    }>(src);
    try {
      assertZeroEval(pair.compiledCode);
      const nat = pair.nativeMod.runForwardRefMemoSsr("https://alloykit.dev?a=1&b=2", "Hello <World>");
      const cmp = pair.compiledMod.runForwardRefMemoSsr("https://alloykit.dev?a=1&b=2", "Hello <World>");
      expect(cmp).toEqual(nat);
      if (ASSERT_REACT_OPT || pair.opt.nativeStats.adapter_sites > 0) {
        expect(pair.compiledCode).not.toContain("react-dom/server");
      }
    } finally {
      await pair.cleanup();
    }
  });
});
