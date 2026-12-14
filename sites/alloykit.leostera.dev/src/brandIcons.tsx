import type { ReactNode } from "react";
import {
  siApple,
  siBun,
  siClaude,
  siCloudflareworkers,
  siCursor,
  siDrizzle,
  siEsbuild,
  siGooglechrome,
  siHono,
  siNextdotjs,
  siNodedotjs,
  siReact,
  siSolid,
  siSvelte,
  siTrpc,
  siTypescript,
  siVite,
  siVuedotjs,
  siXstate,
  siZod,
  type SimpleIcon,
} from "simple-icons";

export type BrandIconId =
  | "effect"
  | "hono"
  | "zod"
  | "drizzle"
  | "xstate"
  | "trpc"
  | "vite"
  | "esbuild"
  | "bun"
  | "workers"
  | "node"
  | "typescript"
  | "react"
  | "vue"
  | "svelte"
  | "solid"
  | "nextjs"
  | "webkit"
  | "chromium";

const SIMPLE_ICON_MAP: Record<Exclude<BrandIconId, "effect">, SimpleIcon> = {
  hono: siHono,
  zod: siZod,
  drizzle: siDrizzle,
  xstate: siXstate,
  trpc: siTrpc,
  vite: siVite,
  esbuild: siEsbuild,
  bun: siBun,
  workers: siCloudflareworkers,
  node: siNodedotjs,
  typescript: siTypescript,
  react: siReact,
  vue: siVuedotjs,
  svelte: siSvelte,
  solid: siSolid,
  nextjs: siNextdotjs,
  webkit: siApple,
  chromium: siGooglechrome,
};

/**
 * Verbatim official brand SVGs sourced directly from `simple-icons` and
 * `effect.website/favicon.svg`. Never hand-drawn approximations.
 */
export function BrandIcon({ id, size = 16 }: { id: BrandIconId; size?: number }): ReactNode {
  if (id === "effect") {
    return (
      <svg viewBox="0 0 180 180" width={size} height={size} fill="currentColor" aria-hidden="true">
        <path
          fillRule="evenodd"
          clipRule="evenodd"
          d="M159.997 61.2667C160.058 63.2159 159.249 64.9497 157.408 65.9741L139.241 76.0758L155.742 85.3565C157.604 86.4034 158.595 88.3813 158.44 90.3561C158.584 92.3912 157.804 94.2215 155.922 95.2819L93.4411 130.239C92.1387 130.972 90.6802 131.293 89.3417 130.925C88.7428 130.761 88.2007 130.56 87.6313 130.239L25.258 95.1599C23.396 94.113 22.4059 92.1321 22.5612 90.1573C22.4172 88.1222 23.1962 86.295 25.0785 85.2345L41.7611 75.8528L23.7754 65.8506C23.2399 65.5523 22.7769 65.1817 22.3885 64.7569C22.2204 64.5958 22.0658 64.4225 21.9278 64.2372C21.7845 64.0459 21.6585 63.8441 21.553 63.6302C21.5017 63.4961 21.4542 63.362 21.4097 63.228L21.3139 62.9839L21.2468 62.7881C21.2151 62.6902 21.1872 62.5908 21.1616 62.4899L21.1193 62.3091C21.0288 61.8933 20.9896 61.4655 21.0032 61.0362C20.9421 59.087 21.7513 57.3531 23.5921 56.3288L87.3847 20.8554C87.9202 20.5571 88.7678 20.2555 89.3417 20.1455C90.1953 19.9813 90.8439 19.9238 91.6583 20.1455C92.2787 20.3144 92.8514 20.655 93.4343 20.9789L157.225 56.4523C157.32 56.5051 157.413 56.5608 157.504 56.6195C157.59 56.6738 157.673 56.7295 157.755 56.7867C157.83 56.841 157.904 56.8967 157.976 56.954C158.207 57.1362 158.419 57.3351 158.613 57.5475C158.763 57.6921 158.901 57.8442 159.027 58.0054C159.189 58.2133 159.33 58.4362 159.447 58.6727C159.498 58.8068 159.545 58.9394 159.59 59.0734C159.88 59.7648 160.021 60.5135 159.997 61.2667ZM37.8397 90.1603L90.5 120.386L143.16 90.3561L128.595 81.9958L93.3958 101.384C92.0633 102.125 91.0792 102.542 89.6313 102.252C89.0038 102.15 88.1871 101.707 87.6042 101.384L52.4787 81.812L37.8397 90.1603Z"
        />
        <path d="M25.5536 118.558C26.9879 116.145 30.1597 115.33 32.6385 116.708L90.5 149.546L148.532 116.826C151.011 115.446 154.503 116.421 155.617 118.676C156.67 121.434 156.177 124.188 153.691 125.57L93.3958 159.019C92.138 159.719 90.9246 160.238 89.6313 159.887C89.5642 159.869 89.1222 159.738 88.7625 159.598C88.58 159.527 88.0061 159.241 87.6042 159.019L27.4819 125.454C24.9933 124.07 24.1162 120.984 25.5536 118.558Z" />
      </svg>
    );
  }

  const icon = SIMPLE_ICON_MAP[id];
  return (
    <svg viewBox="0 0 24 24" width={size} height={size} fill="currentColor" aria-hidden="true">
      <path d={icon.path} />
    </svg>
  );
}

