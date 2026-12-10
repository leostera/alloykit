/**
 * The AlloyKit mark: a hollow color triangle filled with a real-time 2D
 * domain-warped fluid color simulation and cute upright eyes in the cutout.
 * Hovering smoothly ramps up angular velocity while churning & mixing the fluid
 * colors inside; leaving lets it coast down slowly into a clean upright rest.
 * Honors prefers-reduced-motion.
 */

export const MARK_SIZE = 96;
export const KNOT_CENTER = { x: 48, y: 48 } as const;

export const OUTER_RADIUS = 41;
export const INNER_RADIUS = 19.5;

export const SETTLED_MS = 460;
export const BLINK_MS = 150;

/** Top speed reached while hovering (~15.5 revolutions/sec = ~98 rad/s — optical ring blur). */
export const MAX_OMEGA = 98;

export interface SpinState {
  readonly angle: number;
  readonly omega: number;
  readonly fluidTime: number;
  readonly swirl: number;
}

export const INITIAL_SPIN: SpinState = {
  angle: 0,
  omega: 0,
  fluidTime: 0,
  swirl: 0,
};

export interface KnotPose {
  /** Rotation of the triangle in radians. */
  readonly angle: number;
  /** Fluid simulation time in seconds. */
  readonly fluidTime: number;
  /** Vortex mixing intensity driven by angular speed (0..1). */
  readonly swirl: number;
  /** Uniform spring scale. */
  readonly scale: number;
  /** Eye openness (0..1). */
  readonly eyeOpen: number;
  /** Joyful ^ ^ squint at high RPM (0..1). */
  readonly happy: number;
}

export const STILL: KnotPose = {
  angle: 0,
  fluidTime: 0,
  swirl: 0,
  scale: 1,
  eyeOpen: 1,
  happy: 0,
};

const clamp = (v: number) => Math.min(1, Math.max(0, v));
const easeOutQuint = (v: number) => 1 - (1 - clamp(v)) ** 5;
const easeOutBack = (v: number) => {
  const x = clamp(v) - 1;
  const c = 1.15;
  return 1 + (c + 1) * x * x * x + c * x * x;
};

/** Returns the 3 vertices of an upward-pointing equilateral triangle rotated by angle. */
export function triangleVertices(
  radius: number,
  angle = 0,
  cx = KNOT_CENTER.x,
  cy = KNOT_CENTER.y,
): readonly [readonly [number, number], readonly [number, number], readonly [number, number]] {
  const a0 = -Math.PI / 2 + angle;
  const a1 = a0 + (Math.PI * 2) / 3;
  const a2 = a0 + (Math.PI * 4) / 3;
  return [
    [cx + Math.cos(a0) * radius, cy + Math.sin(a0) * radius],
    [cx + Math.cos(a1) * radius, cy + Math.sin(a1) * radius],
    [cx + Math.cos(a2) * radius, cy + Math.sin(a2) * radius],
  ];
}

export function entrance(ms: number): KnotPose {
  if (ms >= SETTLED_MS) return STILL;
  const p = clamp(ms / SETTLED_MS);
  const spin = easeOutQuint(p);
  return {
    angle: (-(Math.PI * 2) / 3) * (1 - spin),
    fluidTime: ms * 0.0011,
    swirl: 0.4 * (1 - spin),
    scale: 0.8 + 0.2 * easeOutBack(p),
    eyeOpen: clamp((ms - 180) / 140),
    happy: 0,
  };
}

/**
 * Pure physics step for hover ramp-up and viscous coast-down:
 * - While hovering: smoothly ramps angular speed up toward MAX_OMEGA, accelerating fluid mixing.
 * - After leaving: slowly coasts down via viscous damping and gently aligns to the nearest upright 120° symmetry.
 */
