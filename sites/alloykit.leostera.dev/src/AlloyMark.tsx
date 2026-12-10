import { useEffect, useRef, useState } from "react";
import { animateKnot } from "./knot";

interface AlloyMarkProps {
  size?: number;
  /** Listen on parent element too (useful inside wordmark links). */
  bindParent?: boolean;
}

/** Unified high-DPI fluid color-triangle mark — identical spin & fluid behavior at any size. */
export function AlloyMark({ size = 48, bindParent = false }: AlloyMarkProps) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [fallback, setFallback] = useState(false);

  useEffect(() => {
    const el = canvasRef.current;
    const ctx = el?.getContext("2d");
    if (!el || !ctx) {
      setFallback(true);
      return;
    }
    return animateKnot(el, ctx, bindParent);
  }, [bindParent]);

  if (fallback) {
    return (
      <img
        className="alloy-mark is-interactive"
        src="/alloykit.svg"
        width={size}
        height={size}
        alt=""
        aria-hidden="true"
      />
    );
  }

  return (
    <canvas
      ref={canvasRef}
      className="alloy-mark is-interactive"
      width={size}
      height={size}
      style={{ width: size, height: size }}
      aria-hidden="true"
    />
  );
}