/** Verbatim official OpenAI blossom path (`@lobehub/icons-static-svg/icons/openai.svg`). */
const OPENAI_SVG_PATH =
  "M9.205 8.658v-2.26c0-.19.072-.333.238-.428l4.543-2.616c.619-.357 1.356-.523 2.117-.523 2.854 0 4.662 2.212 4.662 4.566 0 .167 0 .357-.024.547l-4.71-2.759a.797.797 0 00-.856 0l-5.97 3.473zm10.609 8.8V12.06c0-.333-.143-.57-.429-.737l-5.97-3.473 1.95-1.118a.433.433 0 01.476 0l4.543 2.617c1.309.76 2.189 2.378 2.189 3.948 0 1.808-1.07 3.473-2.76 4.163zM7.802 12.703l-1.95-1.142c-.167-.095-.239-.238-.239-.428V5.899c0-2.545 1.95-4.472 4.591-4.472 1 0 1.927.333 2.712.928L8.23 5.067c-.285.166-.428.404-.428.737v6.898zM12 15.128l-2.795-1.57v-3.33L12 8.658l2.795 1.57v3.33L12 15.128zm1.796 7.23c-1 0-1.927-.332-2.712-.927l4.686-2.712c.285-.166.428-.404.428-.737v-6.898l1.974 1.142c.167.095.238.238.238.428v5.233c0 2.545-1.974 4.472-4.614 4.472zm-5.637-5.303l-4.544-2.617c-1.308-.761-2.188-2.378-2.188-3.948A4.482 4.482 0 014.21 6.327v5.423c0 .333.143.571.428.738l5.947 3.449-1.95 1.118a.432.432 0 01-.476 0zm-.262 3.9c-2.688 0-4.662-2.021-4.662-4.519 0-.19.024-.38.047-.57l4.686 2.71c.286.167.571.167.856 0l5.97-3.448v2.26c0 .19-.07.333-.237.428l-4.543 2.616c-.619.357-1.356.523-2.117.523zm5.899 2.83a5.947 5.947 0 005.827-4.756C22.287 18.339 24 15.84 24 13.296c0-1.665-.713-3.282-1.998-4.448.119-.5.19-.999.19-1.498 0-3.401-2.759-5.947-5.946-5.947-.642 0-1.26.095-1.88.31A5.962 5.962 0 0010.205 0a5.947 5.947 0 00-5.827 4.757C1.713 5.447 0 7.945 0 10.49c0 1.666.713 3.283 1.998 4.448-.119.5-.19 1-.19 1.499 0 3.401 2.759 5.946 5.946 5.946.642 0 1.26-.095 1.88-.309a5.96 5.96 0 004.162 1.713z";

/**
 * Verbatim official coding-agent brand marks:
 * Claude (`simple-icons`), OpenAI / Codex (`openai.svg`), Cursor (`simple-icons`),
 * and OpenCode (`opencode.ai/favicon.svg`).
 */
export function AgentMarks() {
  return (
    <span className="agent-marks" aria-hidden="true">
      <svg viewBox="0 0 24 24" width="17" height="17" fill={`#${siClaude.hex}`}>
        <path d={siClaude.path} />
      </svg>
      <svg viewBox="0 0 24 24" width="17" height="17" fill="#171918" fillRule="evenodd">
        <path d={OPENAI_SVG_PATH} />
      </svg>
      <svg viewBox="0 0 24 24" width="17" height="17" fill="#171918">
        <path d={siCursor.path} />
      </svg>
      <svg viewBox="0 0 512 512" width="17" height="17" fill="none">
        <rect width="512" height="512" rx="64" fill="#131010" />
        <path d="M320 224V352H192V224H320Z" fill="#5A5858" />
        <path
          fillRule="evenodd"
          clipRule="evenodd"
          d="M384 416H128V96H384V416ZM320 160H192V352H320V160Z"
          fill="#ffffff"
        />
      </svg>
    </span>
  );
}
