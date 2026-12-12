/**
 * Differential oracle tests for `alloyc-adapter-vue` (Vue 3 post-bundle AOT compiler).
 *
 * Compiles bundled Vue 3 client & SSR bundles through the native `alloyc` CLI binary
 * and asserts exact runtime output parity against the unoptimized bundles across:
 *   - Static VNode hoisting & `createStaticVNode` fusion (respecting `openBlock`/`createElementBlock`)
 *   - Static & semi-static `normalizeClass` and `normalizeStyle` partial evaluation
 *   - Vue SSR AOT (`ssrRenderAttrs`, `ssrInterpolate`, adjacent `_push` folding, pure static `renderToString`)
 *   - `@vue/server-renderer` dead-library erasure
 *   - Sound fallbacks with structured `Diagnostic::fallback` JSON diagnostics
 */

import { describe, expect, test } from "bun:test";
import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);
const REPO_ROOT = resolve(import.meta.dir, "..");
const RELEASE_BIN = resolve(REPO_ROOT, "target/release/alloyc");
const ALLOYC_BIN = existsSync(RELEASE_BIN)
  ? RELEASE_BIN
  : resolve(REPO_ROOT, "target/debug/alloyc");

interface CliDiagnostic {
  readonly source: string;
  readonly kind: string;
  readonly code: string;
  readonly message: string;
}

interface CliReport {
  readonly stats: {
    readonly adapter_sites: number;
    readonly erased_packages: readonly string[];
  };
  readonly diagnostics: readonly CliDiagnostic[];
}

async function compileWithAlloycCli(
  bundleCode: string,
  options: { readonly minify?: boolean } = {},
): Promise<{
  readonly dir: string;
  readonly nativePath: string;
  readonly compiledPath: string;
  readonly compiledCode: string;
  readonly report: CliReport;
  readonly cleanup: () => Promise<void>;
}> {
  const dir = await mkdtemp(join(tmpdir(), "alloykit-vue-oracle-"));
  const nativePath = join(dir, "native.mjs");
  const compiledPath = join(dir, "compiled.mjs");
  await writeFile(nativePath, bundleCode);

  const args = [nativePath, "-o", compiledPath, "--diagnostics", "json"];
  if (options.minify === false) {
    args.push("--no-minify");
  }

  try {
    const { stderr } = await execFileAsync(ALLOYC_BIN, args, {
      cwd: REPO_ROOT,
      maxBuffer: 16 * 1024 * 1024,
    });
    const compiledCode = await readFile(compiledPath, "utf8");
    const report: CliReport = JSON.parse(stderr);
    return {
      dir,
      nativePath,
      compiledPath,
      compiledCode,
      report,
      cleanup: () => rm(dir, { recursive: true, force: true }),
    };
  } catch (err) {
    await rm(dir, { recursive: true, force: true });
    throw err;
  }
}