export function stepSpinPhysics(
  state: SpinState,
  dtSec: number,
  hovering: boolean,
): SpinState {
  const dt = Math.min(0.05, Math.max(0, dtSec));
  let { angle, omega, fluidTime, swirl } = state;

  if (hovering) {
    // Progressive turbine-like acceleration: starts gently, ramps smoothly up into full circle blur
    const ramp = 1 - Math.exp(-dt * 0.85);
    const accelFloor = omega < 4 ? 10 * dt : 0;
    omega = Math.min(MAX_OMEGA, omega + (MAX_OMEGA - omega) * ramp + accelFloor);
    angle += omega * dt;
  } else {
    // Slow viscous coast-down from full blur back into crisp spinning triangle blades
    omega *= Math.exp(-dt * 0.72);
    if (omega > 0.35) {
      angle += omega * dt;
    } else {
      omega = 0;
      const step = (Math.PI * 2) / 3;
      const target = Math.round(angle / step) * step;
      const diff = target - angle;
      if (Math.abs(diff) < 0.002) {
        angle = target;
      } else {
        angle += diff * (1 - Math.exp(-dt * 5.0));
      }
    }
  }

  // Fluid mixing & optical blur intensity scale directly with angular velocity
  const targetSwirl = clamp(omega / 68);
  swirl += (targetSwirl - swirl) * (1 - Math.exp(-dt * 5.5));
  fluidTime += dt * (0.75 + omega * 0.16);

  return { angle, omega, fluidTime, swirl };
}

export function blink(ms: number): number {
  return Math.sin(Math.PI * clamp(ms / BLINK_MS));
}

export type IdleMoveKind = "twirl" | "spin";

export const IDLE_MOVE_DURATION_MS: Record<IdleMoveKind, number> = {
  twirl: 920,
  spin: 1180,
};

export interface IdleMoveSample {
  readonly angleDelta: number;
  readonly swirlBoost: number;
  readonly scaleBoost: number;
  readonly happyBoost: number;
}

/**
 * Pure idle motion curve:
 * - "twirl": playful back-and-forth rock (~22° -> -15° -> +6° -> 0°) with a tiny hop.
 * - "spin": full 360° (2π) smooth spin with a touch of fluid swirl and joyful ^ ^ peak.
 */
export function sampleIdleMove(
  kind: IdleMoveKind,
  ms: number,
  direction: 1 | -1 = 1,
): IdleMoveSample {
  const duration = IDLE_MOVE_DURATION_MS[kind];
  const t = clamp(ms / duration);
  if (t <= 0 || t >= 1) {
    return { angleDelta: 0, swirlBoost: 0, scaleBoost: 0, happyBoost: 0 };
  }

  if (kind === "twirl") {
    // Damped sinusoidal rock that starts and ends smoothly at 0
    const env = Math.sin(Math.PI * t);
    const wave = Math.sin(t * Math.PI * 2.5);
    const angleDelta = direction * 0.42 * env * wave;
    return {
      angleDelta,
      swirlBoost: 0.1 * env,
      scaleBoost: 0.03 * env,
      happyBoost: 0.35 * Math.sin(Math.PI * t) ** 2,
    };
  }

  // Full 360° spin with smooth quintic ease-in-out
  const eased = t < 0.5 ? 16 * t ** 5 : 1 - (-2 * t + 2) ** 5 / 2;
  const peak = Math.sin(Math.PI * t);
  return {
    angleDelta: direction * Math.PI * 2 * eased,
    swirlBoost: 0.28 * peak * peak,
    scaleBoost: 0.05 * peak,
    happyBoost: 0.85 * peak * peak,
  };
}

/** Smooth 6-stop painter's color-triangle palette (yellow -> green -> blue -> violet -> red -> orange). */
const FLUID_PALETTE: readonly (readonly [number, number, number])[] = [
  [248, 200, 38], // sunlit yellow-gold
  [44, 154, 108], // emerald green
  [24, 96, 152], // cobalt blue
  [104, 48, 126], // rich violet
  [228, 60, 44], // vermilion red
  [242, 130, 34], // glowing orange
];

