import { BrandIcon, type BrandIconId } from "./brandIcons";

export interface WorksWithItem {
  readonly id: BrandIconId;
  readonly name: string;
}

export const WORKS_WITH_ITEMS: readonly WorksWithItem[] = [
  { id: "effect", name: "Effect" },
  { id: "hono", name: "Hono" },
  { id: "zod", name: "Zod" },
  { id: "drizzle", name: "Drizzle" },
  { id: "xstate", name: "XState" },
  { id: "trpc", name: "tRPC" },
  { id: "vite", name: "Vite" },
  { id: "esbuild", name: "esbuild" },
  { id: "bun", name: "Bun" },
  { id: "workers", name: "Cloudflare Workers" },
  { id: "node", name: "Node.js" },
  { id: "typescript", name: "TypeScript" },
];

export function WorksWithStrip() {
  return (
    <section className="works-with" aria-label="Works with">
      <div className="container works-with-inner">
        <span className="works-with-label">WORKS WITH</span>
        <div className="works-with-viewport">
          <div className="works-with-track">
            {[0, 1].map((dup) => (
              <div
                key={dup}
                className="works-with-group"
                aria-hidden={dup === 1 ? true : undefined}
              >
                {WORKS_WITH_ITEMS.map((item) => (
                  <div key={`${dup}-${item.id}`} className="works-with-item">
                    <span className="works-with-icon">
                      <BrandIcon id={item.id} size={item.id === "effect" ? 20 : 18} />
                    </span>
                    <span className="works-with-name">{item.name}</span>
                  </div>
                ))}
              </div>
            ))}
          </div>
        </div>
      </div>
    </section>
  );
}