const VUE_SHARED_AND_SSR_RUNTIME = `
const isArray = Array.isArray;
const isString = (v) => typeof v === "string";
const isObject = (v) => v !== null && typeof v === "object";
const isFunction = (v) => typeof v === "function";
const objectToString = Object.prototype.toString;
const isOn = (k) => k.charCodeAt(0) === 111 && k.charCodeAt(1) === 110 && (k.charCodeAt(2) > 122 || k.charCodeAt(2) < 97);
const hyphenateRE = /\\B([A-Z])/g;
function hyphenate(str) { return str.replace(hyphenateRE, "-$1").toLowerCase(); }

function escapeHtml(string) {
  const str = "" + string;
  const match = /["'&<>]/.exec(str);
  if (!match) return str;
  let html = "", escaped, index, lastIndex = 0;
  for (index = match.index; index < str.length; index++) {
    switch (str.charCodeAt(index)) {
      case 34: escaped = "&quot;"; break;
      case 38: escaped = "&amp;"; break;
      case 39: escaped = "&#39;"; break;
      case 60: escaped = "&lt;"; break;
      case 62: escaped = "&gt;"; break;
      default: continue;
    }
    if (lastIndex !== index) html += str.slice(lastIndex, index);
    lastIndex = index + 1;
    html += escaped;
  }
  return lastIndex !== index ? html + str.slice(lastIndex, index) : html;
}

function normalizeClass(value) {
  let res = "";
  if (isString(value)) {
    res = value;
  } else if (isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      const normalized = normalizeClass(value[i]);
      if (normalized) res += normalized + " ";
    }
  } else if (isObject(value)) {
    for (const name in value) {
      if (value[name]) res += name + " ";
    }
  }
  return res.trim();
}

const listDelimiterRE = /;(?![^(]*\\))/g;
const propertyDelimiterRE = /:([^]+)/;
const styleCommentRE = /\\/\\*[^]*?\\*\\//g;
function parseStringStyle(cssText) {
  const ret = {};
  cssText.replace(styleCommentRE, "").split(listDelimiterRE).forEach((item) => {
    if (item) {
      const tmp = item.split(propertyDelimiterRE);
      tmp.length > 1 && (ret[tmp[0].trim()] = tmp[1].trim());
    }
  });
  return ret;
}

function normalizeStyle(value) {
  if (isArray(value)) {
    const res = {};
    for (let i = 0; i < value.length; i++) {
      const item = value[i];
      const normalized = isString(item) ? parseStringStyle(item) : normalizeStyle(item);
      if (normalized) {
        for (const key in normalized) res[key] = normalized[key];
      }
    }
    return res;
  } else if (isString(value) || isObject(value)) {
    return value;
  }
}

function stringifyStyle(styles) {
  let ret = "";
  if (!styles || isString(styles)) return ret;
  for (const key in styles) {
    const value = styles[key];
    const normalizedKey = key.startsWith("--") ? key : hyphenate(key);
    if (isArray(value)) {
      for (let i = 0; i < value.length; i++) ret += normalizedKey + ":" + value[i] + ";";
    } else if (isString(value) || typeof value === "number") {
      ret += normalizedKey + ":" + value + ";";
    }
  }
  return ret;
}

function toDisplayString(val) {
  return val == null
    ? ""
    : isArray(val) || (isObject(val) && (val.toString === objectToString || !isFunction(val.toString)))
      ? JSON.stringify(val, null, 2)
      : String(val);
}

const specialBooleanAttrs = new Set("itemscope,allowfullscreen,formnovalidate,ismap,nomodule,novalidate,readonly,async,autofocus,autoplay,controls,default,defer,disabled,hidden,inert,loop,open,required,reversed,scoped,seamless,checked,muted,multiple,selected".split(","));
const propsToAttrMap = { acceptCharset: "accept-charset", className: "class", htmlFor: "for", httpEquiv: "http-equiv" };
const ignoredProps = new Set(["", "key", "ref", "innerHTML", "textContent", "ref_key", "ref_for"]);
const voidTags = new Set("area,base,br,col,embed,hr,img,input,link,meta,param,source,track,wbr".split(","));

function ssrInterpolate(v) { return escapeHtml(toDisplayString(v)); }
function ssrRenderClass(raw) { return escapeHtml(normalizeClass(raw)); }
function ssrRenderStyle(raw) {
  if (!raw) return "";
  if (isString(raw)) return escapeHtml(raw);
  const styles = stringifyStyle(normalizeStyle(raw));
  return styles ? escapeHtml(styles) : "";
}
function ssrRenderDynamicAttr(key, value, tag) {
  if (value == null) return "";
  const t = typeof value;
  if (t !== "string" && t !== "number" && t !== "boolean") return "";
  const attrName = tag && tag.indexOf("-") > 0 ? key : propsToAttrMap[key] || key.toLowerCase();
  if (specialBooleanAttrs.has(attrName)) return (!!value || value === "") ? " " + attrName : "";
  if (/[>/="'\\u0009\\u000a\\u000c\\u0020]/.test(attrName)) return "";
  return value === "" ? " " + attrName : " " + attrName + '="' + escapeHtml(value) + '"';
}
function ssrRenderAttrs(props, tag) {
  let ret = "";
  for (const key in props) {
    if (ignoredProps.has(key) || isOn(key) || (tag === "textarea" && key === "value")) continue;
    const value = props[key];
    if (key === "class") ret += ' class="' + ssrRenderClass(value) + '"';
    else if (key === "style") ret += ' style="' + ssrRenderStyle(value) + '"';
    else ret += ssrRenderDynamicAttr(key, value, tag);
  }
  return ret;
}

const Static = Symbol("v-stc");
const blockStack = [];
let currentBlock = null;
function openBlock(disableTracking = false) { blockStack.push(currentBlock = disableTracking ? null : []); }
function setupBlock(vnode) {
  vnode.dynamicChildren = currentBlock;
  blockStack.pop();
  currentBlock = blockStack[blockStack.length - 1] || null;
  return vnode;
}
function createBaseVNode(type, props = null, children = null, patchFlag = 0, dynamicProps = null, shapeFlag = 1, isBlockNode = false) {
  const vnode = { __v_isVNode: true, type, props, children, patchFlag, dynamicProps, shapeFlag, dynamicChildren: null };
  if (currentBlock && !isBlockNode && patchFlag > 0) currentBlock.push(vnode);
  return vnode;
}
function createElementBlock(type, props, children, patchFlag, dynamicProps, shapeFlag) {
  return setupBlock(createBaseVNode(type, props, children, patchFlag, dynamicProps, shapeFlag, true));
}
function createStaticVNode(content, numberOfNodes) {
  const vnode = createBaseVNode(Static, null, content);
  vnode.staticCount = numberOfNodes;
  return vnode;
}
function withDirectives(vnode, dirs) {
  vnode.dirs = dirs;
  return vnode;
}
const Teleport = { __isTeleport: true };
function renderVNodeToHtml(v) {
  if (v == null) return "";
  if (typeof v === "string" || typeof v === "number") return escapeHtml(v);
  if (v.type === Static) return v.children;
  let out = "<" + v.type + (v.props ? ssrRenderAttrs(v.props, v.type) : "") + ">";
  if (!voidTags.has(v.type)) {
    if (Array.isArray(v.children)) {
      for (const c of v.children) out += renderVNodeToHtml(c);
    } else if (v.children != null) {
      out += renderVNodeToHtml(v.children);
    }
    out += "</" + v.type + ">";
  }
  return out;
}
function createSSRApp(comp) { return comp; }
async function renderToString(comp) {
  const unrollBuffer = (b) => b.join("");
  if (comp.ssrRender) {
    const buf = [];
    comp.ssrRender({}, (c) => buf.push(c));
    return unrollBuffer(buf);
  }
  return renderVNodeToHtml(comp.render());
}
`;