function sampleFluidPalette(u: number): readonly [number, number, number] {
  const wrapped = ((u % 1) + 1) % 1;
  const scaled = wrapped * FLUID_PALETTE.length;
  const i0 = Math.floor(scaled) % FLUID_PALETTE.length;
  const i1 = (i0 + 1) % FLUID_PALETTE.length;
  const f = scaled - Math.floor(scaled);
  const t = 0.5 - 0.5 * Math.cos(f * Math.PI);
  const c0 = FLUID_PALETTE[i0]!;
  const c1 = FLUID_PALETTE[i1]!;
  return [
    c0[0] + (c1[0] - c0[0]) * t,
    c0[1] + (c1[1] - c0[1]) * t,
    c0[2] + (c1[2] - c0[2]) * t,
  ];
}

// Reusable offscreen fluid simulation buffer (72x72 px — crisp even when zoomed in!)
const FLUID_RES = 72;
let fluidCanvas: HTMLCanvasElement | null = null;
let fluidCtx: CanvasRenderingContext2D | null = null;
let fluidImage: ImageData | null = null;

function renderFluidBuffer(time: number, swirl: number): HTMLCanvasElement | null {
  if (typeof document === "undefined") return null;
  if (!fluidCanvas) {
    fluidCanvas = document.createElement("canvas");
    fluidCanvas.width = FLUID_RES;
    fluidCanvas.height = FLUID_RES;
    fluidCtx = fluidCanvas.getContext("2d");
    if (fluidCtx) {
      fluidImage = fluidCtx.createImageData(FLUID_RES, FLUID_RES);
    }
  }
  if (!fluidCtx || !fluidImage) return null;

  const data = fluidImage.data;
  const t = time * 1.1;
  // As swirl ramps up, domain warping & vortex shear mix the colors deeply
  const vortexBoost = 0.9 + swirl * 2.6;

  let offset = 0;
  for (let py = 0; py < FLUID_RES; py++) {
    const ny = (py / (FLUID_RES - 1)) * 2 - 1;
    for (let px = 0; px < FLUID_RES; px++) {
      const nx = (px / (FLUID_RES - 1)) * 2 - 1;

      let x = nx * 1.65;
      let y = ny * 1.65;

      // Rotational vortex shear increases smoothly with spin speed
      const r = Math.hypot(x, y);
      const twist = swirl * 2.4 * Math.exp(-r * 0.5);
      if (twist > 0.001) {
        const ct = Math.cos(twist);
        const st = Math.sin(twist);
        const tx = x * ct - y * st;
        y = x * st + y * ct;
        x = tx;
      }

      // Multi-octave incompressible curl-fluid warp
      const wx1 = Math.sin(y * 2.2 + t) * 0.45 + Math.cos((x - y) * 1.7 - t * 0.8) * 0.26;
      const wy1 = Math.cos(x * 2.1 - t * 0.9) * 0.45 + Math.sin((x + y) * 1.6 + t * 0.7) * 0.26;
      x += wx1 * vortexBoost;
      y += wy1 * vortexBoost;

      const wx2 = Math.sin(y * 3.2 - t * 1.35) * (0.22 + swirl * 0.18);
      const wy2 = Math.cos(x * 3.1 + t * 1.25) * (0.22 + swirl * 0.18);
      x += wx2;
      y += wy2;

      const theta = Math.atan2(y, x);
      const wave = (0.07 + swirl * 0.1) * Math.sin(x * 2.4 + y * 2.1 - t * 1.4);
      const u = (theta + Math.PI / 2) / (Math.PI * 2) + wave;
      const [cr, cg, cb] = sampleFluidPalette(u);

      const ridge = Math.max(0, Math.sin(x * 2.8 - y * 2.5 + t * 1.1)) ** 4 * (22 + swirl * 18);

      data[offset++] = Math.min(255, cr + ridge);
      data[offset++] = Math.min(255, cg + ridge);
      data[offset++] = Math.min(255, cb + ridge);
      data[offset++] = 255;
    }
  }

  fluidCtx.putImageData(fluidImage, 0, 0);
  return fluidCanvas;
}

