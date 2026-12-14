// Run "bun run og" in the site directory. Render at the actual card size, offline.
import { mkdirSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { createCanvas, GlobalFonts } from "@napi-rs/canvas";
import { drawKnot, KNOT_CENTER, MARK_SIZE, STILL } from "../src/knot.ts";

const root = resolve(import.meta.dirname, "..");
const output = resolve(root, "public/og-v2");
const width = 1200;
const height = 630;
const ink = "#161d21";
const copper = "#c45014";
const teal = "#116d7b";

const cards = [
  ["home", "AlloyKit", "An optimizing TypeScript compiler"],
  ["benchmarks", "Benchmarks", "Bundle size, speed, and memory by runtime"],
  ["correctness", "Correctness", "How we test the compiler"],
  ["play", "Playground", "Try AlloyKit in your browser"],
  ["research", "Research", "Papers and proofs behind AlloyKit"],
  ["changelog", "Changelog", "What’s new in AlloyKit"],
];

function font(family, source, weight) {
  const file = source + "-latin-" + weight + "-normal.woff2";
  const path = resolve(root, "node_modules/@fontsource", source, "files", file);
  if (!GlobalFonts.registerFromPath(path, family)) throw new Error("Missing font " + path);
}

font("Display", "bricolage-grotesque", 800);
font("Subhead", "bricolage-grotesque", 700);
font("Mono", "ibm-plex-mono", 600);

// The site mark creates a small offscreen canvas for its fluid color field.
globalThis.document = { createElement: () => createCanvas(1, 1) };

function background(ctx) {
  ctx.fillStyle = "#f7f6f1";
  ctx.fillRect(0, 0, width, height);
  for (const [x, y, r, color] of [
    [1224, -35, 720, "#f5a36050"],
    [-25, 670, 860, "#56b0bf45"],
    [600, 185, 510, "#ffffffdd"],
  ]) {
    const light = ctx.createRadialGradient(x, y, 0, x, y, r);
    light.addColorStop(0, color);
    light.addColorStop(1, color.slice(0, 7) + "00");
    ctx.fillStyle = light;
    ctx.fillRect(0, 0, width, height);
  }
}

function star(ctx, x, y, size, color) {
  ctx.save();
  ctx.fillStyle = color;
  ctx.translate(x, y);
  ctx.rotate(0.57);
  ctx.scale(size, size);
  ctx.beginPath();
  ctx.moveTo(0, -1);
  for (let i = 0; i < 4; i++) {
    ctx.quadraticCurveTo(0.09, -0.09, 1, 0);
    ctx.rotate(Math.PI / 2);
  }
  ctx.fill();
  ctx.restore();
}

function line(ctx, color, stroke, ...points) {
  ctx.beginPath();
  ctx.strokeStyle = color;
  ctx.lineWidth = stroke;
  ctx.lineJoin = ctx.lineCap = "round";
  for (const [x, y] of points) ctx.lineTo(x, y);
  ctx.stroke();
}

function mascot(ctx, page) {
  const logo = createCanvas(MARK_SIZE * 3, MARK_SIZE * 3);
  const face = logo.getContext("2d");
  const scale = logo.width / MARK_SIZE;
  face.scale(scale, scale);
  drawKnot(face, { ...STILL, fluidTime: 11.24, happy: page === "changelog" ? 1 : 0 });
  ctx.save();
  ctx.translate(width / 2, 191);
  star(ctx, -137, -44, 13, "#ee9158");
  star(ctx, -146, 24, 10, teal);
  star(ctx, 155, -29, 13, copper);
  star(ctx, 125, -89, 5, "#35ae98");
  if (page === "benchmarks") ctx.rotate(0.13);
  if (page === "changelog") ctx.rotate(-0.09);
  const displayScale = 2.8;
  ctx.drawImage(logo, -KNOT_CENTER.x * displayScale, -KNOT_CENTER.y * displayScale,
    MARK_SIZE * displayScale, MARK_SIZE * displayScale);
  switch (page) {
    case "research":
      // Round reading glasses, centred on the eyes.
      ctx.strokeStyle = ink;
      ctx.lineWidth = 2.8;
      for (const x of [-13, 13]) {
        ctx.beginPath();
        ctx.arc(x, 4, 11, 0, 2 * Math.PI);
        ctx.stroke();
      }
      line(ctx, ink, 3, [-2, 3], [2, 3]);
      break;
    case "benchmarks":
      line(ctx, teal, 6, [-119, -19], [-69, -19]);
      line(ctx, "#ee9158", 6, [-106, -3], [-79, -3]);
      line(ctx, copper, 6, [-124, 13], [-89, 13]);
      break;
    case "play":
      line(ctx, teal, 8, [-93, -35], [-116, -14], [-93, 7]);
      line(ctx, copper, 8, [93, -35], [116, -14], [93, 7]);
      break;
    case "correctness":
      ctx.beginPath();
      ctx.arc(77, 36, 28, 0, 2 * Math.PI);
      ctx.fillStyle = "#10806c";
      ctx.fill();
      ctx.strokeStyle = "#fffefb";
      ctx.lineWidth = 5;
      ctx.stroke();
      line(ctx, "#fffefb", 6, [64, 36], [73, 45], [90, 28]);
      break;
    case "changelog":
      line(ctx, teal, 6, [-75, -68], [-64, -55]);
      line(ctx, "#ee9158", 6, [64, -56], [81, -72]);
      line(ctx, "#8c67ae", 6, [84, -34], [103, -40]);
      break;
  }
  ctx.restore();
}

function label(ctx, text, baseline, type, tracking, color, offset = 0) {
  ctx.font = type;
  ctx.letterSpacing = tracking + "px";
  const { width: length } = ctx.measureText(text);
  if (length > width - 160) throw new Error("Oversize label " + text);
  ctx.fillStyle = color;
  ctx.fillText(text, width / 2 + offset - length / 2, baseline);
  return length;
}

function render([page, title, subtitle]) {
  const canvas = createCanvas(width, height);
  const ctx = canvas.getContext("2d");
  background(ctx);
  mascot(ctx, page);
  const size = page === "home" ? 146 : 131;
  label(ctx, title, 385, "800 " + size + "px Display", -0.052 * size, ink);
  label(ctx, subtitle, 461, "700 33px Subhead", -0.88, ink);
  const url = "alloykit.leostera.dev" + (page === "home" ? "" : "/" + page);
  const length = label(ctx, url, 551, "600 32px Mono", -1.44, copper, -22);
  const right = width / 2 + length / 2 - 22;
  line(ctx, "#ce693fa6", 2, [right - length, 562], [right, 562]);
  line(ctx, copper, 4, [right + 29, 550], [right + 49, 530], [right + 30, 530]);
  line(ctx, copper, 4, [right + 49, 530], [right + 49, 549]);
  return canvas.toBuffer("image/png");
}

mkdirSync(output, { recursive: true });
for (const card of cards) writeFileSync(resolve(output, card[0] + ".png"), render(card));