describe("alloyc-adapter-vue differential oracle", () => {
  test("client hoisting, createStaticVNode fusion, normalizeClass, normalizeStyle, and SSR parity", async () => {
    const src = `${VUE_SHARED_AND_SSR_RUNTIME}
const StaticHero = {
  render() {
    return createBaseVNode("section", { class: ["hero", { dark: true }], id: "hero" }, [
      createBaseVNode("h1", null, "AlloyKit <Vue 3>"),
      createBaseVNode("img", { src: "/icon.png", alt: "" }),
      createBaseVNode("input", { disabled: true, readonly: false })
    ]);
  }
};

export function evalClass(cond, isLarge) {
  return [
    normalizeClass(["btn", cond ? "active" : "", { disabled: false }]),
    normalizeClass(["card", { lg: isLarge, fixed: true }]),
    normalizeClass({ " a ": true, " b ": true }),
    normalizeClass([null, false, 0, undefined, "ok"]),
  ];
}

export function evalStyle(cond, color) {
  return [
    normalizeStyle({ color: "red", fontSize: "14px" }),
    normalizeStyle(["/* comment */ color: red; background: url(data:image/png;base64,a;b)", { color: "blue" }]),
    normalizeStyle([{ display: "flex" }, cond ? { fontWeight: "bold" } : null]),
    normalizeStyle(["gap: 4px", { color }]),
  ];
}

export function evalSsr(ctx) {
  const buf = [];
  function ssrRender(_ctx, _push) {
    _push(\`<div\${ssrRenderAttrs({ class: ["panel", _ctx.open ? "open" : ""], id: _ctx.id, disabled: _ctx.disabled, htmlFor: "in1", title: "" })}>\`);
    _push(\`<h2>\${ssrInterpolate("Title & <Tag>")}</h2>\`);
    _push(\`<p>\${ssrInterpolate(_ctx.body)}</p>\`);
    _push(\`</div>\`);
  }
  ssrRender(ctx, (c) => buf.push(c));
  return buf.join("");
}

export function evalStaticSsr() {
  return renderToString(createSSRApp(StaticHero));
}

export function renderPage(ctx) {
  return (openBlock(), createElementBlock("main", { class: normalizeClass(["wrap", ctx.dark ? "dark" : ""]) }, [
    createBaseVNode("header", { class: "hdr" }, [
      createBaseVNode("h1", null, "Docs"),
      createBaseVNode("p", null, "Fast & Safe")
    ]),
    createBaseVNode("hr", null),
    createBaseVNode("span", null, toDisplayString(ctx.count), 1)
  ]));
}

export function renderPageHtml(ctx) {
  return renderVNodeToHtml(renderPage(ctx));
}
`;

    const pair = await compileWithAlloycCli(src, { minify: true });
    try {
      expect(pair.report.stats.adapter_sites).toBeGreaterThanOrEqual(8);
      expect(pair.report.diagnostics.some((d) => d.code === "vue.static_vnode.fused")).toBe(true);
      expect(pair.report.diagnostics.some((d) => d.code === "vue.ssr_push.folded")).toBe(true);
      expect(pair.report.diagnostics.some((d) => d.code === "vue.ssr_component.compiled")).toBe(true);

      const nativeMod = await import(pathToFileURL(pair.nativePath).href);
      const compiledMod = await import(pathToFileURL(pair.compiledPath).href);

      for (const cond of [true, false]) {
        for (const isLarge of [true, false]) {
          expect(compiledMod.evalClass(cond, isLarge)).toEqual(nativeMod.evalClass(cond, isLarge));
        }
        expect(compiledMod.evalStyle(cond, "teal")).toEqual(nativeMod.evalStyle(cond, "teal"));
      }

      const ssrInputs = [
        { open: true, id: "a&b", disabled: true, body: "<script>x</script>" },
        { open: false, id: "", disabled: false, body: null },
        { open: true, id: null, disabled: "", body: { k: [1, 2] } },
      ];
      for (const inp of ssrInputs) {
        expect(compiledMod.evalSsr(inp)).toBe(nativeMod.evalSsr(inp));
      }

      expect(await compiledMod.evalStaticSsr()).toBe(await nativeMod.evalStaticSsr());
      expect(compiledMod.renderPageHtml({ dark: true, count: 42 })).toBe(
        nativeMod.renderPageHtml({ dark: true, count: 42 }),
      );

      // Verify hoisted createStaticVNode reuses identical VNode instance across renders
      const v1 = compiledMod.renderPage({ dark: true, count: 1 });
      const v2 = compiledMod.renderPage({ dark: false, count: 2 });
      expect(v1.children[0]).toBe(v2.children[0]);
      expect(v1.children[0].staticCount).toBe(2);
    } finally {
      await pair.cleanup();
    }
  });

  test("pure static SSR bundle erases @vue/server-renderer completely", async () => {
    const src = `${VUE_SHARED_AND_SSR_RUNTIME}
const Page = {
  ssrRender(_ctx, _push) {
    _push(\`<main\${ssrRenderAttrs({ class: ["page", "static"], id: "root" })}>\`);
    _push(\`<h1>\${ssrInterpolate("Zero-Runtime Vue SSR & AOT")}</h1>\`);
    _push(\`</main>\`);
  }
};

export function handle() {
  return renderToString(createSSRApp(Page));
}
`;

    const pair = await compileWithAlloycCli(src, { minify: true });
    try {
      expect(pair.report.stats.erased_packages).toContain("@vue/server-renderer");
      expect(pair.compiledCode).not.toContain("unrollBuffer");
      expect(pair.compiledCode).toContain("Zero-Runtime Vue SSR &amp; AOT");

      const nativeMod = await import(pathToFileURL(pair.nativePath).href);
      const compiledMod = await import(pathToFileURL(pair.compiledPath).href);
      expect(await compiledMod.handle()).toBe(await nativeMod.handle());
    } finally {
      await pair.cleanup();
    }
  });

  test("emits fallback diagnostics and preserves parity on directives, Teleport, spreads, and shadowed bindings", async () => {
    const src = `${VUE_SHARED_AND_SSR_RUNTIME}
export function runDynamic(ctx) {
  const shadowed = (normalizeClass) => normalizeClass("raw");
  const withDir = withDirectives(createBaseVNode("div", null, "dir"), [["focus", true]]);
  const teleported = createBaseVNode(Teleport, { to: "body" }, [createBaseVNode("p", null, "modal")]);
  const spreadAttrs = ssrRenderAttrs({ ...ctx.attrs });
  return {
    shadowed: shadowed((x) => "custom:" + x),
    hasDirs: Array.isArray(withDir.dirs) && withDir.dirs.length === 1,
    isTeleport: teleported.type === Teleport,
    spreadAttrs,
  };
}
`;

    const pair = await compileWithAlloycCli(src, { minify: false });
    try {
      const fallbacks = pair.report.diagnostics
        .filter((d) => d.source === "vue" && d.kind === "fallback")
        .map((d) => d.code);
      expect(fallbacks).toContain("vue.shadowed_binding.fallback");
      expect(fallbacks).toContain("vue.directive.fallback");
      expect(fallbacks).toContain("vue.builtin_component.fallback");
      expect(fallbacks).toContain("vue.dynamic_props.fallback");

      const nativeMod = await import(pathToFileURL(pair.nativePath).href);
      const compiledMod = await import(pathToFileURL(pair.compiledPath).href);
      const input = { attrs: { id: "x", class: "y" } };
      expect(compiledMod.runDynamic(input)).toEqual(nativeMod.runDynamic(input));
    } finally {
      await pair.cleanup();
    }
  });
});