/**
 * Exact polar distance to an equilateral triangle of circumradius R at angle phi.
 * Blending between this and a constant circle radius yields a seamless, spike-free
 * optical transition from crisp triangle (morph=0) to pure spinning circle (morph=1).
 */
function traceMorphedTriangle(
  ctx: CanvasRenderingContext2D,
  cx: number,
  cy: number,
  circumRadius: number,
  rotation: number,
  morph: number,
  circleScale: number,
  steps = 96,
): void {
  const sector = (Math.PI * 2) / 3;
  const halfSector = Math.PI / 3;
  const inRadius = circumRadius * 0.5;
  const circleR = circumRadius * circleScale;
  // Slightly soften the triangle vertices as morph begins so corners never look spiky
  const m = clamp(morph);

  for (let i = 0; i <= steps; i++) {
    const theta = (i / steps) * Math.PI * 2;
    // Edge normals of an upward-pointing equilateral triangle are at +PI/2 (bottom), -PI/6, -5PI/6
    const edgeRel = theta - (Math.PI / 2 + rotation) + halfSector;
    const edgeMod = (((edgeRel % sector) + sector) % sector) - halfSector;
    const exactTriR = Math.min(circumRadius, inRadius / Math.max(0.5, Math.cos(edgeMod)));

    const r = exactTriR * (1 - m) + circleR * m;
    const x = cx + Math.cos(theta) * r;
    const y = cy + Math.sin(theta) * r;
    if (i === 0) ctx.moveTo(x, y);
    else ctx.lineTo(x, y);
  }
  ctx.closePath();
}

/** Draws the fluid-filled hollow color triangle + cute upright face onto a 96×96 context. */
export function drawKnot(
  ctx: CanvasRenderingContext2D,
  pose: KnotPose,
  blinkAmt = 0,
): void {
  ctx.clearRect(0, 0, MARK_SIZE, MARK_SIZE);
  ctx.save();

  const cx = KNOT_CENTER.x;
  const cy = KNOT_CENTER.y;

  if (pose.scale !== 1) {
    ctx.translate(cx, cy);
    ctx.scale(pose.scale, pose.scale);
    ctx.translate(-cx, -cy);
  }

  const fluid = renderFluidBuffer(pose.fluidTime, pose.swirl);

  // Seamless triangle-to-circle optical blur: smoothly morphs the hollow triangle
  // into a crisp spinning liquid ring with zero spiky ghost artifacts or edge clipping!
  const blur = pose.swirl;
  const morph = blur * blur * (3 - 2 * blur); // smoothstep 0..1

  const paintShape = (angle: number, alpha: number, m: number) => {
    ctx.save();
    ctx.globalAlpha = alpha;
    ctx.beginPath();
    traceMorphedTriangle(ctx, cx, cy, OUTER_RADIUS, angle, m, 0.88);
    traceMorphedTriangle(ctx, cx, cy, INNER_RADIUS, angle, m, 0.82);
    ctx.clip("evenodd");
    if (fluid) {
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = "high";
      ctx.drawImage(fluid, 0, 0, MARK_SIZE, MARK_SIZE);
    } else {
      const grad = ctx.createConicGradient(-Math.PI / 2 + angle, cx, cy);
      grad.addColorStop(0.0, "#f7c424");
      grad.addColorStop(0.16, "#2c9268");
      grad.addColorStop(0.34, "#15588c");
      grad.addColorStop(0.5, "#592d6b");
      grad.addColorStop(0.67, "#df3b2c");
      grad.addColorStop(0.84, "#ef7e22");
      grad.addColorStop(1.0, "#f7c424");
      ctx.fillStyle = grad;
      ctx.fillRect(0, 0, MARK_SIZE, MARK_SIZE);
    }
    ctx.restore();
  };

  // Soft trailing blur ONLY during mid-speed transition (fades away cleanly once full circle forms)
  const midTrail = Math.sin(Math.PI * blur) * 0.28;
  if (midTrail > 0.03) {
    paintShape(pose.angle - 0.16, midTrail, morph);
  }
  paintShape(pose.angle, 1, morph);

  // Cute upright eyes + rosy cheeks + tiny smile nestled cleanly inside the center cutout
  const fx = cx;
  const fy = cy + 2.2 * (1 - morph);
  const open = clamp(pose.eyeOpen) * (1 - clamp(blinkAmt));

  ctx.fillStyle = "rgba(240, 128, 92, 0.52)";
  ctx.beginPath();
  ctx.ellipse(fx - 7.6, fy + 2.4, 2.2, 1.4, 0, 0, Math.PI * 2);
  ctx.ellipse(fx + 7.6, fy + 2.4, 2.2, 1.4, 0, 0, Math.PI * 2);
  ctx.fill();

  const leftEyeX = fx - 4.3;
  const rightEyeX = fx + 4.3;
  const eyeY = fy - 0.8;

  if (pose.happy > 0.45) {
    ctx.strokeStyle = "#182126";
    ctx.lineWidth = 2.0;
    ctx.lineCap = "round";
    for (const ex of [leftEyeX, rightEyeX]) {
      ctx.beginPath();
      ctx.arc(ex, eyeY + 1.1, 2.4, Math.PI * 1.15, Math.PI * 1.85);
      ctx.stroke();
    }
  } else if (open > 0.18) {
    const ry = 2.5 * open;
    ctx.fillStyle = "#182126";
    for (const ex of [leftEyeX, rightEyeX]) {
      ctx.beginPath();
      ctx.ellipse(ex, eyeY, 2.35, ry, 0, 0, Math.PI * 2);
      ctx.fill();
      if (open > 0.6) {
        ctx.fillStyle = "#ffffff";
        ctx.beginPath();
        ctx.arc(ex + 0.78, eyeY - 0.8, 0.85, 0, Math.PI * 2);
        ctx.fill();
        ctx.fillStyle = "#182126";
      }
    }
  } else {
    ctx.strokeStyle = "#182126";
    ctx.lineWidth = 1.9;
    ctx.lineCap = "round";
    for (const ex of [leftEyeX, rightEyeX]) {
      ctx.beginPath();
      ctx.moveTo(ex - 2.2, eyeY);
      ctx.lineTo(ex + 2.2, eyeY);
      ctx.stroke();
    }
  }

  ctx.strokeStyle = "#182126";
  ctx.lineWidth = 1.9;
  ctx.lineCap = "round";
  ctx.beginPath();
  ctx.moveTo(fx - 2.5, fy + 2.8);
  ctx.quadraticCurveTo(fx, fy + (pose.happy > 0.45 ? 6.1 : 5.2), fx + 2.5, fy + 2.8);
  ctx.stroke();

  ctx.restore();
}

/** Runs the 60fps fluid + hover-accelerated spin physics loop; returns cleanup. */
export function animateKnot(
  canvas: HTMLCanvasElement,
  ctx: CanvasRenderingContext2D,
  bindParent = false,
): () => void {
  const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  function resize() {
    const dpr = Math.min(window.devicePixelRatio || 1, 3);
    const rect = canvas.getBoundingClientRect();
    const css = Math.max(rect.width || canvas.width || 48, 24);
    const target = Math.round(css * dpr);
    if (canvas.width !== target || canvas.height !== target) {
      canvas.width = target;
      canvas.height = target;
    }
    ctx.setTransform(target / MARK_SIZE, 0, 0, target / MARK_SIZE, 0, 0);
  }

  resize();

  if (reduced) {
    drawKnot(ctx, STILL, 0);
    return () => {};
  }

  let rafId: number | null = null;
  const startMs = performance.now();
  let lastMs = startMs;
  let state: SpinState = INITIAL_SPIN;
  let blinkStart: number | null = null;
  let nextBlink = startMs + 2600 + Math.random() * 2200;
  let idleMove: { kind: IdleMoveKind; start: number; dir: 1 | -1; baseAngle: number } | null = null;
  let nextIdleMove = startMs + 3400 + Math.random() * 4800;
  let hoverScale = 0;
  let hovering = false;

  const cancelIdleMove = (now: number) => {
    if (!idleMove) return;
    const sample = sampleIdleMove(idleMove.kind, now - idleMove.start, idleMove.dir);
    state = { ...state, angle: idleMove.baseAngle + sample.angleDelta };
    idleMove = null;
    nextIdleMove = now + 5200 + Math.random() * 5200;
  };

  const targetEl = bindParent ? (canvas.parentElement ?? canvas) : canvas;

  const onEnter = () => {
    cancelIdleMove(performance.now());
    hovering = true;
  };
  const onLeave = () => {
    hovering = false;
    nextIdleMove = performance.now() + 5800 + Math.random() * 5200;
  };
  const onClick = () => {
    cancelIdleMove(performance.now());
    // Clicking gives an immediate joyful turbine kick
    state = { ...state, omega: Math.min(MAX_OMEGA, Math.max(state.omega + 28, 36)) };
  };

  targetEl.addEventListener("pointerenter", onEnter);
  targetEl.addEventListener("pointerleave", onLeave);
  targetEl.addEventListener("click", onClick);

  const frame = (now: number) => {
    resize();
    const dtSec = Math.min(0.05, Math.max(0, (now - lastMs) / 1000));
    lastMs = now;
    const elapsed = now - startMs;

    let pose: KnotPose;
    if (elapsed < SETTLED_MS) {
      pose = entrance(elapsed);
      state = { ...state, fluidTime: pose.fluidTime };
    } else {
      if (blinkStart === null && now >= nextBlink) {
        blinkStart = now;
      }

      state = stepSpinPhysics(state, dtSec, hovering);
      hoverScale += ((hovering ? 1 : 0) - hoverScale) * (1 - Math.exp(-dtSec * 8));

      // Trigger occasional spontaneous twirl or full 360° spin while resting
      if (!hovering && state.omega === 0 && idleMove === null && now >= nextIdleMove) {
        const kind: IdleMoveKind = Math.random() < 0.42 ? "spin" : "twirl";
        const dir: 1 | -1 = Math.random() < 0.5 ? 1 : -1;
        idleMove = { kind, start: now, dir, baseAngle: state.angle };
      }

      let idleSample: IdleMoveSample = {
        angleDelta: 0,
        swirlBoost: 0,
        scaleBoost: 0,
        happyBoost: 0,
      };
      if (idleMove !== null) {
        const moveElapsed = now - idleMove.start;
        if (moveElapsed >= IDLE_MOVE_DURATION_MS[idleMove.kind]) {
          idleMove = null;
          nextIdleMove = now + 5200 + Math.random() * 5600;
        } else {
          idleSample = sampleIdleMove(idleMove.kind, moveElapsed, idleMove.dir);
        }
      }

      pose = {
        angle: (idleMove ? idleMove.baseAngle : state.angle) + idleSample.angleDelta,
        fluidTime: state.fluidTime + idleSample.swirlBoost * 0.25,
        swirl: clamp(state.swirl + idleSample.swirlBoost),
        scale: 1 + 0.045 * hoverScale + 0.03 * state.swirl + idleSample.scaleBoost,
        eyeOpen: 1,
        happy: clamp(Math.max((state.omega - 7) / 10, idleSample.happyBoost)),
      };
    }

    let blinkAmt = 0;
    if (blinkStart !== null) {
      const bdt = now - blinkStart;
      if (bdt >= BLINK_MS) {
        blinkStart = null;
        nextBlink = now + 3000 + Math.random() * 2600;
      } else {
        blinkAmt = blink(bdt);
      }
    }

    drawKnot(ctx, pose, blinkAmt);
    rafId = requestAnimationFrame(frame);
  };

  rafId = requestAnimationFrame(frame);

  return () => {
    if (rafId !== null) cancelAnimationFrame(rafId);
    targetEl.removeEventListener("pointerenter", onEnter);
    targetEl.removeEventListener("pointerleave", onLeave);
    targetEl.removeEventListener("click", onClick);
  };
}
